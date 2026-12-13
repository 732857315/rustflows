//! USB HID usage（Keyboard/Keypad 页）与 Windows 扫描码（Set 1）互转。
//!
//! 注入和捕获都用扫描码而不是虚拟键码：扫描码对应物理键位，与当前键盘布局无关，
//! 这和 HID usage 的含义一致（对方按下的是哪个键，这边就按下同一个位置的键）。

/// 扫描码与是否为扩展键（E0 前缀）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScanCode {
    /// Set 1 扫描码（不含前缀）。
    pub code: u16,
    /// 是否带 E0 前缀。
    pub extended: bool,
}

const fn n(code: u16) -> ScanCode {
    ScanCode {
        code,
        extended: false,
    }
}

const fn e(code: u16) -> ScanCode {
    ScanCode {
        code,
        extended: true,
    }
}

/// Pause 键的 HID usage。它的扫描码是 E1 1D 45 序列，注入时改用虚拟键码。
pub const HID_PAUSE: u16 = 0x48;

/// (HID usage, 扫描码)。反查时取第一个匹配项，因此同一扫描码的首选 usage 放在前面。
const TABLE: &[(u16, ScanCode)] = &[
    // 字母 A..Z
    (0x04, n(0x1E)),
    (0x05, n(0x30)),
    (0x06, n(0x2E)),
    (0x07, n(0x20)),
    (0x08, n(0x12)),
    (0x09, n(0x21)),
    (0x0A, n(0x22)),
    (0x0B, n(0x23)),
    (0x0C, n(0x17)),
    (0x0D, n(0x24)),
    (0x0E, n(0x25)),
    (0x0F, n(0x26)),
    (0x10, n(0x32)),
    (0x11, n(0x31)),
    (0x12, n(0x18)),
    (0x13, n(0x19)),
    (0x14, n(0x10)),
    (0x15, n(0x13)),
    (0x16, n(0x1F)),
    (0x17, n(0x14)),
    (0x18, n(0x16)),
    (0x19, n(0x2F)),
    (0x1A, n(0x11)),
    (0x1B, n(0x2D)),
    (0x1C, n(0x15)),
    (0x1D, n(0x2C)),
    // 数字 1..9、0
    (0x1E, n(0x02)),
    (0x1F, n(0x03)),
    (0x20, n(0x04)),
    (0x21, n(0x05)),
    (0x22, n(0x06)),
    (0x23, n(0x07)),
    (0x24, n(0x08)),
    (0x25, n(0x09)),
    (0x26, n(0x0A)),
    (0x27, n(0x0B)),
    // 回车、Esc、退格、Tab、空格、符号
    (0x28, n(0x1C)),
    (0x29, n(0x01)),
    (0x2A, n(0x0E)),
    (0x2B, n(0x0F)),
    (0x2C, n(0x39)),
    (0x2D, n(0x0C)),
    (0x2E, n(0x0D)),
    (0x2F, n(0x1A)),
    (0x30, n(0x1B)),
    (0x31, n(0x2B)),
    (0x32, n(0x2B)),
    (0x33, n(0x27)),
    (0x34, n(0x28)),
    (0x35, n(0x29)),
    (0x36, n(0x33)),
    (0x37, n(0x34)),
    (0x38, n(0x35)),
    (0x39, n(0x3A)),
    // F1..F12
    (0x3A, n(0x3B)),
    (0x3B, n(0x3C)),
    (0x3C, n(0x3D)),
    (0x3D, n(0x3E)),
    (0x3E, n(0x3F)),
    (0x3F, n(0x40)),
    (0x40, n(0x41)),
    (0x41, n(0x42)),
    (0x42, n(0x43)),
    (0x43, n(0x44)),
    (0x44, n(0x57)),
    (0x45, n(0x58)),
    // PrintScreen、ScrollLock、Pause
    (0x46, e(0x37)),
    (0x47, n(0x46)),
    (HID_PAUSE, n(0x45)),
    // 编辑与方向键
    (0x49, e(0x52)),
    (0x4A, e(0x47)),
    (0x4B, e(0x49)),
    (0x4C, e(0x53)),
    (0x4D, e(0x4F)),
    (0x4E, e(0x51)),
    (0x4F, e(0x4D)),
    (0x50, e(0x4B)),
    (0x51, e(0x50)),
    (0x52, e(0x48)),
    // 小键盘
    (0x53, e(0x45)),
    (0x54, e(0x35)),
    (0x55, n(0x37)),
    (0x56, n(0x4A)),
    (0x57, n(0x4E)),
    (0x58, e(0x1C)),
    (0x59, n(0x4F)),
    (0x5A, n(0x50)),
    (0x5B, n(0x51)),
    (0x5C, n(0x4B)),
    (0x5D, n(0x4C)),
    (0x5E, n(0x4D)),
    (0x5F, n(0x47)),
    (0x60, n(0x48)),
    (0x61, n(0x49)),
    (0x62, n(0x52)),
    (0x63, n(0x53)),
    // 102 键的额外键、菜单键、小键盘等号
    (0x64, n(0x56)),
    (0x65, e(0x5D)),
    (0x67, n(0x59)),
    // F13..F24
    (0x68, n(0x64)),
    (0x69, n(0x65)),
    (0x6A, n(0x66)),
    (0x6B, n(0x67)),
    (0x6C, n(0x68)),
    (0x6D, n(0x69)),
    (0x6E, n(0x6A)),
    (0x6F, n(0x6B)),
    (0x70, n(0x6C)),
    (0x71, n(0x6D)),
    (0x72, n(0x6E)),
    (0x73, n(0x76)),
    // 静音、音量
    (0x7F, e(0x20)),
    (0x80, e(0x30)),
    (0x81, e(0x2E)),
    // 小键盘逗号、日文键盘
    (0x85, n(0x7E)),
    (0x87, n(0x73)),
    (0x88, n(0x70)),
    (0x89, n(0x7D)),
    (0x8A, n(0x79)),
    (0x8B, n(0x7B)),
    // 修饰键：左 Ctrl、Shift、Alt、Win，右 Ctrl、Shift、Alt、Win
    (0xE0, n(0x1D)),
    (0xE1, n(0x2A)),
    (0xE2, n(0x38)),
    (0xE3, e(0x5B)),
    (0xE4, e(0x1D)),
    (0xE5, n(0x36)),
    (0xE6, e(0x38)),
    (0xE7, e(0x5C)),
];

