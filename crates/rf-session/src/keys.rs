//! 统一键位映射引擎：支持跨设备自动适配、统一 Mac/Windows 风格、精细修饰键微调、
//! 滚轮方向反转，以及通过平台后端应用到本机系统的键盘风格改写。
//!
//! 关键防粘连保证：[`PeerKeys`] 记录每个已按下物理 HID 键实际发送给远端的目标 HID 键；
//! 即使在按住修饰键的途中切换键位方案，松开时仍精确释放当初发出的目标键，绝不卡键。

use std::collections::HashMap;

use rf_input::{HidUsage, InputEvent};
use rf_platform::{LocalKeymapSpec, Os};

const HID_CAPS: u16 = 0x39;
const HID_ESC: u16 = 0x29;
const HID_L_CTRL: u16 = 0xE0;
const HID_L_ALT: u16 = 0xE2;
const HID_L_GUI: u16 = 0xE3;
const HID_R_CTRL: u16 = 0xE4;
const HID_R_ALT: u16 = 0xE6;
const HID_R_GUI: u16 = 0xE7;

/// 跨设备控制键位方案（控制远端电脑时生效，远程桌面与键鼠共享共用）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum KeymapProfile {
    /// 智能适配（默认）：Mac ↔ Windows/Linux 跨系统自动互换 `⌘/Win` 与 `Ctrl`，同系保持原生。
    #[default]
    Auto,
    /// 统一 Mac 风格：控制任何远端系统均以 `⌘/Win` 作为主快捷键（控制 Win/Linux 时自动转为 `Ctrl`）。
    Mac,
    /// 统一 Windows 风格：控制任何远端系统均以 `Ctrl` 作为主快捷键（控制 macOS 时自动转为 `⌘`）。
    Windows,
    /// 原生直通：不做方案级 `Ctrl ↔ ⌘/Win` 改写，物理键码直接送达远端。
    Native,
}

impl KeymapProfile {
    /// 持久化标识。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Mac => "mac",
            Self::Windows => "windows",
            Self::Native => "native",
        }
    }

    /// 从持久化标识解析。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "smart" => Some(Self::Auto),
            "mac" | "macos" => Some(Self::Mac),
            "win" | "windows" => Some(Self::Windows),
            "native" | "raw" | "off" => Some(Self::Native),
            _ => None,
        }
    }

    /// 简短界面名称。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "智能适配",
            Self::Mac => "统一 Mac",
            Self::Windows => "统一 Win",
            Self::Native => "原生直通",
        }
    }

    /// 轮换下一档（供远程桌面/KVM 工具栏快捷切换）。
    pub const fn next(self) -> Self {
        match self {
            Self::Auto => Self::Mac,
            Self::Mac => Self::Windows,
            Self::Windows => Self::Native,
            Self::Native => Self::Auto,
        }
    }
}

/// Caps Lock 键映射模式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum CapsLockMode {
    /// 保持大小写锁定。
    #[default]
    Native,
    /// 映射为左 Ctrl（编程/终端/HHKB 习惯）。
    Ctrl,
    /// 映射为 Escape（Vim 习惯）。
    Escape,
}

impl CapsLockMode {
    /// 持久化标识。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Ctrl => "ctrl",
            Self::Escape => "escape",
        }
    }

    /// 从持久化标识解析。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "native" | "off" => Some(Self::Native),
            "ctrl" | "control" => Some(Self::Ctrl),
            "esc" | "escape" => Some(Self::Escape),
            _ => None,
        }
    }

    /// 紧凑编码（与 [`LocalKeymapSpec::caps_lock`] 一致）。
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Native => 0,
            Self::Ctrl => 1,
            Self::Escape => 2,
        }
    }

    /// 简短界面名称。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Native => "原生",
            Self::Ctrl => "Ctrl",
            Self::Escape => "Escape",
        }
    }
}

/// 本机系统级键盘输入风格（修改当前这台电脑自身的快捷键习惯，退出 RustFlows 自动还原）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum LocalKeyStyle {
    /// 保持操作系统原生键位（默认，不做任何系统级修改）。
    #[default]
    Native,
    /// Mac 改 Windows 风格：在本机互换 `Ctrl ↔ ⌘`（物理 `Ctrl+C/V` 直接复制粘贴）。
    Windows,
    /// Windows / Linux 改 Mac 风格（`Ctrl ↔ Alt`）：空格旁 `Alt` 充当 `⌘`，不误触开始菜单。
    MacAlt,
    /// Windows / Linux 改 Mac 风格（`Ctrl ↔ Win`）：适合外接 Apple 键盘或习惯 `Win` 键充当 `⌘`。
    MacGui,
}

