//! USB HID usage（Keyboard/Keypad 页）与 Windows 扫描码（Set 1）互转。
//!
//! 注入和捕获都用扫描码而不是虚拟键码：扫描码对应物理键位，与当前键盘布局无关，
//! 这和 HID usage 的含义一致（对方按下的是哪个键，这边就按下同一个位置的键）。

use std::collections::VecDeque;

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
        0x7C..=0x87 => Some(0x68 + (vk - 0x7C) as u16), // F13..F24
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
        0x6F => Some(0x54),
        0x6A => Some(0x55),
        0x6D => Some(0x56),
        0x6B => Some(0x57),
        0x61..=0x69 => Some(0x59 + (vk - 0x61) as u16),
        0x60 => Some(0x62),
        0x6E => Some(0x63),
        0xE2 => Some(0x64), // VK_OEM_102
        0x5D => Some(0x65), // VK_APPS
        0x6C => Some(0x85), // VK_SEPARATOR
        0x1C => Some(0x8A),
        0x1D => Some(0x8B),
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
/// - 扫描码为 0 或少数品牌笔记本/蓝牙键盘上报非标准扫描码时，安全回退至完整虚拟键码映射，避免漏键泄漏到本机。
pub fn hook_key_to_hid(vk: u32, scan: u32, extended: bool) -> Option<u16> {
    if vk == 0x13 {
        return Some(HID_PAUSE);
    }
    if scan == 0 {
        if extended {
            match vk {
                0x0D => return Some(0x58), // 小键盘 Enter
                0x11 => return Some(0xE4), // 右 Control
                0x12 => return Some(0xE6), // 右 Alt
                _ => {}
            }
        }
        return vk_to_hid_fallback(vk);
    }
    if scan > 0xFF || (scan == 0x2A && extended) {
        return None;
    }
    if scan == 0x36 {
        return Some(0xE5);
    }
    scan_to_hid(scan, extended)
        .or_else(|| vk_to_hid(vk))
        .or_else(|| vk_to_hid_fallback(vk))
}

/// Raw Input `RAWKEYBOARD.Flags` 位定义。
pub const RI_KEY_BREAK: u16 = 0x0001;
pub const RI_KEY_E0: u16 = 0x0002;
pub const RI_KEY_E1: u16 = 0x0004;

/// Windows Raw Input 键盘包（`RAWKEYBOARD`）转换为 `(HID usage, pressed)`。
///
/// 过滤 `VKey == 0xFF`（NumLock 假扩展前缀 / Pause 拆包次包 / 键盘溢出码），确保与 `WH_KEYBOARD_LL` 语义一致。
pub fn raw_key_to_hid(make_code: u16, flags: u16, vkey: u16) -> Option<(u16, bool)> {
    if vkey == 0xFF {
        return None;
    }
    let pressed = (flags & RI_KEY_BREAK) == 0;
    if (flags & RI_KEY_E1) != 0 || vkey == 0x13 {
        return Some((HID_PAUSE, pressed));
    }
    let extended = (flags & RI_KEY_E0) != 0;
    let usage = hook_key_to_hid(u32::from(vkey), u32::from(make_code), extended)?;
    Some((usage, pressed))
}

/// `WH_KEYBOARD_LL` 收到按键时经去重器后的处理决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookKeyAction {
    /// 正常转发给上层并按上层判定拦截。
    Dispatch,
    /// 同一次按键已由 Raw Input 兜底在极短窗口内发往远端：直接在本机吞掉即可，不重复发送。
    SwallowDuplicate,
}

/// `WH_KEYBOARD_LL` 与 `WM_INPUT`（Raw Input 键盘）协同去重器：
///
/// - 正常情况下 `WH_KEYBOARD_LL` 以 0ms 延迟处理并吞掉本机按键，同时抵消对应的 Raw Input 包，绝不重发；
/// - 当 Windows 前台为管理员窗口（UIPI 隔离）、系统菜单或钩子刚被系统静默移除导致 `WH_KEYBOARD_LL` 未触发时，
///   `WM_INPUT` 仍能收到物理键盘事件，等待 `FALLBACK_DELAY_MS`（15ms）确认钩子未到后立刻兜底转发，
///   确保越边后的**第一拍按键**也能立即生效。
#[derive(Debug, Default)]
pub struct KbdCoalescer {
    recent_hook: VecDeque<(u64, u16, bool)>,
    pending_raw: VecDeque<(u64, u16, bool)>,
    recent_fallback: VecDeque<(u64, u16, bool)>,
}

