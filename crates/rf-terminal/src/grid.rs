//! 有界网格、滚动区域操作和有界历史缓冲区。

use std::collections::VecDeque;

use crate::cell::Cell;
use crate::style::Style;

/// 一行单元格。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    cells: Vec<Cell>,
    wrapped: bool,
}

impl Line {
    fn blank(cols: usize, style: Style) -> Self {
        Self {
            cells: vec![Cell::blank(style); cols],
            wrapped: false,
        }
    }

    /// 单元格切片。
    pub fn cells(&self) -> &[Cell] {
        &self.cells
    }

    pub(crate) fn cells_mut(&mut self) -> &mut Vec<Cell> {
        &mut self.cells
    }

    pub(crate) fn set_wrapped(&mut self, wrapped: bool) {
        self.wrapped = wrapped;
    }

    /// 该行是否通过自动换行接到下一行。
    pub const fn is_wrapped(&self) -> bool {
        self.wrapped
    }

    /// 拼接可见文本；跳过宽字符续格。
    pub fn text(&self) -> String {
        let mut out = String::new();
        for cell in &self.cells {
            if !cell.is_continuation() {
                out.push_str(cell.text());
            }
        }
        out
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct GridCursor {
    pub row: u16,
    pub col: u16,
}

/// 网格。`history` 只由主屏幕写入，容量有上限。
#[derive(Debug, Clone)]
pub(crate) struct Grid {
    rows: usize,
    cols: usize,
    lines: Vec<Line>,
    history: VecDeque<Line>,
    max_history: usize,
}

impl Grid {
    pub(crate) fn new(rows: usize, cols: usize, max_history: usize) -> Self {
        Self {
            rows,
            cols,
            lines: vec![Line::blank(cols, Style::new()); rows],
            history: VecDeque::new(),
            max_history,
        }
    }

    pub(crate) fn line(&self, row: usize) -> Option<&Line> {
        self.lines.get(row)
    }

    pub(crate) fn line_mut(&mut self, row: usize) -> Option<&mut Line> {
        self.lines.get_mut(row)
    }

    pub(crate) fn lines_mut(&mut self) -> &mut [Line] {
        &mut self.lines
    }

    pub(crate) fn normalize_row(&mut self, row: usize) {
        if let Some(line) = self.lines.get_mut(row) {
            let cols = self.cols;
            normalize_line(line, cols, Style::new());
        }
    }

    pub(crate) fn history_len(&self) -> usize {
        self.history.len()
    }

    pub(crate) fn history_line(&self, index: usize) -> Option<&Line> {
        self.history.get(index)
    }

    pub(crate) fn clear_history(&mut self) {
        self.history.clear();
    }

    pub(crate) fn clear(&mut self, style: Style) {
        self.lines = vec![Line::blank(self.cols, style); self.rows];
    }

    fn push_history(&mut self, line: Line) {
        if self.max_history == 0 {
            return;
        }
        while self.history.len() >= self.max_history {
            self.history.pop_front();
        }
        self.history.push_back(line);
    }

    pub(crate) fn scroll_up(
        &mut self,
        top: usize,
        bottom: usize,
        count: usize,
        style: Style,
        history: bool,
    ) {
        if top > bottom || bottom >= self.rows || count == 0 {
            return;
        }
        let count = count.min(bottom - top + 1);
        for _ in 0..count {
            let removed = self.lines.remove(top);
            if history && top == 0 {
                self.push_history(removed);
            }
            self.lines.insert(bottom, Line::blank(self.cols, style));
        }
    }

    pub(crate) fn scroll_down(&mut self, top: usize, bottom: usize, count: usize, style: Style) {
        if top > bottom || bottom >= self.rows || count == 0 {
            return;
        }
        let count = count.min(bottom - top + 1);
        for _ in 0..count {
            self.lines.remove(bottom);
            self.lines.insert(top, Line::blank(self.cols, style));
        }
    }

    pub(crate) fn insert_lines(
        &mut self,
        top: usize,
        bottom: usize,
        at: usize,
        count: usize,
        style: Style,
    ) {
        if top > bottom || bottom >= self.rows || at < top || at > bottom || count == 0 {
            return;
        }
        let count = count.min(bottom - at + 1);
        for _ in 0..count {
            self.lines.remove(bottom);
            self.lines.insert(at, Line::blank(self.cols, style));
        }
    }

    pub(crate) fn delete_lines(
        &mut self,
        top: usize,
        bottom: usize,
        at: usize,
        count: usize,
        style: Style,
    ) {
        if top > bottom || bottom >= self.rows || at < top || at > bottom || count == 0 {
            return;
        }
        let count = count.min(bottom - at + 1);
        for _ in 0..count {
            self.lines.remove(at);
            self.lines.insert(bottom, Line::blank(self.cols, style));
        }
    }

    pub(crate) fn resize_clamp(&mut self, rows: usize, cols: usize, cursor: &mut GridCursor) {
        for line in &mut self.lines {
            resize_line(line, cols, Style::new());
        }
        for line in &mut self.history {
            resize_line(line, cols, Style::new());
        }
        if rows > self.rows {
            for _ in self.rows..rows {
                self.lines.push(Line::blank(cols, Style::new()));
            }
        } else if rows < self.rows {
            self.lines.truncate(rows);
        }
        self.rows = rows;
        self.cols = cols;
        cursor.row = cursor.row.min((rows.saturating_sub(1)) as u16);
        cursor.col = cursor.col.min((cols.saturating_sub(1)) as u16);
    }

    pub(crate) fn resize_reflow(&mut self, rows: usize, cols: usize, cursor: &mut GridCursor) {
        let cursor_line = self.history.len() + usize::from(cursor.row);
        let cursor_col = usize::from(cursor.col);
        let mut all: Vec<Line> = self.history.drain(..).collect();
        all.append(&mut self.lines);
        while all.len() > 1 {
            let Some(last) = all.last() else {
                break;
            };
            let blank = !last.wrapped && last.cells.iter().all(|cell| cell.is_blank());
            if !blank {
                break;
            }
            all.pop();
        }
        let mut out: Vec<Line> = Vec::new();
        let mut mapped: Option<(usize, usize)> = None;
        let mut i = 0;
        while i < all.len() {
            let mut cells: Vec<Cell> = Vec::new();
            let mut cursor_flat: Option<usize> = None;
            while let Some(line) = all.get(i) {
                let take = if line.wrapped {
                    line.cells.len()
                } else {
                    content_len(&line.cells)
                };
                let line_start = cells.len();
                if i == cursor_line {
                    cursor_flat = Some(line_start + cursor_col.min(take));
                }
                cells.extend(line.cells[..take].iter().cloned());
                let wrapped = line.wrapped;
                i += 1;
                if !wrapped || i >= all.len() {
                    break;
                }
            }
            let para_start = out.len();
            if cells.is_empty() {
                out.push(Line::blank(cols, Style::new()));
            } else {
                let mut index = 0;
                while index < cells.len() {
                    let mut line_cells = Vec::with_capacity(cols);
                    let mut used = 0;
                    while used < cols {
                        let Some(cell) = cells.get(index) else {
                            break;
                        };
                        let width = cell.width_cells();
                        if width == 2 {
                            if cols < 2 {
                                line_cells.push(Cell::blank(cell.style()));
                                index += 1;
                                used += 1;
                                continue;
                            }
                            if used + 2 > cols {
                                line_cells.push(Cell::blank(cell.style()));
                                used += 1;
                                break;
                            }
                            line_cells.push(cell.clone());
                            index += 1;
                            used += 2;
                            if let Some(next) = cells.get(index)
                                && next.is_continuation()
                            {
                                line_cells.push(next.clone());
                                index += 1;
                            }
                            continue;
                        }
                        if width == 0 {
                            line_cells.push(Cell::blank(cell.style()));
                            index += 1;
                            used += 1;
                            continue;
                        }
                        line_cells.push(cell.clone());
                        index += 1;
                        used += 1;
                    }
                    let at_end = index >= cells.len();
                    while used < cols {
                        line_cells.push(Cell::blank(Style::new()));
                        used += 1;
                    }
                    out.push(Line {
                        cells: line_cells,
                        wrapped: !at_end,
                    });
                }
            }
            if let Some(flat) = cursor_flat {
                let line_offset = flat / cols;
                let last = out.len().saturating_sub(1).max(para_start);
                let line_index = (para_start + line_offset).min(last);
                let col = flat % cols;
                mapped = Some((line_index, col.min(cols.saturating_sub(1))));
            }
        }
        if out.is_empty() {
            out.push(Line::blank(cols, Style::new()));
        }
        let total = out.len();
        let start = total.saturating_sub(rows);
        let mut screen = out.split_off(start);
        let mut history: VecDeque<Line> = out.into_iter().collect();
        while history.len() > self.max_history {
            history.pop_front();
        }
        while screen.len() < rows {
            screen.push(Line::blank(cols, Style::new()));
        }
        self.rows = rows;
        self.cols = cols;
        self.lines = screen;
        self.history = history;
        if let Some((line, col)) = mapped {
            let row = line.saturating_sub(start).min(rows.saturating_sub(1));
            cursor.row = row as u16;
            cursor.col = col.min(cols.saturating_sub(1)) as u16;
        } else {
            cursor.row = cursor.row.min((rows.saturating_sub(1)) as u16);
            cursor.col = cursor.col.min((cols.saturating_sub(1)) as u16);
        }
    }
}

fn content_len(cells: &[Cell]) -> usize {
    let mut end = 0;
    for (index, cell) in cells.iter().enumerate() {
        if !cell.is_blank() && !cell.is_continuation() {
            end = index + cell.width_cells();
        }
    }
    end.min(cells.len())
}

fn resize_line(line: &mut Line, cols: usize, style: Style) {
    line.cells.resize(cols, Cell::blank(style));
    normalize_line(line, cols, style);
}

fn normalize_line(line: &mut Line, cols: usize, style: Style) {
    let len = line.cells.len().min(cols);
    for index in 0..len {
        let width = line.cells[index].width_kind();
        match width {
            crate::cell::CellWidth::Wide => {
                let valid = index + 1 < len
                    && line.cells[index + 1].width_kind() == crate::cell::CellWidth::Continuation;
                if !valid {
                    line.cells[index] = Cell::blank(style);
                }
            }
            crate::cell::CellWidth::Continuation => {
                let valid =
                    index > 0 && line.cells[index - 1].width_kind() == crate::cell::CellWidth::Wide;
                if !valid {
                    line.cells[index] = Cell::blank(style);
                }
            }
            crate::cell::CellWidth::Single => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scroll_up_records_bounded_history() {
        let mut grid = Grid::new(3, 4, 2);
        for row in 0..3 {
            if let Some(line) = grid.line_mut(row) {
                line.cells[0] = Cell::from_char(
                    char::from(b'a' + row as u8),
                    Style::new(),
                    crate::cell::CellWidth::Single,
                );
            }
        }
        grid.scroll_up(0, 2, 2, Style::new(), true);
        assert_eq!(grid.history_len(), 2);
        assert_eq!(
            grid.history_line(0).map(Line::text),
            Some("a   ".to_string())
        );
        assert_eq!(
            grid.history_line(1).map(Line::text),
            Some("b   ".to_string())
        );
        grid.scroll_up(0, 2, 1, Style::new(), true);
        assert_eq!(grid.history_len(), 2);
        assert_eq!(
            grid.history_line(0).map(Line::text),
            Some("b   ".to_string())
        );
    }

    #[test]
    fn scroll_region_does_not_touch_history() {
        let mut grid = Grid::new(4, 3, 10);
        if let Some(line) = grid.line_mut(1) {
            line.cells[0] = Cell::from_char('x', Style::new(), crate::cell::CellWidth::Single);
        }
        grid.scroll_up(1, 2, 1, Style::new(), true);
        assert_eq!(grid.history_len(), 0);
        assert_eq!(grid.line(1).map(Line::text), Some("   ".to_string()));
        assert_eq!(grid.line(2).map(Line::text), Some("   ".to_string()));
    }

    #[test]
    fn clamp_resize_truncates_and_pads() {
        let mut grid = Grid::new(2, 4, 4);
        if let Some(line) = grid.line_mut(0) {
            line.cells[0] = Cell::from_char('a', Style::new(), crate::cell::CellWidth::Single);
        }
        let mut cursor = GridCursor { row: 1, col: 3 };
        grid.resize_clamp(3, 2, &mut cursor);
        assert_eq!(grid.rows, 3);
        assert_eq!(grid.cols, 2);
        assert_eq!(cursor.row, 1);
        assert_eq!(cursor.col, 1);
        assert_eq!(grid.line(0).map(Line::text), Some("a ".to_string()));
    }

    #[test]
    fn reflow_moves_content_and_wide_pairs() {
        let mut grid = Grid::new(2, 4, 10);
        if let Some(line) = grid.line_mut(0) {
            line.cells[0] = Cell::from_char('a', Style::new(), crate::cell::CellWidth::Single);
            line.cells[1] = Cell::from_char('你', Style::new(), crate::cell::CellWidth::Wide);
            line.cells[2] = Cell::continuation(Style::new());
            line.cells[3] = Cell::from_char('b', Style::new(), crate::cell::CellWidth::Single);
        }
        let mut cursor = GridCursor { row: 0, col: 0 };
        grid.resize_reflow(3, 3, &mut cursor);
        assert_eq!(grid.line(0).map(Line::text), Some("a你".to_string()));
        assert_eq!(grid.line(1).map(Line::text), Some("b  ".to_string()));
        assert_eq!(grid.line(2).map(Line::text), Some("   ".to_string()));
        assert_eq!(cursor.row, 0);
    }
}
