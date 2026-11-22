//! 终端网格、模式、滚动区域和安全的事件输出接口。
//!
//! 这是一个确定性的 VT 子集：支持常用 C0、光标移动、擦除、SGR、私有模式、
//! 备用屏幕、滚动区域和 OSC 元数据。它不执行任何转义字符串，不访问剪贴板，
//! 也不声称完整 VT 兼容。

use std::collections::VecDeque;

use crate::cell::{Cell, CellWidth, char_width};
use crate::grid::{Grid, GridCursor, Line};
use crate::parser::{
    CsiPrefix, CsiSequence, DEFAULT_MAX_OSC_BYTES, EscSequence, OscSequence, Parser, StringKind,
};
use crate::size::TerminalSize;
use crate::style::{Style, apply_sgr};

/// 滚动缓冲区硬上限。
pub const HARD_MAX_SCROLLBACK: usize = 10_000;
/// 事件队列硬上限。
pub const HARD_MAX_EVENTS: usize = 4096;
/// OSC 载荷硬上限。
pub const HARD_MAX_OSC_BYTES: usize = 65_536;
/// 标题硬上限。
pub const HARD_MAX_TITLE_BYTES: usize = 4096;

/// 终端资源上限。构造时会被进一步夹到硬上限。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalLimits {
    /// 历史行上限。
    pub max_scrollback: usize,
    /// 待取事件上限。
    pub max_events: usize,
    /// OSC 载荷字节上限。
    pub max_osc_bytes: usize,
    /// 标题字节上限。
    pub max_title_bytes: usize,
}

impl Default for TerminalLimits {
    fn default() -> Self {
        Self {
            max_scrollback: 1000,
            max_events: 256,
            max_osc_bytes: DEFAULT_MAX_OSC_BYTES,
            max_title_bytes: 256,
        }
    }
}

impl TerminalLimits {
    fn bounded(mut self) -> Self {
        self.max_scrollback = self.max_scrollback.min(HARD_MAX_SCROLLBACK);
        self.max_events = self.max_events.min(HARD_MAX_EVENTS);
        self.max_osc_bytes = self.max_osc_bytes.clamp(16, HARD_MAX_OSC_BYTES);
        self.max_title_bytes = self.max_title_bytes.clamp(1, HARD_MAX_TITLE_BYTES);
        self
    }
}

/// 鼠标跟踪模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MouseMode {
    /// 关闭。
    #[default]
    Off,
    /// X10 兼容模式（仅按下）。
    X10,
    /// 普通模式（按下/释放）。
    Normal,
    /// 按键拖动模式。
    Button,
    /// 任意移动模式。
    Any,
}

/// 鼠标坐标编码。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MouseEncoding {
    /// 默认 X10 编码。
    #[default]
    Default,
    /// UTF-8 坐标。
    Utf8,
    /// SGR 扩展编码。
    Sgr,
    /// urxvt 扩展编码。
    Urxvt,
}

/// 终端模式。presenter 只应在对应模式启用时发送鼠标或 bracketed paste 输入。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalModes {
    /// 光标可见。
    pub cursor_visible: bool,
    /// 自动换行（DECAWM）。
    pub autowrap: bool,
    /// 原点模式。
    pub origin: bool,
    /// 插入模式（IRM）。
    pub insert: bool,
    /// 应用光标键模式（DECCKM）。
    pub application_cursor_keys: bool,
    /// 焦点事件。
    pub focus_events: bool,
    /// Bracketed paste。
    pub bracketed_paste: bool,
    /// 鼠标模式。
    pub mouse_mode: MouseMode,
    /// 鼠标编码。
    pub mouse_encoding: MouseEncoding,
}

impl Default for TerminalModes {
    fn default() -> Self {
        Self {
            cursor_visible: true,
            autowrap: true,
            origin: false,
            insert: false,
            application_cursor_keys: false,
            focus_events: false,
            bracketed_paste: false,
            mouse_mode: MouseMode::Off,
            mouse_encoding: MouseEncoding::Default,
        }
    }
}

/// 剪贴板请求方向。请求永远只作为事件报告，不产生副作用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardOperation {
    /// 读取请求（OSC 52 空载荷或 `?`）。
    Read,
    /// 写入请求。
    Write,
}

/// 未实现序列的种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SequenceKind {
    /// CSI。
    Csi,
    /// ESC。
    Esc,
}

/// presenter 使用的事件。所有字符串都已截断和清理。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalEvent {
    /// BEL。
    Bell,
    /// 窗口标题变化。
    TitleChanged {
        /// 安全标题。
        title: String,
        /// 是否截断。
        truncated: bool,
    },
    /// 图标名变化。
    IconNameChanged {
        /// 安全名称。
        name: String,
        /// 是否截断。
        truncated: bool,
    },
    /// OSC 52 被忽略。
    ClipboardAccessIgnored {
        /// 请求方向。
        operation: ClipboardOperation,
        /// 编码载荷字节数。
        bytes: usize,
    },
    /// OSC 8 超链接被忽略。
    HyperlinkIgnored {
        /// 载荷字节数。
        bytes: usize,
    },
    /// 字符串内容被丢弃。
    StringDiscarded {
        /// 类型。
        kind: StringKind,
        /// 计数长度。
        bytes: usize,
        /// 是否超过上限。
        truncated: bool,
    },
    /// 未实现的 OSC 被忽略。
    OscIgnored {
        /// 命令号。
        number: Option<u16>,
    },
    /// 备用屏幕切换。
    AlternateScreen {
        /// 是否激活。
        active: bool,
    },
    /// 光标可见性变化。
    CursorVisibility {
        /// 当前可见性。
        visible: bool,
    },
    /// 应答字节，presenter 可决定是否写回会话。
    Reply {
        /// 已限长的应答。
        bytes: Vec<u8>,
    },
    /// 未实现的控制序列。
    UnknownSequence {
        /// 种类。
        kind: SequenceKind,
    },
}

/// 一次输入的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FeedStats {
    /// 已消费字节数。
    pub bytes_consumed: usize,
    /// 本次新增事件数。
    pub events_emitted: usize,
    /// 累计丢弃事件数。
    pub events_dropped_total: u64,
}

/// 光标位置，0 基。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CursorPosition {
    /// 行。
    pub row: u16,
    /// 列。
    pub col: u16,
}

