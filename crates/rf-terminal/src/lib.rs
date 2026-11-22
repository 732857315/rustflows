//! 有界、确定性的终端模型（README §4.3、§7.4）。
//!
//! 本 crate 是 sans-IO 的：输入字节由调用方喂入，presenter 从事件队列和网格读取状态。
//! 没有平台 API、没有 unsafe、没有剪贴板或命令执行。
//!
//! 已实现：增量 UTF-8、CR/LF/BS/TAB、Unicode/CJK 宽度、常用 CSI 光标移动与擦除、
//! SGR、私有模式、备用屏幕、滚动区域、光标可见性、bracketed paste、鼠标模式标志、
//! 有界 OSC/DCS/APC/SOS/PM 处理和标题元数据。
//!
//! 尺寸直接构造或 resize 时会被夹到硬上限。reflow 保留单元格内容，光标用保守的
//! 近似映射并始终夹到新边界，不保证锚定到同一字素。
//!
//! 未实现：完整 VT100/VT220/xterm 兼容、字符集切换、DEC 图形、六点线、真彩色
//! 调色板重定义、OSC 52 剪贴板访问、超链接打开、窗口操作、鼠标事件编码和字体渲染。
//! 未实现序列被忽略或报告为 [`TerminalEvent::UnknownSequence`]。
//!
//! | 安全不变量 | 实现位置 |
//! |---|---|
//! | 参数、字符串长度和事件队列有界 | [`TerminalLimits`]、本文件导出的解析上限常量 |
//! | OSC 52 永不写剪贴板 | [`TerminalEvent::ClipboardAccessIgnored`] |
//! | 字符串内容绝不执行 | OSC/DCS/APC/SOS/PM 解析器 |
//! | 畸形或截断序列安全恢复 | 内部增量解析状态机 |
//! | 网格和历史缓冲区有界 | 内部有界网格、[`HARD_MAX_SCROLLBACK`] |

mod cell;
mod grid;
mod parser;
mod size;
mod style;
mod terminal;

pub use cell::{Cell, CellWidth, MAX_CELL_BYTES, char_width};
pub use grid::Line;
pub use parser::{
    DEFAULT_MAX_OSC_BYTES, MAX_CSI_CHARS, MAX_CSI_INTERMEDIATES, MAX_CSI_PARAMS,
    MAX_ESC_INTERMEDIATES, MAX_STRING_BYTES, StringKind,
};
pub use size::{DEFAULT_COLS, DEFAULT_ROWS, MAX_COLS, MAX_ROWS, SizeError, TerminalSize};
pub use style::{Attributes, Color, SgrReport, Style, apply_sgr};
pub use terminal::{
    ClipboardOperation, CursorPosition, FeedStats, HARD_MAX_EVENTS, HARD_MAX_OSC_BYTES,
    HARD_MAX_SCROLLBACK, HARD_MAX_TITLE_BYTES, MouseEncoding, MouseMode, SequenceKind, Terminal,
    TerminalEvent, TerminalLimits, TerminalModes,
};

/// 常量上限汇总。用于 fuzz 和边界测试。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HardLimits {
    /// 最大行数。
    pub rows: u16,
    /// 最大列数。
    pub cols: u16,
    /// 最大历史行数。
    pub scrollback: usize,
    /// 最大事件数。
    pub events: usize,
    /// 最大 OSC 载荷字节。
    pub osc_bytes: usize,
}

/// 当前硬上限。
pub const HARD_LIMITS: HardLimits = HardLimits {
    rows: MAX_ROWS,
    cols: MAX_COLS,
    scrollback: HARD_MAX_SCROLLBACK,
    events: HARD_MAX_EVENTS,
    osc_bytes: HARD_MAX_OSC_BYTES,
};
