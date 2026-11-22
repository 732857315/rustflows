#![allow(clippy::unwrap_used, clippy::expect_used)]

use rf_terminal::{
    CellWidth, ClipboardOperation, Color, MouseEncoding, MouseMode, Terminal, TerminalEvent,
    TerminalLimits, TerminalSize,
};

fn size(rows: u16, cols: u16) -> TerminalSize {
    TerminalSize::new(rows, cols).unwrap()
}

#[test]
fn split_utf8_csi_wide_and_sgr_at_every_boundary() {
    let input = "\x1b[31m你a\x1b[0m".as_bytes();
    for split in 1..input.len() {
        let mut term = Terminal::new(size(2, 6));
        term.feed(&input[..split]);
        term.feed(&input[split..]);
        assert_eq!(term.row_text(0).as_deref(), Some("你a   "), "split {split}");
        let wide = term.cell(0, 0).unwrap();
        assert_eq!(wide.width_kind(), CellWidth::Wide);
        assert_eq!(wide.style().fg, Color::Indexed(1));
        assert!(term.cell(0, 1).unwrap().is_continuation());
        assert_eq!(term.cell(0, 3).unwrap().style().fg, Color::Default);
    }
}

#[test]
fn invalid_utf8_and_truncated_sequences_recover() {
    let mut term = Terminal::new(size(2, 8));
    term.feed(b"ab\xffcd\xe4\xbd");
    term.finish();
    assert_eq!(term.row_text(0).as_deref(), Some("ab\u{fffd}cd\u{fffd}  "));
    term.feed(b"ok");
    assert!(term.row_text(0).unwrap().contains("ok"));
}

#[test]
fn oscillator_clipboard_hyperlinks_and_title_are_inert() {
    let limits = TerminalLimits {
        max_title_bytes: 8,
        max_events: 16,
        ..TerminalLimits::default()
    };
    let mut term = Terminal::new_with_limits(size(2, 10), limits);
    term.feed(b"\x1b]0;hello\x01world\x07");
    assert_eq!(term.title(), Some("hellowor"));
    term.feed(b"\x1b]52;c;c2VjcmV0\x07");
    assert_eq!(term.title(), Some("hellowor"));
    term.feed(b"\x1b]8;;https://example.invalid/\x07");
    let events = term.take_events();
    assert!(events.iter().any(|event| matches!(
        event,
        TerminalEvent::ClipboardAccessIgnored {
            operation: ClipboardOperation::Write,
            ..
        }
    )));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, TerminalEvent::HyperlinkIgnored { .. }))
    );
    assert_eq!(term.row_text(0).as_deref(), Some("          "));
}

#[test]
fn hostile_strings_are_bounded_and_never_rendered() {
    let limits = TerminalLimits {
        max_scrollback: 2,
        max_events: 8,
        max_osc_bytes: 64,
        ..TerminalLimits::default()
    };
    let mut term = Terminal::new_with_limits(size(3, 8), limits);
    let mut payload = Vec::new();
    payload.extend_from_slice(b"\x1b]0;");
    payload.extend(std::iter::repeat_n(b'A', 20_000));
    payload.push(0x07);
    payload.extend_from_slice(b"\x1bPq");
    payload.extend(std::iter::repeat_n(b'#', 20_000));
    payload.extend_from_slice(b"\x1b\\");
    payload.extend_from_slice(b"\x1b_X");
    payload.extend(std::iter::repeat_n(b'z', 20_000));
    payload.extend_from_slice(b"\x1b\\");
    for _ in 0..1000 {
        payload.extend_from_slice(b"\x1b[1z");
    }
    term.feed(&payload);
    assert!(term.pending_events() <= 8);
    assert!(term.dropped_events() > 0);
    assert!(term.title().is_some_and(|title| title.len() <= 64));
    assert_eq!(term.row_text(0).as_deref(), Some("        "));
    assert!(term.scrollback_len() <= 2);
}

#[test]
fn split_csi_parameters_are_bounded() {
    let mut term = Terminal::new(size(2, 10));
    term.feed(b"\x1b[");
    for _ in 0..100 {
        term.feed(b"1;");
    }
    term.feed(b"31mZ");
    assert_eq!(term.row_text(0).as_deref(), Some("Z         "));
    assert_eq!(term.cell(0, 0).unwrap().style().fg, Color::Default);
}

#[test]
fn scrollback_is_bounded_and_oldest_is_dropped() {
    let limits = TerminalLimits {
        max_scrollback: 3,
        ..TerminalLimits::default()
    };
    let mut term = Terminal::new_with_limits(size(2, 5), limits);
    for index in 0..50 {
        term.feed(format!("L{index}\r\n").as_bytes());
    }
    assert_eq!(term.scrollback_len(), 3);
    assert!(term.scrollback_text(2).unwrap().starts_with("L4"));
    term.feed(b"\x1b[3J");
    assert_eq!(term.scrollback_len(), 0);
}

#[test]
fn alternate_screen_keeps_primary_history_and_content() {
    let mut term = Terminal::new(size(2, 4));
    term.feed(b"one\r\ntwo\r\n");
    let history = term.scrollback_len();
    term.feed(b"\x1b[?1049h");
    assert!(term.alternate_screen_active());
    assert_eq!(term.scrollback_len(), history);
    term.feed(b"alt");
    assert_eq!(term.row_text(0).as_deref(), Some("alt "));
    term.feed(b"\x1b[?1049l");
    assert!(!term.alternate_screen_active());
    assert_eq!(term.row_text(0).as_deref(), Some("two "));
}

#[test]
fn resize_clamp_and_reflow_keep_cursor_in_bounds() {
    let mut term = Terminal::new(size(4, 6));
    term.feed(b"abcdefghij");
    term.resize(size(2, 3));
    assert_eq!(term.size(), size(2, 3));
    assert!(term.cursor().row < 2);
    assert!(term.cursor().col < 3);
    term.resize_reflow(size(4, 5));
    assert_eq!(term.size(), size(4, 5));
    for row in 0..4 {
        assert_eq!(term.line(row).unwrap().cells().len(), 5);
    }
}

#[test]
fn mouse_paste_and_cursor_modes_are_explicit() {
    let mut term = Terminal::new(size(2, 8));
    assert!(!term.bracketed_paste_enabled());
    assert_eq!(term.mouse_mode(), MouseMode::Off);
    term.feed(b"\x1b[?2004h\x1b[?1000h\x1b[?1006h\x1b[?25l");
    assert!(term.bracketed_paste_enabled());
    assert_eq!(term.mouse_mode(), MouseMode::Normal);
    assert_eq!(term.mouse_encoding(), MouseEncoding::Sgr);
    assert!(!term.cursor_visible());
    term.feed(b"\x1b[?2004l\x1b[?1000l\x1b[?1006l\x1b[?25h");
    assert!(!term.bracketed_paste_enabled());
    assert_eq!(term.mouse_mode(), MouseMode::Off);
    assert_eq!(term.mouse_encoding(), MouseEncoding::Default);
    assert!(term.cursor_visible());
}

#[test]
fn private_mode_and_string_floods_do_not_panic() {
    let mut term = Terminal::new(size(3, 7));
    for _ in 0..5000 {
        term.feed(b"\x1b[?9999h\x1b[99999;99999H\x1b[38;5;999m");
    }
    for _ in 0..500 {
        term.feed(b"\x1b[2J\x1b[H");
    }
    assert_eq!(term.size(), size(3, 7));
    assert!(term.cursor().row < 3);
    assert!(term.cursor().col < 7);
}