#[derive(Debug, Clone, Copy)]
struct SavedCursor {
    row: u16,
    col: u16,
    pen: Style,
    origin: bool,
    autowrap: bool,
}

#[derive(Debug, Clone)]
struct Screen {
    grid: Grid,
    row: u16,
    col: u16,
    pending_wrap: bool,
    saved: Option<SavedCursor>,
}

impl Screen {
    fn new(size: TerminalSize, max_history: usize) -> Self {
        Self {
            grid: Grid::new(usize::from(size.rows), usize::from(size.cols), max_history),
            row: 0,
            col: 0,
            pending_wrap: false,
            saved: None,
        }
    }

    fn cursor(&self) -> GridCursor {
        GridCursor {
            row: self.row,
            col: self.col,
        }
    }

    fn set_cursor(&mut self, cursor: GridCursor) {
        self.row = cursor.row;
        self.col = cursor.col;
    }
}

/// 有界终端模型。
#[derive(Debug)]
pub struct Terminal {
    size: TerminalSize,
    primary: Screen,
    alternate: Screen,
    alt_active: bool,
    pen: Style,
    modes: TerminalModes,
    scroll_top: u16,
    scroll_bottom: u16,
    title: Option<String>,
    icon_name: Option<String>,
    parser: Parser,
    events: VecDeque<TerminalEvent>,
    limits: TerminalLimits,
    dropped_events: u64,
}

impl Terminal {
    /// 以默认上限创建终端。
    pub fn new(size: TerminalSize) -> Self {
        Self::new_with_limits(size, TerminalLimits::default())
    }

    /// 以指定上限创建终端。
    pub fn new_with_limits(size: TerminalSize, limits: TerminalLimits) -> Self {
        let size = TerminalSize::clamped(size.rows, size.cols);
        let limits = limits.bounded();
        let primary = Screen::new(size, limits.max_scrollback);
        let alternate = Screen::new(size, 0);
        Self {
            size,
            primary,
            alternate,
            alt_active: false,
            pen: Style::new(),
            modes: TerminalModes::default(),
            scroll_top: 0,
            scroll_bottom: size.rows.saturating_sub(1),
            title: None,
            icon_name: None,
            parser: Parser::new(limits.max_osc_bytes),
            events: VecDeque::new(),
            limits,
            dropped_events: 0,
        }
    }

    /// 当前尺寸。
    pub const fn size(&self) -> TerminalSize {
        self.size
    }

    /// 光标位置。
    pub const fn cursor(&self) -> CursorPosition {
        CursorPosition {
            row: if self.alt_active {
                self.alternate.row
            } else {
                self.primary.row
            },
            col: if self.alt_active {
                self.alternate.col
            } else {
                self.primary.col
            },
        }
    }

    /// 模式快照。
    pub const fn modes(&self) -> TerminalModes {
        self.modes
    }

    /// 光标是否可见。
    pub const fn cursor_visible(&self) -> bool {
        self.modes.cursor_visible
    }

    /// Bracketed paste 是否启用。
    pub const fn bracketed_paste_enabled(&self) -> bool {
        self.modes.bracketed_paste
    }

    /// 鼠标模式。
    pub const fn mouse_mode(&self) -> MouseMode {
        self.modes.mouse_mode
    }

    /// 鼠标编码。
    pub const fn mouse_encoding(&self) -> MouseEncoding {
        self.modes.mouse_encoding
    }

    /// 备用屏幕是否激活。
    pub const fn alternate_screen_active(&self) -> bool {
        self.alt_active
    }

    /// 滚动区域，0 基闭区间。
    pub const fn scroll_region(&self) -> (u16, u16) {
        (self.scroll_top, self.scroll_bottom)
    }

    /// 安全标题。
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// 安全图标名。
    pub fn icon_name(&self) -> Option<&str> {
        self.icon_name.as_deref()
    }

    /// 当前屏幕的可见行。
    pub fn line(&self, row: u16) -> Option<&Line> {
        self.screen().grid.line(usize::from(row))
    }

    /// 当前屏幕某个单元格。
    pub fn cell(&self, row: u16, col: u16) -> Option<&Cell> {
        self.line(row)?.cells().get(usize::from(col))
    }

    /// 历史行数。
    pub fn scrollback_len(&self) -> usize {
        self.primary.grid.history_len()
    }

    /// 历史行，0 为最旧。
    pub fn scrollback_line(&self, index: usize) -> Option<&Line> {
        self.primary.grid.history_line(index)
    }

    /// 可见行文本。
    pub fn row_text(&self, row: u16) -> Option<String> {
        self.line(row).map(Line::text)
    }

    /// 历史行文本。
    pub fn scrollback_text(&self, index: usize) -> Option<String> {
        self.scrollback_line(index).map(Line::text)
    }

    /// 待取事件数。
    pub fn pending_events(&self) -> usize {
        self.events.len()
    }

    /// 累计丢弃事件数。
    pub const fn dropped_events(&self) -> u64 {
        self.dropped_events
    }

    /// 取出所有事件。调用方负责有界处理。
    pub fn take_events(&mut self) -> Vec<TerminalEvent> {
        self.events.drain(..).collect()
    }

    /// 喂入字节。调用是增量的，UTF-8 和转义序列可以跨调用。
    pub fn feed(&mut self, bytes: &[u8]) -> FeedStats {
        let before_events = self.events.len();
        let mut parser = core::mem::take(&mut self.parser);
        parser.feed(bytes, self);
        self.parser = parser;
        FeedStats {
            bytes_consumed: bytes.len(),
            events_emitted: self.events.len().saturating_sub(before_events),
            events_dropped_total: self.dropped_events,
        }
    }

    /// 结束输入，刷新未完成的 UTF-8 编码并丢弃未完成字符串。
    pub fn finish(&mut self) -> FeedStats {
        let before_events = self.events.len();
        let mut parser = core::mem::take(&mut self.parser);
        parser.finish(self);
        self.parser = parser;
        FeedStats {
            bytes_consumed: 0,
            events_emitted: self.events.len().saturating_sub(before_events),
            events_dropped_total: self.dropped_events,
        }
    }

    /// 调整尺寸：保留左上角内容，截断或补空，夹住光标。滚动区域重置为全屏。
    pub fn resize(&mut self, size: TerminalSize) {
        self.resize_internal(size, false);
    }

    /// 调整尺寸并重排软换行内容。滚动区域重置为全屏。
    pub fn resize_reflow(&mut self, size: TerminalSize) {
        self.resize_internal(size, true);
    }

