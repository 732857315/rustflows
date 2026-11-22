//! 增量 UTF-8 解码和转义序列状态机。
//!
//! 解析器只产生动作，不执行任何字符串内容。所有参数、字符串和中间结果都有上限；
//! 截断或畸形输入会回到 ground 状态并继续解析后续字节。

use std::str;

/// CSI 参数数量上限。
pub const MAX_CSI_PARAMS: usize = 16;
/// 单个 CSI 序列的字符上限。
pub const MAX_CSI_CHARS: usize = 256;
/// CSI 中间字节上限。
pub const MAX_CSI_INTERMEDIATES: usize = 2;
/// ESC 中间字节上限。
pub const MAX_ESC_INTERMEDIATES: usize = 2;
/// 默认 OSC 载荷上限。
pub const DEFAULT_MAX_OSC_BYTES: usize = 4096;
/// 非 OSC 字符串序列的计数上限（内容总是丢弃）。
pub const MAX_STRING_BYTES: usize = 4096;

/// 不同类型字符串序列。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StringKind {
    /// OSC。
    Osc,
    /// DCS。
    Dcs,
    /// APC。
    Apc,
    /// SOS。
    Sos,
    /// PM。
    Pm,
}

/// CSI 私有前缀。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CsiPrefix {
    /// 无前缀。
    None,
    /// `?`。
    Question,
    /// `>`。
    Greater,
    /// `<`。
    Less,
    /// `=`。
    Equal,
}

/// 已解析的 CSI 序列。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CsiSequence {
    /// 私有前缀。
    pub(crate) prefix: CsiPrefix,
    /// 参数，空参数按 0 保留。
    pub(crate) params: Vec<u16>,
    /// 中间字节。
    pub(crate) intermediates: Vec<u8>,
    /// 终止字节。
    pub(crate) final_byte: char,
    /// 是否因参数或长度上限被截断。截断序列应整体忽略。
    pub(crate) truncated: bool,
}

impl CsiSequence {
    /// 第一个参数，缺省为 0。
    pub(crate) fn param(&self, index: usize) -> u16 {
        self.params.get(index).copied().unwrap_or(0)
    }

    /// 参数按缺省值解释：0 变为 `fallback`。
    pub(crate) fn param_or(&self, index: usize, fallback: u16) -> u16 {
        match self.params.get(index).copied().unwrap_or(0) {
            0 => fallback,
            value => value,
        }
    }
}

/// 已解析的 ESC 序列。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EscSequence {
    /// 中间字节。
    pub(crate) intermediates: Vec<u8>,
    /// 终止字节。
    pub(crate) final_byte: char,
}

/// 已解析的 OSC 序列。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OscSequence {
    /// 命令号；非法或溢出时为 None。
    pub(crate) number: Option<u16>,
    /// 命令后的载荷。
    pub(crate) payload: String,
    /// 载荷是否被截断。
    pub(crate) truncated: bool,
}

pub(crate) trait Sink {
    fn print(&mut self, ch: char);
    fn control(&mut self, byte: u8);
    fn csi(&mut self, sequence: &CsiSequence);
    fn esc(&mut self, sequence: &EscSequence);
    fn osc(&mut self, sequence: &OscSequence);
    fn string_discarded(&mut self, kind: StringKind, length: usize, truncated: bool);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    EscapeIntermediate,
    Csi,
    CsiIntermediate,
    Osc,
    OscEscape,
    String(StringKind),
    StringEscape(StringKind),
}

#[derive(Debug, Clone)]
struct Utf8Decoder {
    pending: Vec<u8>,
}

impl Utf8Decoder {
    fn new() -> Self {
        Self {
            pending: Vec::with_capacity(4),
        }
    }

    fn push(&mut self, byte: u8, out: &mut Vec<char>) {
        self.pending.push(byte);
        loop {
            match str::from_utf8(&self.pending) {
                Ok(text) => {
                    out.extend(text.chars());
                    self.pending.clear();
                    return;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    if valid > 0
                        && let Ok(text) = str::from_utf8(&self.pending[..valid])
                    {
                        out.extend(text.chars());
                    }
                    match error.error_len() {
                        Some(invalid) => {
                            out.push('\u{fffd}');
                            self.pending.drain(..valid + invalid);
                            if self.pending.is_empty() {
                                return;
                            }
                        }
                        None => {
                            self.pending.drain(..valid);
                            if self.pending.len() >= 4 {
                                out.push('\u{fffd}');
                                self.pending.clear();
                            }
                            return;
                        }
                    }
                }
            }
        }
    }