impl LocalKeyStyle {
    /// 持久化标识。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Windows => "windows",
            Self::MacAlt => "mac-alt",
            Self::MacGui => "mac-gui",
        }
    }

    /// 从持久化标识解析。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "native" | "off" => Some(Self::Native),
            "win" | "windows" => Some(Self::Windows),
            "mac" | "mac-alt" | "mac_alt" => Some(Self::MacAlt),
            "mac-gui" | "mac_gui" | "mac-win" => Some(Self::MacGui),
            _ => None,
        }
    }

    /// 简短界面名称。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Native => "系统原生",
            Self::Windows => "Win 风格",
            Self::MacAlt => "Mac (Ctrl↔Alt)",
            Self::MacGui => "Mac (Ctrl↔Win)",
        }
    }
}

/// 完整统一键位配置。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeymapConfig {
    /// 跨设备控制键位方案（远程桌面与键鼠共享共用）。
    pub profile: KeymapProfile,
    /// 外接不同布局键盘时互换左右 `Alt/Option` 与 `Win/⌘`。
    pub swap_alt_gui: bool,
    /// `Caps Lock` 重映射模式。
    pub caps_lock: CapsLockMode,
    /// 反转远端垂直滚轮方向（Mac 自然滚动与 Windows 传统滚动互转）。
    pub invert_wheel: bool,
    /// 本机系统级输入风格（Mac 改 Win 风格 / Win 改 Mac 风格）。
    pub local_style: LocalKeyStyle,
    /// 同时将 `Alt/⌘` 互换与 `Caps Lock` 映射应用到本机系统。
    pub local_apply_extras: bool,
}

impl KeymapConfig {
    /// 仅设置是否跨系统互换 `Ctrl ↔ ⌘`（兼容旧版 `swap_shortcut_keys` 布尔开关）。
    pub const fn from_legacy_swap(swap: bool) -> Self {
        Self {
            profile: if swap {
                KeymapProfile::Auto
            } else {
                KeymapProfile::Native
            },
            swap_alt_gui: false,
            caps_lock: CapsLockMode::Native,
            invert_wheel: false,
            local_style: LocalKeyStyle::Native,
            local_apply_extras: false,
        }
    }

    /// 计算在 `local` 操作系统上应提交给 [`rf_platform::PlatformBackend::set_local_keymap`] 的规格。
    pub const fn local_spec_for(self, local: Os) -> LocalKeymapSpec {
        let mut spec = LocalKeymapSpec {
            swap_ctrl_gui: false,
            swap_ctrl_alt: false,
            swap_alt_gui: false,
            caps_lock: 0,
        };
        if self.local_apply_extras {
            spec.swap_alt_gui = self.swap_alt_gui;
            spec.caps_lock = self.caps_lock.as_u8();
        }
        match (local.is_apple(), self.local_style) {
            (true, LocalKeyStyle::Windows) => spec.swap_ctrl_gui = true,
            (false, LocalKeyStyle::MacAlt) => spec.swap_ctrl_alt = true,
            (false, LocalKeyStyle::MacGui) => spec.swap_ctrl_gui = true,
            _ => {}
        }
        spec
    }