/// HID usage 对应的扫描码。
pub fn hid_to_scan(usage: u16) -> Option<ScanCode> {
    TABLE.iter().find(|(u, _)| *u == usage).map(|(_, s)| *s)
}

/// 扫描码对应的 HID usage。超出 0xFF 的扫描码（例如 AltGr 产生的假 Ctrl）不对应物理键。
pub fn scan_to_hid(code: u32, extended: bool) -> Option<u16> {
    let code = u16::try_from(code).ok().filter(|c| *c <= 0xFF)?;
    let key = ScanCode { code, extended };
    TABLE.iter().find(|(_, s)| *s == key).map(|(u, _)| *u)
}

/// 没有扫描码时（部分多媒体键盘或其他软件注入的事件）按虚拟键码识别。
pub fn vk_to_hid(vk: u32) -> Option<u16> {
    match vk {
        0x13 => Some(HID_PAUSE),
        0xAD => Some(0x7F),
        0xAE => Some(0x81),
        0xAF => Some(0x80),
        _ => None,
    }
}

/// 扫描码为 0（如蓝牙/虚拟键盘或输入法转发键）时的完整虚拟键码回退映射。
fn vk_to_hid_fallback(vk: u32) -> Option<u16> {
    match vk {
        0x41..=0x5A => Some(0x04 + (vk - 0x41) as u16),
        0x31..=0x39 => Some(0x1E + (vk - 0x31) as u16),
        0x30 => Some(0x27),
        0x0D => Some(0x28),
        0x1B => Some(0x29),
        0x08 => Some(0x2A),
        0x09 => Some(0x2B),
        0x20 => Some(0x2C),
        0xBD => Some(0x2D),
        0xBB => Some(0x2E),
        0xDB => Some(0x2F),
        0xDD => Some(0x30),
        0xDC => Some(0x31),
        0xBA => Some(0x33),
        0xDE => Some(0x34),
        0xC0 => Some(0x35),
        0xBC => Some(0x36),
        0xBE => Some(0x37),
        0xBF => Some(0x38),
        0x14 => Some(0x39),
        0x70..=0x7B => Some(0x3A + (vk - 0x70) as u16),
        0x2C => Some(0x46),
        0x91 => Some(0x47),
        0x13 => Some(HID_PAUSE),
        0x2D => Some(0x49),
        0x24 => Some(0x4A),
        0x21 => Some(0x4B),
        0x2E => Some(0x4C),
        0x23 => Some(0x4D),
        0x22 => Some(0x4E),
        0x27 => Some(0x4F),
        0x25 => Some(0x50),
        0x28 => Some(0x51),
        0x26 => Some(0x52),
        0x90 => Some(0x53),
        0xAD => Some(0x7F),
        0xAE => Some(0x81),
        0xAF => Some(0x80),
        0xA2 | 0x11 => Some(0xE0),
        0xA0 | 0x10 => Some(0xE1),
        0xA4 | 0x12 => Some(0xE2),
        0x5B => Some(0xE3),
        0xA3 => Some(0xE4),
        0xA1 => Some(0xE5),
        0xA5 => Some(0xE6),
        0x5C => Some(0xE7),
        _ => None,
    }
}