    fn finish(&mut self, out: &mut Vec<char>) {
        if !self.pending.is_empty() {
            self.pending.clear();
            out.push('\u{fffd}');
        }
    }
}

/// 增量转义解析器。
#[derive(Debug, Clone)]
pub(crate) struct Parser {
    state: State,
    decoder: Utf8Decoder,
    params: [u16; MAX_CSI_PARAMS],
    param_count: usize,
    has_current: bool,
    current: u32,
    csi_prefix: CsiPrefix,
    csi_intermediates: Vec<u8>,
    csi_chars: usize,
    csi_truncated: bool,
    csi_started: bool,
    esc_intermediates: Vec<u8>,
    osc_number: Option<u16>,
    osc_header_done: bool,
    osc_header_overflow: bool,
    osc_payload: String,
    osc_bytes: usize,
    osc_truncated: bool,
    string_length: usize,
    string_truncated: bool,
    max_osc_bytes: usize,
    scratch: Vec<char>,
}

impl Default for Parser {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_OSC_BYTES)
    }
}

impl Parser {
    /// 以指定 OSC 载荷上限创建解析器。
    pub(crate) fn new(max_osc_bytes: usize) -> Self {
        Self {
            state: State::Ground,
            decoder: Utf8Decoder::new(),
            params: [0; MAX_CSI_PARAMS],
            param_count: 0,
            has_current: false,
            current: 0,
            csi_prefix: CsiPrefix::None,
            csi_intermediates: Vec::with_capacity(MAX_CSI_INTERMEDIATES),
            csi_chars: 0,
            csi_truncated: false,
            csi_started: false,
            esc_intermediates: Vec::with_capacity(MAX_ESC_INTERMEDIATES),
            osc_number: None,
            osc_header_done: false,
            osc_header_overflow: false,
            osc_payload: String::new(),
            osc_bytes: 0,
            osc_truncated: false,
            string_length: 0,
            string_truncated: false,
            max_osc_bytes: max_osc_bytes.max(16),
            scratch: Vec::with_capacity(4),
        }
    }

    /// 输入字节。跨多次调用的 UTF-8 和转义序列会保持状态。
    pub(crate) fn feed<S: Sink>(&mut self, bytes: &[u8], sink: &mut S) {
        for &byte in bytes {
            self.scratch.clear();
            self.decoder.push(byte, &mut self.scratch);
            let count = self.scratch.len();
            for index in 0..count {
                let ch = self.scratch[index];
                self.dispatch(ch, sink);
            }
        }
    }

    /// 输入结束。未完成编码产生替换字符，未完成控制序列被安全丢弃。
    pub(crate) fn finish<S: Sink>(&mut self, sink: &mut S) {
        self.scratch.clear();
        self.decoder.finish(&mut self.scratch);
        let count = self.scratch.len();
        for index in 0..count {
            let ch = self.scratch[index];
            self.dispatch(ch, sink);
        }
        match self.state {
            State::String(kind) | State::StringEscape(kind) => {
                sink.string_discarded(kind, self.string_length, true);
            }
            State::Osc | State::OscEscape => {
                sink.string_discarded(StringKind::Osc, self.osc_bytes, true);
            }
            _ => {}
        }
        self.reset_state();
    }

    fn dispatch<S: Sink>(&mut self, ch: char, sink: &mut S) {
        match self.state {
            State::Ground => self.ground(ch, sink),
            State::Escape => self.escape(ch, sink),
            State::EscapeIntermediate => self.escape_intermediate(ch, sink),
            State::Csi => self.csi(ch, sink),
            State::CsiIntermediate => self.csi_intermediate(ch, sink),
            State::Osc => self.osc(ch, sink),
            State::OscEscape => self.osc_escape(ch, sink),
            State::String(kind) => self.string(ch, sink, kind),
            State::StringEscape(kind) => self.string_escape(ch, sink, kind),
        }
    }

