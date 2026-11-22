//! 按住集合与摘要。

use std::collections::BTreeSet;

use crate::event::{InputEvent, MouseButton};
use crate::hid::HidUsage;

/// 当前按住的键和按钮。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeldSet {
    keys: BTreeSet<HidUsage>,
    buttons: BTreeSet<MouseButton>,
}

impl HeldSet {
    /// 空集合。
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录一个状态事件。返回该事件是否改变了集合（重复按下、无对应按下的松开返回 false）。
    /// 非状态事件返回 false。
    pub fn apply(&mut self, ev: &InputEvent) -> bool {
        match *ev {
            InputEvent::Key {
                usage,
                pressed: true,
            } => self.keys.insert(usage),
            InputEvent::Key {
                usage,
                pressed: false,
            } => self.keys.remove(&usage),
            InputEvent::Button {
                button,
                pressed: true,
            } => self.buttons.insert(button),
            InputEvent::Button {
                button,
                pressed: false,
            } => self.buttons.remove(&button),
            _ => false,
        }
    }

    /// 键是否按住。
    pub fn contains_key(&self, usage: HidUsage) -> bool {
        self.keys.contains(&usage)
    }

    /// 按钮是否按住。
    pub fn contains_button(&self, button: MouseButton) -> bool {
        self.buttons.contains(&button)
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }

    /// 按住的键和按钮总数。
    pub fn len(&self) -> usize {
        self.keys.len() + self.buttons.len()
    }

    /// 清空，不生成释放事件。
    pub fn clear(&mut self) {
        self.keys.clear();
        self.buttons.clear();
    }

    /// 清空并返回释放事件，顺序为：按钮 → 普通键 → 修饰键。
    ///
    /// 修饰键最后释放，避免目标端在普通键释放前看到修饰键状态突变。
    pub fn drain_releases(&mut self) -> Vec<InputEvent> {
        let buttons = std::mem::take(&mut self.buttons);
        let keys = std::mem::take(&mut self.keys);
        let (mods, plain): (Vec<_>, Vec<_>) = keys.into_iter().partition(|k| k.is_modifier());
        buttons
            .into_iter()
            .map(InputEvent::button_up)
            .chain(plain.into_iter().map(InputEvent::key_up))
            .chain(mods.into_iter().map(InputEvent::key_up))
            .collect()
    }

    /// 按住集合的确定性摘要，用于心跳一致性检查。
    ///
    /// FNV-1a 64，只用于检测双方状态不一致，不是密码学摘要；
    /// 完整性由承载层的 AEAD 保证。与插入顺序无关。
    pub fn digest(&self) -> u64 {
        const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
        const PRIME: u64 = 0x0000_0100_0000_01b3;
        let mut h = OFFSET;
        let mut feed = |bytes: &[u8]| {
            for b in bytes {
                h ^= u64::from(*b);
                h = h.wrapping_mul(PRIME);
            }
        };
        for k in &self.keys {
            let [hi, lo] = k.get().to_be_bytes();
            feed(&[b'K', hi, lo]);
        }
        for b in &self.buttons {
            // to_wire 只返回 1..=5。
            feed(&[b'B', b.to_wire() as u8]);
        }
        h
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_independent_of_order_and_distinguishes_sets() {
        let mut a = HeldSet::new();
        a.apply(&InputEvent::key_down(HidUsage::A));
        a.apply(&InputEvent::key_down(HidUsage::LEFT_SHIFT));
        let mut b = HeldSet::new();
        b.apply(&InputEvent::key_down(HidUsage::LEFT_SHIFT));
        b.apply(&InputEvent::key_down(HidUsage::A));
        assert_eq!(a.digest(), b.digest());

        b.apply(&InputEvent::button_down(MouseButton::Left));
        assert_ne!(a.digest(), b.digest());
        assert_ne!(HeldSet::new().digest(), a.digest());
    }

    #[test]
    fn releases_in_safe_order() {
        let mut s = HeldSet::new();
        s.apply(&InputEvent::key_down(HidUsage::LEFT_CTRL));
        s.apply(&InputEvent::key_down(HidUsage::C));
        s.apply(&InputEvent::button_down(MouseButton::Left));
        assert_eq!(
            s.drain_releases(),
            vec![
                InputEvent::button_up(MouseButton::Left),
                InputEvent::key_up(HidUsage::C),
                InputEvent::key_up(HidUsage::LEFT_CTRL),
            ]
        );
        assert!(s.is_empty());
    }
}
