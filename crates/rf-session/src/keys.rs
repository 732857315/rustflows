//! 控制另一种系统时的快捷键适配。

use rf_input::{HidUsage, InputEvent};
use rf_platform::Os;

/// 对方的系统与是否互换快捷键修饰键（来自握手与本机偏好）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PeerKeys {
    /// 对方系统；旧版本未告知时为 None。
    pub peer: Option<Os>,
    /// 本机偏好：Mac 与 Windows/Linux 之间互换 Ctrl 与 Command。
    pub swap: bool,
}

impl PeerKeys {
    /// 由握手中对方声明的平台标识与本机偏好建立。
    pub fn new(peer_platform: &str, swap: bool) -> Self {
        Self {
            peer: Os::from_id(peer_platform),
            swap,
        }
    }

    /// 发给对方之前改写按键事件；其他事件不变。按下与松开按同一规则改写，对方的按住状态保持一致。
    pub fn map(&self, event: InputEvent) -> InputEvent {
        match event {
            InputEvent::Key { usage, pressed } if self.swap => {
                let mapped = rf_platform::shortcut_key(Os::current(), self.peer, usage.get());
                InputEvent::Key {
                    usage: HidUsage::new(mapped).unwrap_or(usage),
                    pressed,
                }
            }
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(usage: u16) -> InputEvent {
        InputEvent::Key {
            usage: HidUsage::new(usage).unwrap(),
            pressed: true,
        }
    }

    #[test]
    fn maps_only_keys_and_only_across_families() {
        let other = if Os::current().is_apple() {
            "windows"
        } else {
            "macos"
        };
        let swapped = PeerKeys::new(other, true);
        assert_eq!(swapped.map(key(0xE3)), key(0xE0));
        assert_eq!(swapped.map(key(0xE0)), key(0xE3));
        assert_eq!(swapped.map(key(0x06)), key(0x06));
        let wheel = InputEvent::Wheel { dx: 1, dy: 2 };
        assert_eq!(swapped.map(wheel), wheel);
        assert_eq!(PeerKeys::new(other, false).map(key(0xE3)), key(0xE3));
        assert_eq!(PeerKeys::new("", true).map(key(0xE3)), key(0xE3));
        assert_eq!(
            PeerKeys::new(Os::current().id(), true).map(key(0xE3)),
            key(0xE3)
        );
    }
}
