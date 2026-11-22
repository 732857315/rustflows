//! 颜色、字符属性和 SGR 应用。默认色是终端调色板默认值。

/// 终端颜色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Color {
    /// 终端默认色。
    #[default]
    Default,
    /// 调色板索引（0..=255）。
    Indexed(u8),
    /// 24 位真彩色。
    Rgb {
        /// 红。
        r: u8,
        /// 绿。
        g: u8,
        /// 蓝。
        b: u8,
    },
}

/// 字符属性位集合。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Attributes(u16);

impl Attributes {
    /// 粗体。
    pub const BOLD: Self = Self(1 << 0);
    /// 淡色。
    pub const DIM: Self = Self(1 << 1);
    /// 斜体。
    pub const ITALIC: Self = Self(1 << 2);
    /// 下划线。
    pub const UNDERLINE: Self = Self(1 << 3);
    /// 闪烁。
    pub const BLINK: Self = Self(1 << 4);
    /// 反显。
    pub const REVERSE: Self = Self(1 << 5);
    /// 隐藏。
    pub const HIDDEN: Self = Self(1 << 6);
    /// 删除线。
    pub const STRIKETHROUGH: Self = Self(1 << 7);
    /// 上划线。
    pub const OVERLINE: Self = Self(1 << 8);

    /// 空集合。
    pub const fn empty() -> Self {
        Self(0)
    }

    /// 原始位。
    pub const fn bits(self) -> u16 {
        self.0
    }

    /// 是否包含全部给定属性。
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// 是否没有属性。
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// 插入属性。
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// 移除属性。
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }
}

/// 单元格样式。默认前景、背景均为 [`Color::Default`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Style {
    /// 前景色。
    pub fg: Color,
    /// 背景色。
    pub bg: Color,
    /// 字符属性。
    pub attrs: Attributes,
}

impl Style {
    /// 默认样式。
    pub const fn new() -> Self {
        Self {
            fg: Color::Default,
            bg: Color::Default,
            attrs: Attributes::empty(),
        }
    }

    /// 重置全部渲染属性。
    pub fn reset(&mut self) {
        *self = Self::new();
    }
}

/// SGR 参数解析结果的附加信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SgrReport {
    /// 是否遇到未知或截断参数。未知参数被忽略。
    pub ignored: bool,
}

/// 应用 SGR 参数。空参数等价于 0。
pub fn apply_sgr(style: &mut Style, params: &[u16]) -> SgrReport {
    let mut report = SgrReport::default();
    if params.is_empty() {
        style.reset();
        return report;
    }
    let mut i = 0;
    while i < params.len() {
        let p = params[i];
        match p {
            0 => style.reset(),
            1 => style.attrs.insert(Attributes::BOLD),
            2 => style.attrs.insert(Attributes::DIM),
            3 => style.attrs.insert(Attributes::ITALIC),
            4 => style.attrs.insert(Attributes::UNDERLINE),
            5 | 6 => style.attrs.insert(Attributes::BLINK),
            7 => style.attrs.insert(Attributes::REVERSE),
            8 => style.attrs.insert(Attributes::HIDDEN),
            9 => style.attrs.insert(Attributes::STRIKETHROUGH),
            21 => style.attrs.insert(Attributes::UNDERLINE),
            22 => {
                style.attrs.remove(Attributes::BOLD);
                style.attrs.remove(Attributes::DIM);
            }
            23 => style.attrs.remove(Attributes::ITALIC),
            24 => style.attrs.remove(Attributes::UNDERLINE),
            25 => style.attrs.remove(Attributes::BLINK),
            27 => style.attrs.remove(Attributes::REVERSE),
            28 => style.attrs.remove(Attributes::HIDDEN),
            29 => style.attrs.remove(Attributes::STRIKETHROUGH),
            30..=37 => style.fg = Color::Indexed((p - 30) as u8),
            38 => {
                let (color, used) = extended_color(&params[i + 1..]);
                match color {
                    Some(c) => style.fg = c,
                    None => report.ignored = true,
                }
                i += used;
            }
            39 => style.fg = Color::Default,
            40..=47 => style.bg = Color::Indexed((p - 40) as u8),
            48 => {
                let (color, used) = extended_color(&params[i + 1..]);
                match color {
                    Some(c) => style.bg = c,
                    None => report.ignored = true,
                }
                i += used;
            }
            49 => style.bg = Color::Default,
            53 => style.attrs.insert(Attributes::OVERLINE),
            55 => style.attrs.remove(Attributes::OVERLINE),
            90..=97 => style.fg = Color::Indexed((p - 90 + 8) as u8),
            100..=107 => style.bg = Color::Indexed((p - 100 + 8) as u8),
            _ => report.ignored = true,
        }
        i += 1;
    }
    report
}

fn extended_color(rest: &[u16]) -> (Option<Color>, usize) {
    match rest.first().copied() {
        Some(5) => match rest.get(1).copied() {
            Some(index) if index <= 255 => (Some(Color::Indexed(index as u8)), 2),
            Some(_) => (None, 2),
            None => (None, 1),
        },
        Some(2) => {
            let r = rest.get(1).copied();
            let g = rest.get(2).copied();
            let b = rest.get(3).copied();
            match (r, g, b) {
                (Some(r), Some(g), Some(b)) if r <= 255 && g <= 255 && b <= 255 => (
                    Some(Color::Rgb {
                        r: r as u8,
                        g: g as u8,
                        b: b as u8,
                    }),
                    4,
                ),
                (Some(_), Some(_), Some(_)) => (None, 4),
                _ => (None, 1),
            }
        }
        Some(_) | None => (None, 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_sgr_and_reset() {
        let mut style = Style::new();
        apply_sgr(&mut style, &[1, 4, 31, 44]);
        assert_eq!(style.fg, Color::Indexed(1));
        assert_eq!(style.bg, Color::Indexed(4));
        assert!(style.attrs.contains(Attributes::BOLD));
        assert!(style.attrs.contains(Attributes::UNDERLINE));
        apply_sgr(&mut style, &[22, 24, 39, 49]);
        assert_eq!(style, Style::new());
    }

    #[test]
    fn extended_and_invalid_colors() {
        let mut style = Style::new();
        apply_sgr(&mut style, &[38, 5, 200]);
        assert_eq!(style.fg, Color::Indexed(200));
        apply_sgr(&mut style, &[48, 2, 1, 2, 3]);
        assert_eq!(style.bg, Color::Rgb { r: 1, g: 2, b: 3 });
        apply_sgr(&mut style, &[38, 5, 300]);
        assert_eq!(style.fg, Color::Indexed(200));
        let report = apply_sgr(&mut style, &[38, 5]);
        assert!(report.ignored);
        let report = apply_sgr(&mut style, &[999]);
        assert!(report.ignored);
    }
}
