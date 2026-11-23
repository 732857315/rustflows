//! 屏幕图块编码：适合桌面内容的无损编码。
//!
//! - 画面切成 [`TILE`]×[`TILE`] 像素的图块，只发送与“对方已经收到的内容”不同的图块；
//! - 每个图块的 BGRA 像素用 LZ4 压缩（文字、界面压缩率高，解压极快）；
//! - 一帧可以分成多个包。发送方拒绝某个包（例如连接拥塞）时，其中的图块不计入“对方已收到”，
//!   下一帧自动重发，因此丢弃包不会造成画面错误；
//! - 静止的画面不产生任何数据。
//!
//! 包格式（大端）：`"RFT1"`、宽 u32、高 u32、帧序号 u32、图块数 u16，然后每块
//! `列 u16、行 u16、压缩长度 u32、压缩数据`。

use std::fmt;

/// 图块边长（像素）。
pub const TILE: u32 = 64;
const MAGIC: &[u8; 4] = b"RFT1";
const HEADER: usize = 4 + 4 + 4 + 4 + 2;
const TILE_HEADER: usize = 2 + 2 + 4;
/// 画面最大边长。
pub const MAX_DIMENSION: u32 = 8192;

/// 解码失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TileError {
    /// 包格式不对或被截断。
    Malformed,
    /// 尺寸超出范围。
    BadSize(u32, u32),
    /// 图块位置超出画面。
    TileOutOfRange(u16, u16),
    /// 压缩数据损坏。
    Corrupt,
}

impl fmt::Display for TileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TileError::Malformed => f.write_str("图块包格式不正确"),
            TileError::BadSize(w, h) => write!(f, "画面尺寸 {w}×{h} 超出范围"),
            TileError::TileOutOfRange(x, y) => write!(f, "图块 ({x}, {y}) 超出画面"),
            TileError::Corrupt => f.write_str("图块数据损坏"),
        }
    }
}

impl std::error::Error for TileError {}

/// 一帧 BGRA 画面（只读引用）。
#[derive(Debug, Clone, Copy)]
pub struct BgraRef<'a> {
    /// 宽（像素）。
    pub width: u32,
    /// 高（像素）。
    pub height: u32,
    /// 每行字节数（不小于宽 × 4）。
    pub stride: usize,
    /// 像素数据。
    pub data: &'a [u8],
}

impl BgraRef<'_> {
    fn valid(&self) -> bool {
        (1..=MAX_DIMENSION).contains(&self.width)
            && (1..=MAX_DIMENSION).contains(&self.height)
            && self.stride >= self.width as usize * 4
            && self.data.len() >= self.stride * (self.height as usize - 1) + self.width as usize * 4
    }
}

fn tiles_along(n: u32) -> u32 {
    n.div_ceil(TILE)
}

/// 图块在画面中的像素矩形 (x, y, w, h)。
fn tile_rect(width: u32, height: u32, tx: u32, ty: u32) -> (u32, u32, u32, u32) {
    let (x, y) = (tx * TILE, ty * TILE);
    (x, y, TILE.min(width - x), TILE.min(height - y))
}

/// 一次编码的统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EncodeStats {
    /// 与对方已收到内容不同的图块数。
    pub changed: u32,
    /// 已被接受发送的图块数。
    pub sent: u32,
    /// 发送的字节数。
    pub bytes: usize,
    /// 是否因发送方拒绝而留下未发送的图块。
    pub backlogged: bool,
}

/// 编码器：记住对方已经收到的画面。
#[derive(Debug, Default)]
pub struct TileEncoder {
    width: u32,
    height: u32,
    /// 对方已收到的画面（紧凑 BGRA）。
    reference: Vec<u8>,
    /// 每个图块对方是否已有内容。
    known: Vec<bool>,
    seq: u32,
}

impl TileEncoder {
    /// 新的编码器（第一帧发送全部图块）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 让对方重新接收完整画面（例如对方刚切换了显示器）。
    pub fn reset(&mut self) {
        self.known.iter_mut().for_each(|k| *k = false);
    }

