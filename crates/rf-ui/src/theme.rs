//! 配色系统（现代工作台深色/浅色双主题）。颜色按 sRGB 指定。

/// sRGB 颜色，分量 0..=1。
pub(crate) type Rgba = [f32; 4];

const fn hex(rgb: u32) -> Rgba {
    [
        ((rgb >> 16) & 0xff) as f32 / 255.0,
        ((rgb >> 8) & 0xff) as f32 / 255.0,
        (rgb & 0xff) as f32 / 255.0,
        1.0,
    ]
}

const fn hexa(rgb: u32, a: f32) -> Rgba {
    [
        ((rgb >> 16) & 0xff) as f32 / 255.0,
        ((rgb >> 8) & 0xff) as f32 / 255.0,
        (rgb & 0xff) as f32 / 255.0,
        a,
    ]
}

/// 一套配色。
#[derive(Debug, Clone, Copy)]
pub(crate) struct Theme {
    pub(crate) bg: Rgba,
    /// 侧栏背景。
    pub(crate) sidebar: Rgba,
    /// 卡片下方的淡阴影。
    pub(crate) shadow: Rgba,
    /// 开关关闭时的底色。
    pub(crate) switch_off: Rgba,
    /// 卡片/面板背景。
    pub(crate) surface: Rgba,
    /// 抬升面板（如顶部工具栏、活跃标签）。
    pub(crate) elevated: Rgba,
    pub(crate) border: Rgba,
    pub(crate) hover: Rgba,
    pub(crate) text: Rgba,
    pub(crate) muted: Rgba,
    pub(crate) accent: Rgba,
    pub(crate) accent_hover: Rgba,
    pub(crate) accent_pressed: Rgba,
    pub(crate) accent_soft: Rgba,
    pub(crate) on_accent: Rgba,
    pub(crate) success: Rgba,
    pub(crate) success_soft: Rgba,
    pub(crate) warning: Rgba,
    pub(crate) warning_soft: Rgba,
    pub(crate) danger: Rgba,
    pub(crate) danger_soft: Rgba,
    pub(crate) neutral_soft: Rgba,
    /// 输入框全选高亮背景。
    pub(crate) selection: Rgba,
    /// 滚动条滑块。
    pub(crate) scrollbar: Rgba,
    /// 终端背景、前景与光标。ANSI 配色按深色背景设计，两套主题都使用深色终端。
    pub(crate) term_bg: Rgba,
    pub(crate) term_fg: Rgba,
    pub(crate) term_cursor: Rgba,
}

impl Theme {
    pub(crate) const LIGHT: Theme = Theme {
        bg: hex(0xF6F7F9),
        sidebar: hex(0xEFF1F5),
        shadow: [0.06, 0.09, 0.16, 0.045],
        switch_off: hex(0xCFD5DF),
        surface: hex(0xFFFFFF),
        elevated: hex(0xFFFFFF),
        border: hex(0xE3E7EF),
        hover: hex(0xE7ECF4),
        text: hex(0x111827),
        muted: hex(0x525D70),
        accent: hex(0x2563EB),
        accent_hover: hex(0x1D4ED8),
        accent_pressed: hex(0x1E40AF),
        accent_soft: hex(0xE6EFFD),
        on_accent: hex(0xFFFFFF),
        success: hex(0x15803D),
        success_soft: hex(0xDCFCE7),
        warning: hex(0xB45309),
        warning_soft: hex(0xFEF3C7),
        danger: hex(0xDC2626),
        danger_soft: hex(0xFEE2E2),
        neutral_soft: hex(0xECEFF5),
        selection: hexa(0x2563EB, 0.20),
        scrollbar: hexa(0x64748B, 0.36),
        term_bg: hex(0x0F131A),
        term_fg: hex(0xDCE3EC),
        term_cursor: [0.36, 0.58, 1.0, 0.85],
    };

    pub(crate) const DARK: Theme = Theme {
        bg: hex(0x0B0D12),
        sidebar: hex(0x10131C),
        shadow: [0.0, 0.0, 0.0, 0.38],
        switch_off: hex(0x313A4D),
        surface: hex(0x141925),
        elevated: hex(0x1B2232),
        border: hex(0x252D40),
        hover: hex(0x1D2537),
        text: hex(0xF1F5F9),
        muted: hex(0x94A3B8),
        accent: hex(0x3B82F6),
        accent_hover: hex(0x60A5FA),
        accent_pressed: hex(0x2563EB),
        accent_soft: hex(0x162646),
        on_accent: hex(0xFFFFFF),
        success: hex(0x22C55E),
        success_soft: hex(0x102C1E),
        warning: hex(0xF59E0B),
        warning_soft: hex(0x31240E),
        danger: hex(0xEF4444),
        danger_soft: hex(0x35161D),
        neutral_soft: hex(0x1A2130),
        selection: hexa(0x3B82F6, 0.32),
        scrollbar: hexa(0x94A3B8, 0.36),
        term_bg: hex(0x07090E),
        term_fg: hex(0xE2E8F0),
        term_cursor: [0.38, 0.65, 1.0, 0.90],
    };

    pub(crate) fn pick(dark: bool) -> Theme {
        if dark { Theme::DARK } else { Theme::LIGHT }
    }
}

/// 界面配色模式：默认跟随操作系统浅色/深色外观，也支持手动锁定深色或浅色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ThemeMode {
    #[default]
    System,
    Dark,
    Light,
}

impl ThemeMode {
    pub(crate) const fn next(self) -> Self {
        match self {
            ThemeMode::System => ThemeMode::Dark,
            ThemeMode::Dark => ThemeMode::Light,
            ThemeMode::Light => ThemeMode::System,
        }
    }

    pub(crate) const fn resolve_dark(self, system_dark: bool) -> bool {
        match self {
            ThemeMode::System => system_dark,
            ThemeMode::Dark => true,
            ThemeMode::Light => false,
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            ThemeMode::System => "跟随系统",
            ThemeMode::Dark => "深色",
            ThemeMode::Light => "浅色",
        }
    }

    pub(crate) const fn toast(self, effective_dark: bool) -> &'static str {
        match self {
            ThemeMode::System => {
                if effective_dark {
                    "主题已切换为「跟随系统」（当前深色）"
                } else {
                    "主题已切换为「跟随系统」（当前浅色）"
                }
            }
            ThemeMode::Dark => "已切换到深色主题",
            ThemeMode::Light => "已切换到浅色主题",
        }
    }
}

/// sRGB → 线性，用于只能输出到 sRGB 表面时的转换。
pub(crate) fn to_linear(c: Rgba) -> Rgba {
    let f = |v: f32| {
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    [f(c[0]), f(c[1]), f(c[2]), c[3]]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_mode_defaults_to_system_and_cycles() {
        let m = ThemeMode::default();
        assert_eq!(m, ThemeMode::System);
        assert_eq!(m.label(), "跟随系统");
        assert!(m.resolve_dark(true));
        assert!(!m.resolve_dark(false));

        let d = m.next();
        assert_eq!(d, ThemeMode::Dark);
        assert!(d.resolve_dark(false));

        let l = d.next();
        assert_eq!(l, ThemeMode::Light);
        assert!(!l.resolve_dark(true));

        assert_eq!(l.next(), ThemeMode::System);
    }
}