    fn ground<S: Sink>(&mut self, ch: char, sink: &mut S) {
        let code = ch as u32;
        match ch {
            '\u{1b}' => {
                self.state = State::Escape;
                self.esc_intermediates.clear();
            }
            '\u{18}' | '\u{1a}' => {}
            _ if code < 0x20 || code == 0x7f => sink.control(code as u8),
            '\u{84}' => sink.control(0x0a),
            '\u{85}' => {
                sink.control(0x0d);
                sink.control(0x0a);
            }
            '\u{88}' => {}
            '\u{8d}' => sink.control(0x0a),
            '\u{9b}' => self.begin_csi(),
            '\u{9d}' => self.begin_osc(),
            '\u{90}' => self.begin_string(StringKind::Dcs),
            '\u{98}' => self.begin_string(StringKind::Sos),
            '\u{9e}' => self.begin_string(StringKind::Pm),
            '\u{9f}' => self.begin_string(StringKind::Apc),
            _ if (0x80..=0x9f).contains(&code) => {}
            _ => sink.print(ch),
        }
    }

    fn escape<S: Sink>(&mut self, ch: char, sink: &mut S) {
        let code = ch as u32;
        match ch {
            '[' => self.begin_csi(),
            ']' => self.begin_osc(),
            'P' => self.begin_string(StringKind::Dcs),
            'X' => self.begin_string(StringKind::Sos),
            '^' => self.begin_string(StringKind::Pm),
            '_' => self.begin_string(StringKind::Apc),
            '\\' => self.reset_state(),
            '\u{18}' | '\u{1a}' => self.reset_state(),
            '\u{1b}' => {}
            _ if code < 0x20 || code == 0x7f => {}
            c if (0x20..=0x2f).contains(&code) => {
                self.esc_intermediates.clear();
                self.esc_intermediates.push(c as u8);
                self.state = State::EscapeIntermediate;
            }
            c if (0x30..=0x7e).contains(&code) => {
                let sequence = EscSequence {
                    intermediates: self.esc_intermediates.clone(),
                    final_byte: c,
                };
                sink.esc(&sequence);
                self.reset_state();
            }
            _ => {
                self.reset_state();
                self.ground(ch, sink);
            }
        }
    }

    fn escape_intermediate<S: Sink>(&mut self, ch: char, sink: &mut S) {
        let code = ch as u32;
        match ch {
            '\u{18}' | '\u{1a}' => self.reset_state(),
            '\u{1b}' => {
                self.reset_state();
                self.state = State::Escape;
            }
            _ if code < 0x20 || code == 0x7f => {}
            c if (0x20..=0x2f).contains(&code) => {
                if self.esc_intermediates.len() < MAX_ESC_INTERMEDIATES {
                    self.esc_intermediates.push(c as u8);
                }
            }
            c if (0x30..=0x7e).contains(&code) => {
                let sequence = EscSequence {
                    intermediates: self.esc_intermediates.clone(),
                    final_byte: c,
                };
                sink.esc(&sequence);
                self.reset_state();
            }
            _ => {
                self.reset_state();
                self.ground(ch, sink);
            }
        }
    }

    fn begin_csi(&mut self) {
        self.state = State::Csi;
        self.params = [0; MAX_CSI_PARAMS];
        self.param_count = 0;
        self.has_current = false;
        self.current = 0;
        self.csi_prefix = CsiPrefix::None;
        self.csi_intermediates.clear();
        self.csi_chars = 0;
        self.csi_truncated = false;
        self.csi_started = false;
    }

    fn csi<S: Sink>(&mut self, ch: char, sink: &mut S) {
        let code = ch as u32;
        self.bump_csi();
        match ch {
            '\u{18}' | '\u{1a}' => self.reset_state(),
            '\u{1b}' => {
                self.reset_state();
                self.state = State::Escape;
            }
            _ if code < 0x20 || code == 0x7f => {}
            '0'..='9' => {
                self.csi_started = true;
                self.has_current = true;
                let digit = code - u32::from(b'0');
                self.current = self.current.saturating_mul(10).saturating_add(digit);
                if self.current > u32::from(u16::MAX) {
                    self.csi_truncated = true;
                    self.current = u32::from(u16::MAX);
                }
            }
            ';' | ':' => {
                self.csi_started = true;
                self.finish_param();
            }
            '?' | '>' | '<' | '=' if !self.csi_started => {
                self.csi_started = true;
                self.csi_prefix = match ch {
                    '?' => CsiPrefix::Question,
                    '>' => CsiPrefix::Greater,
                    '<' => CsiPrefix::Less,
                    _ => CsiPrefix::Equal,
                };
            }
            c if (0x20..=0x2f).contains(&code) => {
                self.csi_started = true;
                if self.csi_intermediates.len() < MAX_CSI_INTERMEDIATES {
                    self.csi_intermediates.push(c as u8);
                } else {
                    self.csi_truncated = true;
                }
                self.state = State::CsiIntermediate;
            }
            c if (0x40..=0x7e).contains(&code) => {
                self.finish_csi(c, sink);
            }
            _ => self.reset_state(),
        }
    }

