//! 输入看门狗（sans-IO）。

/// 在 `timeout_ms` 内没有喂狗就触发一次。触发后自动解除，需再次 `feed` 才重新计时。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Watchdog {
    timeout_ms: u64,
    deadline: Option<u64>,
}

impl Watchdog {
    /// 未启动的看门狗。
    pub fn new(timeout_ms: u64) -> Self {
        Self {
            timeout_ms,
            deadline: None,
        }
    }

    /// 喂狗（同时启动）。`now` 为单调毫秒。
    pub fn feed(&mut self, now: u64) {
        self.deadline = Some(now.saturating_add(self.timeout_ms));
    }

    /// 停止计时。
    pub fn disarm(&mut self) {
        self.deadline = None;
    }

    /// 下一次触发时间。
    pub fn deadline(&self) -> Option<u64> {
        self.deadline
    }

    /// 是否在计时。
    pub fn is_armed(&self) -> bool {
        self.deadline.is_some()
    }

    /// 到期则返回 true 并解除。
    pub fn poll_expired(&mut self, now: u64) -> bool {
        match self.deadline {
            Some(d) if now >= d => {
                self.deadline = None;
                true
            }
            _ => false,
        }
    }

    /// 超时时长。
    pub fn timeout_ms(&self) -> u64 {
        self.timeout_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fires_once_after_timeout() {
        let mut w = Watchdog::new(100);
        assert!(!w.poll_expired(1_000));
        w.feed(0);
        assert!(!w.poll_expired(99));
        w.feed(50);
        assert!(!w.poll_expired(149));
        assert!(w.poll_expired(150));
        assert!(!w.poll_expired(10_000));
        assert!(!w.is_armed());
    }
}
