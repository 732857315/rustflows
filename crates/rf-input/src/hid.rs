//! USB HID Usage Page 0x07（Keyboard/Keypad）。

use std::fmt;

/// 不在 Keyboard/Keypad 页已定义范围内的 usage。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid keyboard HID usage {0:#x}")]
pub struct InvalidHidUsage(pub u32);

/// 规范化物理键标识。
///
/// 只接受 HID Usage Tables 中 Keyboard/Keypad 页已定义的 usage：
/// `0x04..=0xA4`、`0xB0..=0xDD`、`0xE0..=0xE7`。保留区和 0x00–0x03（错误码）一律拒绝。
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HidUsage(u16);

impl HidUsage {
    /// A。
    pub const A: HidUsage = HidUsage(0x04);
    /// C。
    pub const C: HidUsage = HidUsage(0x06);
    /// V。
    pub const V: HidUsage = HidUsage(0x19);
    /// Enter。
    pub const ENTER: HidUsage = HidUsage(0x28);
    /// Escape。
    pub const ESCAPE: HidUsage = HidUsage(0x29);
    /// Backspace。
    pub const BACKSPACE: HidUsage = HidUsage(0x2A);
    /// Tab。
    pub const TAB: HidUsage = HidUsage(0x2B);
    /// Space。
    pub const SPACE: HidUsage = HidUsage(0x2C);
    /// F1。
    pub const F1: HidUsage = HidUsage(0x3A);
    /// F12。
    pub const F12: HidUsage = HidUsage(0x45);
    /// Scroll Lock。
    pub const SCROLL_LOCK: HidUsage = HidUsage(0x47);
    /// Pause。
    pub const PAUSE: HidUsage = HidUsage(0x48);
    /// 左 Ctrl。
    pub const LEFT_CTRL: HidUsage = HidUsage(0xE0);
    /// 左 Shift。
    pub const LEFT_SHIFT: HidUsage = HidUsage(0xE1);
    /// 左 Alt / Option。
    pub const LEFT_ALT: HidUsage = HidUsage(0xE2);
    /// 左 GUI（Windows / Command）。
    pub const LEFT_GUI: HidUsage = HidUsage(0xE3);
    /// 右 Ctrl。
    pub const RIGHT_CTRL: HidUsage = HidUsage(0xE4);
    /// 右 Shift。
    pub const RIGHT_SHIFT: HidUsage = HidUsage(0xE5);
    /// 右 Alt / Option。
    pub const RIGHT_ALT: HidUsage = HidUsage(0xE6);
    /// 右 GUI。
    pub const RIGHT_GUI: HidUsage = HidUsage(0xE7);

    /// 校验并构造。
    pub const fn new(usage: u16) -> Result<Self, InvalidHidUsage> {
        match usage {
            0x04..=0xA4 | 0xB0..=0xDD | 0xE0..=0xE7 => Ok(HidUsage(usage)),
            _ => Err(InvalidHidUsage(usage as u32)),
        }
    }

    /// 从线上的 u32 解析。
    pub const fn from_wire(usage: u32) -> Result<Self, InvalidHidUsage> {
        if usage > u16::MAX as u32 {
            return Err(InvalidHidUsage(usage));
        }
        Self::new(usage as u16)
    }

    /// usage 数值。
    pub const fn get(self) -> u16 {
        self.0
    }

    /// 是否为修饰键（0xE0–0xE7）。
    pub const fn is_modifier(self) -> bool {
        matches!(self.0, 0xE0..=0xE7)
    }
}

impl fmt::Debug for HidUsage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HidUsage({:#04x})", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        for bad in [0x00, 0x01, 0x03, 0xA5, 0xAF, 0xDE, 0xDF, 0xE8, 0xFFFF] {
            assert!(HidUsage::new(bad).is_err(), "{bad:#x}");
        }
        for good in [0x04, 0xA4, 0xB0, 0xDD, 0xE0, 0xE7] {
            assert!(HidUsage::new(good).is_ok(), "{good:#x}");
        }
        assert!(HidUsage::from_wire(0x1_0004).is_err());
    }

    #[test]
    fn modifiers() {
        assert!(HidUsage::LEFT_CTRL.is_modifier());
        assert!(HidUsage::RIGHT_GUI.is_modifier());
        assert!(!HidUsage::A.is_modifier());
    }
}
