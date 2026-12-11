//! # VT / ANSI Input Byte Sequence Encoding
//!
//! Translates crossterm [`KeyEvent`]s into ANSI VT/xterm input byte sequences for transmission over remote
//! pseudo-terminal (PTY) connections.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Converts a crossterm [`KeyEvent`] to its corresponding ANSI VT byte sequence,
/// including standard xterm modifier parameters.
pub fn key_event_to_bytes(key: &KeyEvent) -> Option<Vec<u8>> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    let mod_code = 1 + if shift { 1 } else { 0 } + if alt { 2 } else { 0 } + if ctrl { 4 } else { 0 };

    match key.code {
        KeyCode::Char(c) => {
            if ctrl {
                let byte = match c {
                    'a'..='z' => (c as u8 - b'a') + 1,
                    'A'..='Z' => (c as u8 - b'A') + 1,
                    ' ' | '@' | '2' => 0x00,
                    '[' | '3' => 0x1b,
                    '\\' | '4' => 0x1c,
                    ']' | '5' => 0x1d,
                    '^' | '6' => 0x1e,
                    '_' | '/' | '7' => 0x1f,
                    '?' | '8' => 0x7f,
                    _ => return None,
                };
                if alt { Some(vec![0x1b, byte]) } else { Some(vec![byte]) }
            } else if alt {
                let mut v = vec![0x1b];
                let mut buf = [0u8; 4];
                v.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                Some(v)
            } else {
                let mut buf = [0u8; 4];
                Some(c.encode_utf8(&mut buf).as_bytes().to_vec())
            }
        }
        KeyCode::Enter => {
            if alt {
                Some(vec![0x1b, b'\r'])
            } else {
                Some(vec![b'\r'])
            }
        }
        KeyCode::Backspace => {
            if alt {
                Some(vec![0x1b, 0x7f])
            } else {
                Some(vec![0x7f])
            }
        }
        KeyCode::Tab => {
            if shift {
                Some(vec![0x1b, b'[', b'Z'])
            } else if alt {
                Some(vec![0x1b, b'\t'])
            } else {
                Some(vec![b'\t'])
            }
        }
        KeyCode::BackTab => Some(vec![0x1b, b'[', b'Z']),
        KeyCode::Esc => Some(vec![0x1b]),
        KeyCode::Up => {
            if mod_code > 1 {
                Some(format!("\x1b[1;{mod_code}A").into_bytes())
            } else {
                Some(vec![0x1b, b'[', b'A'])
            }
        }
        KeyCode::Down => {
            if mod_code > 1 {
                Some(format!("\x1b[1;{mod_code}B").into_bytes())
            } else {
                Some(vec![0x1b, b'[', b'B'])
            }
        }
        KeyCode::Right => {
            if mod_code > 1 {
                Some(format!("\x1b[1;{mod_code}C").into_bytes())
            } else {
                Some(vec![0x1b, b'[', b'C'])
            }
        }
        KeyCode::Left => {
            if mod_code > 1 {
                Some(format!("\x1b[1;{mod_code}D").into_bytes())
            } else {
                Some(vec![0x1b, b'[', b'D'])
            }
        }
        KeyCode::Home => {
            if mod_code > 1 {
                Some(format!("\x1b[1;{mod_code}H").into_bytes())
            } else {
                Some(vec![0x1b, b'[', b'H'])
            }
        }
        KeyCode::End => {
            if mod_code > 1 {
                Some(format!("\x1b[1;{mod_code}F").into_bytes())
            } else {
                Some(vec![0x1b, b'[', b'F'])
            }
        }
        KeyCode::PageUp => {
            if mod_code > 1 {
                Some(format!("\x1b[5;{mod_code}~").into_bytes())
            } else {
                Some(vec![0x1b, b'[', b'5', b'~'])
            }
        }
        KeyCode::PageDown => {
            if mod_code > 1 {
                Some(format!("\x1b[6;{mod_code}~").into_bytes())
            } else {
                Some(vec![0x1b, b'[', b'6', b'~'])
            }
        }
        KeyCode::Delete => {
            if mod_code > 1 {
                Some(format!("\x1b[3;{mod_code}~").into_bytes())
            } else {
                Some(vec![0x1b, b'[', b'3', b'~'])
            }
        }
        KeyCode::Insert => {
            if mod_code > 1 {
                Some(format!("\x1b[2;{mod_code}~").into_bytes())
            } else {
                Some(vec![0x1b, b'[', b'2', b'~'])
            }
        }
        KeyCode::Null => {
            if alt {
                Some(vec![0x1b, 0x00])
            } else {
                Some(vec![0x00])
            }
        }
        KeyCode::F(n) => match n {
            1..=4 => {
                let char_suffix = match n {
                    1 => b'P',
                    2 => b'Q',
                    3 => b'R',
                    4 => b'S',
                    _ => return None,
                };
                if mod_code > 1 {
                    Some(format!("\x1b[1;{mod_code}{}", char_suffix as char).into_bytes())
                } else {
                    Some(vec![0x1b, b'O', char_suffix])
                }
            }
            5..=20 => {
                let base_num = match n {
                    5 => 15,
                    6 => 17,
                    7 => 18,
                    8 => 19,
                    9 => 20,
                    10 => 21,
                    11 => 23,
                    12 => 24,
                    13 => 25,
                    14 => 26,
                    15 => 28,
                    16 => 29,
                    17 => 31,
                    18 => 32,
                    19 => 33,
                    20 => 34,
                    _ => return None,
                };
                if mod_code > 1 {
                    Some(format!("\x1b[{base_num};{mod_code}~").into_bytes())
                } else {
                    Some(format!("\x1b[{base_num}~").into_bytes())
                }
            }
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_key_event_to_bytes_mappings() {
        // Regular character
        let key = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
        assert_eq!(key_event_to_bytes(&key), Some(vec![b'a']));

        // Ctrl+C
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(key_event_to_bytes(&ctrl_c), Some(vec![0x03]));

        // Ctrl+D
        let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert_eq!(key_event_to_bytes(&ctrl_d), Some(vec![0x04]));

        // Enter
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(key_event_to_bytes(&enter), Some(vec![b'\r']));

        // Plain arrows
        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(key_event_to_bytes(&up), Some(vec![0x1b, b'[', b'A']));
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(key_event_to_bytes(&down), Some(vec![0x1b, b'[', b'B']));

        // Modified arrows
        let ctrl_right = KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL);
        assert_eq!(key_event_to_bytes(&ctrl_right), Some(b"\x1b[1;5C".to_vec()));
        let alt_left = KeyEvent::new(KeyCode::Left, KeyModifiers::ALT);
        assert_eq!(key_event_to_bytes(&alt_left), Some(b"\x1b[1;3D".to_vec()));
        let shift_up = KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT);
        assert_eq!(key_event_to_bytes(&shift_up), Some(b"\x1b[1;2A".to_vec()));

        // Backspace
        let bs = KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE);
        assert_eq!(key_event_to_bytes(&bs), Some(vec![0x7f]));

        // Alt+x
        let alt_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT);
        assert_eq!(key_event_to_bytes(&alt_x), Some(vec![0x1b, b'x']));
    }

    #[test]
    fn test_key_event_to_bytes_f_keys_and_null() {
        // Unmodified F1-F4
        assert_eq!(
            key_event_to_bytes(&KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE)),
            Some(vec![0x1b, b'O', b'P'])
        );
        assert_eq!(
            key_event_to_bytes(&KeyEvent::new(KeyCode::F(4), KeyModifiers::NONE)),
            Some(vec![0x1b, b'O', b'S'])
        );

        // Modified F1-F4 (Shift = 2, Alt = 3, Ctrl = 5, Ctrl+Shift = 6)
        assert_eq!(
            key_event_to_bytes(&KeyEvent::new(KeyCode::F(1), KeyModifiers::SHIFT)),
            Some(b"\x1b[1;2P".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(&KeyEvent::new(KeyCode::F(2), KeyModifiers::ALT)),
            Some(b"\x1b[1;3Q".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(&KeyEvent::new(KeyCode::F(3), KeyModifiers::CONTROL)),
            Some(b"\x1b[1;5R".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(&KeyEvent::new(
                KeyCode::F(4),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )),
            Some(b"\x1b[1;6S".to_vec())
        );

        // KeyCode::Null (Ctrl+Space)
        assert_eq!(
            key_event_to_bytes(&KeyEvent::new(KeyCode::Null, KeyModifiers::NONE)),
            Some(vec![0x00])
        );
        assert_eq!(
            key_event_to_bytes(&KeyEvent::new(KeyCode::Null, KeyModifiers::ALT)),
            Some(vec![0x1b, 0x00])
        );
    }

    #[test]
    fn test_key_event_to_bytes_extended_chords() {
        // Plain enter vs alt+enter
        assert_eq!(
            key_event_to_bytes(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Some(vec![b'\r'])
        );
        assert_eq!(
            key_event_to_bytes(&KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)),
            Some(vec![0x1b, b'\r'])
        );

        // Plain backspace vs alt+backspace
        assert_eq!(
            key_event_to_bytes(&KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)),
            Some(vec![0x7f])
        );
        assert_eq!(
            key_event_to_bytes(&KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT)),
            Some(vec![0x1b, 0x7f])
        );

        // Plain tab vs alt+tab vs shift+tab / backtab vs ctrl+tab
        assert_eq!(
            key_event_to_bytes(&KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
            Some(vec![b'\t'])
        );
        assert_eq!(
            key_event_to_bytes(&KeyEvent::new(KeyCode::Tab, KeyModifiers::ALT)),
            Some(vec![0x1b, b'\t'])
        );
        assert_eq!(
            key_event_to_bytes(&KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT)),
            Some(vec![0x1b, b'[', b'Z'])
        );
        assert_eq!(
            key_event_to_bytes(&KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE)),
            Some(vec![0x1b, b'[', b'Z'])
        );
        assert_eq!(
            key_event_to_bytes(&KeyEvent::new(KeyCode::Tab, KeyModifiers::CONTROL)),
            Some(vec![b'\t'])
        );
    }

    #[test]
    fn test_key_event_to_bytes_unix_control_digit_and_slash_chords() {
        for (ch, expected) in [
            ('2', 0x00),
            ('3', 0x1b),
            ('4', 0x1c),
            ('5', 0x1d),
            ('6', 0x1e),
            ('7', 0x1f),
            ('/', 0x1f),
            ('8', 0x7f),
        ] {
            assert_eq!(
                key_event_to_bytes(&KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)),
                Some(vec![expected]),
                "Failed for Ctrl+{ch}"
            );
        }
    }

    #[test]
    fn test_key_event_to_bytes_extended_function_keys() {
        for (f_num, seq) in [
            (13, "\x1b[25~"),
            (14, "\x1b[26~"),
            (15, "\x1b[28~"),
            (16, "\x1b[29~"),
            (17, "\x1b[31~"),
            (18, "\x1b[32~"),
            (19, "\x1b[33~"),
            (20, "\x1b[34~"),
        ] {
            assert_eq!(
                key_event_to_bytes(&KeyEvent::new(KeyCode::F(f_num), KeyModifiers::NONE)),
                Some(seq.as_bytes().to_vec()),
                "Failed for F{f_num}"
            );
        }
        assert_eq!(
            key_event_to_bytes(&KeyEvent::new(KeyCode::F(13), KeyModifiers::SHIFT)),
            Some(b"\x1b[25;2~".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(&KeyEvent::new(KeyCode::F(21), KeyModifiers::NONE)),
            None
        );
    }
}
