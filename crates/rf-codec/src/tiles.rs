//! 屏幕图块编码：支持纯无损 LZ4（`RFT1`）与智能混合自适应编码（`RFT2`：文字/UI 图块无损 LZ4 +
//! 复杂画面/大面积拖动快速 JPEG + 静止后渐进无损锐化）。
//!
//! - 画面切成 [`TILE`]×[`TILE`] 像素的图块，只发送与“对方已经收到的内容”不同的图块；
//! - 少量变化（打字、悬停、终端滚动少量行）直接走无损 LZ4，文字 100% 像素级锐利；
//! - 大面积拖动窗口、滚动网页或播放视频时，高熵图块自动切换纯 Rust 快速 JPEG，单帧体积缩小 10–20 倍，
//!   局域网轻松跑满 50–60 FPS；画面静止后自动渐进补发无损图块恢复像素级清晰度；
//! - 一帧可以分成多个包。发送方拒绝某个包（例如连接拥塞）时，其中的图块不计入“对方已收到”，
//!   下一帧自动重发，因此丢弃包不会造成画面错误；
//! - 静止的画面不产生任何数据。
//!
//! 包格式（大端）：
//! - `RFT1`：`"RFT1"`、宽 u32、高 u32、帧序号 u32、图块数 u16，然后每块
//!   `列 u16、行 u16、压缩长度 u32、LZ4 压缩数据`。
//! - `RFT2`：`"RFT2"`、宽 u32、高 u32、帧序号 u32、图块数 u16，然后每块
//!   `列 u16、行 u16、编码类型 u8（0=LZ4 无损，1=JPEG）、压缩长度 u32、压缩数据`。

use std::fmt;

use jpeg_encoder::{ColorType, Encoder as JpegEncoder, SamplingFactor};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

/// 图块边长（像素）。
pub const TILE: u32 = 64;
const MAGIC_V1: &[u8; 4] = b"RFT1";
const MAGIC_V2: &[u8; 4] = b"RFT2";
const HEADER: usize = 4 + 4 + 4 + 4 + 2;
const TILE_HEADER_V1: usize = 2 + 2 + 4;
const TILE_HEADER_V2: usize = 2 + 2 + 1 + 4;
const CODEC_LZ4: u8 = 0;
const CODEC_JPEG: u8 = 1;
/// 画面最大边长。
pub const MAX_DIMENSION: u32 = 8192;
/// 智能模式下视为“精细静态操作”的变化图块数阈值（低于此值全部走无损 LZ4，打字/移动光标/小窗口永不糊字）。
const SMART_LOSSLESS_TILE_THRESHOLD: usize = 48;
/// 智能模式下视为“大面积剧烈运动”的变化图块数阈值（整屏滚动/拖动/视频播放时临时切 4:2:0 快速 JPEG，静止 90ms 后自动无损锐化）。
const SMART_HEAVY_MOTION_THRESHOLD: usize = 120;
/// 智能模式下尝试 JPEG 的 LZ4 体积阈值（字节）。代码/文字图块 LZ4 通常 < 3200 字节，直接无损发送。
const SMART_JPEG_SIZE_THRESHOLD: usize = 3200;
/// 智能模式大面积运动时的 LZ4 体积阈值（字节），更快切入 JPEG 以维持 50–60 FPS。
const SMART_HEAVY_JPEG_SIZE_THRESHOLD: usize = 1800;
/// 省流模式下尝试 JPEG 的 LZ4 体积阈值（字节）。
const FAST_JPEG_SIZE_THRESHOLD: usize = 960;

/// 编码策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TileMode {
    /// 兼容模式：纯无损 LZ4（`RFT1`，兼容旧版客户端）。
    #[default]
    Lossless,
    /// 智能混合（`RFT2`）：文字/小面积变动无损 LZ4，大面积运动/复杂图块快速 JPEG，静止后自动无损锐化。
    Smart {
        /// JPEG 质量（1..=100，推荐 80）。
        quality: u8,
    },
    /// 流畅省流（`RFT2`）：更积极地对中复杂图块使用 JPEG，适合弱网或公网连接。
    Fast {
        /// JPEG 质量（1..=100，推荐 68）。
        quality: u8,
    },
}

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
    /// 本次以有损 JPEG 发送的图块数。
    pub jpeg_sent: u32,
    /// 发送的字节数。
    pub bytes: usize,
    /// 是否因发送方拒绝而留下未发送的图块。
    pub backlogged: bool,
}