    fn resize_internal(&mut self, size: TerminalSize, reflow: bool) {
        let size = TerminalSize::clamped(size.rows, size.cols);
        let rows = usize::from(size.rows);
        let cols = usize::from(size.cols);
        let mut primary_cursor = self.primary.cursor();
        let mut alternate_cursor = self.alternate.cursor();
        if reflow {
            self.primary
                .grid
                .resize_reflow(rows, cols, &mut primary_cursor);
            self.alternate
                .grid
                .resize_reflow(rows, cols, &mut alternate_cursor);
        } else {
            self.primary
                .grid
                .resize_clamp(rows, cols, &mut primary_cursor);
            self.alternate
                .grid
                .resize_clamp(rows, cols, &mut alternate_cursor);
        }
        self.primary.set_cursor(primary_cursor);
        self.alternate.set_cursor(alternate_cursor);
        self.primary.pending_wrap = false;
        self.alternate.pending_wrap = false;
        self.scroll_top = 0;
        self.scroll_bottom = size.rows.saturating_sub(1);
        self.size = size;
    }

    /// 完整软重置（DECSTR）。
    pub fn soft_reset(&mut self) {
        self.pen = Style::new();
        self.modes = TerminalModes {
            insert: false,
            origin: false,
            ..TerminalModes::default()
        };
        self.scroll_top = 0;
        self.scroll_bottom = self.size.rows.saturating_sub(1);
        self.active_mut().pending_wrap = false;
    }

    /// 完整重置（RIS）。
    pub fn reset(&mut self) {
        let limits = self.limits;
        let primary = Screen::new(self.size, limits.max_scrollback);
        let alternate = Screen::new(self.size, 0);
        self.primary = primary;
        self.alternate = alternate;
        self.alt_active = false;
        self.pen = Style::new();
        self.modes = TerminalModes::default();
        self.scroll_top = 0;
        self.scroll_bottom = self.size.rows.saturating_sub(1);
        self.title = None;
        self.icon_name = None;
        self.parser = Parser::new(limits.max_osc_bytes);
    }

    fn screen(&self) -> &Screen {
        if self.alt_active {
            &self.alternate
        } else {
            &self.primary
        }
    }

    fn active_mut(&mut self) -> &mut Screen {
        if self.alt_active {
            &mut self.alternate
        } else {
            &mut self.primary
        }
    }

    fn push_event(&mut self, event: TerminalEvent) {
        if self.events.len() >= self.limits.max_events {
            self.dropped_events = self.dropped_events.saturating_add(1);
        } else {
            self.events.push_back(event);
        }
    }

    fn region(&self) -> (usize, usize) {
        (
            usize::from(self.scroll_top),
            usize::from(self.scroll_bottom),
        )
    }

    fn rows(&self) -> usize {
        usize::from(self.size.rows)
    }

    fn cols(&self) -> usize {
        usize::from(self.size.cols)
    }

    fn blank(&self) -> Cell {
        Cell::blank(self.pen)
    }

    fn print_char(&mut self, ch: char) {
        let width = char_width(ch);
        if width == 0 {
            self.append_combining(ch);
            return;
        }
        let width = width.min(2);
        let rows = self.rows();
        let cols = self.cols();
        if cols == 0 || rows == 0 {
            return;
        }
        if self.active_mut().pending_wrap {
            if self.modes.autowrap {
                self.soft_wrap();
            } else {
                self.active_mut().pending_wrap = false;
            }
        }
        if width == 2 && cols < 2 {
            return;
        }
        let (mut row, mut col) = {
            let screen = self.screen();
            (usize::from(screen.row), usize::from(screen.col))
        };
        if width == 2 && col + 2 > cols {
            if self.modes.autowrap {
                self.soft_wrap();
                let screen = self.screen();
                row = usize::from(screen.row);
                col = usize::from(screen.col);
            } else {
                return;
            }
        }
        if self.modes.insert {
            self.insert_blanks(width);
        }
        let style = self.pen;
        let cell = Cell::from_char(
            ch,
            style,
            if width == 2 {
                CellWidth::Wide
            } else {
                CellWidth::Single
            },
        );
        let continuation = Cell::continuation(style);
        {
            let screen = self.active_mut();
            if let Some(line) = screen.grid.line_mut(row) {
                if col < line.cells_mut().len() {
                    line.cells_mut()[col] = cell;
                }
                if width == 2 && col + 1 < line.cells_mut().len() {
                    line.cells_mut()[col + 1] = continuation;
                }
            }
        }
        let next = col + width;
        let autowrap = self.modes.autowrap;
        let screen = self.active_mut();
        if next >= cols {
            screen.col = (cols - 1) as u16;
            screen.pending_wrap = autowrap;
        } else {
            screen.col = next as u16;
            screen.pending_wrap = false;
        }
    }

    fn append_combining(&mut self, ch: char) {
        let cols = self.cols();
        let screen = self.screen();
        let row = usize::from(screen.row);
        let col = usize::from(screen.col);
        let (target_row, mut target_col) = if screen.pending_wrap && cols > 0 {
            (row, cols - 1)
        } else if col > 0 {
            (row, col - 1)
        } else if row > 0 {
            let previous = screen.grid.line(row - 1);
            if previous.is_some_and(Line::is_wrapped) && cols > 0 {
                (row - 1, cols - 1)
            } else {
                return;
            }
        } else {
            return;
        };
        let grid = &mut self.active_mut().grid;
        let Some(line) = grid.line_mut(target_row) else {
            return;
        };
        if target_col >= line.cells_mut().len() {
            return;
        }
        if line.cells_mut()[target_col].is_continuation() && target_col > 0 {
            target_col -= 1;
        }
        line.cells_mut()[target_col].push_combining(ch);
    }

    fn soft_wrap(&mut self) {
        let (top, bottom) = self.region();
        let row = usize::from(self.screen().row);
        let rows = self.rows();
        if let Some(line) = self.active_mut().grid.line_mut(row) {
            line.set_wrapped(true);
        }
        if row == bottom && row >= top {
            self.scroll_up_region(1);
        } else if row + 1 < rows {
            self.active_mut().row = (row + 1) as u16;
        } else {
            self.scroll_up_full(1);
        }
        let screen = self.active_mut();
        screen.col = 0;
        screen.pending_wrap = false;
    }

