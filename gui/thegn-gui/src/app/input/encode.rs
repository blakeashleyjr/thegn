//! A key press → the bytes for a PTY program, through the shared encoder.
//!
//! `thegn_term::input::encode_key_event` knows the program's modes
//! (application cursor and keypad, modifyOtherKeys / CSI-u, and the kitty
//! keyboard protocol when the program pushed flags). This wrapper adds only
//! what a text-producing keyboard needs on top: committed text for keys that
//! have no key (compose results, IME), and the two legacy Ctrl+symbol bytes
//! xterm sends that the shared encoder leaves to CSI-u.

use thegn_term::input::{Key, KeyEvent, KeyEventKind, Mods, TermModes, encode_key_event};

use crate::app::KeyInput;

/// The bytes for `k` under `modes`; `None` when the key has no byte form
/// (a dead key's own press, an unmapped named key).
pub fn pty_bytes(k: &KeyInput, modes: &TermModes) -> Option<Vec<u8>> {
    let text = k.text.as_deref().filter(|t| !t.is_empty());
    let Some(key) = k.key else {
        // Compose results and IME text have no single key: type them.
        let typed: String = text?.chars().filter(|c| !c.is_control()).collect();
        return (!typed.is_empty()).then(|| typed.into_bytes());
    };
    // xterm: Ctrl+/ and Ctrl+- are US (0x1f) — readline's undo. The shared
    // encoder (byte-identical to the TUI host) sends CSI-u for them, so map
    // them here in legacy mode; a kitty program gets the kitty form below.
    if modes.kitty.is_empty()
        && k.mods.contains(Mods::CTRL)
        && !k.mods.contains(Mods::SUPER)
        && matches!(key, Key::Char('/' | '-'))
    {
        let mut out = Vec::with_capacity(2);
        if k.mods.contains(Mods::ALT) {
            out.push(0x1b);
        }
        out.push(0x1f);
        return Some(out);
    }
    let typed = !k.mods.contains(Mods::CTRL)
        && !k.mods.contains(Mods::ALT)
        && !k.mods.contains(Mods::SUPER);
    let ev = KeyEvent {
        key,
        mods: k.mods,
        kind: KeyEventKind::Press,
        text: if typed { text } else { None },
        shifted_key: None,
        base_layout_key: None,
    };
    encode_key_event(&ev, modes)
        .or_else(|| typed.then(|| text.map(|t| t.as_bytes().to_vec())).flatten())
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_term::input::KeypadKey;
    use thegn_term::modes::KittyFlags;

    fn k(key: Key, mods: Mods) -> KeyInput {
        let text = match key {
            Key::Char(c) if !mods.contains(Mods::CTRL) => Some(c.to_string()),
            _ => None,
        };
        KeyInput {
            key: Some(key),
            text,
            mods,
        }
    }

    fn legacy() -> TermModes {
        TermModes::default()
    }

    fn app_cursor() -> TermModes {
        TermModes {
            app_cursor: true,
            ..legacy()
        }
    }

    fn app_keypad() -> TermModes {
        TermModes {
            app_keypad: true,
            ..legacy()
        }
    }

    fn bytes(key: Key, mods: Mods, modes: &TermModes) -> Option<Vec<u8>> {
        pty_bytes(&k(key, mods), modes)
    }

    const C: Mods = Mods::CTRL;
    const A: Mods = Mods::ALT;
    const S: Mods = Mods::SHIFT;
    const N: Mods = Mods::NONE;

    #[test]
    fn ctrl_letters_are_c0_bytes() {
        for (c, want) in [
            ('a', 0x01u8),
            ('c', 0x03),
            ('d', 0x04),
            ('l', 0x0c),
            ('z', 0x1a),
            ('A', 0x01),
            ('Z', 0x1a),
        ] {
            assert_eq!(
                bytes(Key::Char(c), C, &legacy()),
                Some(vec![want]),
                "Ctrl+{c}"
            );
        }
        // Ctrl+Shift+letter is the same byte (the layout already shifted the glyph).
        assert_eq!(bytes(Key::Char('A'), C | S, &legacy()), Some(vec![0x01]));
        // Ctrl+Alt+letter is ESC-prefixed.
        assert_eq!(
            bytes(Key::Char('a'), C | A, &legacy()),
            Some(vec![0x1b, 0x01])
        );
    }

    #[test]
    fn ctrl_symbols() {
        for (c, want) in [
            (' ', 0x00u8),
            ('@', 0x00),
            ('[', 0x1b),
            ('\\', 0x1c),
            (']', 0x1d),
            ('^', 0x1e),
            ('_', 0x1f),
            ('?', 0x7f),
        ] {
            assert_eq!(
                bytes(Key::Char(c), C, &legacy()),
                Some(vec![want]),
                "Ctrl+{c:?}"
            );
        }
        // Ctrl+/ and Ctrl+- are US, with Alt ESC-prefixed.
        assert_eq!(bytes(Key::Char('/'), C, &legacy()), Some(vec![0x1f]));
        assert_eq!(bytes(Key::Char('-'), C, &legacy()), Some(vec![0x1f]));
        assert_eq!(
            bytes(Key::Char('/'), C | A, &legacy()),
            Some(vec![0x1b, 0x1f])
        );
        // Ctrl+digit has no legacy byte (naive arithmetic would send XON): CSI-u.
        assert_eq!(
            bytes(Key::Char('1'), C, &legacy()),
            Some(b"\x1b[49;5u".to_vec())
        );
        assert_eq!(bytes(Key::Backspace, C, &legacy()), Some(vec![0x08]));
    }

    #[test]
    fn ctrl_slash_in_a_kitty_program_uses_the_kitty_form() {
        let kitty = TermModes {
            kitty: KittyFlags::DISAMBIGUATE,
            ..legacy()
        };
        let got = bytes(Key::Char('/'), C, &kitty).unwrap();
        assert_ne!(got, vec![0x1f]);
        assert_eq!(
            got.first(),
            Some(&0x1b),
            "an escape sequence, not a C0 byte: {got:?}"
        );
    }

    #[test]
    fn tab_and_enter_with_modifiers() {
        assert_eq!(bytes(Key::Tab, N, &legacy()), Some(b"\t".to_vec()));
        assert_eq!(bytes(Key::Tab, S, &legacy()), Some(b"\x1b[Z".to_vec()));
        assert_eq!(bytes(Key::Tab, C, &legacy()), Some(b"\x1b[9;5u".to_vec()));
        assert_eq!(bytes(Key::Enter, N, &legacy()), Some(b"\r".to_vec()));
        assert_eq!(bytes(Key::Enter, A, &legacy()), Some(b"\x1b\r".to_vec()));
        // Shift+Enter is plain Enter until the program opts into extended keys.
        assert_eq!(bytes(Key::Enter, S, &legacy()), Some(b"\r".to_vec()));
        let ext = TermModes {
            extended_keys: true,
            ..legacy()
        };
        assert_eq!(bytes(Key::Enter, S, &ext), Some(b"\x1b[13;2u".to_vec()));
        assert_eq!(
            bytes(Key::Backspace, A, &legacy()),
            Some(b"\x1b\x7f".to_vec())
        );
        assert_eq!(bytes(Key::Escape, N, &legacy()), Some(vec![0x1b]));
    }

    #[test]
    fn alt_letters_are_esc_prefixed() {
        assert_eq!(bytes(Key::Char('b'), A, &legacy()), Some(b"\x1bb".to_vec()));
        assert_eq!(bytes(Key::Char('f'), A, &legacy()), Some(b"\x1bf".to_vec()));
        assert_eq!(bytes(Key::Char('1'), A, &legacy()), Some(b"\x1b1".to_vec()));
    }

    #[test]
    fn arrows_follow_application_cursor_and_modifiers() {
        assert_eq!(bytes(Key::Up, N, &legacy()), Some(b"\x1b[A".to_vec()));
        assert_eq!(bytes(Key::Up, N, &app_cursor()), Some(b"\x1bOA".to_vec()));
        assert_eq!(bytes(Key::Home, N, &app_cursor()), Some(b"\x1bOH".to_vec()));
        assert_eq!(
            bytes(Key::Up, C, &app_cursor()),
            Some(b"\x1b[1;5A".to_vec()),
            "modifiers force CSI even in application mode"
        );
        assert_eq!(bytes(Key::Left, A, &legacy()), Some(b"\x1b[1;3D".to_vec()));
        assert_eq!(
            bytes(Key::Right, C | S, &legacy()),
            Some(b"\x1b[1;6C".to_vec())
        );
        assert_eq!(bytes(Key::Delete, N, &legacy()), Some(b"\x1b[3~".to_vec()));
        assert_eq!(
            bytes(Key::PageUp, C, &legacy()),
            Some(b"\x1b[5;5~".to_vec())
        );
    }

    #[test]
    fn keypad_with_numlock_on_follows_application_keypad_mode() {
        let key = |kp, mods, modes: &TermModes| bytes(Key::Keypad(kp), mods, modes);
        // NumLock on, numeric mode: the digits and operators type.
        assert_eq!(key(KeypadKey::Digit(5), N, &legacy()), Some(b"5".to_vec()));
        assert_eq!(key(KeypadKey::Add, N, &legacy()), Some(b"+".to_vec()));
        assert_eq!(key(KeypadKey::Enter, N, &legacy()), Some(b"\r".to_vec()));
        assert_eq!(key(KeypadKey::Decimal, N, &legacy()), Some(b".".to_vec()));
        // Application keypad mode: SS3 sequences.
        assert_eq!(
            key(KeypadKey::Digit(5), N, &app_keypad()),
            Some(b"\x1bOu".to_vec())
        );
        assert_eq!(
            key(KeypadKey::Digit(0), N, &app_keypad()),
            Some(b"\x1bOp".to_vec())
        );
        assert_eq!(
            key(KeypadKey::Enter, N, &app_keypad()),
            Some(b"\x1bOM".to_vec())
        );
        assert_eq!(
            key(KeypadKey::Add, N, &app_keypad()),
            Some(b"\x1bOk".to_vec())
        );
        // A modified keypad key types its main-block twin.
        assert_eq!(
            key(KeypadKey::Digit(5), S, &app_keypad()),
            Some(b"5".to_vec())
        );
    }

    #[test]
    fn keypad_with_numlock_off_is_navigation() {
        // The edge turns NumLock-off keypad keys into Home/End/arrows/…
        assert_eq!(bytes(Key::Home, N, &app_keypad()), Some(b"\x1b[H".to_vec()));
        assert_eq!(bytes(Key::Left, N, &app_keypad()), Some(b"\x1b[D".to_vec()));
        assert_eq!(
            bytes(Key::Insert, N, &app_keypad()),
            Some(b"\x1b[2~".to_vec())
        );
    }

    #[test]
    fn function_keys_with_modifiers() {
        assert_eq!(bytes(Key::F(1), N, &legacy()), Some(b"\x1bOP".to_vec()));
        assert_eq!(bytes(Key::F(4), N, &legacy()), Some(b"\x1bOS".to_vec()));
        assert_eq!(bytes(Key::F(1), S, &legacy()), Some(b"\x1b[1;2P".to_vec()));
        assert_eq!(bytes(Key::F(2), C, &legacy()), Some(b"\x1b[1;5Q".to_vec()));
        assert_eq!(bytes(Key::F(5), N, &legacy()), Some(b"\x1b[15~".to_vec()));
        assert_eq!(bytes(Key::F(5), C, &legacy()), Some(b"\x1b[15;5~".to_vec()));
        assert_eq!(
            bytes(Key::F(12), A, &legacy()),
            Some(b"\x1b[24;3~".to_vec())
        );
        assert_eq!(
            bytes(Key::F(9), C | S, &legacy()),
            Some(b"\x1b[20;6~".to_vec())
        );
        assert_eq!(bytes(Key::F(13), N, &legacy()), None);
    }

    #[test]
    fn layout_text_is_typed_verbatim() {
        // Shifted and AltGr characters arrive as the glyph the layout made.
        for (c, want) in [
            ('A', "A"),
            ('!', "!"),
            ('@', "@"),
            ('é', "é"),
            ('ß', "ß"),
            ('€', "€"),
        ] {
            let ki = KeyInput {
                key: Some(Key::Char(c)),
                text: Some(c.to_string()),
                mods: N,
            };
            assert_eq!(
                pty_bytes(&ki, &legacy()),
                Some(want.as_bytes().to_vec()),
                "{c}"
            );
        }
    }

    #[test]
    fn dead_keys_and_compose_and_ime_text() {
        // A dead key's own press: nothing.
        assert_eq!(
            pty_bytes(
                &KeyInput {
                    key: None,
                    text: None,
                    mods: N
                },
                &legacy()
            ),
            None
        );
        // A compose sequence that yields several characters.
        assert_eq!(
            pty_bytes(
                &KeyInput {
                    key: None,
                    text: Some("ij".into()),
                    mods: N
                },
                &legacy()
            ),
            Some(b"ij".to_vec())
        );
        // CJK text from a key with no neutral key.
        assert_eq!(
            pty_bytes(
                &KeyInput {
                    key: None,
                    text: Some("日本".into()),
                    mods: N
                },
                &legacy()
            ),
            Some("日本".as_bytes().to_vec())
        );
        // Control characters in text are never typed.
        assert_eq!(
            pty_bytes(
                &KeyInput {
                    key: None,
                    text: Some("\u{1b}[31m".into()),
                    mods: N
                },
                &legacy()
            ),
            Some(b"[31m".to_vec())
        );
        assert_eq!(
            pty_bytes(
                &KeyInput {
                    key: None,
                    text: Some("\u{7}".into()),
                    mods: N
                },
                &legacy()
            ),
            None
        );
    }

    #[test]
    fn kitty_programs_get_kitty_encodings() {
        let kitty = TermModes {
            kitty: KittyFlags::DISAMBIGUATE,
            ..legacy()
        };
        // Escape is disambiguated, Alt+letter is CSI-u (not ESC b).
        let esc = bytes(Key::Escape, N, &kitty).unwrap();
        assert!(esc.starts_with(b"\x1b["), "{esc:?}");
        let alt_b = bytes(Key::Char('b'), A, &kitty).unwrap();
        assert!(
            alt_b.starts_with(b"\x1b[") && alt_b.ends_with(b"u"),
            "{alt_b:?}"
        );
        // Plain text still types.
        assert_eq!(bytes(Key::Char('b'), N, &kitty), Some(b"b".to_vec()));
    }
}