    fn csi_intermediate<S: Sink>(&mut self, ch: char, sink: &mut S) {
        let code = ch as u32;
        self.bump_csi();
        match ch {
            '\u{18}' | '\u{1a}' => self.reset_state(),
            '\u{1b}' => {
                self.reset_state();
                self.state = State::Escape;
            }
            _ if code < 0x20 || code == 0x7f => {}
            c if (0x20..=0x2f).contains(&code) => {
                if self.csi_intermediates.len() < MAX_CSI_INTERMEDIATES {
                    self.csi_intermediates.push(c as u8);
                } else {
                    self.csi_truncated = true;
                }
            }
            c if (0x30..=0x7e).contains(&code) => self.finish_csi(c, sink),
            _ => self.reset_state(),
        }
    }

    fn bump_csi(&mut self) {
        self.csi_chars = self.csi_chars.saturating_add(1);
        if self.csi_chars > MAX_CSI_CHARS {
            self.csi_truncated = true;
        }
    }

    fn finish_param(&mut self) {
        let value = if self.has_current {
            self.current.min(u32::from(u16::MAX)) as u16
        } else {
            0
        };
        self.has_current = false;
        self.current = 0;
        if self.param_count < MAX_CSI_PARAMS {
            self.params[self.param_count] = value;
            self.param_count += 1;
        } else {
            self.csi_truncated = true;
        }
    }

    fn finish_csi<S: Sink>(&mut self, final_byte: char, sink: &mut S) {
        if self.has_current || self.param_count > 0 {
            self.finish_param();
        }
        let mut params = Vec::with_capacity(self.param_count);
        params.extend_from_slice(&self.params[..self.param_count]);
        let sequence = CsiSequence {
            prefix: self.csi_prefix,
            params,
            intermediates: self.csi_intermediates.clone(),
            final_byte,
            truncated: self.csi_truncated,
        };
        sink.csi(&sequence);
        self.reset_state();
    }

    fn begin_osc(&mut self) {
        self.state = State::Osc;
        self.osc_number = None;
        self.osc_header_done = false;
        self.osc_header_overflow = false;
        self.osc_payload.clear();
        self.osc_bytes = 0;
        self.osc_truncated = false;
    }

    fn osc<S: Sink>(&mut self, ch: char, sink: &mut S) {
        match ch {
            '\u{07}' => {
                self.finish_osc(sink);
            }
            '\u{1b}' => self.state = State::OscEscape,
            '\u{18}' | '\u{1a}' => {
                let length = self.osc_bytes;
                let truncated = self.osc_truncated;
                self.reset_state();
                sink.string_discarded(StringKind::Osc, length, truncated);
            }
            c if (c as u32) < 0x20 || c == '\u{7f}' => {}
            c if (0x80..=0x9f).contains(&(c as u32)) => {}
            c => self.osc_push(c),
        }
    }

    fn osc_push(&mut self, ch: char) {
        if !self.osc_header_done {
            if ch.is_ascii_digit() {
                let digit = u16::from(ch as u8 - b'0');
                let next = self
                    .osc_number
                    .unwrap_or(0)
                    .checked_mul(10)
                    .and_then(|value| value.checked_add(digit));
                match next {
                    Some(value) => self.osc_number = Some(value),
                    None => {
                        self.osc_header_overflow = true;
                        self.osc_number = None;
                    }
                }
                return;
            }
            if ch == ';' {
                self.osc_header_done = true;
                if self.osc_header_overflow {
                    self.osc_number = None;
                }
                self.osc_header_overflow = false;
                return;
            }
            self.osc_header_done = true;
            self.osc_number = None;
            self.osc_push_payload(ch);
            return;
        }
        self.osc_push_payload(ch);
    }