impl KbdCoalescer {
    /// Raw Input 确认 `WH_KEYBOARD_LL` 未触发前等待的毫秒数。
    pub const FALLBACK_DELAY_MS: u64 = 15;
    /// 与最近一次已处理事件配对抵消的最大时间差（毫秒）。
    const MATCH_WINDOW_MS: u64 = 60;

    fn prune(&mut self, now_ms: u64) {
        while self
            .recent_hook
            .front()
            .is_some_and(|(t, _, _)| now_ms.saturating_sub(*t) > Self::MATCH_WINDOW_MS)
        {
            self.recent_hook.pop_front();
        }
        while self
            .recent_fallback
            .front()
            .is_some_and(|(t, _, _)| now_ms.saturating_sub(*t) > Self::MATCH_WINDOW_MS)
        {
            self.recent_fallback.pop_front();
        }
    }

    fn take_matching(q: &mut VecDeque<(u64, u16, bool)>, usage: u16, pressed: bool) -> bool {
        if let Some(pos) = q.iter().position(|(_, u, p)| *u == usage && *p == pressed) {
            let _ = q.remove(pos);
            true
        } else {
            false
        }
    }

    /// `WH_KEYBOARD_LL` 捕获到按键（仅在需要转发到远端或通用记录时调用）。
    pub fn on_hook(&mut self, now_ms: u64, usage: u16, pressed: bool, frozen: bool) -> HookKeyAction {
        self.prune(now_ms);
        // 抵消可能抢先到达队列的同一 Raw Input 包。
        let _ = Self::take_matching(&mut self.pending_raw, usage, pressed);
        if frozen && Self::take_matching(&mut self.recent_fallback, usage, pressed) {
            return HookKeyAction::SwallowDuplicate;
        }
        if frozen {
            if self.recent_hook.len() >= 32 {
                self.recent_hook.pop_front();
            }
            self.recent_hook.push_back((now_ms, usage, pressed));
        }
        HookKeyAction::Dispatch
    }

    /// `WM_INPUT`（`RIM_TYPEKEYBOARD`）在 `FROZEN == true` 时收到按键。
    /// 返回是否需要在 `FALLBACK_DELAY_MS` 后唤醒定时器检查兜底转发。
    pub fn on_raw(&mut self, now_ms: u64, usage: u16, pressed: bool) -> bool {
        self.prune(now_ms);
        if Self::take_matching(&mut self.recent_hook, usage, pressed) {
            return false;
        }
        if self.pending_raw.len() >= 64 {
            self.pending_raw.pop_front();
        }
        self.pending_raw.push_back((now_ms, usage, pressed));
        true
    }

    /// 取出等待超过 `FALLBACK_DELAY_MS` 仍未被 `WH_KEYBOARD_LL` 认领的按键，供立即兜底转发。
    pub fn flush_expired(&mut self, now_ms: u64) -> Vec<(u16, bool)> {
        self.prune(now_ms);
        let mut out = Vec::new();
        while self
            .pending_raw
            .front()
            .is_some_and(|(t, _, _)| now_ms.saturating_sub(*t) >= Self::FALLBACK_DELAY_MS)
        {
            if let Some((_, usage, pressed)) = self.pending_raw.pop_front() {
                if self.recent_fallback.len() >= 32 {
                    self.recent_fallback.pop_front();
                }
                self.recent_fallback.push_back((now_ms, usage, pressed));
                out.push((usage, pressed));
            }
        }
        out
    }

    /// 是否仍有待定 Raw Input 按键等待定时器检查。
    pub fn has_pending(&self) -> bool {
        !self.pending_raw.is_empty()
    }

    /// 切回本机时清空全部待定与历史记录。
    pub fn clear(&mut self) {
        self.recent_hook.clear();
        self.pending_raw.clear();
        self.recent_fallback.clear();
    }
}

/// `WH_MOUSE_LL` 活跃移动掉钩检测器：
///
/// 绝不以「距离上次钩子回调的空闲时长」误判掉钩（否则在远端点击打字 2 秒后一碰鼠标就会误拆重挂钩子）；
/// 仅当**持续收到硬件 Raw Input 鼠标位移达 100ms 且期间 `WH_MOUSE_LL` 一次也未推进**时，才判定钩子被系统移除并请求重挂。
#[derive(Debug, Default)]
pub struct MouseHookWatchdog {
    missed_since_ms: Option<u64>,
    last_rearm_ms: Option<u64>,
}