    fn line_feed(&mut self) {
        let (top, bottom) = self.region();
        let row = usize::from(self.screen().row);
        let rows = self.rows();
        if let Some(line) = self.active_mut().grid.line_mut(row) {
            line.set_wrapped(false);
        }
        if row == bottom && row >= top {
            self.scroll_up_region(1);
        } else if row + 1 < rows {
            self.active_mut().row = (row + 1) as u16;
        } else {
            self.scroll_up_full(1);
        }
        self.active_mut().pending_wrap = false;
    }

    fn reverse_index(&mut self) {
        let (top, bottom) = self.region();
        let row = usize::from(self.screen().row);
        if row == top {
            let style = self.pen;
            self.active_mut().grid.scroll_down(top, bottom, 1, style);
        } else if row > 0 {
            self.active_mut().row = (row - 1) as u16;
        }
        self.active_mut().pending_wrap = false;
    }

    fn scroll_up_region(&mut self, count: usize) {
        let (top, bottom) = self.region();
        let style = self.pen;
        let history = !self.alt_active && top == 0;
        self.active_mut()
            .grid
            .scroll_up(top, bottom, count, style, history);
        self.active_mut().pending_wrap = false;
    }

    fn scroll_up_full(&mut self, count: usize) {
        let bottom = self.rows().saturating_sub(1);
        let style = self.pen;
        let history = !self.alt_active;
        self.active_mut()
            .grid
            .scroll_up(0, bottom, count, style, history);
        self.active_mut().pending_wrap = false;
    }

    fn execute_control(&mut self, byte: u8) {
        match byte {
            0x07 => self.push_event(TerminalEvent::Bell),
            0x08 => {
                let screen = self.active_mut();
                if screen.col > 0 {
                    screen.col -= 1;
                }
                screen.pending_wrap = false;
            }
            0x09 => {
                let cols = self.cols();
                let screen = self.active_mut();
                let col = usize::from(screen.col);
                let next = ((col / 8) + 1) * 8;
                screen.col = next.min(cols.saturating_sub(1)) as u16;
                screen.pending_wrap = false;
            }
            0x0a..=0x0c => self.line_feed(),
            0x0d => {
                let screen = self.active_mut();
                screen.col = 0;
                screen.pending_wrap = false;
            }
            _ => {}
        }
    }

    fn save_cursor(&mut self) {
        let screen = self.screen();
        let saved = SavedCursor {
            row: screen.row,
            col: screen.col,
            pen: self.pen,
            origin: self.modes.origin,
            autowrap: self.modes.autowrap,
        };
        self.active_mut().saved = Some(saved);
    }

    fn restore_cursor(&mut self) {
        let Some(saved) = self.screen().saved else {
            return;
        };
        let rows = self.rows();
        let cols = self.cols();
        let screen = self.active_mut();
        screen.row = usize::from(saved.row).min(rows.saturating_sub(1)) as u16;
        screen.col = usize::from(saved.col).min(cols.saturating_sub(1)) as u16;
        screen.pending_wrap = false;
        self.pen = saved.pen;
        self.modes.origin = saved.origin;
        self.modes.autowrap = saved.autowrap;
    }

    fn home_cursor(&mut self) {
        let (top, _) = self.region();
        let origin = self.modes.origin;
        let screen = self.active_mut();
        screen.row = if origin { top as u16 } else { 0 };
        screen.col = 0;
        screen.pending_wrap = false;
    }

    fn cursor_position(&mut self, row_param: u16, col_param: u16) {
        let rows = self.rows();
        let cols = self.cols();
        let (top, bottom) = self.region();
        let row = if self.modes.origin {
            let offset = usize::from(row_param.saturating_sub(1));
            (top + offset).min(bottom)
        } else {
            usize::from(row_param.saturating_sub(1)).min(rows.saturating_sub(1))
        };
        let col = usize::from(col_param.saturating_sub(1)).min(cols.saturating_sub(1));
        let screen = self.active_mut();
        screen.row = row as u16;
        screen.col = col as u16;
        screen.pending_wrap = false;
    }

    fn move_vertical(&mut self, up: bool, count: u16) {
        let (top, bottom) = self.region();
        let row = usize::from(self.screen().row);
        let count = usize::from(count.max(1));
        let new_row = if up {
            let limit = if self.modes.origin || (row >= top && row <= bottom) {
                top
            } else {
                0
            };
            row.saturating_sub(count).max(limit)
        } else {
            let limit = if self.modes.origin || (row >= top && row <= bottom) {
                bottom
            } else {
                self.rows().saturating_sub(1)
            };
            (row + count).min(limit)
        };
        let screen = self.active_mut();
        screen.row = new_row as u16;
        screen.pending_wrap = false;
    }

    fn move_horizontal(&mut self, left: bool, count: u16) {
        let cols = self.cols();
        let col = usize::from(self.screen().col);
        let count = usize::from(count.max(1));
        let new_col = if left {
            col.saturating_sub(count)
        } else {
            (col + count).min(cols.saturating_sub(1))
        };
        let screen = self.active_mut();
        screen.col = new_col as u16;
        screen.pending_wrap = false;
    }

    fn set_column(&mut self, col_param: u16) {
        let cols = self.cols();
        let col = usize::from(col_param.saturating_sub(1)).min(cols.saturating_sub(1));
        let screen = self.active_mut();
        screen.col = col as u16;
        screen.pending_wrap = false;
    }

    fn set_row(&mut self, row_param: u16) {
        let rows = self.rows();
        let (top, bottom) = self.region();
        let row = if self.modes.origin {
            (top + usize::from(row_param.saturating_sub(1))).min(bottom)
        } else {
            usize::from(row_param.saturating_sub(1)).min(rows.saturating_sub(1))
        };
        let screen = self.active_mut();
        screen.row = row as u16;
        screen.pending_wrap = false;
    }

    fn erase_line(&mut self, mode: u16) {
        let cols = self.cols();
        let col = usize::from(self.screen().col);
        let row = usize::from(self.screen().row);
        let blank = self.blank();
        let range = match mode {
            0 => col..cols,
            1 => 0..(col + 1).min(cols),
            2 => 0..cols,
            _ => return,
        };
        if let Some(line) = self.active_mut().grid.line_mut(row) {
            for index in range {
                if let Some(cell) = line.cells_mut().get_mut(index) {
                    *cell = blank.clone();
                }
            }
        }
        self.active_mut().pending_wrap = false;
    }

