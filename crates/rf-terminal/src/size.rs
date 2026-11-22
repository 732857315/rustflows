//! 终端尺寸与硬上限。终端网格永远不超过这些值。

use core::fmt;

/// 网格允许的最大行数。
pub const MAX_ROWS: u16 = 500;
/// 网格允许的最大列数。
pub const MAX_COLS: u16 = 400;
/// 默认行数。
pub const DEFAULT_ROWS: u16 = 24;
/// 默认列数。
pub const DEFAULT_COLS: u16 = 80;

/// 终端尺寸（行、列）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TerminalSize {
    /// 行数，至少为 1。
    pub rows: u16,
    /// 列数，至少为 1。
    pub cols: u16,
}

/// 无效尺寸。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SizeError {
    /// 行数越界。
    #[error("rows must be in 1..={MAX_ROWS}, got {0}")]
    Rows(u16),
    /// 列数越界。
    #[error("cols must be in 1..={MAX_COLS}, got {0}")]
    Cols(u16),
}

impl TerminalSize {
    /// 构造尺寸并检查硬上限。
    pub const fn new(rows: u16, cols: u16) -> Result<Self, SizeError> {
        if rows == 0 || rows > MAX_ROWS {
            return Err(SizeError::Rows(rows));
        }
        if cols == 0 || cols > MAX_COLS {
            return Err(SizeError::Cols(cols));
        }
        Ok(Self { rows, cols })
    }

    /// 把任意输入夹到合法范围。
    pub const fn clamped(rows: u16, cols: u16) -> Self {
        let rows = if rows < 1 {
            1
        } else if rows > MAX_ROWS {
            MAX_ROWS
        } else {
            rows
        };
        let cols = if cols < 1 {
            1
        } else if cols > MAX_COLS {
            MAX_COLS
        } else {
            cols
        };
        Self { rows, cols }
    }

    /// 行数与列数之积。
    pub const fn cell_count(self) -> u32 {
        self.rows as u32 * self.cols as u32
    }

    /// 是否至少可容纳一个双宽字符。
    pub const fn supports_wide(self) -> bool {
        self.cols >= 2
    }
}

impl Default for TerminalSize {
    fn default() -> Self {
        Self {
            rows: DEFAULT_ROWS,
            cols: DEFAULT_COLS,
        }
    }
}

impl fmt::Display for TerminalSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}", self.cols, self.rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_zero_and_oversized() {
        assert_eq!(TerminalSize::new(0, 80), Err(SizeError::Rows(0)));
        assert_eq!(TerminalSize::new(24, 0), Err(SizeError::Cols(0)));
        assert_eq!(
            TerminalSize::new(MAX_ROWS + 1, 80),
            Err(SizeError::Rows(MAX_ROWS + 1))
        );
        assert_eq!(
            TerminalSize::new(24, MAX_COLS + 1),
            Err(SizeError::Cols(MAX_COLS + 1))
        );
    }

    #[test]
    fn clamps_into_bounds() {
        assert_eq!(
            TerminalSize::clamped(0, 0),
            TerminalSize { rows: 1, cols: 1 }
        );
        assert_eq!(
            TerminalSize::clamped(u16::MAX, u16::MAX),
            TerminalSize {
                rows: MAX_ROWS,
                cols: MAX_COLS
            }
        );
        assert_eq!(TerminalSize::default(), TerminalSize { rows: 24, cols: 80 });
        assert_eq!(
            TerminalSize::new(2, 3).map(|s| s.to_string()),
            Ok("3x2".to_string())
        );
        assert!(TerminalSize::new(1, 2).is_ok_and(|s| s.supports_wide()));
        assert!(!TerminalSize::new(1, 1).is_ok_and(|s| s.supports_wide()));
    }
}