/// 编码器：记住对方已经收到的画面，并跟踪待静止锐化的有损图块。
#[derive(Debug, Default)]
pub struct TileEncoder {
    width: u32,
    height: u32,
    /// 对方已收到的画面（紧凑 BGRA）。
    reference: Vec<u8>,
    /// 每个图块对方是否已有内容。
    known: Vec<bool>,
    /// 每个图块当前是否为有损 JPEG（用于画面静止后自动补发无损 LZ4 锐化）。
    lossy: Vec<bool>,
    /// 复用单图块像素缓冲，避免每块重复堆分配。
    scratch_raw: Vec<u8>,
    /// 复用单图块 LZ4 压缩输出缓冲，消除每块热路径堆分配。
    scratch_lz4: Vec<u8>,
    /// 复用单图块 JPEG 编码缓冲。
    scratch_jpeg: Vec<u8>,
    // 记录首个未入队图块的空间位置。下次重算脏块后从这里续发，避免活跃窗口
    // 反复占满首包。只存坐标，不保留已过时的像素或上一帧列表的索引。
    resume_at: Option<(u32, u32)>,
    seq: u32,
}

impl TileEncoder {
    /// 新的编码器（第一帧发送全部图块）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 让对方重新接收完整画面（例如对方刚切换了显示器）。
    pub fn reset(&mut self) {
        self.resume_at = None;
        self.known.iter_mut().for_each(|k| *k = false);
        self.lossy.iter_mut().for_each(|l| *l = false);
    }

    /// 彻底释放参考帧与临时缓冲区内存（用于切入 H.264 或长时间暂停省内存）。
    pub fn release_memory(&mut self) {
        self.resume_at = None;
        self.width = 0;
        self.height = 0;
        self.reference = Vec::new();
        self.known = Vec::new();
        self.lossy = Vec::new();
        self.scratch_raw = Vec::new();
        self.scratch_lz4 = Vec::new();
        self.scratch_jpeg = Vec::new();
    }

    /// 是否仍有待静止无损锐化的有损图块。
    pub fn has_lossy_tiles(&self) -> bool {
        self.lossy.iter().any(|l| *l)
    }

    /// 兼容接口：以纯无损 `RFT1` 模式编码一帧。
    pub fn encode(
        &mut self,
        frame: BgraRef<'_>,
        max_packet: usize,
        send: impl FnMut(Vec<u8>) -> bool,
    ) -> EncodeStats {
        self.encode_with_mode(frame, max_packet, TileMode::Lossless, send)
    }