impl MouseHookWatchdog {
    /// 距离上次 `WH_MOUSE_LL` 超过该时长后，才开始记录活跃鼠标失联窗口（毫秒）。
    pub const STALE_GATE_MS: u64 = 80;
    /// 判定活跃鼠标移动期间 `WH_MOUSE_LL` 失联的最小持续时长（毫秒）。
    pub const MISS_WINDOW_MS: u64 = 100;
    /// 两次重挂请求之间的最小节流间隔（毫秒）。
    pub const REARM_COOLDOWN_MS: u64 = 1_000;

    /// 收到一次硬件 Raw Input 鼠标移动时调用；返回 `true` 表示需要重挂低级钩子。
    pub fn on_raw_mouse(&mut self, now_ms: u64, last_mouse_hook_ms: u64) -> bool {
        if let Some(since) = self.missed_since_ms {
            if last_mouse_hook_ms >= since
                || now_ms.saturating_sub(last_mouse_hook_ms) <= Self::STALE_GATE_MS
            {
                self.missed_since_ms = None;
                return false;
            }
            let cooldown_ok = self
                .last_rearm_ms
                .is_none_or(|prev| now_ms.saturating_sub(prev) >= Self::REARM_COOLDOWN_MS);
            if now_ms.saturating_sub(since) >= Self::MISS_WINDOW_MS && cooldown_ok {
                self.missed_since_ms = None;
                self.last_rearm_ms = Some(now_ms);
                return true;
            }
            false
        } else {
            if now_ms.saturating_sub(last_mouse_hook_ms) > Self::STALE_GATE_MS {
                self.missed_since_ms = Some(now_ms);
            }
            false
        }
    }