    fn erase_display(&mut self, mode: u16) {
        let rows = self.rows();
        let cols = self.cols();
        let row = usize::from(self.screen().row);
        let col = usize::from(self.screen().col);
        match mode {
            0 => {
                let blank = self.blank();
                let style = self.pen;
                let grid = &mut self.active_mut().grid;
                if let Some(line) = grid.line_mut(row) {
                    for index in col..cols {
                        if let Some(cell) = line.cells_mut().get_mut(index) {
                            *cell = blank.clone();
                        }
                    }
                }
                for index in (row + 1)..rows {
                    if let Some(line) = grid.line_mut(index) {
                        for cell in line.cells_mut() {
                            *cell = Cell::blank(style);
                        }
                    }
                }
            }
            1 => {
                let style = self.pen;
                let grid = &mut self.active_mut().grid;
                for index in 0..row {
                    if let Some(line) = grid.line_mut(index) {
                        for cell in line.cells_mut() {
                            *cell = Cell::blank(style);
                        }
                    }
                }
                if let Some(line) = grid.line_mut(row) {
                    for index in 0..=col.min(cols.saturating_sub(1)) {
                        if let Some(cell) = line.cells_mut().get_mut(index) {
                            *cell = Cell::blank(style);
                        }
                    }
                }
            }
            2 => {
                let style = self.pen;
                for line in self.active_mut().grid.lines_mut() {
                    for cell in line.cells_mut() {
                        *cell = Cell::blank(style);
                    }
                }
            }
            3 => {
                self.primary.grid.clear_history();
            }
            _ => {}
        }
        self.active_mut().pending_wrap = false;
    }

    fn erase_chars(&mut self, count: u16) {
        let cols = self.cols();
        let col = usize::from(self.screen().col);
        let row = usize::from(self.screen().row);
        let end = (col + usize::from(count.max(1))).min(cols);
        let blank = self.blank();
        if let Some(line) = self.active_mut().grid.line_mut(row) {
            for index in col..end {
                if let Some(cell) = line.cells_mut().get_mut(index) {
                    *cell = blank.clone();
                }
            }
        }
        self.active_mut().pending_wrap = false;
    }

    fn insert_blanks(&mut self, count: usize) {
        let cols = self.cols();
        let col = usize::from(self.screen().col);
        let row = usize::from(self.screen().row);
        let style = self.pen;
        let blank = Cell::blank(style);
        let grid = &mut self.active_mut().grid;
        if let Some(line) = grid.line_mut(row) {
            for _ in 0..count {
                if col < line.cells_mut().len() {
                    line.cells_mut().insert(col, blank.clone());
                    line.cells_mut().truncate(cols);
                }
            }
            line.cells_mut().resize(cols, Cell::blank(style));
        }
        grid.normalize_row(row);
    }

    fn insert_chars(&mut self, count: u16) {
        self.insert_blanks(usize::from(count.max(1)));
        self.active_mut().pending_wrap = false;
    }

    fn delete_chars(&mut self, count: u16) {
        let cols = self.cols();
        let col = usize::from(self.screen().col);
        let row = usize::from(self.screen().row);
        let style = self.pen;
        let grid = &mut self.active_mut().grid;
        if let Some(line) = grid.line_mut(row) {
            for _ in 0..usize::from(count.max(1)) {
                if col < line.cells_mut().len() {
                    line.cells_mut().remove(col);
                }
            }
            line.cells_mut().resize(cols, Cell::blank(style));
        }
        grid.normalize_row(row);
        self.active_mut().pending_wrap = false;
    }

    fn insert_lines(&mut self, count: u16) {
        let (top, bottom) = self.region();
        let row = usize::from(self.screen().row);
        if row < top || row > bottom {
            return;
        }
        let style = self.pen;
        self.active_mut()
            .grid
            .insert_lines(top, bottom, row, usize::from(count.max(1)), style);
        self.active_mut().pending_wrap = false;
    }

    fn delete_lines(&mut self, count: u16) {
        let (top, bottom) = self.region();
        let row = usize::from(self.screen().row);
        if row < top || row > bottom {
            return;
        }
        let style = self.pen;
        self.active_mut()
            .grid
            .delete_lines(top, bottom, row, usize::from(count.max(1)), style);
        self.active_mut().pending_wrap = false;
    }

    fn set_scroll_region(&mut self, top: u16, bottom: u16) {
        let rows = self.rows();
        let top = usize::from(top.max(1)).min(rows);
        let bottom = usize::from(bottom.max(1)).min(rows);
        if top >= bottom {
            return;
        }
        self.scroll_top = (top - 1) as u16;
        self.scroll_bottom = (bottom - 1) as u16;
        self.home_cursor();
    }

    fn set_private_mode(&mut self, mode: u16, enabled: bool) {
        match mode {
            1 => self.modes.application_cursor_keys = enabled,
            6 => {
                self.modes.origin = enabled;
                self.home_cursor();
            }
            7 => self.modes.autowrap = enabled,
            9 => {
                self.modes.mouse_mode = if enabled {
                    MouseMode::X10
                } else if self.modes.mouse_mode == MouseMode::X10 {
                    MouseMode::Off
                } else {
                    self.modes.mouse_mode
                };
            }
            25 => {
                if self.modes.cursor_visible != enabled {
                    self.modes.cursor_visible = enabled;
                    self.push_event(TerminalEvent::CursorVisibility { visible: enabled });
                }
            }
            47 | 1047 => {
                if enabled {
                    self.enter_alternate(false);
                } else {
                    self.exit_alternate(false);
                }
            }
            1048 => {
                if enabled {
                    self.save_cursor();
                } else {
                    self.restore_cursor();
                }
            }
            1049 => {
                if enabled {
                    self.enter_alternate(true);
                } else {
                    self.exit_alternate(true);
                }
            }
            1000 => {
                self.modes.mouse_mode = if enabled {
                    MouseMode::Normal
                } else if self.modes.mouse_mode == MouseMode::Normal {
                    MouseMode::Off
                } else {
                    self.modes.mouse_mode
                };
            }
            1002 => {
                self.modes.mouse_mode = if enabled {
                    MouseMode::Button
                } else if self.modes.mouse_mode == MouseMode::Button {
                    MouseMode::Off
                } else {
                    self.modes.mouse_mode
                };
            }
            1003 => {
                self.modes.mouse_mode = if enabled {
                    MouseMode::Any
                } else if self.modes.mouse_mode == MouseMode::Any {
                    MouseMode::Off
                } else {
                    self.modes.mouse_mode
                };
            }
            1004 => self.modes.focus_events = enabled,
            1005 => {
                self.modes.mouse_encoding = if enabled {
                    MouseEncoding::Utf8
                } else if self.modes.mouse_encoding == MouseEncoding::Utf8 {
                    MouseEncoding::Default
                } else {
                    self.modes.mouse_encoding
                };
            }
            1006 => {
                self.modes.mouse_encoding = if enabled {
                    MouseEncoding::Sgr
                } else if self.modes.mouse_encoding == MouseEncoding::Sgr {
                    MouseEncoding::Default
                } else {
                    self.modes.mouse_encoding
                };
            }
            1015 => {
                self.modes.mouse_encoding = if enabled {
                    MouseEncoding::Urxvt
                } else if self.modes.mouse_encoding == MouseEncoding::Urxvt {
                    MouseEncoding::Default
                } else {
                    self.modes.mouse_encoding
                };
            }
            2004 => self.modes.bracketed_paste = enabled,
            _ => {}
        }
    }