    fn osc_push_payload(&mut self, ch: char) {
        if self.osc_bytes + ch.len_utf8() > self.max_osc_bytes {
            self.osc_truncated = true;
            return;
        }
        self.osc_payload.push(ch);
        self.osc_bytes += ch.len_utf8();
    }

    fn finish_osc<S: Sink>(&mut self, sink: &mut S) {
        let sequence = OscSequence {
            number: self.osc_number,
            payload: self.osc_payload.clone(),
            truncated: self.osc_truncated,
        };
        sink.osc(&sequence);
        self.reset_state();
    }

    fn osc_escape<S: Sink>(&mut self, ch: char, sink: &mut S) {
        if ch == '\\' {
            self.finish_osc(sink);
            return;
        }
        let length = self.osc_bytes;
        let truncated = self.osc_truncated;
        self.reset_state();
        sink.string_discarded(StringKind::Osc, length, truncated);
        self.state = State::Escape;
        self.escape(ch, sink);
    }

    fn begin_string(&mut self, kind: StringKind) {
        self.state = State::String(kind);
        self.string_length = 0;
        self.string_truncated = false;
    }

    fn string<S: Sink>(&mut self, ch: char, sink: &mut S, kind: StringKind) {
        match ch {
            '\u{1b}' => self.state = State::StringEscape(kind),
            '\u{18}' | '\u{1a}' => {
                let length = self.string_length;
                let truncated = self.string_truncated;
                self.reset_state();
                sink.string_discarded(kind, length, truncated);
            }
            '\u{07}' => {}
            c if (c as u32) < 0x20 || c == '\u{7f}' => {}
            c => {
                self.string_length = self.string_length.saturating_add(c.len_utf8());
                if self.string_length > MAX_STRING_BYTES {
                    self.string_truncated = true;
                }
            }
        }
    }

    fn string_escape<S: Sink>(&mut self, ch: char, sink: &mut S, kind: StringKind) {
        if ch == '\\' {
            let length = self.string_length;
            let truncated = self.string_truncated;
            self.reset_state();
            sink.string_discarded(kind, length, truncated);
            return;
        }
        let length = self.string_length;
        let truncated = self.string_truncated;
        self.reset_state();
        sink.string_discarded(kind, length, truncated);
        self.state = State::Escape;
        self.escape(ch, sink);
    }

