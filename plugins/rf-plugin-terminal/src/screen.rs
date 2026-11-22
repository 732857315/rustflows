//! 终端网格 → 界面快照。

use rf_plugin::{TermRun, TerminalView};
use rf_terminal::{Attributes, CellWidth, Color, Style, Terminal};

/// xterm 默认 16 色（sRGB）。
const ANSI16: [[u8; 3]; 16] = [
    [0x00, 0x00, 0x00],
    [0xcd, 0x31, 0x31],
    [0x0d, 0xbc, 0x79],
    [0xe5, 0xe5, 0x10],
    [0x24, 0x72, 0xc8],
    [0xbc, 0x3f, 0xbc],
    [0x11, 0xa8, 0xcd],
    [0xcc, 0xcc, 0xcc],
    [0x66, 0x66, 0x66],
    [0xf1, 0x4c, 0x4c],
    [0x23, 0xd1, 0x8b],
    [0xf5, 0xf5, 0x43],
    [0x3b, 0x8e, 0xea],
    [0xd6, 0x70, 0xd6],
    [0x29, 0xb8, 0xdb],
    [0xf2, 0xf2, 0xf2],
];

/// xterm 256 色调色板。
pub(crate) fn palette(index: u8) -> [u8; 3] {
    match index {
        0..=15 => ANSI16[usize::from(index)],
        16..=231 => {
            let i = index - 16;
            let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            [level(i / 36), level((i / 6) % 6), level(i % 6)]
        }
        232..=255 => {
            let v = 8 + (index - 232) * 10;
            [v, v, v]
        }
    }
}

fn rgb(color: Color) -> Option<[u8; 3]> {
    match color {
        Color::Default => None,
        Color::Indexed(i) => Some(palette(i)),
        Color::Rgb { r, g, b } => Some([r, g, b]),
    }
}

fn same_look(a: &Style, b: &Style) -> bool {
    a.fg == b.fg && a.bg == b.bg && a.attrs == b.attrs
}

fn run(col: u16, width: u16, text: String, style: &Style) -> TermRun {
    let bold = style.attrs.contains(Attributes::BOLD);
    // 粗体的 0–7 号颜色按惯例提亮。
    let fg = match style.fg {
        Color::Indexed(i) if bold && i < 8 => Some(palette(i + 8)),
        other => rgb(other),
    };
    TermRun {
        col,
        width,
        text,
        fg,
        bg: rgb(style.bg),
        bold,
        underline: style.attrs.contains(Attributes::UNDERLINE),
        inverse: style.attrs.contains(Attributes::REVERSE),
    }
}

/// 当前屏幕的快照。相同样式的连续单宽字符合并为一段，双宽字符单独成段以保证按列对齐。
pub(crate) fn snapshot(term: &Terminal) -> TerminalView {
    let size = term.size();
    let mut lines = Vec::with_capacity(usize::from(size.rows));
    for row in 0..size.rows {
        let mut runs: Vec<TermRun> = Vec::new();
        let Some(line) = term.line(row) else {
            lines.push(runs);
            continue;
        };
        let mut pending: Option<(u16, String, Style)> = None;
        for (col, cell) in line.cells().iter().enumerate() {
            let col = col as u16;
            let style = cell.style();
            match cell.width_kind() {
                CellWidth::Continuation => {}
                CellWidth::Wide => {
                    if let Some((start, text, st)) = pending.take() {
                        runs.push(run(start, col - start, text, &st));
                    }
                    runs.push(run(col, 2, cell.text().to_owned(), &style));
                }
                CellWidth::Single => {
                    let text = if cell.text().is_empty() {
                        " "
                    } else {
                        cell.text()
                    };
                    match &mut pending {
                        Some((_, buf, st)) if same_look(st, &style) => buf.push_str(text),
                        _ => {
                            if let Some((start, buf, st)) = pending.take() {
                                runs.push(run(start, col - start, buf, &st));
                            }
                            pending = Some((col, text.to_owned(), style));
                        }
                    }
                }
            }
        }
        if let Some((start, buf, st)) = pending.take() {
            let end = line.cells().len() as u16;
            runs.push(run(start, end - start, buf, &st));
        }
        // 去掉行尾没有背景、反显或下划线的空白，减少绘制量。
        while let Some(last) = runs.last_mut() {
            if last.bg.is_some() || last.inverse || last.underline {
                break;
            }
            let trimmed = last.text.trim_end_matches(' ').len();
            let removed = (last.text.len() - trimmed) as u16;
            if removed == 0 {
                break;
            }
            last.text.truncate(trimmed);
            last.width = last.width.saturating_sub(removed);
            if last.text.is_empty() {
                runs.pop();
            }
        }
        lines.push(runs);
    }
    let cursor = term.cursor();
    TerminalView {
        cols: size.cols,
        rows: size.rows,
        lines,
        cursor: term.cursor_visible().then_some((cursor.row, cursor.col)),
    }
}

#[cfg(test)]
mod tests {
    use rf_terminal::TerminalSize;

    use super::*;

    #[test]
    fn styled_and_wide_runs() {
        let mut t = Terminal::new(TerminalSize::new(3, 20).unwrap());
        t.feed("ab\x1b[31mcd\x1b[0m中e".as_bytes());
        let v = snapshot(&t);
        assert_eq!((v.rows, v.cols), (3, 20));
        let row = &v.lines[0];
        assert_eq!(row[0].text, "ab");
        assert_eq!((row[1].text.as_str(), row[1].fg), ("cd", Some(palette(1))));
        assert_eq!(
            (row[2].col, row[2].width, row[2].text.as_str()),
            (4, 2, "中")
        );
        assert_eq!((row[3].col, row[3].text.as_str()), (6, "e"));
        assert_eq!(v.cursor, Some((0, 7)));
        assert!(v.lines[1].is_empty());
    }

    #[test]
    fn palette_cube_and_gray() {
        assert_eq!(palette(16), [0, 0, 0]);
        assert_eq!(palette(231), [255, 255, 255]);
        assert_eq!(palette(244), [128, 128, 128]);
    }
}