    fn enter_alternate(&mut self, save: bool) {
        if self.alt_active {
            return;
        }
        if save {
            let screen = &self.primary;
            self.primary.saved = Some(SavedCursor {
                row: screen.row,
                col: screen.col,
                pen: self.pen,
                origin: self.modes.origin,
                autowrap: self.modes.autowrap,
            });
        }
        self.alt_active = true;
        self.alternate.grid.clear(Style::new());
        self.alternate.row = 0;
        self.alternate.col = 0;
        self.alternate.pending_wrap = false;
        self.push_event(TerminalEvent::AlternateScreen { active: true });
    }

    fn exit_alternate(&mut self, restore: bool) {
        if !self.alt_active {
            return;
        }
        self.alt_active = false;
        if restore {
            let saved = self.primary.saved;
            if let Some(saved) = saved {
                let rows = self.rows();
                let cols = self.cols();
                self.primary.row = usize::from(saved.row).min(rows.saturating_sub(1)) as u16;
                self.primary.col = usize::from(saved.col).min(cols.saturating_sub(1)) as u16;
                self.primary.pending_wrap = false;
                self.pen = saved.pen;
                self.modes.origin = saved.origin;
                self.modes.autowrap = saved.autowrap;
            }
        }
        self.push_event(TerminalEvent::AlternateScreen { active: false });
    }

    fn handle_esc(&mut self, sequence: &EscSequence) {
        if !sequence.intermediates.is_empty() {
            return;
        }
        match sequence.final_byte {
            '7' => self.save_cursor(),
            '8' => self.restore_cursor(),
            'D' => self.line_feed(),
            'E' => {
                let screen = self.active_mut();
                screen.col = 0;
                screen.pending_wrap = false;
                self.line_feed();
            }
            'M' => self.reverse_index(),
            'H' => {}
            'Z' => {
                let cols = self.cols();
                let screen = self.active_mut();
                let col = usize::from(screen.col);
                let previous = if col == 0 { 0 } else { ((col - 1) / 8) * 8 };
                screen.col = previous.min(cols.saturating_sub(1)) as u16;
                screen.pending_wrap = false;
            }
            'c' => self.reset(),
            '=' | '>' | '\\' => {}
            _ => self.push_event(TerminalEvent::UnknownSequence {
                kind: SequenceKind::Esc,
            }),
        }
    }

    fn handle_csi(&mut self, sequence: &CsiSequence) {
        if sequence.truncated {
            return;
        }
        if !sequence.intermediates.is_empty() {
            if sequence.intermediates == [b'!'] && sequence.final_byte == 'p' {
                self.soft_reset();
            }
            return;
        }
        match sequence.prefix {
            CsiPrefix::Question => {
                match sequence.final_byte {
                    'h' => {
                        for param in &sequence.params {
                            self.set_private_mode(*param, true);
                        }
                    }
                    'l' => {
                        for param in &sequence.params {
                            self.set_private_mode(*param, false);
                        }
                    }
                    _ => {}
                }
                return;
            }
            CsiPrefix::Greater | CsiPrefix::Less | CsiPrefix::Equal => return,
            CsiPrefix::None => {}
        }
        match sequence.final_byte {
            'A' => self.move_vertical(true, sequence.param_or(0, 1)),
            'B' => self.move_vertical(false, sequence.param_or(0, 1)),
            'C' => self.move_horizontal(false, sequence.param_or(0, 1)),
            'D' => self.move_horizontal(true, sequence.param_or(0, 1)),
            'E' => {
                self.move_vertical(false, sequence.param_or(0, 1));
                let screen = self.active_mut();
                screen.col = 0;
                screen.pending_wrap = false;
            }
            'F' => {
                self.move_vertical(true, sequence.param_or(0, 1));
                let screen = self.active_mut();
                screen.col = 0;
                screen.pending_wrap = false;
            }
            'G' => self.set_column(sequence.param_or(0, 1)),
            'H' | 'f' => {
                self.cursor_position(sequence.param_or(0, 1), sequence.param_or(1, 1));
            }
            'd' => self.set_row(sequence.param_or(0, 1)),
            'J' => self.erase_display(sequence.param(0)),
            'K' => self.erase_line(sequence.param(0)),
            'X' => self.erase_chars(sequence.param_or(0, 1)),
            'L' => self.insert_lines(sequence.param_or(0, 1)),
            'M' => self.delete_lines(sequence.param_or(0, 1)),
            'P' => self.delete_chars(sequence.param_or(0, 1)),
            '@' => self.insert_chars(sequence.param_or(0, 1)),
            'S' => {
                let count = usize::from(sequence.param_or(0, 1));
                self.scroll_up_region(count);
            }
            'T' => {
                let count = usize::from(sequence.param_or(0, 1));
                let (top, bottom) = self.region();
                let style = self.pen;
                self.active_mut()
                    .grid
                    .scroll_down(top, bottom, count, style);
                self.active_mut().pending_wrap = false;
            }
            'm' => {
                let report = apply_sgr(&mut self.pen, &sequence.params);
                if report.ignored {
                    self.push_event(TerminalEvent::UnknownSequence {
                        kind: SequenceKind::Csi,
                    });
                }
            }
            'r' => {
                let top = sequence.param_or(0, 1);
                let bottom = sequence.param_or(1, self.size.rows);
                self.set_scroll_region(top, bottom);
            }
            's' => self.save_cursor(),
            'u' => self.restore_cursor(),
            'h' | 'l' => {
                let enabled = sequence.final_byte == 'h';
                for param in &sequence.params {
                    if *param == 4 {
                        self.modes.insert = enabled;
                    }
                }
            }
            'n' => {
                if sequence.prefix == CsiPrefix::None && sequence.params.len() == 1 {
                    match sequence.params[0] {
                        5 => self.push_event(TerminalEvent::Reply {
                            bytes: b"\x1b[0n".to_vec(),
                        }),
                        6 => {
                            let cursor = self.cursor();
                            let report = format!(
                                "\x1b[{};{}R",
                                cursor.row.saturating_add(1),
                                cursor.col.saturating_add(1)
                            );
                            self.push_event(TerminalEvent::Reply {
                                bytes: report.into_bytes(),
                            });
                        }
                        _ => {}
                    }
                }
            }
            _ => self.push_event(TerminalEvent::UnknownSequence {
                kind: SequenceKind::Csi,
            }),
        }
    }