    /// 每次 `WH_MOUSE_LL` 正常触发时复位计时。
    pub fn on_hook_alive(&mut self) {
        self.missed_since_ms = None;
    }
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
        // 低级钩子转换：兼容右 Shift 带扩展位、无扫描码回退、非标准扫描码回退，同时继续拦截 AltGr / NumLock 假键。
        assert_eq!(hook_key_to_hid(0xA1, 0x36, true), Some(0xE5));
        assert_eq!(hook_key_to_hid(0xA1, 0x36, false), Some(0xE5));
        assert_eq!(hook_key_to_hid(0x41, 0, false), Some(0x04));
        assert_eq!(hook_key_to_hid(0x41, 0x7A, false), Some(0x04));
        assert_eq!(hook_key_to_hid(0x0D, 0, false), Some(0x28));
        assert_eq!(hook_key_to_hid(0xA2, 0x21D, false), None);
        assert_eq!(hook_key_to_hid(0xA0, 0x2A, true), None);
        // Raw Input 键盘转换：支持普通键、扩展键、Pause，忽略 VKey == 0xFF 假前缀包。
        assert_eq!(raw_key_to_hid(0x1E, 0, 0x41), Some((0x04, true)));
        assert_eq!(raw_key_to_hid(0x1E, RI_KEY_BREAK, 0x41), Some((0x04, false)));
        assert_eq!(raw_key_to_hid(0x48, RI_KEY_E0, 0x26), Some((0x52, true)));
        assert_eq!(raw_key_to_hid(0x1D, RI_KEY_E1, 0x13), Some((HID_PAUSE, true)));
        assert_eq!(raw_key_to_hid(0x2A, RI_KEY_E0, 0xFF), None);
    }

    #[test]
    fn coalescer_dedups_both_orders_and_falls_back_when_hook_blocked() {
        let mut c = KbdCoalescer::default();
        // 1. 正常顺序：钩子先到，Raw Input 1ms 后到 → 仅钩子转发一次，无兜底重复。
        assert_eq!(c.on_hook(100, 0x04, true, true), HookKeyAction::Dispatch);
        assert!(!c.on_raw(101, 0x04, true));
        assert!(c.flush_expired(130).is_empty());

        // 2. 反序竞态：Raw Input 先到，钩子 2ms 后到 → 钩子抵消待定队列并转发一次，无重复。
        assert!(c.on_raw(200, 0x05, true));
        assert_eq!(c.on_hook(202, 0x05, true, true), HookKeyAction::Dispatch);
        assert!(!c.has_pending());
        assert!(c.flush_expired(230).is_empty());

        // 3. 钩子被 UIPI 屏蔽：仅 Raw Input 到达 → 15ms 后自动兜底转发按下与松开。
        assert!(c.on_raw(300, 0x06, true));
        assert!(c.on_raw(305, 0x06, false));
        assert!(c.flush_expired(310).is_empty());
        assert_eq!(c.flush_expired(315), vec![(0x06, true)]);
        assert_eq!(c.flush_expired(320), vec![(0x06, false)]);

        // 4. 极端迟到钩子：在兜底刚发完后到达 → 仅吞掉，不再重复转发。
        assert!(c.on_raw(400, 0x07, true));
        assert_eq!(c.flush_expired(416), vec![(0x07, true)]);
        assert_eq!(
            c.on_hook(425, 0x07, true, true),
            HookKeyAction::SwallowDuplicate
        );

        // 5. 切回本机清空未到期队列。
        assert!(c.on_raw(500, 0x08, true));
        c.clear();
        assert!(!c.has_pending());
        assert!(c.flush_expired(600).is_empty());
    }

    #[test]
    fn mouse_watchdog_ignores_typing_idle_and_rearms_only_on_real_hook_loss() {
        let mut wd = MouseHookWatchdog::default();
        // 用户在 Mac 上点击打字 10 秒未动鼠标（last_mouse_hook_ms = 1_000），随后开始移动鼠标：
        // 首帧 WM_INPUT 可能抢先 WH_MOUSE_LL 1ms 到达，绝不能误触发重挂！
        assert!(!wd.on_raw_mouse(11_000, 1_000));
        // 1ms 后 WH_MOUSE_LL 正常触发（last_mouse_hook_ms 更新为 11_001），看门狗立刻复位。
        assert!(!wd.on_raw_mouse(11_005, 11_001));
        assert!(!wd.on_raw_mouse(11_500, 11_495));

        // 真正掉钩（例如 UAC/锁屏后 WH_MOUSE_LL 彻底停止，而 Raw Input 持续 100ms）：
        assert!(!wd.on_raw_mouse(20_000, 11_495));
        assert!(!wd.on_raw_mouse(20_060, 11_495));
        assert!(
            wd.on_raw_mouse(20_100, 11_495),
            "持续活跃移动 100ms 无钩子回调应触发重挂"
        );
        // 1s 冷却期内不重复重挂；冷却结束后再次失联可立刻恢复。
        assert!(!wd.on_raw_mouse(20_500, 11_495));
        assert!(!wd.on_raw_mouse(20_900, 11_495));
        assert!(wd.on_raw_mouse(21_100, 11_495));
    }

    #[test]
    fn raw_and_hook_agree_on_every_scan_and_both_transitions() {
        for &(usage, scan) in TABLE {
            let vk = if usage == HID_PAUSE { 0x13 } else { 0 };
            let expected = if usage == 0x32 { 0x31 } else { usage };
            assert_eq!(
                hook_key_to_hid(u32::from(vk), u32::from(scan.code), scan.extended),
                Some(expected)
            );
            let flags = if scan.extended { RI_KEY_E0 } else { 0 };
            assert_eq!(raw_key_to_hid(scan.code, flags, vk), Some((expected, true)));
            assert_eq!(
                raw_key_to_hid(scan.code, flags | RI_KEY_BREAK, vk),
                Some((expected, false))
            );
        }
    }

    #[test]
    fn virtual_keyboards_preserve_extended_keys_without_scan_codes() {
        for (vk, usage) in [(0x0D, 0x58), (0x11, 0xE4), (0x12, 0xE6)] {
            assert_eq!(raw_key_to_hid(0, RI_KEY_E0, vk), Some((usage, true)));
        }
        for (vk, usage) in (0x60..=0x6F)
            .zip([
                0x62, 0x59, 0x5A, 0x5B, 0x5C, 0x5D, 0x5E, 0x5F, 0x60, 0x61, 0x55, 0x57, 0x85, 0x56,
                0x63, 0x54,
            ])
            .chain((0x7C..=0x87).zip(0x68..=0x73))
            .chain([(0x5D, 0x65), (0xE2, 0x64)])
        {
            assert_eq!(hook_key_to_hid(vk, 0, false), Some(usage));
        }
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