    fn reset_state(&mut self) {
        self.state = State::Ground;
        self.esc_intermediates.clear();
        self.csi_intermediates.clear();
        self.osc_payload.clear();
        self.osc_bytes = 0;
        self.osc_truncated = false;
        self.osc_header_done = false;
        self.osc_number = None;
        self.string_length = 0;
        self.string_truncated = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Default)]
    struct Recorder {
        printed: String,
        controls: Vec<u8>,
        csi: Vec<CsiSequence>,
        esc: Vec<EscSequence>,
        osc: Vec<OscSequence>,
        discarded: Vec<(StringKind, usize, bool)>,
    }

    impl Sink for Recorder {
        fn print(&mut self, ch: char) {
            self.printed.push(ch);
        }

        fn control(&mut self, byte: u8) {
            self.controls.push(byte);
        }

        fn csi(&mut self, sequence: &CsiSequence) {
            self.csi.push(sequence.clone());
        }

        fn esc(&mut self, sequence: &EscSequence) {
            self.esc.push(sequence.clone());
        }

        fn osc(&mut self, sequence: &OscSequence) {
            self.osc.push(sequence.clone());
        }

        fn string_discarded(&mut self, kind: StringKind, length: usize, truncated: bool) {
            self.discarded.push((kind, length, truncated));
        }
    }

    #[test]
    fn split_utf8_is_incremental() {
        let bytes = "你a\u{0301}".as_bytes();
        for split in 1..bytes.len() {
            let mut parser = Parser::default();
            let mut recorder = Recorder::default();
            parser.feed(&bytes[..split], &mut recorder);
            parser.feed(&bytes[split..], &mut recorder);
            assert_eq!(recorder.printed, "你a\u{0301}");
        }
    }

    #[test]
    fn invalid_and_truncated_utf8_recovers() {
        let mut parser = Parser::default();
        let mut recorder = Recorder::default();
        parser.feed(&[0xff, b'a', 0xe4, 0xbd], &mut recorder);
        assert_eq!(recorder.printed, "\u{fffd}a");
        parser.finish(&mut recorder);
        assert_eq!(recorder.printed, "\u{fffd}a\u{fffd}");
    }

    #[test]
    fn split_csi_and_private_modes() {
        let mut parser = Parser::default();
        let mut recorder = Recorder::default();
        parser.feed(b"\x1b[?20", &mut recorder);
        assert!(recorder.csi.is_empty());
        parser.feed(b"04h", &mut recorder);
        assert_eq!(recorder.csi.len(), 1);
        assert_eq!(recorder.csi[0].prefix, CsiPrefix::Question);
        assert_eq!(recorder.csi[0].params, vec![2004]);
        assert_eq!(recorder.csi[0].final_byte, 'h');
    }

    #[test]
    fn csi_parameter_and_length_bounds() {
        let mut parser = Parser::default();
        let mut recorder = Recorder::default();
        let mut input = String::from("\x1b[");
        for _ in 0..64 {
            input.push_str("1;");
        }
        input.push('m');
        parser.feed(input.as_bytes(), &mut recorder);
        assert_eq!(recorder.csi.len(), 1);
        assert!(recorder.csi[0].truncated);

        let mut long = String::from("\x1b[");
        long.push_str(&"9".repeat(MAX_CSI_CHARS + 10));
        long.push('m');
        parser.feed(long.as_bytes(), &mut recorder);
        assert!(recorder.csi[1].truncated);
    }

    #[test]
    fn osc_bounds_and_abort() {
        let mut parser = Parser::new(32);
        let mut recorder = Recorder::default();
        parser.feed(b"\x1b]0;title\x07", &mut recorder);
        assert_eq!(recorder.osc.len(), 1);
        assert_eq!(recorder.osc[0].number, Some(0));
        assert_eq!(recorder.osc[0].payload, "title");

        let mut long = String::from("\x1b]0;");
        long.push_str(&"x".repeat(100));
        long.push('\x07');
        parser.feed(long.as_bytes(), &mut recorder);
        assert!(recorder.osc[1].truncated);
        assert!(recorder.osc[1].payload.len() <= 32);

        parser.feed(b"\x1b]52;c;abc\x1bX", &mut recorder);
        assert_eq!(recorder.discarded.len(), 1);
        assert_eq!(recorder.discarded[0].0, StringKind::Osc);
    }

    #[test]
    fn dcs_is_counted_but_discarded() {
        let mut parser = Parser::default();
        let mut recorder = Recorder::default();
        let mut input = String::from("\x1bPq");
        input.push_str(&"#".repeat(MAX_STRING_BYTES + 20));
        input.push_str("\x1b\\\x1b[2J");
        parser.feed(input.as_bytes(), &mut recorder);
        assert_eq!(recorder.discarded.len(), 1);
        assert_eq!(recorder.discarded[0].0, StringKind::Dcs);
        assert!(recorder.discarded[0].2);
        assert_eq!(recorder.csi.len(), 1);
        assert_eq!(recorder.csi[0].final_byte, 'J');
    }

    #[test]
    fn sos_pm_and_apc_are_discarded() {
        let mut parser = Parser::default();
        let mut recorder = Recorder::default();
        parser.feed(b"\x1bXsos\x1b\\\x1b^pm\x1b\\\x1b_apc\x1b\\", &mut recorder);
        assert!(recorder.printed.is_empty());
        assert_eq!(recorder.discarded.len(), 3);
        assert_eq!(recorder.discarded[0].0, StringKind::Sos);
        assert_eq!(recorder.discarded[1].0, StringKind::Pm);
        assert_eq!(recorder.discarded[2].0, StringKind::Apc);
    }

    #[test]
    fn malformed_sequences_do_not_swallow_text() {
        let mut parser = Parser::default();
        let mut recorder = Recorder::default();
        parser.feed(
            b"\x1b[12;34Xhello\x1b]0;unterminated\x1b\\world",
            &mut recorder,
        );
        assert_eq!(recorder.printed, "helloworld");
        assert_eq!(recorder.csi.len(), 1);
        assert_eq!(recorder.csi[0].final_byte, 'X');
        assert_eq!(recorder.osc.len(), 1);
        assert_eq!(recorder.osc[0].payload, "unterminated");
    }
}
