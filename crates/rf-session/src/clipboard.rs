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
/// 单次同步的最大字节数（数据通道单帧上限为 1 MiB）。
pub const MAX_CLIPBOARD_BYTES: usize = 900 * 1024;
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

/// 一个会话中的剪贴板同步状态。
#[derive(Debug)]
pub struct ClipboardSync {
    last_count: Option<u64>,
    last_digest: Option<Sha256Digest>,
    polled: Option<Instant>,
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
            sent: 0,
            received: 0,
        })
    }

    /// 本机剪贴板有新复制时返回要发给对方的消息。
    pub fn poll(&mut self, platform: &dyn PlatformBackend) -> Option<Vec<u8>> {
        if self.polled.is_some_and(|t| t.elapsed() < POLL) {
            return None;
        }
        self.polled = Some(Instant::now());
        let count = platform.clipboard_change_count()?;
        if self.last_count == Some(count) {
            return None;
        }
        self.last_count = Some(count);
        let text = platform.clipboard_text()?;
        if text.is_empty() || text.len() > MAX_CLIPBOARD_BYTES {
            return None;
        }
        let digest = Sha256Digest::of(text.as_bytes());
        if self.last_digest == Some(digest) {
            // 是我们刚从对方写入的内容。
            return None;
        }
        self.last_digest = Some(digest);
        self.sent += 1;
        Some(encode(&text))
    }

    /// 应用对方发来的剪贴板。返回是否写入了本机剪贴板。
    pub fn apply(&mut self, platform: &dyn PlatformBackend, payload: &[u8]) -> bool {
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
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use rf_platform::{BackendInfo, Permission, PermissionState, PlatformError};

    use super::*;

    /// 内存中的剪贴板。
    #[derive(Default)]
    struct Board(Mutex<(u64, String)>);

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
            Some(self.0.lock().unwrap().1.clone())
        }
        fn set_clipboard_text(&self, text: &str) -> Result<(), PlatformError> {
            let mut b = self.0.lock().unwrap();
            b.0 += 1;
            b.1 = text.to_owned();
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
}
