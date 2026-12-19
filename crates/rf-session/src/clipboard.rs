//! 会话中的剪贴板同步：一端复制后，另一端可以直接粘贴。
//!
//! - 只同步会话开始之后的新复制，不推送连接前就在剪贴板里的内容；
//! - 收到对方的内容写入本机剪贴板后，记住这次变化，不会再把它发回去（避免来回回声）；
//! - 目前同步文字，大小与格式由 rf-transfer 的剪贴板限制校验。

use std::time::{Duration, Instant};

use rf_platform::PlatformBackend;
use rf_transfer::{ClipboardItem, ClipboardLimits, ClipboardPayload, Sha256Digest};

const MAGIC: &[u8; 6] = b"RFCLIP";
const FORMAT_TEXT: u8 = 0;
const FORMAT_PNG: u8 = 1;
const FORMAT_PNG_CHUNK: u8 = 2;
/// 单次纯文本同步的最大字节数（数据通道单帧上限为 1 MiB）。
pub const MAX_CLIPBOARD_BYTES: usize = 900 * 1024;
/// 单次 PNG 图片剪贴板同步的最大字节数（16 MiB，超出单帧上限时自动分片）。
pub const MAX_CLIPBOARD_PNG_BYTES: usize = 16 * 1024 * 1024;
const PNG_CHUNK_SIZE: usize = 768 * 1024;
/// 单张分片 PNG 允许的最大分片数（16 MiB / 768 KiB = 22，留足兼容余量并阻止恶意 `total=65535` 放大分配）。
const MAX_PNG_CHUNKS: u16 = 256;
/// 两次检查本机剪贴板之间的最短间隔。
const POLL: Duration = Duration::from_millis(400);

fn limits() -> ClipboardLimits {
    ClipboardLimits::new(
        1,
        MAX_CLIPBOARD_BYTES,
        MAX_CLIPBOARD_BYTES,
        [rf_transfer::ClipboardFormat::Text],
    )
}

/// 是否为剪贴板消息。
pub fn is_clipboard_message(payload: &[u8]) -> bool {
    payload.starts_with(MAGIC)
}

/// 编码一条纯文本剪贴板同步载荷（空文本或超过上限时返回 `None`）。
pub fn encode_clipboard_text(text: &str) -> Option<Vec<u8>> {
    if text.is_empty() || text.len() > MAX_CLIPBOARD_BYTES {
        return None;
    }
    Some(encode(text))
}

fn encode(text: &str) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.push(FORMAT_TEXT);
    out.extend_from_slice(text.as_bytes());
    out
}

fn decode(payload: &[u8]) -> Option<String> {
    let rest = payload.strip_prefix(MAGIC.as_slice())?;
    let (&format, body) = rest.split_first()?;
    if format != FORMAT_TEXT {
        return None;
    }
    let text = std::str::from_utf8(body).ok()?;
    // 校验大小与格式（空内容、过大、非 UTF-8 都拒绝）。
    ClipboardPayload::new(vec![ClipboardItem::text(text)], &limits()).ok()?;
    Some(text.to_owned())
}

fn encode_png_frames(png: &[u8], id: u32) -> Vec<Vec<u8>> {
    if png.len() <= MAX_CLIPBOARD_BYTES {
        let mut out = Vec::with_capacity(MAGIC.len() + 1 + png.len());
        out.extend_from_slice(MAGIC);
        out.push(FORMAT_PNG);
        out.extend_from_slice(png);
        return vec![out];
    }
    let total = png.len().div_ceil(PNG_CHUNK_SIZE);
    let Ok(total_u16) = u16::try_from(total) else {
        return Vec::new();
    };
    png.chunks(PNG_CHUNK_SIZE)
        .enumerate()
        .map(|(idx, part)| {
            let mut out = Vec::with_capacity(MAGIC.len() + 1 + 8 + part.len());
            out.extend_from_slice(MAGIC);
            out.push(FORMAT_PNG_CHUNK);
            out.extend_from_slice(&id.to_be_bytes());
            out.extend_from_slice(&(idx as u16).to_be_bytes());
            out.extend_from_slice(&total_u16.to_be_bytes());
            out.extend_from_slice(part);
            out
        })
        .collect()
}

#[derive(Debug)]
struct PendingPng {
    id: u32,
    total: u16,
    received: u16,
    parts: Vec<Option<Vec<u8>>>,
    total_bytes: usize,
}

/// 一个会话中的剪贴板同步状态（支持纯文本与最大 16 MiB PNG 图片，双向防回声）。
#[derive(Debug)]
pub struct ClipboardSync {
    last_count: Option<u64>,
    last_digest: Option<Sha256Digest>,
    polled: Option<Instant>,
    next_png_id: u32,
    pending_png: Option<PendingPng>,
    /// 已发给对方的次数。
    pub sent: u64,
    /// 已从对方收到的次数。
    pub received: u64,
}