    fn handle_osc(&mut self, sequence: &OscSequence) {
        match sequence.number {
            Some(0) => {
                let (text, truncated) =
                    sanitize_metadata(&sequence.payload, self.limits.max_title_bytes);
                let truncated = truncated || sequence.truncated;
                self.title = Some(text.clone());
                self.icon_name = Some(text.clone());
                self.push_event(TerminalEvent::TitleChanged {
                    title: text,
                    truncated,
                });
            }
            Some(1) => {
                let (text, truncated) =
                    sanitize_metadata(&sequence.payload, self.limits.max_title_bytes);
                let truncated = truncated || sequence.truncated;
                self.icon_name = Some(text.clone());
                self.push_event(TerminalEvent::IconNameChanged {
                    name: text,
                    truncated,
                });
            }
            Some(2) => {
                let (text, truncated) =
                    sanitize_metadata(&sequence.payload, self.limits.max_title_bytes);
                let truncated = truncated || sequence.truncated;
                self.title = Some(text.clone());
                self.push_event(TerminalEvent::TitleChanged {
                    title: text,
                    truncated,
                });
            }
            Some(8) => self.push_event(TerminalEvent::HyperlinkIgnored {
                bytes: sequence.payload.len(),
            }),
            Some(52) => {
                let read = sequence.payload.is_empty() || sequence.payload.starts_with('?');
                self.push_event(TerminalEvent::ClipboardAccessIgnored {
                    operation: if read {
                        ClipboardOperation::Read
                    } else {
                        ClipboardOperation::Write
                    },
                    bytes: sequence.payload.len(),
                });
            }
            Some(_) | None => self.push_event(TerminalEvent::OscIgnored {
                number: sequence.number,
            }),
        }
    }
}

impl crate::parser::Sink for Terminal {
    fn print(&mut self, ch: char) {
        self.print_char(ch);
    }

    fn control(&mut self, byte: u8) {
        self.execute_control(byte);
    }

    fn csi(&mut self, sequence: &CsiSequence) {
        self.handle_csi(sequence);
    }

    fn esc(&mut self, sequence: &EscSequence) {
        self.handle_esc(sequence);
    }

    fn osc(&mut self, sequence: &OscSequence) {
        self.handle_osc(sequence);
    }

    fn string_discarded(&mut self, kind: StringKind, length: usize, truncated: bool) {
        self.push_event(TerminalEvent::StringDiscarded {
            kind,
            bytes: length,
            truncated,
        });
    }
}