    /// 生成供设置页「键位」实时展示的单行映射摘要。
    pub fn preview_for_peer(self, local: Os, peer: Os) -> String {
        let keys = PeerKeys::with_os(local, Some(peer), self);
        let fmt_local = |u: u16| match (local.is_apple(), u) {
            (true, HID_L_CTRL) => "⌃Ctrl",
            (true, HID_L_ALT) => "⌥Opt",
            (true, HID_L_GUI) => "⌘Cmd",
            (false, HID_L_CTRL) => "Ctrl",
            (false, HID_L_ALT) => "Alt",
            (false, HID_L_GUI) => "Win",
            _ => "Key",
        };
        let fmt_peer = |u: u16| match (peer.is_apple(), u) {
            (true, HID_L_CTRL) => "⌃Ctrl",
            (true, HID_L_ALT) => "⌥Opt",
            (true, HID_L_GUI) => "⌘Cmd",
            (false, HID_L_CTRL) => "Ctrl",
            (false, HID_L_ALT) => "Alt",
            (false, HID_L_GUI) => "Win",
            _ => "Key",
        };
        let mut parts = Vec::with_capacity(4);
        for src in [HID_L_CTRL, HID_L_ALT, HID_L_GUI] {
            let dst = keys.map_usage(src);
            parts.push(format!("{} → {}", fmt_local(src), fmt_peer(dst)));
        }
        if self.caps_lock != CapsLockMode::Native {
            let dst = match self.caps_lock {
                CapsLockMode::Ctrl => fmt_peer(keys.map_usage(HID_L_CTRL)),
                CapsLockMode::Escape => "Esc",
                CapsLockMode::Native => "Caps",
            };
            parts.push(format!("Caps → {dst}"));
        }
        parts.join("  ·  ")
    }
}

/// 面向某台对端设备的有状态键位映射器（追踪已按下键防止切方案时卡键）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerKeys {
    local: Option<Os>,
    /// 对方系统；旧版本未告知时为 None。
    pub peer: Option<Os>,
    /// 当前生效的键位配置。
    pub config: KeymapConfig,
    /// 本机物理 HID → 实际发给远端的 HID，确保松开时精准释放同一键。
    held: HashMap<u16, u16>,
}

impl PeerKeys {
    /// 兼容旧签名：按是否互换 `Ctrl ↔ ⌘` 建立。
    pub fn new(peer_platform: &str, swap: bool) -> Self {
        Self::with_config(peer_platform, KeymapConfig::from_legacy_swap(swap))
    }

    /// 由握手中对方声明的平台标识与统一键位配置建立。
    pub fn with_config(peer_platform: &str, config: KeymapConfig) -> Self {
        Self {
            local: Some(Os::current()),
            peer: Os::from_id(peer_platform),
            config,
            held: HashMap::new(),
        }
    }

    /// 指定本机与对端系统（用于实时对照预览与单元测试）。
    pub fn with_os(local: Os, peer: Option<Os>, config: KeymapConfig) -> Self {
        Self {
            local: Some(local),
            peer,
            config,
            held: HashMap::new(),
        }
    }

    /// 在不断开会话的前提下热更新键位配置；当前已按住的键仍按原有映射释放。
    pub fn set_config(&mut self, config: KeymapConfig) {
        self.config = config;
    }

    fn should_swap_ctrl_gui(&self) -> bool {
        let local = self.local.unwrap_or_else(Os::current);
        let Some(peer) = self.peer else {
            return false;
        };
        match self.config.profile {
            KeymapProfile::Auto => local.is_apple() != peer.is_apple(),
            // 统一 Mac 风格：对端是非 Apple 时，把 GUI（⌘）作为主快捷键映射到 Ctrl。
            KeymapProfile::Mac => !peer.is_apple(),
            // 统一 Windows 风格：对端是 Apple 时，把 Ctrl 作为主快捷键映射到 ⌘。
            KeymapProfile::Windows => peer.is_apple(),
            KeymapProfile::Native => false,
        }
    }

    /// 计算单个 HID 键码的纯映射结果（不修改按住账本）。
    pub fn map_usage(&self, usage: u16) -> u16 {
        let mut u = usage;
        if u == HID_CAPS {
            u = match self.config.caps_lock {
                CapsLockMode::Native => HID_CAPS,
                CapsLockMode::Ctrl => HID_L_CTRL,
                CapsLockMode::Escape => HID_ESC,
            };
        }
        if self.config.swap_alt_gui {
            u = match u {
                HID_L_ALT => HID_L_GUI,
                HID_L_GUI => HID_L_ALT,
                HID_R_ALT => HID_R_GUI,
                HID_R_GUI => HID_R_ALT,
                other => other,
            };
        }
        if self.should_swap_ctrl_gui() {
            u = match u {
                HID_L_CTRL => HID_L_GUI,
                HID_L_GUI => HID_L_CTRL,
                HID_R_CTRL => HID_R_GUI,
                HID_R_GUI => HID_R_CTRL,
                other => other,
            };
        }
        u
    }