impl ClipboardSync {
    /// 开始同步：记住当前剪贴板，只同步之后的变化。平台不支持剪贴板时返回 None。
    pub fn new(platform: &dyn PlatformBackend) -> Option<Self> {
        let count = platform.clipboard_change_count()?;
        Some(Self {
            last_count: Some(count),
            last_digest: None,
            polled: None,
            next_png_id: 1,
            pending_png: None,
            sent: 0,
            received: 0,
        })
    }

    /// 本机剪贴板有新复制时返回要发给对方的全部消息帧（大 PNG 图片自动分片）。
    pub fn poll_frames(&mut self, platform: &dyn PlatformBackend) -> Vec<Vec<u8>> {
        if self.polled.is_some_and(|t| t.elapsed() < POLL) {
            return Vec::new();
        }
        self.polled = Some(Instant::now());
        let Some(count) = platform.clipboard_change_count() else {
            return Vec::new();
        };
        if self.last_count == Some(count) {
            return Vec::new();
        }
        self.last_count = Some(count);
        if let Some(text) = platform.clipboard_text()
            && !text.is_empty()
            && text.len() <= MAX_CLIPBOARD_BYTES
        {
            let digest = Sha256Digest::of(text.as_bytes());
            if self.last_digest == Some(digest) {
                return Vec::new();
            }
            self.last_digest = Some(digest);
            self.sent += 1;
            return vec![encode(&text)];
        }
        if let Some(png) = platform.clipboard_png()
            && !png.is_empty()
            && png.len() <= MAX_CLIPBOARD_PNG_BYTES
        {
            let digest = Sha256Digest::of(&png);
            if self.last_digest == Some(digest) {
                return Vec::new();
            }
            self.last_digest = Some(digest);
            let id = self.next_png_id;
            self.next_png_id = self.next_png_id.wrapping_add(1).max(1);
            let frames = encode_png_frames(&png, id);
            if !frames.is_empty() {
                self.sent += 1;
            }
            return frames;
        }
        Vec::new()
    }

    /// 本机剪贴板有新复制时返回单帧消息（兼容旧调用方；若需支持超过 900 KiB 的 PNG 请改用 `poll_frames`）。
    pub fn poll(&mut self, platform: &dyn PlatformBackend) -> Option<Vec<u8>> {
        let mut frames = self.poll_frames(platform);
        (frames.len() == 1).then(|| frames.remove(0))
    }

    /// 应用对方发来的剪贴板。返回是否写入了本机剪贴板。
    pub fn apply(&mut self, platform: &dyn PlatformBackend, payload: &[u8]) -> bool {
        let Some(rest) = payload.strip_prefix(MAGIC.as_slice()) else {
            return false;
        };
        let Some((&format, body)) = rest.split_first() else {
            return false;
        };
        match format {
            FORMAT_TEXT => {
                let Some(text) = decode(payload) else {
                    return false;
                };
                let digest = Sha256Digest::of(text.as_bytes());
                if self.last_digest == Some(digest) {
                    return false;
                }
                if platform.set_clipboard_text(&text).is_err() {
                    return false;
                }
                self.last_digest = Some(digest);
                self.last_count = platform.clipboard_change_count();
                self.received += 1;
                true
            }
            FORMAT_PNG => self.apply_png(platform, body),
            FORMAT_PNG_CHUNK => {
                if body.len() < 8 {
                    return false;
                }
                let id = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                let index = u16::from_be_bytes([body[4], body[5]]);
                let total = u16::from_be_bytes([body[6], body[7]]);
                let data = &body[8..];
                if total == 0 || total > MAX_PNG_CHUNKS || index >= total || data.is_empty() {
                    return false;
                }
                let reset = self
                    .pending_png
                    .as_ref()
                    .is_none_or(|p| p.id != id || p.total != total);
                if reset {
                    self.pending_png = Some(PendingPng {
                        id,
                        total,
                        received: 0,
                        parts: vec![None; usize::from(total)],
                        total_bytes: 0,
                    });
                }
                let complete = if let Some(p) = self.pending_png.as_mut() {
                    if p.parts[usize::from(index)].is_none() {
                        if p.total_bytes.saturating_add(data.len()) > MAX_CLIPBOARD_PNG_BYTES {
                            self.pending_png = None;
                            return false;
                        }
                        p.total_bytes += data.len();
                        p.parts[usize::from(index)] = Some(data.to_vec());
                        p.received += 1;
                    }
                    p.received == p.total
                } else {
                    false
                };
                if !complete {
                    return false;
                }
                let Some(done) = self.pending_png.take() else {
                    return false;
                };
                let mut assembled = Vec::with_capacity(done.total_bytes);
                for part in done.parts {
                    let Some(bytes) = part else {
                        return false;
                    };
                    assembled.extend_from_slice(&bytes);
                }
                self.apply_png(platform, &assembled)
            }
            _ => false,
        }
    }

