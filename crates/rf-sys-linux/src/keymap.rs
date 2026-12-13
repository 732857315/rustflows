//! USB HID usage（Keyboard/Keypad 页）与 Linux evdev / X11 键码互转。
//!
//! X11（evdev 驱动）的 keycode 恒等于 Linux 内核 evdev 键码加 8（`x11 = evdev + 8`），
//! 与当前键盘布局无关，与 USB HID usage 的物理键位语义一致。

/// X11 keycode 与 Linux evdev 键码之间的固定偏移。
pub const EVDEV_TO_X11_OFFSET: u8 = 8;

/// `(USB HID usage, Linux evdev keycode)` 映射表。
///
/// 反查取首项，因此首选 usage 放在前面。
const TABLE: &[(u16, u8)] = &[
    // 字母 A..Z
    (0x04, 30), // A
    (0x05, 48), // B
    (0x06, 46), // C
    (0x07, 32), // D
    (0x08, 18), // E
    (0x09, 33), // F
    (0x0A, 34), // G
    (0x0B, 35), // H
    (0x0C, 23), // I
    (0x0D, 36), // J
    (0x0E, 37), // K
    (0x0F, 38), // L
    (0x10, 50), // M
    (0x11, 49), // N
    (0x12, 24), // O
    (0x13, 25), // P
    (0x14, 16), // Q
    (0x15, 19), // R
    (0x16, 31), // S
    (0x17, 20), // T
    (0x18, 22), // U
    (0x19, 47), // V
    (0x1A, 17), // W
    (0x1B, 45), // X
    (0x1C, 21), // Y
    (0x1D, 44), // Z
    // 数字 1..9、0
    (0x1E, 2),
    (0x1F, 3),
    (0x20, 4),
    (0x21, 5),
    (0x22, 6),
    (0x23, 7),
    (0x24, 8),
    (0x25, 9),
    (0x26, 10),
    (0x27, 11),
    // 回车、Esc、退格、Tab、空格、符号
    (0x28, 28),  // Enter
    (0x29, 1),   // Esc
    (0x2A, 14),  // Backspace
    (0x2B, 15),  // Tab
    (0x2C, 57),  // Space
    (0x2D, 12),  // -
    (0x2E, 13),  // =
    (0x2F, 26),  // [
    (0x30, 27),  // ]
    (0x31, 43),  // \
    (0x32, 43),  // Non-US #
    (0x33, 39),  // ;
    (0x34, 40),  // '
    (0x35, 41),  // `
    (0x36, 51),  // ,
    (0x37, 52),  // .
    (0x38, 53),  // /
    (0x39, 58),  // CapsLock
    // F1..F12
    (0x3A, 59),
    (0x3B, 60),
    (0x3C, 61),
    (0x3D, 62),
    (0x3E, 63),
    (0x3F, 64),
    (0x40, 65),
    (0x41, 66),
    (0x42, 67),
    (0x43, 68),
    (0x44, 87),
    (0x45, 88),
    // 功能与导航键
    (0x46, 99),  // PrintScreen
    (0x47, 70),  // ScrollLock
    (0x48, 119), // Pause
    (0x49, 110), // Insert
    (0x4A, 102), // Home
    (0x4B, 104), // PageUp
    (0x4C, 111), // Delete
    (0x4D, 107), // End
    (0x4E, 109), // PageDown
    (0x4F, 106), // Right
    (0x50, 105), // Left
    (0x51, 108), // Down
    (0x52, 103), // Up
    // 小键盘
    (0x53, 69), // NumLock
    (0x54, 98), // KP /
    (0x55, 55), // KP *
    (0x56, 74), // KP -
    (0x57, 78), // KP +
    (0x58, 96), // KP Enter
    (0x59, 79), // KP 1
    (0x5A, 80), // KP 2
    (0x5B, 81), // KP 3
    (0x5C, 75), // KP 4
    (0x5D, 76), // KP 5
    (0x5E, 77), // KP 6
    (0x5F, 71), // KP 7
    (0x60, 72), // KP 8
    (0x61, 73), // KP 9
    (0x62, 82), // KP 0
    (0x63, 83), // KP .
    (0x64, 86), // Non-US \
    (0x65, 127), // Menu / Compose
    // 修饰键
    (0xE0, 29),  // Left Ctrl
    (0xE1, 42),  // Left Shift
    (0xE2, 56),  // Left Alt
    (0xE3, 125), // Left Super
    (0xE4, 97),  // Right Ctrl
    (0xE5, 54),  // Right Shift
    (0xE6, 100), // Right Alt
    (0xE7, 126), // Right Super
];

/// USB HID usage → X11 keycode。
pub fn hid_to_x11(usage: u16) -> Option<u8> {
    TABLE
        .iter()
        .find_map(|&(h, ev)| (h == usage).then_some(ev.saturating_add(EVDEV_TO_X11_OFFSET)))
}

/// X11 keycode → USB HID usage。
pub fn x11_to_hid(keycode: u8) -> Option<u16> {
    let ev = keycode.checked_sub(EVDEV_TO_X11_OFFSET)?;
    TABLE.iter().find_map(|&(h, e)| (e == ev).then_some(h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_common_keys_and_modifiers() {
        for usage in [
            0x04, 0x1D, 0x1E, 0x27, 0x28, 0x29, 0x2C, 0x3A, 0x45, 0x4F, 0x50, 0x51, 0x52, 0xE0,
            0xE1, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7,
        ] {
            let x11 = hid_to_x11(usage).expect("应有对应 X11 keycode");
            assert_eq!(x11_to_hid(x11), Some(usage), "usage=0x{usage:02X}");
        }
        assert_eq!(hid_to_x11(0x29), Some(9)); // Esc = evdev 1 + 8
        assert_eq!(hid_to_x11(0x04), Some(38)); // A = evdev 30 + 8
        assert_eq!(x11_to_hid(0), None);
        assert_eq!(x11_to_hid(7), None);
    }
}
