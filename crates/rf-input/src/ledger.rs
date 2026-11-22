//! 被控端已注入按键账本（README §6.2 不变量 5）。

use crate::event::InputEvent;
use crate::held::HeldSet;

/// 账本计数。所有丢弃都计数，不静默。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LedgerStats {
    /// 已注入的事件数（含强制释放）。
    pub injected: u64,
    /// 已按住时又收到的按下（自动重复），照常注入。
    pub repeats: u64,
    /// 没有对应按下的松开，被丢弃。
    pub orphan_releases: u64,
    /// 由 `release_all` 生成的强制释放数。
    pub forced_releases: u64,
}

/// 被控端注入账本：记录已经注入且尚未释放的键和按钮。
#[derive(Debug, Default)]
pub struct InjectionLedger {
    held: HeldSet,
    stats: LedgerStats,
}

impl InjectionLedger {
    /// 空账本。
    pub fn new() -> Self {
        Self::default()
    }

    /// 判断一个已通过授权和序号检查的事件是否应注入，并更新账本。
    ///
    /// - 按下：注入；已按住时计为重复。
    /// - 松开：只有在账本里按住时才注入，否则丢弃并计数。
    /// - 指针和滚轮：注入。
    pub fn admit(&mut self, ev: InputEvent) -> Option<InputEvent> {
        let changed = self.held.apply(&ev);
        match ev {
            InputEvent::Key { pressed: true, .. } | InputEvent::Button { pressed: true, .. }
                if !changed =>
            {
                self.stats.repeats += 1;
            }
            InputEvent::Key { pressed: false, .. } | InputEvent::Button { pressed: false, .. }
                if !changed =>
            {
                self.stats.orphan_releases += 1;
                return None;
            }
            _ => {}
        }
        self.stats.injected += 1;
        Some(ev)
    }

    /// 释放全部：返回需要注入的释放事件（按钮 → 普通键 → 修饰键）。
    pub fn release_all(&mut self) -> Vec<InputEvent> {
        let releases = self.held.drain_releases();
        let n = releases.len() as u64;
        self.stats.forced_releases += n;
        self.stats.injected += n;
        releases
    }

    /// 当前按住集合。
    pub fn held(&self) -> &HeldSet {
        &self.held
    }

    /// 当前按住集合摘要。
    pub fn digest(&self) -> u64 {
        self.held.digest()
    }

    /// 计数。
    pub fn stats(&self) -> LedgerStats {
        self.stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::MouseButton;
    use crate::hid::HidUsage;

    #[test]
    fn orphan_release_dropped_and_counted() {
        let mut l = InjectionLedger::new();
        assert_eq!(l.admit(InputEvent::key_up(HidUsage::A)), None);
        assert_eq!(l.stats().orphan_releases, 1);
        assert_eq!(l.stats().injected, 0);
    }

    #[test]
    fn repeat_down_injected_and_counted() {
        let mut l = InjectionLedger::new();
        let down = InputEvent::key_down(HidUsage::A);
        assert_eq!(l.admit(down), Some(down));
        assert_eq!(l.admit(down), Some(down));
        assert_eq!(l.stats().repeats, 1);
        assert_eq!(
            l.admit(InputEvent::key_up(HidUsage::A)),
            Some(InputEvent::key_up(HidUsage::A))
        );
        assert!(l.held().is_empty());
    }

    #[test]
    fn release_all_empties_and_counts() {
        let mut l = InjectionLedger::new();
        l.admit(InputEvent::key_down(HidUsage::LEFT_SHIFT));
        l.admit(InputEvent::button_down(MouseButton::Right));
        let rel = l.release_all();
        assert_eq!(rel.len(), 2);
        assert!(l.held().is_empty());
        assert_eq!(l.stats().forced_releases, 2);
        assert!(l.release_all().is_empty());
    }
}
