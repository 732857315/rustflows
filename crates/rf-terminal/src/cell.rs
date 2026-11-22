//! 单元格。宽字符占用一个基格和一个续格；组合字符附加到前一格，长度有上限。

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::style::Style;

/// 单元格最多保存的 UTF-8 字节数。
pub const MAX_CELL_BYTES: usize = 32;

/// 单元格在网格中的占位类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CellWidth {
    /// 普通单宽字符。
    Single,
    /// 双宽字符的左半部分。
    Wide,
    /// 双宽字符的右半部分。
    Continuation,
}

/// 终端单元格。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Cell {
    text: String,
    style: Style,
    width: CellWidth,
}

impl Cell {
    /// 空格。
    pub fn blank(style: Style) -> Self {
        Self {
            text: String::from(" "),
            style,
            width: CellWidth::Single,
        }
    }

    /// 宽字符右半部分。
    pub fn continuation(style: Style) -> Self {
        Self {
            text: String::new(),
            style,
            width: CellWidth::Continuation,
        }
    }

    pub(crate) fn from_char(ch: char, style: Style, width: CellWidth) -> Self {
        let mut text = String::with_capacity(4);
        text.push(ch);
        if text.len() > MAX_CELL_BYTES {
            text.truncate(MAX_CELL_BYTES);
        }
        Self { text, style, width }
    }

    /// 文本。续格为空串。
    pub fn text(&self) -> &str {
        &self.text
    }

    /// 样式。
    pub const fn style(&self) -> Style {
        self.style
    }

    /// 占位类型。
    pub const fn width_kind(&self) -> CellWidth {
        self.width
    }

    /// 占用的网格列数：单宽 1，双宽基格 2，续格 0。
    pub const fn width_cells(&self) -> usize {
        match self.width {
            CellWidth::Single => 1,
            CellWidth::Wide => 2,
            CellWidth::Continuation => 0,
        }
    }

    /// 是否为空续格。
    pub const fn is_continuation(&self) -> bool {
        matches!(self.width, CellWidth::Continuation)
    }

    /// 是否可见文本为空。
    pub fn is_blank(&self) -> bool {
        self.text == " " || self.text.is_empty()
    }

    /// 显示宽度。组合序列按 Unicode 宽度计算。
    pub fn display_width(&self) -> usize {
        UnicodeWidthStr::width(self.text.as_str())
    }

    /// 追加一个零宽字符；超过上限或不再构成单个字素簇时返回 false。
    pub(crate) fn push_combining(&mut self, ch: char) -> bool {
        if self.width == CellWidth::Continuation {
            return false;
        }
        let mut candidate = self.text.clone();
        candidate.push(ch);
        if candidate.len() > MAX_CELL_BYTES {
            return false;
        }
        let last = candidate
            .graphemes(true)
            .next_back()
            .unwrap_or(candidate.as_str());
        if last.len() > MAX_CELL_BYTES || last.is_empty() {
            return false;
        }
        self.text.clear();
        self.text.push_str(last);
        true
    }
}

/// 单个字符的显示宽度；控制字符返回 0。
pub fn char_width(ch: char) -> usize {
    UnicodeWidthChar::width(ch).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths_and_combining() {
        let mut cell = Cell::from_char('你', Style::new(), CellWidth::Wide);
        assert_eq!(cell.width_cells(), 2);
        assert_eq!(cell.display_width(), 2);
        assert!(cell.push_combining('\u{0301}'));
        assert_eq!(cell.display_width(), 2);
        let too_long = "a".repeat(MAX_CELL_BYTES);
        let mut tiny = Cell::from_char('x', Style::new(), CellWidth::Single);
        assert!(tiny.push_combining('\u{0301}'));
        assert!(tiny.text().len() <= MAX_CELL_BYTES);
        assert_eq!(too_long.len(), MAX_CELL_BYTES);
        assert_eq!(char_width('\u{0301}'), 0);
        assert_eq!(char_width('a'), 1);
        assert!(Cell::continuation(Style::new()).is_continuation());
        assert!(Cell::blank(Style::new()).is_blank());
    }
}
