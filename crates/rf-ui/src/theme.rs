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
    /// 滚动条滑块。
    pub(crate) scrollbar: Rgba,
    /// 终端背景、前景与光标。ANSI 配色按深色背景设计，两套主题都使用深色终端。
    pub(crate) term_bg: Rgba,
    pub(crate) term_fg: Rgba,
    pub(crate) term_cursor: Rgba,
}

impl Theme {
    pub(crate) const LIGHT: Theme = Theme {
        bg: hex(0xF3F5F9),
        sidebar: hex(0xF9FAFC),
        shadow: [0.05, 0.08, 0.16, 0.06],
        switch_off: hex(0xCBD2DC),
        surface: hex(0xFFFFFF),
        elevated: hex(0xFFFFFF),
        border: hex(0xDFE4EC),
        hover: hex(0xECEFF5),
        text: hex(0x111827),
        muted: hex(0x64748B),
        accent: hex(0x2563EB),
        accent_hover: hex(0x1D4ED8),
        accent_pressed: hex(0x1E40AF),
        accent_soft: hex(0xE8F0FE),
        on_accent: hex(0xFFFFFF),
        success: hex(0x15803D),
        success_soft: hex(0xDCFCE7),
        warning: hex(0xB45309),
        warning_soft: hex(0xFEF3C7),
        danger: hex(0xDC2626),
        danger_soft: hex(0xFEE2E2),
        neutral_soft: hex(0xEDF1F7),
        scrollbar: hexa(0x64748B, 0.35),
        term_bg: hex(0x0F131A),
        term_fg: hex(0xDCE3EC),
        term_cursor: [0.36, 0.58, 1.0, 0.85],
    };

    pub(crate) const DARK: Theme = Theme {
        bg: hex(0x0A0D14),
        sidebar: hex(0x0F131D),
        shadow: [0.0, 0.0, 0.0, 0.42],
        switch_off: hex(0x2D3548),
        surface: hex(0x141A27),
        elevated: hex(0x1B2335),
        border: hex(0x232D42),
        hover: hex(0x1E273B),
        text: hex(0xF1F5F9),
        muted: hex(0x8E9BB0),
        accent: hex(0x3B82F6),
        accent_hover: hex(0x60A5FA),
        accent_pressed: hex(0x2563EB),
        accent_soft: hex(0x172542),
        on_accent: hex(0xFFFFFF),
        success: hex(0x22C55E),
        success_soft: hex(0x102C20),
        warning: hex(0xF59E0B),
        warning_soft: hex(0x322510),
        danger: hex(0xEF4444),
        danger_soft: hex(0x35171D),
        neutral_soft: hex(0x1B2233),
        scrollbar: hexa(0x8E9BB0, 0.38),
        term_bg: hex(0x070A10),
        term_fg: hex(0xE2E8F0),
        term_cursor: [0.38, 0.65, 1.0, 0.90],
    };

    pub(crate) fn pick(dark: bool) -> Theme {
        if dark { Theme::DARK } else { Theme::LIGHT }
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
