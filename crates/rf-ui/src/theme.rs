//! 配色。颜色按 sRGB 指定。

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
    pub(crate) surface: Rgba,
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
    pub(crate) danger: Rgba,
    pub(crate) danger_soft: Rgba,
    pub(crate) neutral_soft: Rgba,
    /// 终端背景、前景与光标。ANSI 配色按深色背景设计，两套主题都使用深色终端。
    pub(crate) term_bg: Rgba,
    pub(crate) term_fg: Rgba,
    pub(crate) term_cursor: Rgba,
}

impl Theme {
    pub(crate) const LIGHT: Theme = Theme {
        bg: hex(0xF5F6F8),
        sidebar: hex(0xFBFBFC),
        shadow: [0.06, 0.09, 0.16, 0.05],
        switch_off: hex(0xD5D9E0),
        surface: hex(0xFFFFFF),
        border: hex(0xE3E5EA),
        hover: hex(0xF0F2F5),
        text: hex(0x1D2129),
        muted: hex(0x6B7280),
        accent: hex(0x2F6BFF),
        accent_hover: hex(0x255AE0),
        accent_pressed: hex(0x1E4CC2),
        accent_soft: hex(0xE8EFFF),
        on_accent: hex(0xFFFFFF),
        success: hex(0x1A7F37),
        success_soft: hex(0xE3F5E8),
        danger: hex(0xC62828),
        danger_soft: hex(0xFDECEC),
        neutral_soft: hex(0xEEF0F3),
        term_bg: hex(0x1E1F22),
        term_fg: hex(0xD4D7DD),
        term_cursor: [0.36, 0.55, 1.0, 0.75],
    };

    pub(crate) const DARK: Theme = Theme {
        bg: hex(0x141619),
        sidebar: hex(0x1A1C20),
        shadow: [0.0, 0.0, 0.0, 0.25],
        switch_off: hex(0x3A3F47),
        surface: hex(0x1E2126),
        border: hex(0x2E333B),
        hover: hex(0x262A31),
        text: hex(0xE6E8EB),
        muted: hex(0x9AA1AC),
        accent: hex(0x5B8CFF),
        accent_hover: hex(0x6E9BFF),
        accent_pressed: hex(0x4675E8),
        accent_soft: hex(0x22314F),
        on_accent: hex(0xFFFFFF),
        success: hex(0x4CC373),
        success_soft: hex(0x1C3326),
        danger: hex(0xFF6B6B),
        danger_soft: hex(0x3A2224),
        neutral_soft: hex(0x2A2F36),
        term_bg: hex(0x111214),
        term_fg: hex(0xD4D7DD),
        term_cursor: [0.36, 0.55, 1.0, 0.75],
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