    /// 编码一帧。每凑满约 `max_packet` 字节交给 `send`；`send` 返回 false 表示这个包没有发出，
    /// 本帧剩余的图块留到下一帧。
    pub fn encode(
        &mut self,
        frame: BgraRef<'_>,
        max_packet: usize,
        mut send: impl FnMut(Vec<u8>) -> bool,
    ) -> EncodeStats {
        let mut stats = EncodeStats::default();
        if !frame.valid() {
            return stats;
        }
        if frame.width != self.width || frame.height != self.height {
            self.width = frame.width;
            self.height = frame.height;
            self.reference = vec![0; frame.width as usize * frame.height as usize * 4];
            self.known =
                vec![false; (tiles_along(frame.width) * tiles_along(frame.height)) as usize];
        }
        self.seq = self.seq.wrapping_add(1);
        let (cols, rows) = (tiles_along(self.width), tiles_along(self.height));
        let mut packet = Packet::new(self.width, self.height, self.seq);
        let mut pending: Vec<(u32, u32)> = Vec::new();
        let row_bytes = self.width as usize * 4;
        for ty in 0..rows {
            for tx in 0..cols {
                let idx = (ty * cols + tx) as usize;
                let (x, y, w, h) = tile_rect(self.width, self.height, tx, ty);
                let changed = !self.known[idx]
                    || (0..h).any(|r| {
                        let src = (y + r) as usize * frame.stride + x as usize * 4;
                        let dst = (y + r) as usize * row_bytes + x as usize * 4;
                        let n = w as usize * 4;
                        frame.data[src..src + n] != self.reference[dst..dst + n]
                    });
                if !changed {
                    continue;
                }
                stats.changed += 1;
                if stats.backlogged {
                    continue;
                }
                let mut raw = Vec::with_capacity((w * h * 4) as usize);
                for r in 0..h {
                    let src = (y + r) as usize * frame.stride + x as usize * 4;
                    raw.extend_from_slice(&frame.data[src..src + w as usize * 4]);
                }
                packet.push(tx as u16, ty as u16, &lz4_flex::compress(&raw));
                pending.push((tx, ty));
                if packet.len() >= max_packet {
                    let bytes = packet.len();
                    if send(
                        std::mem::replace(
                            &mut packet,
                            Packet::new(self.width, self.height, self.seq),
                        )
                        .finish(),
                    ) {
                        self.commit(&frame, &pending);
                        stats.sent += pending.len() as u32;
                        stats.bytes += bytes;
                    } else {
                        stats.backlogged = true;
                    }
                    pending.clear();
                }
            }
        }
        if !pending.is_empty() && !stats.backlogged {
            let bytes = packet.len();
            if send(packet.finish()) {
                self.commit(&frame, &pending);
                stats.sent += pending.len() as u32;
                stats.bytes += bytes;
            } else {
                stats.backlogged = true;
            }
        }
        stats
    }

    fn commit(&mut self, frame: &BgraRef<'_>, tiles: &[(u32, u32)]) {
        let cols = tiles_along(self.width);
        let row_bytes = self.width as usize * 4;
        for &(tx, ty) in tiles {
            let (x, y, w, h) = tile_rect(self.width, self.height, tx, ty);
            for r in 0..h {
                let src = (y + r) as usize * frame.stride + x as usize * 4;
                let dst = (y + r) as usize * row_bytes + x as usize * 4;
                let n = w as usize * 4;
                self.reference[dst..dst + n].copy_from_slice(&frame.data[src..src + n]);
            }
            self.known[(ty * cols + tx) as usize] = true;
        }
    }
}

struct Packet {
    buf: Vec<u8>,
    count: u16,
}

impl Packet {
    fn new(width: u32, height: u32, seq: u32) -> Self {
        let mut buf = Vec::with_capacity(64 * 1024);
        buf.extend_from_slice(MAGIC);
        buf.extend_from_slice(&width.to_be_bytes());
        buf.extend_from_slice(&height.to_be_bytes());
        buf.extend_from_slice(&seq.to_be_bytes());
        buf.extend_from_slice(&0u16.to_be_bytes());
        Self { buf, count: 0 }
    }

    fn push(&mut self, tx: u16, ty: u16, data: &[u8]) {
        self.buf.extend_from_slice(&tx.to_be_bytes());
        self.buf.extend_from_slice(&ty.to_be_bytes());
        self.buf
            .extend_from_slice(&(data.len() as u32).to_be_bytes());
        self.buf.extend_from_slice(data);
        self.count += 1;
    }