/// Windows 低级键盘钩子事件转换为 HID usage：
/// - 优先按物理扫描码识别（布局无关）；
/// - 兼容部分 Windows 版本给右 Shift（扫描码 `0x36`）带 `LLKHF_EXTENDED` 标志位的行为；
/// - 严格继续忽略 AltGr 假左 Ctrl（`scan > 0xFF`）与 NumLock 假扩展左 Shift（`0x2A, extended`）；
/// - 扫描码为 0 时回退至完整虚拟键码映射。
pub fn hook_key_to_hid(vk: u32, scan: u32, extended: bool) -> Option<u16> {
    if vk == 0x13 {
        return Some(HID_PAUSE);
    }
    if scan == 0 {
        return vk_to_hid_fallback(vk);
    }
    if scan == 0x36 {
        return Some(0xE5);
    }
    scan_to_hid(scan, extended).or_else(|| (scan <= 0xFF).then(|| vk_to_hid(vk)).flatten())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_digits_and_modifiers() {
        assert_eq!(hid_to_scan(0x04), Some(n(0x1E)));
        assert_eq!(hid_to_scan(0x27), Some(n(0x0B)));
        assert_eq!(hid_to_scan(0xE3), Some(e(0x5B)));
        assert_eq!(scan_to_hid(0x1D, false), Some(0xE0));
        assert_eq!(scan_to_hid(0x1D, true), Some(0xE4));
        assert_eq!(scan_to_hid(0x48, true), Some(0x52), "扩展 48 是上方向键");
        assert_eq!(scan_to_hid(0x48, false), Some(0x60), "非扩展 48 是小键盘 8");
        assert_eq!(scan_to_hid(0x45, true), Some(0x53), "NumLock");
        assert_eq!(scan_to_hid(0x45, false), Some(HID_PAUSE));
    }

    #[test]
    fn fake_and_unknown_codes_are_ignored() {
        // AltGr 产生的假左 Ctrl、NumLock 打开时方向键前的假 Shift。
        assert_eq!(scan_to_hid(0x21D, false), None);
        assert_eq!(scan_to_hid(0x2A, true), None);
        assert_eq!(hid_to_scan(0x01), None);
        assert_eq!(vk_to_hid(0xAF), Some(0x80));
        assert_eq!(vk_to_hid(0x41), None);
        // 低级钩子转换：兼容右 Shift 带扩展位、无扫描码回退，同时继续拦截 AltGr / NumLock 假键。
        assert_eq!(hook_key_to_hid(0xA1, 0x36, true), Some(0xE5));
        assert_eq!(hook_key_to_hid(0xA1, 0x36, false), Some(0xE5));
        assert_eq!(hook_key_to_hid(0x41, 0, false), Some(0x04));
        assert_eq!(hook_key_to_hid(0x0D, 0, false), Some(0x28));
        assert_eq!(hook_key_to_hid(0xA2, 0x21D, false), None);
        assert_eq!(hook_key_to_hid(0xA0, 0x2A, true), None);
    }

    #[test]
    fn every_usage_roundtrips_except_shared_codes() {
        for (usage, scan) in TABLE {
            let back = scan_to_hid(u32::from(scan.code), scan.extended).unwrap();
            if *usage == 0x32 {
                // 非美式 # 与反斜杠共用同一个扫描码。
                assert_eq!(back, 0x31);
            } else {
                assert_eq!(back, *usage, "usage {usage:#x}");
            }
        }
        // 同一扫描码不能出现两次（除了上面共用的一对）。
        let mut seen = std::collections::HashSet::new();
        for (usage, scan) in TABLE {
            if *usage != 0x32 {
                assert!(seen.insert(*scan), "重复的扫描码 {scan:?}");
            }
        }
    }
}