    /// 发给对方之前改写输入事件（按键修饰映射 + 可选滚轮反转）。
    pub fn map(&mut self, event: InputEvent) -> InputEvent {
        match event {
            InputEvent::Key { usage, pressed } => {
                let raw = usage.get();
                let mapped = if pressed {
                    if let Some(&prev) = self.held.get(&raw) {
                        prev
                    } else {
                        let dst = self.map_usage(raw);
                        self.held.insert(raw, dst);
                        dst
                    }
                } else {
                    self.held.remove(&raw).unwrap_or_else(|| self.map_usage(raw))
                };
                InputEvent::Key {
                    usage: HidUsage::new(mapped).unwrap_or(usage),
                    pressed,
                }
            }
            InputEvent::Wheel { dx, dy } if self.config.invert_wheel => InputEvent::Wheel {
                dx,
                dy: dy.saturating_neg(),
            },
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(usage: u16, pressed: bool) -> InputEvent {
        InputEvent::Key {
            usage: HidUsage::new(usage).unwrap(),
            pressed,
        }
    }

    #[test]
    fn maps_only_keys_and_only_across_families_in_auto() {
        let mut mac_to_win = PeerKeys::with_os(Os::MacOs, Some(Os::Windows), KeymapConfig::default());
        assert_eq!(mac_to_win.map(key(HID_L_GUI, true)), key(HID_L_CTRL, true));
        assert_eq!(mac_to_win.map(key(HID_L_CTRL, true)), key(HID_L_GUI, true));
        assert_eq!(mac_to_win.map(key(0x06, true)), key(0x06, true));
        assert_eq!(
            mac_to_win.map(InputEvent::Wheel { dx: 1, dy: 2 }),
            InputEvent::Wheel { dx: 1, dy: 2 }
        );

        let mut mac_to_mac = PeerKeys::with_os(Os::MacOs, Some(Os::MacOs), KeymapConfig::default());
        assert_eq!(mac_to_mac.map(key(HID_L_GUI, true)), key(HID_L_GUI, true));

        let mut unknown = PeerKeys::with_os(Os::MacOs, None, KeymapConfig::default());
        assert_eq!(unknown.map(key(HID_L_GUI, true)), key(HID_L_GUI, true));
    }

    #[test]
    fn unified_profiles_caps_alt_gui_and_wheel_inversion() {
        let cfg = KeymapConfig {
            profile: KeymapProfile::Windows,
            swap_alt_gui: false,
            caps_lock: CapsLockMode::Escape,
            invert_wheel: true,
            local_style: LocalKeyStyle::Windows,
            local_apply_extras: true,
        };
        let mut mac_to_win = PeerKeys::with_os(Os::MacOs, Some(Os::Windows), cfg);
        assert_eq!(mac_to_win.map(key(HID_L_CTRL, true)), key(HID_L_CTRL, true));
        assert_eq!(mac_to_win.map(key(HID_CAPS, true)), key(HID_ESC, true));
        assert_eq!(
            mac_to_win.map(InputEvent::Wheel { dx: 0, dy: 120 }),
            InputEvent::Wheel { dx: 0, dy: -120 }
        );

        let mut mac_to_mac = PeerKeys::with_os(Os::MacOs, Some(Os::MacOs), cfg);
        assert_eq!(mac_to_mac.map(key(HID_L_CTRL, true)), key(HID_L_GUI, true));

        // 切方案期间松开旧键必须释放最初发出的目标键，避免卡键。
        mac_to_mac.set_config(KeymapConfig::from_legacy_swap(false));
        assert_eq!(mac_to_mac.map(key(HID_L_CTRL, false)), key(HID_L_GUI, false));
        // 下一次按下再采用新方案。
        assert_eq!(mac_to_mac.map(key(HID_L_CTRL, true)), key(HID_L_CTRL, true));

        let spec = cfg.local_spec_for(Os::MacOs);
        assert!(spec.swap_ctrl_gui);
        assert_eq!(spec.caps_lock, 2);
        assert_eq!(spec.map_hid(HID_L_CTRL), HID_L_GUI);
        assert_eq!(spec.map_hid(HID_CAPS), HID_ESC);

        let win_mac = KeymapConfig {
            local_style: LocalKeyStyle::MacAlt,
            ..KeymapConfig::default()
        }
        .local_spec_for(Os::Windows);
        assert!(win_mac.swap_ctrl_alt);
        assert_eq!(win_mac.map_hid(HID_L_ALT), HID_L_CTRL);
    }
}