    /// 按指定策略编码一帧。每凑满约 `max_packet` 字节交给 `send`；`send` 返回 false 表示
    /// 发送队列已满，本帧剩余的图块留到下一帧发送。
    pub fn encode_with_mode(
        &mut self,
        frame: BgraRef<'_>,
        max_packet: usize,
        mode: TileMode,
        mut send: impl FnMut(Vec<u8>) -> bool,
    ) -> EncodeStats {
        let mut stats = EncodeStats::default();
        if !frame.valid() {
            return stats;
        }
        if frame.width != self.width || frame.height != self.height {
            self.resume_at = None;
            self.width = frame.width;
            self.height = frame.height;
            self.reference = vec![0; frame.width as usize * frame.height as usize * 4];
            let count = (tiles_along(frame.width) * tiles_along(frame.height)) as usize;
            self.known = vec![false; count];
            self.lossy = vec![false; count];
        }
        let (cols, rows) = (tiles_along(self.width), tiles_along(self.height));
        let row_bytes = self.width as usize * 4;
        let mut changed_tiles: Vec<(u32, u32)> = Vec::new();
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
                if changed {
                    changed_tiles.push((tx, ty));
                }
            }
        }
        stats.changed = changed_tiles.len() as u32;
        if changed_tiles.is_empty() {
            self.resume_at = None;
            return stats;
        }
        if let Some((x, y)) = self.resume_at.take() {
            let first = changed_tiles.partition_point(|&(tx, ty)| (ty, tx) < (y, x));
            changed_tiles.rotate_left(first);
        }

        let v2 = !matches!(mode, TileMode::Lossless);
        let heavy_motion = changed_tiles.len() > SMART_HEAVY_MOTION_THRESHOLD;
        let chroma_444 = matches!(mode, TileMode::Smart { .. }) && !heavy_motion;
        let (allow_jpeg, jpeg_quality, size_threshold) = match mode {
            TileMode::Lossless => (false, 80, usize::MAX),
            TileMode::Smart { quality } => {
                let base_q = quality.clamp(40, 95);
                if heavy_motion {
                    (true, base_q.min(78), SMART_HEAVY_JPEG_SIZE_THRESHOLD)
                } else {
                    (
                        changed_tiles.len() > SMART_LOSSLESS_TILE_THRESHOLD,
                        base_q,
                        SMART_JPEG_SIZE_THRESHOLD,
                    )
                }
            }
            TileMode::Fast { quality } => (
                true,
                quality.clamp(35, 92),
                FAST_JPEG_SIZE_THRESHOLD,
            ),
        };

        self.seq = self.seq.wrapping_add(1);
        let mut packet = Packet::new(v2, self.width, self.height, self.seq);
        let mut pending: Vec<(u32, u32, bool)> = Vec::new();
        let mut pending_jpeg = 0u32;

        for (tx, ty) in changed_tiles {
            if stats.backlogged {
                break;
            }
            let (x, y, w, h) = tile_rect(self.width, self.height, tx, ty);
            self.extract_tile(&frame, x, y, w, h);
            let lz4_len = self.compress_tile_lz4();
            let use_jpeg = allow_jpeg
                && w >= 8
                && h >= 8
                && lz4_len > size_threshold
                && self.encode_tile_jpeg(w as u16, h as u16, jpeg_quality, chroma_444)
                && self.scratch_jpeg.len() < lz4_len;
            if use_jpeg {
                packet.push_v2(tx as u16, ty as u16, CODEC_JPEG, &self.scratch_jpeg);
                pending.push((tx, ty, true));
                pending_jpeg += 1;
            } else if v2 {
                packet.push_v2(tx as u16, ty as u16, CODEC_LZ4, &self.scratch_lz4[..lz4_len]);
                pending.push((tx, ty, false));
            } else {
                packet.push_v1(tx as u16, ty as u16, &self.scratch_lz4[..lz4_len]);
                pending.push((tx, ty, false));
            }
            if packet.len() >= max_packet {
                let bytes = packet.len();
                let next = Packet::new(v2, self.width, self.height, self.seq);
                if send(std::mem::replace(&mut packet, next).finish()) {
                    self.commit(&frame, &pending);
                    stats.sent += pending.len() as u32;
                    stats.jpeg_sent += pending_jpeg;
                    stats.bytes += bytes;
                } else {
                    self.resume_at = pending.first().map(|&(x, y, _)| (x, y));
                    stats.backlogged = true;
                }
                pending.clear();
                pending_jpeg = 0;
            }
        }
        if !pending.is_empty() && !stats.backlogged {
            let bytes = packet.len();
            if send(packet.finish()) {
                self.commit(&frame, &pending);
                stats.sent += pending.len() as u32;
                stats.jpeg_sent += pending_jpeg;
                stats.bytes += bytes;
            } else {
                self.resume_at = pending.first().map(|&(x, y, _)| (x, y));
                stats.backlogged = true;
            }
        }
        stats
    }

    /// 画面静止后渐进无损锐化：把最多 `max_tiles` 个先前以 JPEG 发送的图块补发为无损 LZ4，
    /// 使静止画面最终恢复 100% 像素级清晰文字。
    pub fn refine_lossless(
        &mut self,
        frame: BgraRef<'_>,
        max_packet: usize,
        max_tiles: usize,
        mut send: impl FnMut(Vec<u8>) -> bool,
    ) -> EncodeStats {
        let mut stats = EncodeStats::default();
        if !frame.valid() || frame.width != self.width || frame.height != self.height || max_tiles == 0
        {
            return stats;
        }
        let (cols, rows) = (tiles_along(self.width), tiles_along(self.height));
        let mut targets: Vec<(u32, u32)> = Vec::new();
        for ty in 0..rows {
            for tx in 0..cols {
                let idx = (ty * cols + tx) as usize;
                if self.known.get(idx).copied().unwrap_or(false)
                    && self.lossy.get(idx).copied().unwrap_or(false)
                {
                    targets.push((tx, ty));
                    if targets.len() >= max_tiles {
                        break;
                    }
                }
            }
            if targets.len() >= max_tiles {
                break;
            }
        }
        stats.changed = targets.len() as u32;
        if targets.is_empty() {
            return stats;
        }
        self.seq = self.seq.wrapping_add(1);
        let mut packet = Packet::new(true, self.width, self.height, self.seq);
        let mut pending: Vec<(u32, u32, bool)> = Vec::new();
        for (tx, ty) in targets {
            let (x, y, w, h) = tile_rect(self.width, self.height, tx, ty);
            self.extract_tile(&frame, x, y, w, h);
            let lz4_len = self.compress_tile_lz4();
            packet.push_v2(tx as u16, ty as u16, CODEC_LZ4, &self.scratch_lz4[..lz4_len]);
            pending.push((tx, ty, false));
            if packet.len() >= max_packet {
                let bytes = packet.len();
                let next = Packet::new(true, self.width, self.height, self.seq);
                if send(std::mem::replace(&mut packet, next).finish()) {
                    self.commit(&frame, &pending);
                    stats.sent += pending.len() as u32;
                    stats.bytes += bytes;
                } else {
                    stats.backlogged = true;
                    break;
                }
                pending.clear();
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

    fn extract_tile(&mut self, frame: &BgraRef<'_>, x: u32, y: u32, w: u32, h: u32) {
        let need = (w * h * 4) as usize;
        self.scratch_raw.clear();
        if self.scratch_raw.capacity() < need {
            self.scratch_raw.reserve(need - self.scratch_raw.capacity());
        }
        for r in 0..h {
            let src = (y + r) as usize * frame.stride + x as usize * 4;
            self.scratch_raw
                .extend_from_slice(&frame.data[src..src + w as usize * 4]);
        }
    }

    fn compress_tile_lz4(&mut self) -> usize {
        let max_out = lz4_flex::block::get_maximum_output_size(self.scratch_raw.len());
        if self.scratch_lz4.len() < max_out {
            self.scratch_lz4.resize(max_out, 0);
        }
        lz4_flex::block::compress_into(&self.scratch_raw, &mut self.scratch_lz4)
            .unwrap_or_else(|_| {
                let fallback = lz4_flex::compress(&self.scratch_raw);
                let n = fallback.len();
                self.scratch_lz4.resize(n, 0);
                self.scratch_lz4[..n].copy_from_slice(&fallback);
                n
            })
    }

    fn encode_tile_jpeg(&mut self, w: u16, h: u16, quality: u8, chroma_444: bool) -> bool {
        self.scratch_jpeg.clear();
        let mut encoder = JpegEncoder::new(&mut self.scratch_jpeg, quality);
        if chroma_444 {
            // 桌面文字与代码高亮采用 4:4:4 全色度编码，彻底消除 4:2:0 色度模糊与彩色文字渗色。
            encoder.set_sampling_factor(SamplingFactor::R_4_4_4);
        }
        encoder
            .encode(&self.scratch_raw, w, h, ColorType::Bgra)
            .is_ok()
    }

    fn commit(&mut self, frame: &BgraRef<'_>, tiles: &[(u32, u32, bool)]) {
        let cols = tiles_along(self.width);
        let row_bytes = self.width as usize * 4;
        for &(tx, ty, is_lossy) in tiles {
            let (x, y, w, h) = tile_rect(self.width, self.height, tx, ty);
            for r in 0..h {
                let src = (y + r) as usize * frame.stride + x as usize * 4;
                let dst = (y + r) as usize * row_bytes + x as usize * 4;
                let n = w as usize * 4;
                self.reference[dst..dst + n].copy_from_slice(&frame.data[src..src + n]);
            }
            let idx = (ty * cols + tx) as usize;
            self.known[idx] = true;
            self.lossy[idx] = is_lossy;
        }
    }
}

struct Packet {
    buf: Vec<u8>,
    count: u16,
}

impl Packet {
    fn new(v2: bool, width: u32, height: u32, seq: u32) -> Self {
        let mut buf = Vec::with_capacity(16 * 1024);
        buf.extend_from_slice(if v2 { MAGIC_V2 } else { MAGIC_V1 });
        buf.extend_from_slice(&width.to_be_bytes());
        buf.extend_from_slice(&height.to_be_bytes());
        buf.extend_from_slice(&seq.to_be_bytes());
        buf.extend_from_slice(&0u16.to_be_bytes());
        Self { buf, count: 0 }
    }

    fn push_v1(&mut self, tx: u16, ty: u16, data: &[u8]) {
        self.buf.extend_from_slice(&tx.to_be_bytes());
        self.buf.extend_from_slice(&ty.to_be_bytes());
        self.buf
            .extend_from_slice(&(data.len() as u32).to_be_bytes());
        self.buf.extend_from_slice(data);
        self.count += 1;
    }

    fn push_v2(&mut self, tx: u16, ty: u16, codec: u8, data: &[u8]) {
        self.buf.extend_from_slice(&tx.to_be_bytes());
        self.buf.extend_from_slice(&ty.to_be_bytes());
        self.buf.push(codec);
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

/// 解码器：维护完整画面（紧凑 BGRA），同时兼容 `RFT1` 无损包与 `RFT2` 混合包。
#[derive(Debug, Default)]
pub struct TileDecoder {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    dirty: Option<(u32, u32, u32, u32)>,
    /// 复用单图块解压缓冲区，消除逐块 LZ4 解压时的堆分配。
    scratch_raw: Vec<u8>,
}

impl TileDecoder {
    /// 新的解码器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 释放整帧像素与临时缓冲区内存（断开或暂停远端画面时归还操作系统内存）。
    pub fn release_memory(&mut self) {
        self.width = 0;
        self.height = 0;
        self.pixels = Vec::new();
        self.dirty = None;
        self.scratch_raw = Vec::new();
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

    /// 应用一个包（自动识别 `RFT1` 与 `RFT2`）。出错时画面保持原样（已应用的图块除外）。
    pub fn apply(&mut self, packet: &[u8]) -> Result<(), TileError> {
        let rd32 = |b: &[u8], i: usize| u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let rd16 = |b: &[u8], i: usize| u16::from_be_bytes([b[i], b[i + 1]]);
        if packet.len() < HEADER {
            return Err(TileError::Malformed);
        }
        let v2 = if &packet[..4] == MAGIC_V2 {
            true
        } else if &packet[..4] == MAGIC_V1 {
            false
        } else {
            return Err(TileError::Malformed);
        };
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
        let tile_hdr = if v2 { TILE_HEADER_V2 } else { TILE_HEADER_V1 };
        let jpeg_opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::BGRA);
        for _ in 0..count {
            if packet.len() < at + tile_hdr {
                return Err(TileError::Malformed);
            }
            let (tx, ty) = (rd16(packet, at), rd16(packet, at + 2));
            let (codec, len) = if v2 {
                (packet[at + 4], rd32(packet, at + 5) as usize)
            } else {
                (CODEC_LZ4, rd32(packet, at + 4) as usize)
            };
            at += tile_hdr;
            if packet.len() < at + len {
                return Err(TileError::Malformed);
            }
            if u32::from(tx) >= tiles_along(width) || u32::from(ty) >= tiles_along(height) {
                return Err(TileError::TileOutOfRange(tx, ty));
            }
            let (x, y, w, h) = tile_rect(width, height, u32::from(tx), u32::from(ty));
            let expected = (w * h * 4) as usize;
            let decoded: &[u8] = match codec {
                CODEC_LZ4 => {
                    if self.scratch_raw.len() < expected {
                        self.scratch_raw.resize(expected, 0);
                    }
                    let written = lz4_flex::block::decompress_into(
                        &packet[at..at + len],
                        &mut self.scratch_raw[..expected],
                    )
                    .map_err(|_| TileError::Corrupt)?;
                    if written != expected {
                        return Err(TileError::Corrupt);
                    }
                    &self.scratch_raw[..expected]
                }
                CODEC_JPEG => {
                    let mut dec = JpegDecoder::new_with_options(&packet[at..at + len], jpeg_opts);
                    let raw = dec.decode().map_err(|_| TileError::Corrupt)?;
                    if raw.len() != expected {
                        return Err(TileError::Corrupt);
                    }
                    self.scratch_raw.clear();
                    self.scratch_raw.extend_from_slice(&raw);
                    &self.scratch_raw[..expected]
                }
                _ => return Err(TileError::Corrupt),
            };
            for r in 0..h as usize {
                let dst = (y as usize + r) * row_bytes + x as usize * 4;
                let src = r * w as usize * 4;
                self.pixels[dst..dst + w as usize * 4]
                    .copy_from_slice(&decoded[src..src + w as usize * 4]);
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

    fn photo_frame(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let r = ((x * 5 + y * 3 + ((x ^ y) & 31)) & 255) as u8;
                let g = ((x * 2 + y * 7 + ((x.wrapping_mul(y)) & 15)) & 255) as u8;
                let b = ((x * 11 + y + ((x + y * 3) & 63)) & 255) as u8;
                out.extend_from_slice(&[b, g, r, 255]);
            }
        }
        out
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
    fn backpressure_rotates_fresh_tiles_and_converges() {
        for mode in [TileMode::Lossless, TileMode::Smart { quality: 90 }] {
            let mut enc = TileEncoder::new();
            let mut dec = TileDecoder::new();
            let (w, h) = (3 * TILE + 1, 2 * TILE + 3);
            let mut visited = std::collections::BTreeSet::new();
            for seed in 0..12 {
                let src = frame(w, h, seed);
                let mut accepted = false;
                let s = enc.encode_with_mode(view(&src, w, h), 1, mode, |p| {
                    if accepted {
                        return false;
                    }
                    accepted = true;
                    dec.apply(&p).unwrap();
                    let tx = u32::from(u16::from_be_bytes([p[18], p[19]]));
                    let ty = u32::from(u16::from_be_bytes([p[20], p[21]]));
                    assert!(visited.insert((tx, ty)), "starvation at {tx},{ty}");
                    let i = ((ty * w + tx) * TILE * 4) as usize;
                    assert_eq!(dec.pixels()[i], src[i]);
                    true
                });
                assert!(s.backlogged);
                assert_eq!(s.sent, 1);
            }
            let last = frame(w, h, 20);
            assert_eq!(run(&mut enc, &mut dec, &last, w, h).sent, 12);
            assert!(dec.pixels() == last);
            assert_eq!(run(&mut enc, &mut dec, &last, w, h).bytes, 0);
        }
    }

    #[test]
    fn rejected_tail_restarts_at_next_still_dirty_position() {
        let mut enc = TileEncoder::new();
        let (w, h) = (3 * TILE, TILE);
        let src = frame(w, h, 0);
        let mut accepted = false;
        // First determine the size of a single full block, then reject the short tail.
        let mut first_len = 0;
        enc.encode(view(&src, w, h), 1, |p| {
            first_len = p.len();
            false
        });
        let s = enc.encode(view(&src, w, h), first_len + 1, |_| {
            !std::mem::replace(&mut accepted, true)
        });
        assert!(s.backlogged);
        assert_eq!(s.sent, 2);
        let mut newer = src;
        newer[0] ^= 1;
        enc.encode(view(&newer, w, h), 1, |p| {
            assert_eq!(p[19], 2);
            false
        });
        enc.reset();
        enc.encode(view(&newer, w, h), 1, |p| {
            assert_eq!(p[19], 0);
            false
        });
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
    fn hybrid_rft2_compresses_motion_and_refines_to_lossless() {
        // 小面积（6×5 = 30 个图块 ≤ 48 阈值）直接保持 100% 无损 LZ4，绝不对局部操作有损压缩。
        let small = photo_frame(384, 320);
        let mut small_enc = TileEncoder::new();
        let mut small_dec = TileDecoder::new();
        let small_stats = small_enc.encode_with_mode(
            view(&small, 384, 320),
            256 * 1024,
            TileMode::Smart { quality: 90 },
            |p| {
                small_dec.apply(&p).unwrap();
                true
            },
        );
        assert_eq!(small_stats.sent, 30);
        assert_eq!(small_stats.jpeg_sent, 0);
        assert_eq!(small_dec.pixels(), &small[..]);

        // 8×7 = 56 个图块（超过 48 阈值），触发 4:4:4 智能混合 JPEG；静止后补发无损完全一致。
        let (w, h) = (512, 448);
        let img = photo_frame(w, h);
        let mut enc = TileEncoder::new();
        let mut dec = TileDecoder::new();
        let stats = enc.encode_with_mode(
            view(&img, w, h),
            512 * 1024,
            TileMode::Smart { quality: 90 },
            |p| {
                assert_eq!(&p[..4], MAGIC_V2);
                dec.apply(&p).unwrap();
                true
            },
        );
        assert_eq!(stats.sent, 56);
        assert!(stats.jpeg_sent > 0, "复杂大面积帧应启用 4:4:4 JPEG 压缩");
        assert!(enc.has_lossy_tiles());
        assert_eq!(dec.size(), (w, h));
        // 4:4:4 Q90 体积仍远小于未压缩 BGRA（512×448×4 ≈ 917KB）。
        assert!(stats.bytes < 360 * 1024, "实际字节数：{}", stats.bytes);

        // 静止渐进锐化：补发无损 LZ4，结束后与原图逐字节一致。
        while enc.has_lossy_tiles() {
            let r = enc.refine_lossless(view(&img, w, h), 512 * 1024, 32, |p| {
                dec.apply(&p).unwrap();
                true
            });
            assert!(r.sent > 0);
        }
        assert_eq!(dec.pixels(), &img[..]);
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
        let mut bad = Packet::new(false, 64, 64, 1);
        bad.push_v1(0, 0, &lz4_flex::compress(&[1, 2, 3]));
        assert_eq!(dec.apply(&bad.finish()), Err(TileError::Corrupt));
        // RFT2 未知编码类型
        let mut bad_v2 = Packet::new(true, 64, 64, 1);
        bad_v2.push_v2(0, 0, 99, &[1, 2, 3]);
        assert_eq!(dec.apply(&bad_v2.finish()), Err(TileError::Corrupt));
        // 超大尺寸
        let mut big = p.clone();
        big[4..8].copy_from_slice(&100_000u32.to_be_bytes());
        assert_eq!(dec.apply(&big), Err(TileError::BadSize(100_000, 64)));
    }

    #[test]
    fn release_memory_frees_buffers_and_resumes_cleanly() {
        let (w, h) = (128, 128);
        let img = frame(w, h, 42);
        let mut enc = TileEncoder::new();
        let mut dec = TileDecoder::new();
        let s1 = run(&mut enc, &mut dec, &img, w, h);
        assert_eq!(s1.sent, 4);
        assert_eq!(dec.pixels(), &img[..]);

        enc.release_memory();
        dec.release_memory();
        assert_eq!(dec.size(), (0, 0));
        assert!(dec.pixels().is_empty());
        assert_eq!(dec.pixels.capacity(), 0);
        assert_eq!(enc.reference.capacity(), 0);

        // 释放后再次编码应无损重建完整画面。
        let s2 = run(&mut enc, &mut dec, &img, w, h);
        assert_eq!(s2.sent, 4);
        assert_eq!(dec.pixels(), &img[..]);
    }
}
