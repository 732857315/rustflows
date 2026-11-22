//! 键盘输入 → 终端字节序列（xterm 约定）。

use rf_plugin::{Key, KeyInput, Modifiers};

/// xterm 修饰键参数：1 + Shift + 2·Alt + 4·Ctrl（Command 按 Alt 处理）。
fn modifier_param(m: Modifiers) -> u8 {
    1 + u8::from(m.shift) + 2 * u8::from(m.alt || m.meta) + 4 * u8::from(m.ctrl)
}

fn has_mods(m: Modifiers) -> bool {
    m.shift || m.alt || m.ctrl || m.meta
}

/// 光标类按键（方向、Home、End）。
fn cursor_key(final_byte: char, mods: Modifiers, application: bool) -> Vec<u8> {
    if has_mods(mods) {
        format!("\x1b[1;{}{final_byte}", modifier_param(mods)).into_bytes()
    } else if application {
        format!("\x1bO{final_byte}").into_bytes()
    } else {
        format!("\x1b[{final_byte}").into_bytes()
    }
}

/// `CSI n ~` 类按键。
fn tilde_key(n: u8, mods: Modifiers) -> Vec<u8> {
    if has_mods(mods) {
        format!("\x1b[{n};{}~", modifier_param(mods)).into_bytes()
    } else {
        format!("\x1b[{n}~").into_bytes()
    }
}

fn ctrl_char(c: char) -> Option<u8> {
    match c.to_ascii_lowercase() {
        c @ 'a'..='z' => Some(c as u8 - b'a' + 1),
        '@' | ' ' | '2' => Some(0),
        '[' | '3' => Some(0x1b),
        '\\' | '4' => Some(0x1c),
        ']' | '5' => Some(0x1d),
        '^' | '6' => Some(0x1e),
        '_' | '-' | '7' => Some(0x1f),
        '?' | '8' => Some(0x7f),
        _ => None,
    }
}

/// 编码一次输入。`application_cursor` 为终端的 DECCKM 模式。
pub(crate) fn encode(input: &KeyInput, application_cursor: bool) -> Vec<u8> {
    let (key, mods) = match input {
        KeyInput::Text(text) => return text.as_bytes().to_vec(),
        KeyInput::Key { key, mods } => (*key, *mods),
    };
    let alt_prefix = |mut bytes: Vec<u8>| {
        if mods.alt {
            bytes.insert(0, 0x1b);
        }
        bytes
    };
    match key {
        Key::Enter => alt_prefix(vec![b'\r']),
        Key::Backspace => alt_prefix(vec![if mods.ctrl { 0x08 } else { 0x7f }]),
        Key::Tab if mods.shift => b"\x1b[Z".to_vec(),
        Key::Tab => vec![b'\t'],
        Key::Escape => vec![0x1b],
        Key::Up => cursor_key('A', mods, application_cursor),
        Key::Down => cursor_key('B', mods, application_cursor),
        Key::Right => cursor_key('C', mods, application_cursor),
        Key::Left => cursor_key('D', mods, application_cursor),
        Key::Home => cursor_key('H', mods, application_cursor),
        Key::End => cursor_key('F', mods, application_cursor),
        Key::Insert => tilde_key(2, mods),
        Key::Delete => tilde_key(3, mods),
        Key::PageUp => tilde_key(5, mods),
        Key::PageDown => tilde_key(6, mods),
        Key::F(n @ 1..=4) => {
            let final_byte = (b'P' + n - 1) as char;
            if has_mods(mods) {
                format!("\x1b[1;{}{final_byte}", modifier_param(mods)).into_bytes()
            } else {
                format!("\x1bO{final_byte}").into_bytes()
            }
        }
        Key::F(n @ 5..=12) => {
            let code = [15, 17, 18, 19, 20, 21, 23, 24][usize::from(n - 5)];
            tilde_key(code, mods)
        }
        Key::F(_) => Vec::new(),
        Key::Char(c) => {
            if mods.ctrl {
                ctrl_char(c)
                    .map(|b| alt_prefix(vec![b]))
                    .unwrap_or_default()
            } else {
                let mut buf = [0u8; 4];
                alt_prefix(c.encode_utf8(&mut buf).as_bytes().to_vec())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(key: Key) -> KeyInput {
        KeyInput::Key {
            key,
            mods: Modifiers::default(),
        }
    }

    fn with(key: Key, mods: Modifiers) -> KeyInput {
        KeyInput::Key { key, mods }
    }

    const CTRL: Modifiers = Modifiers {
        ctrl: true,
        alt: false,
        shift: false,
        meta: false,
    };

    #[test]
    fn common_keys() {
        assert_eq!(
            encode(&KeyInput::Text("你好".into()), false),
            "你好".as_bytes()
        );
        assert_eq!(encode(&key(Key::Enter), false), b"\r");
        assert_eq!(encode(&key(Key::Backspace), false), [0x7f]);
        assert_eq!(encode(&key(Key::Up), false), b"\x1b[A");
        assert_eq!(encode(&key(Key::Up), true), b"\x1bOA");
        assert_eq!(encode(&key(Key::Delete), false), b"\x1b[3~");
        assert_eq!(encode(&key(Key::F(1)), false), b"\x1bOP");
        assert_eq!(encode(&key(Key::F(12)), false), b"\x1b[24~");
    }

    #[test]
    fn control_combinations() {
        assert_eq!(encode(&with(Key::Char('c'), CTRL), false), [0x03]);
        assert_eq!(encode(&with(Key::Char('D'), CTRL), false), [0x04]);
        assert_eq!(encode(&with(Key::Char('['), CTRL), false), [0x1b]);
        assert_eq!(encode(&with(Key::Right, CTRL), false), b"\x1b[1;5C");
        let alt = Modifiers {
            alt: true,
            ..Modifiers::default()
        };
        assert_eq!(encode(&with(Key::Char('b'), alt), false), b"\x1bb");
    }
}