fn sanitize_metadata(payload: &str, max_bytes: usize) -> (String, bool) {
    let mut out = String::new();
    let mut truncated = false;
    for ch in payload.chars() {
        if ch.is_control() {
            continue;
        }
        if out.len() + ch.len_utf8() > max_bytes {
            truncated = true;
            break;
        }
        out.push(ch);
    }
    (out, truncated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::size::TerminalSize;
    use crate::style::{Attributes, Color};

    fn terminal(rows: u16, cols: u16) -> Terminal {
        Terminal::new(TerminalSize::new(rows, cols).unwrap())
    }

    #[test]
    fn cr_lf_bs_tab() {
        let mut term = terminal(3, 10);
        term.feed(b"abc\rX\r\nY\tZ");
        assert_eq!(term.row_text(0).as_deref(), Some("Xbc       "));
        assert_eq!(term.row_text(1).as_deref(), Some("Y       Z "));
        term.feed(b"\x08Q");
        assert_eq!(term.row_text(1).as_deref(), Some("Y       Q "));
    }

    #[test]
    fn wide_chars_and_auto_wrap() {
        let mut term = terminal(2, 4);
        term.feed("ab你cd".as_bytes());
        assert_eq!(term.row_text(0).as_deref(), Some("ab你"));
        assert_eq!(term.row_text(1).as_deref(), Some("cd  "));
        assert!(term.line(0).is_some_and(Line::is_wrapped));
        assert!(
            term.cell(0, 2)
                .is_some_and(|c| c.width_kind() == CellWidth::Wide)
        );
        assert!(term.cell(0, 3).is_some_and(Cell::is_continuation));
    }

    #[test]
    fn scrolling_and_bounded_scrollback() {
        let limits = TerminalLimits {
            max_scrollback: 2,
            ..TerminalLimits::default()
        };
        let mut term = Terminal::new_with_limits(TerminalSize::new(2, 4).unwrap(), limits);
        for ch in ["a", "b", "c", "d", "e"] {
            term.feed(ch.as_bytes());
            term.feed(b"\r\n");
        }
        assert_eq!(term.scrollback_len(), 2);
        assert_eq!(term.scrollback_text(0).as_deref(), Some("c   "));
        assert_eq!(term.scrollback_text(1).as_deref(), Some("d   "));
    }

    #[test]
    fn erase_and_insert_delete() {
        let mut term = terminal(2, 8);
        term.feed(b"abcdef");
        term.feed(b"\x1b[1;3H");
        term.feed(b"\x1b[2P");
        assert_eq!(term.row_text(0).as_deref(), Some("abef    "));
        term.feed(b"\x1b[2@");
        assert_eq!(term.row_text(0).as_deref(), Some("ab  ef  "));
        term.feed(b"\x1b[K");
        assert_eq!(term.row_text(0).as_deref(), Some("ab      "));
        term.feed(b"\x1b[2J");
        assert_eq!(term.row_text(0).as_deref(), Some("        "));
    }

    #[test]
    fn scroll_region_limits_scrolling() {
        let mut term = terminal(4, 4);
        term.feed(b"\x1b[2;3r");
        assert_eq!(term.scroll_region(), (1, 2));
        term.feed(b"\x1b[2;1Haaa\r\nbbb\r\nccc");
        assert_eq!(term.row_text(0).as_deref(), Some("    "));
        assert_eq!(term.row_text(1).as_deref(), Some("bbb "));
        assert_eq!(term.row_text(2).as_deref(), Some("ccc "));
        assert_eq!(term.scrollback_len(), 0);
    }

    #[test]
    fn alternate_screen_round_trip() {
        let mut term = terminal(3, 5);
        term.feed(b"main");
        term.feed(b"\x1b[?1049h");
        assert!(term.alternate_screen_active());
        assert_eq!(term.row_text(0).as_deref(), Some("     "));
        term.feed(b"alt");
        assert_eq!(term.row_text(0).as_deref(), Some("alt  "));
        term.feed(b"\x1b[?1049l");
        assert!(!term.alternate_screen_active());
        assert_eq!(term.row_text(0).as_deref(), Some("main "));
        assert_eq!(term.cursor(), CursorPosition { row: 0, col: 4 });
    }

    #[test]
    fn modes_and_sgr() {
        let mut term = terminal(2, 8);
        term.feed(b"\x1b[?25l\x1b[?2004h\x1b[?1002h\x1b[?1006h\x1b[?1h\x1b[?7l");
        assert!(!term.cursor_visible());
        assert!(term.bracketed_paste_enabled());
        assert_eq!(term.mouse_mode(), MouseMode::Button);
        assert_eq!(term.mouse_encoding(), MouseEncoding::Sgr);
        assert!(term.modes().application_cursor_keys);
        assert!(!term.modes().autowrap);
        term.feed(b"\x1b[1;4;38;5;200;48;2;1;2;3mx");
        let cell = term.cell(0, 0).unwrap();
        assert!(cell.style().attrs.contains(Attributes::BOLD));
        assert_eq!(cell.style().fg, Color::Indexed(200));
        assert_eq!(cell.style().bg, Color::Rgb { r: 1, g: 2, b: 3 });
    }

    #[test]
    fn cursor_visibility_and_private_mode_events() {
        let mut term = terminal(2, 4);
        term.feed(b"\x1b[?25l");
        assert!(!term.cursor_visible());
        let events = term.take_events();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, TerminalEvent::CursorVisibility { visible: false }))
        );
    }

    #[test]
    fn title_is_metadata_only() {
        let mut term = terminal(2, 8);
        term.feed(b"\x1b]0;he\x01llo\x07");
        assert_eq!(term.title(), Some("hello"));
        term.feed(b"\x1b]52;c;c2VjcmV0\x07");
        assert_eq!(term.title(), Some("hello"));
        let events = term.take_events();
        assert!(events.iter().any(|event| matches!(
            event,
            TerminalEvent::ClipboardAccessIgnored {
                operation: ClipboardOperation::Write,
                ..
            }
        )));
        term.feed(b"\x1b]8;;https://example.invalid\x1b\\");
        assert!(
            term.take_events()
                .iter()
                .any(|event| matches!(event, TerminalEvent::HyperlinkIgnored { .. }))
        );
    }

    #[test]
    fn resize_clamps_cursor_and_content() {
        let mut term = terminal(4, 6);
        term.feed(b"abcdef\x1b[4;6HX");
        assert_eq!(term.cursor(), CursorPosition { row: 3, col: 5 });
        term.resize(TerminalSize::new(2, 3).unwrap());
        assert_eq!(term.size(), TerminalSize::new(2, 3).unwrap());
        assert_eq!(term.cursor(), CursorPosition { row: 1, col: 2 });
        assert_eq!(term.row_text(0).as_deref(), Some("abc"));
        assert_eq!(term.row_text(1).as_deref(), Some("   "));
        term.resize(TerminalSize::new(3, 5).unwrap());
        assert_eq!(term.cursor(), CursorPosition { row: 1, col: 2 });
        assert_eq!(term.row_text(0).as_deref(), Some("abc  "));
    }

    #[test]
    fn resize_reflow_wraps_content() {
        let mut term = terminal(4, 6);
        term.feed(b"abcdef");
        assert_eq!(term.row_text(0).as_deref(), Some("abcdef"));
        term.resize_reflow(TerminalSize::new(4, 3).unwrap());
        assert_eq!(term.row_text(0).as_deref(), Some("abc"));
        assert_eq!(term.row_text(1).as_deref(), Some("def"));
        assert!(term.cursor().row <= 3);
        assert!(term.cursor().col <= 2);
    }

    #[test]
    fn private_origin_mode_and_cursor_report() {
        let mut term = terminal(4, 5);
        term.feed(b"\x1b[2;4r\x1b[?6h\x1b[1;1HX");
        assert_eq!(term.row_text(1).as_deref(), Some("X    "));
        term.feed(b"\x1b[6n");
        let events = term.take_events();
        assert!(
            events.iter().any(
                |event| matches!(event, TerminalEvent::Reply { bytes } if bytes == b"\x1b[2;2R")
            )
        );
    }

    #[test]
    fn direct_struct_sizes_are_clamped_to_hard_bounds() {
        let mut term = Terminal::new(TerminalSize { rows: 0, cols: 0 });
        assert_eq!(term.size(), TerminalSize { rows: 1, cols: 1 });
        term.feed(b"x");
        term.resize(TerminalSize {
            rows: u16::MAX,
            cols: 0,
        });
        assert_eq!(
            term.size(),
            TerminalSize {
                rows: crate::size::MAX_ROWS,
                cols: 1
            }
        );
        assert_eq!(term.cursor(), CursorPosition { row: 0, col: 0 });
    }

    #[test]
    fn soft_and_full_reset() {
        let mut term = terminal(2, 4);
        term.feed(b"\x1b[31;1mab\x1b[?2004h");
        term.feed(b"\x1b[!p");
        assert!(!term.bracketed_paste_enabled());
        assert_eq!(term.row_text(0).as_deref(), Some("ab  "));
        term.feed(b"\x1bc");
        assert_eq!(term.row_text(0).as_deref(), Some("    "));
        assert_eq!(term.title(), None);
    }
}