    fn len(&self) -> usize {
        self.buf.len()
    }

    fn finish(mut self) -> Vec<u8> {
        self.buf[16..18].copy_from_slice(&self.count.to_be_bytes());
        self.buf
    }
}

/// 解码器：维护完整画面（紧凑 BGRA）。
#[derive(Debug, Default)]
pub struct TileDecoder {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    dirty: Option<(u32, u32, u32, u32)>,
}

impl TileDecoder {
    /// 新的解码器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 画面宽高。
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// 紧凑 BGRA 像素。
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// 取出自上次调用以来变化的区域 (x, y, w, h)。
    pub fn take_dirty(&mut self) -> Option<(u32, u32, u32, u32)> {
        self.dirty.take()
    }

    /// 应用一个包。出错时画面保持原样（已应用的图块除外）。
    pub fn apply(&mut self, packet: &[u8]) -> Result<(), TileError> {
        let rd32 = |b: &[u8], i: usize| u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let rd16 = |b: &[u8], i: usize| u16::from_be_bytes([b[i], b[i + 1]]);
        if packet.len() < HEADER || &packet[..4] != MAGIC {
            return Err(TileError::Malformed);
        }
        let (width, height) = (rd32(packet, 4), rd32(packet, 8));
        if !(1..=MAX_DIMENSION).contains(&width) || !(1..=MAX_DIMENSION).contains(&height) {
            return Err(TileError::BadSize(width, height));
        }
        if (width, height) != (self.width, self.height) {
            self.width = width;
            self.height = height;
            self.pixels = vec![0; width as usize * height as usize * 4];
            self.dirty = Some((0, 0, width, height));
        }
        let count = rd16(packet, 16);
        let mut at = HEADER;
        let row_bytes = width as usize * 4;
        for _ in 0..count {
            if packet.len() < at + TILE_HEADER {
                return Err(TileError::Malformed);
            }
            let (tx, ty) = (rd16(packet, at), rd16(packet, at + 2));
            let len = rd32(packet, at + 4) as usize;
            at += TILE_HEADER;
            if packet.len() < at + len {
                return Err(TileError::Malformed);
            }
            if u32::from(tx) >= tiles_along(width) || u32::from(ty) >= tiles_along(height) {
                return Err(TileError::TileOutOfRange(tx, ty));
            }
            let (x, y, w, h) = tile_rect(width, height, u32::from(tx), u32::from(ty));
            let raw = lz4_flex::decompress(&packet[at..at + len], (w * h * 4) as usize)
                .map_err(|_| TileError::Corrupt)?;
            if raw.len() != (w * h * 4) as usize {
                return Err(TileError::Corrupt);
            }
            for r in 0..h as usize {
                let dst = (y as usize + r) * row_bytes + x as usize * 4;
                let src = r * w as usize * 4;
                self.pixels[dst..dst + w as usize * 4]
                    .copy_from_slice(&raw[src..src + w as usize * 4]);
            }
            self.dirty = Some(match self.dirty {
                None => (x, y, w, h),
                Some((dx, dy, dw, dh)) => {
                    let (x0, y0) = (dx.min(x), dy.min(y));
                    let (x1, y1) = ((dx + dw).max(x + w), (dy + dh).max(y + h));
                    (x0, y0, x1 - x0, y1 - y0)
                }
            });
            at += len;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(w: u32, h: u32, seed: u8) -> Vec<u8> {
        (0..w * h * 4)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    fn view(data: &[u8], w: u32, h: u32) -> BgraRef<'_> {
        BgraRef {
            width: w,
            height: h,
            stride: w as usize * 4,
            data,
        }
    }

    fn run(enc: &mut TileEncoder, dec: &mut TileDecoder, f: &[u8], w: u32, h: u32) -> EncodeStats {
        enc.encode(view(f, w, h), 64 * 1024, |p| {
            dec.apply(&p).unwrap();
            true
        })
    }

    #[test]
    fn roundtrip_sends_only_changed_tiles() {
        let (w, h) = (200, 130); // 4×3 个图块，边缘图块不满
        let mut enc = TileEncoder::new();
        let mut dec = TileDecoder::new();
        let mut a = frame(w, h, 1);
        let s = run(&mut enc, &mut dec, &a, w, h);
        assert_eq!((s.changed, s.sent), (12, 12));
        assert_eq!(dec.pixels(), &a[..]);
        assert_eq!(dec.take_dirty(), Some((0, 0, w, h)));

        // 静止画面：不发送。
        let s = run(&mut enc, &mut dec, &a, w, h);
        assert_eq!((s.changed, s.bytes), (0, 0));

        // 改一个像素：只发送它所在的图块。
        let i = ((70 * w + 150) * 4) as usize;
        a[i] ^= 0xFF;
        let s = run(&mut enc, &mut dec, &a, w, h);
        assert_eq!(s.sent, 1);
        assert_eq!(dec.pixels(), &a[..]);
        assert_eq!(dec.take_dirty(), Some((128, 64, 64, 64)));
    }

    #[test]
    fn rejected_packets_are_resent_next_frame() {
        let (w, h) = (256, 256);
        let mut enc = TileEncoder::new();
        let mut dec = TileDecoder::new();
        let a = frame(w, h, 7);
        // 包很小、第二个包被拒绝：只有第一个包的图块算作已发送。
        let mut n = 0;
        let s = enc.encode(view(&a, w, h), 1, |p| {
            n += 1;
            if n == 1 {
                dec.apply(&p).unwrap();
                true
            } else {
                false
            }
        });
        assert!(s.backlogged && s.sent == 1 && s.changed == 16);
        // 下一帧（内容相同）补发剩余的 15 个图块，之后两端一致。
        let s = run(&mut enc, &mut dec, &a, w, h);
        assert_eq!(s.sent, 15);
        assert_eq!(dec.pixels(), &a[..]);
    }

    #[test]
    fn stride_size_change_and_reset() {
        let (w, h) = (70, 10);
        let stride = 300; // 带行尾填充
        let mut padded = vec![0xAB; stride * h as usize];
        let compact = frame(w, h, 3);
        for r in 0..h as usize {
            padded[r * stride..r * stride + w as usize * 4]
                .copy_from_slice(&compact[r * w as usize * 4..(r + 1) * w as usize * 4]);
        }
        let mut enc = TileEncoder::new();
        let mut dec = TileDecoder::new();
        enc.encode(
            BgraRef {
                width: w,
                height: h,
                stride,
                data: &padded,
            },
            1 << 20,
            |p| {
                dec.apply(&p).unwrap();
                true
            },
        );
        assert_eq!(dec.pixels(), &compact[..]);
        // 尺寸变化：解码端重置。
        let b = frame(64, 64, 9);
        run(&mut enc, &mut dec, &b, 64, 64);
        assert_eq!((dec.size(), dec.pixels()), ((64, 64), &b[..]));
        // 重置后重发全部图块。
        enc.reset();
        assert_eq!(run(&mut enc, &mut dec, &b, 64, 64).sent, 1);
    }

    #[test]
    fn malformed_packets_are_rejected() {
        let mut dec = TileDecoder::new();
        assert_eq!(dec.apply(b"nope"), Err(TileError::Malformed));
        let mut enc = TileEncoder::new();
        let f = frame(64, 64, 1);
        let mut packets = Vec::new();
        enc.encode(view(&f, 64, 64), 1 << 20, |p| {
            packets.push(p);
            true
        });
        let mut p = packets.remove(0);
        // 截断
        assert_eq!(dec.apply(&p[..p.len() - 1]), Err(TileError::Malformed));
        // 越界图块
        p[18..20].copy_from_slice(&5u16.to_be_bytes());
        assert_eq!(dec.apply(&p), Err(TileError::TileOutOfRange(5, 0)));
        p[18..20].copy_from_slice(&0u16.to_be_bytes());
        // 解压后的大小与图块不符（LZ4 本身没有校验和；传输完整性由 TLS 保证）。
        let mut bad = Packet::new(64, 64, 1);
        bad.push(0, 0, &lz4_flex::compress(&[1, 2, 3]));
        assert_eq!(dec.apply(&bad.finish()), Err(TileError::Corrupt));
        // 超大尺寸
        let mut big = p.clone();
        big[4..8].copy_from_slice(&100_000u32.to_be_bytes());
        assert_eq!(dec.apply(&big), Err(TileError::BadSize(100_000, 64)));
    }
}