    fn apply_png(&mut self, platform: &dyn PlatformBackend, png: &[u8]) -> bool {
        const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
        if png.len() < PNG_SIGNATURE.len()
            || png.len() > MAX_CLIPBOARD_PNG_BYTES
            || !png.starts_with(PNG_SIGNATURE)
        {
            return false;
        }
        let digest = Sha256Digest::of(png);
        if self.last_digest == Some(digest) {
            return false;
        }
        if platform.set_clipboard_png(png).is_err() {
            return false;
        }
        self.last_digest = Some(digest);
        self.last_count = platform.clipboard_change_count();
        self.received += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use rf_platform::{BackendInfo, Permission, PermissionState, PlatformError};

    use super::*;

    /// 内存中的剪贴板（支持文本与 PNG 图片）。
    #[derive(Default)]
    struct Board(Mutex<(u64, String, Option<Vec<u8>>)>);

    impl PlatformBackend for Board {
        fn info(&self) -> BackendInfo {
            BackendInfo::unimplemented("board")
        }
        fn permission(&self, _p: Permission) -> PermissionState {
            PermissionState::Granted
        }
        fn clipboard_change_count(&self) -> Option<u64> {
            Some(self.0.lock().unwrap().0)
        }
        fn clipboard_text(&self) -> Option<String> {
            let t = self.0.lock().unwrap().1.clone();
            (!t.is_empty()).then_some(t)
        }
        fn set_clipboard_text(&self, text: &str) -> Result<(), PlatformError> {
            let mut b = self.0.lock().unwrap();
            b.0 += 1;
            b.1 = text.to_owned();
            b.2 = None;
            Ok(())
        }
        fn clipboard_png(&self) -> Option<Vec<u8>> {
            self.0.lock().unwrap().2.clone()
        }
        fn set_clipboard_png(&self, png: &[u8]) -> Result<(), PlatformError> {
            let mut b = self.0.lock().unwrap();
            b.0 += 1;
            b.1.clear();
            b.2 = Some(png.to_vec());
            Ok(())
        }
    }

    fn poll_now(s: &mut ClipboardSync, p: &Board) -> Option<Vec<u8>> {
        s.polled = None;
        s.poll(p)
    }

    #[test]
    fn syncs_new_copies_both_ways_without_echo() {
        let (a, b) = (Board::default(), Board::default());
        a.set_clipboard_text("连接前的内容").unwrap();
        let mut sa = ClipboardSync::new(&a).unwrap();
        let mut sb = ClipboardSync::new(&b).unwrap();
        // 连接前已有的内容不发送。
        assert!(poll_now(&mut sa, &a).is_none());
        // A 复制 → B 收到。
        a.set_clipboard_text("hello 世界").unwrap();
        let msg = poll_now(&mut sa, &a).unwrap();
        assert!(sb.apply(&b, &msg));
        assert_eq!(b.clipboard_text().as_deref(), Some("hello 世界"));
        // B 不会把收到的内容再发回 A。
        assert!(poll_now(&mut sb, &b).is_none());
        // B 复制新内容 → A 收到；A 也不回声。
        b.set_clipboard_text("from B").unwrap();
        let msg = poll_now(&mut sb, &b).unwrap();
        assert!(sa.apply(&a, &msg));
        assert!(poll_now(&mut sa, &a).is_none());
        assert_eq!((sa.sent, sa.received, sb.sent, sb.received), (1, 1, 1, 1));
    }

    #[test]
    fn rejects_bad_messages() {
        let b = Board::default();
        let mut s = ClipboardSync::new(&b).unwrap();
        assert!(!s.apply(&b, b"RFCLIP\x00"));
        assert!(!s.apply(&b, b"RFCLIP\x07abc"));
        assert!(!s.apply(&b, &[b"RFCLIP\x00".as_slice(), &[0xFF, 0xFE]].concat()));
        let big = "x".repeat(MAX_CLIPBOARD_BYTES + 1);
        assert!(!s.apply(&b, &encode(&big)));
        assert!(is_clipboard_message(&encode("a")) && !is_clipboard_message(b"RFDSEL"));
    }

    #[test]
    fn syncs_chunked_png_without_echo() {
        let (a, b) = (Board::default(), Board::default());
        let mut sa = ClipboardSync::new(&a).unwrap();
        let mut sb = ClipboardSync::new(&b).unwrap();
        let mut png = vec![0u8; MAX_CLIPBOARD_BYTES + 200 * 1024];
        png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        for (i, byte) in png[8..].iter_mut().enumerate() {
            *byte = (i % 251) as u8;
        }
        a.set_clipboard_png(&png).unwrap();
        sa.polled = None;
        let frames = sa.poll_frames(&a);
        assert!(frames.len() >= 2, "expected chunked frames, got {}", frames.len());
        let mut applied = false;
        for (idx, frame) in frames.iter().enumerate() {
            let res = sb.apply(&b, frame);
            if idx + 1 < frames.len() {
                assert!(!res);
            } else {
                applied = res;
            }
        }
        assert!(applied);
        assert_eq!(b.clipboard_png().as_deref(), Some(png.as_slice()));
        sb.polled = None;
        assert!(sb.poll_frames(&b).is_empty());
    }
}
