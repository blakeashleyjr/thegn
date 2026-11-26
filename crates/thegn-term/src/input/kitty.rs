//! The kitty keyboard protocol's key encoding
//! (<https://sw.kovidgoyal.net/kitty/keyboard-protocol/>).
//!
//! Reached only when the program pushed kitty flags (`TermModes::kitty` is
//! non-empty); with none, `encode_key_event` stays on the legacy encoder and
//! its bytes are unchanged. What each flag does here:
//!
//! - **1 disambiguate** — Esc is `CSI 27 u`; a text key with any modifier
//!   other than Shift is `CSI <unshifted code> ; <mods> u`; arrows, Home/End,
//!   Insert/Delete, PageUp/Down and F1–F12 use `CSI 1 ; mods <final>` /
//!   `CSI <n> ; mods ~` (the `1;` and modifiers are dropped when unmodified);
//!   keypad keys get their own code points. Plain text, and Enter, Tab and
//!   Backspace *without* modifiers, keep their legacy bytes. DECCKM is
//!   ignored in this mode: the program asked for the unambiguous forms.
//! - **2 event types** — repeat is `:2`, release `:3` after the modifiers.
//!   Keys that send plain text (and unmodified Enter/Tab/Backspace) never
//!   report events unless flag 8 is also set.
//! - **4 alternate keys** — `code:shifted:base` from [`KeyEvent`]'s layout
//!   fields (the shifted key only when Shift is held).
//! - **8 all keys as escape codes** — text keys, Enter, Tab, Backspace too.
//!   Modifier-key events themselves are not reported: [`Key`] has no modifier
//!   keys, and lock modifiers are not tracked.
//! - **16 associated text** — escape-coded press/repeat events of text keys
//!   (only with flag 8, as in the spec) carry the text as code points.
//!
//! Deviations from the spec's own tables, kept so programs that already rely
//! on them keep working: modified Enter/Tab/Backspace (`Shift+Enter` is the
//! case Claude Code and friends use) are `CSI u` as kitty itself sends them,
//! except Shift+Tab, which stays the legacy `CSI Z`.

use super::{Key, KeyEvent, KeyEventKind, KeypadKey, Mods, TermModes, legacy_press};
use crate::modes::KittyFlags;

/// How a key is spelled once it is escape-coded.
#[derive(Clone, Copy)]
enum Form {
    /// `CSI <code> … u`.
    U(u32),
    /// `CSI <number> ; mods ~`.
    Tilde(u32),
    /// `CSI 1 ; mods <final>`.
    Letter(char),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    /// Sends text when unmodified.
    Text,
    /// Enter, Tab, Backspace: legacy control bytes when unmodified.
    Control,
    Escape,
    Functional,
    Keypad,
}

fn keypad_code(k: KeypadKey) -> Option<u32> {
    Some(match k {
        KeypadKey::Digit(d @ 0..=9) => 57399 + d as u32,
        KeypadKey::Digit(_) => return None,
        KeypadKey::Decimal => 57409,
        KeypadKey::Divide => 57410,
        KeypadKey::Multiply => 57411,
        KeypadKey::Subtract => 57412,
        KeypadKey::Add => 57413,
        KeypadKey::Enter => 57414,
        KeypadKey::Equals => 57415,
    })
}

/// The unshifted key a US-layout shifted symbol sits on. The protocol reports
/// the key, not the character; a toolkit that knows the layout should pass
/// `base_layout_key` instead, but Ctrl+Shift+symbol must still be right on the
/// layout nearly everyone shortcuts on.
fn us_unshift(c: char) -> Option<char> {
    const PAIRS: &str = "!1@2#3$4%5^6&7*8(9)0_-+={[}]|\\:;\"'<,>.?/~`";
    let mut it = PAIRS.chars();
    while let (Some(shifted), Some(base)) = (it.next(), it.next()) {
        if shifted == c {
            return Some(base);
        }
    }
    None
}

/// The protocol's key code for a text key: the lowercase / unshifted form.
fn text_code(c: char, mods: Mods) -> u32 {
    if c.is_uppercase() {
        let mut lower = c.to_lowercase();
        if let (Some(l), None) = (lower.next(), lower.next()) {
            return l as u32;
        }
    }
    if mods.contains(Mods::SHIFT) {
        return us_unshift(c).unwrap_or(c) as u32;
    }
    c as u32
}

fn classify(key: Key, mods: Mods) -> Option<(Class, Form)> {
    Some(match key {
        Key::Char(c) => (Class::Text, Form::U(text_code(c, mods))),
        Key::Enter => (Class::Control, Form::U(13)),
        Key::Tab => (Class::Control, Form::U(9)),
        Key::Backspace => (Class::Control, Form::U(127)),
        Key::Escape => (Class::Escape, Form::U(27)),
        Key::Up => (Class::Functional, Form::Letter('A')),
        Key::Down => (Class::Functional, Form::Letter('B')),
        Key::Right => (Class::Functional, Form::Letter('C')),
        Key::Left => (Class::Functional, Form::Letter('D')),
        Key::Home => (Class::Functional, Form::Letter('H')),
        Key::End => (Class::Functional, Form::Letter('F')),
        Key::Insert => (Class::Functional, Form::Tilde(2)),
        Key::Delete => (Class::Functional, Form::Tilde(3)),
        Key::PageUp => (Class::Functional, Form::Tilde(5)),
        Key::PageDown => (Class::Functional, Form::Tilde(6)),
        Key::F(1) => (Class::Functional, Form::Letter('P')),
        Key::F(2) => (Class::Functional, Form::Letter('Q')),
        // CSI R would collide with the cursor position report.
        Key::F(3) => (Class::Functional, Form::Tilde(13)),
        Key::F(4) => (Class::Functional, Form::Letter('S')),
        Key::F(n @ 5..=12) => (
            Class::Functional,
            Form::Tilde(match n {
                5 => 15,
                6 => 17,
                7 => 18,
                8 => 19,
                9 => 20,
                10 => 21,
                11 => 23,
                _ => 24,
            }),
        ),
        Key::F(_) => return None,
        Key::Keypad(k) => (Class::Keypad, Form::U(keypad_code(k)?)),
    })
}

/// Text the event reports under flag 16, when it reports any.
fn associated_text(ev: &KeyEvent<'_>) -> Option<String> {
    let text: String = match (ev.text, ev.key) {
        (Some(t), _) => t.to_owned(),
        (None, Key::Char(c))
            if !ev.mods.contains(Mods::CTRL)
                && !ev.mods.contains(Mods::ALT)
                && !ev.mods.contains(Mods::SUPER) =>
        {
            c.to_string()
        }
        _ => return None,
    };
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    (!text.is_empty()).then_some(text)
}

pub(super) fn encode(ev: &KeyEvent<'_>, modes: &TermModes) -> Option<Vec<u8>> {
    let flags = modes.kitty;
    let report_all = flags.contains(KittyFlags::REPORT_ALL_KEYS);
    let disambiguate = report_all || flags.contains(KittyFlags::DISAMBIGUATE);
    let events = flags.contains(KittyFlags::REPORT_EVENT_TYPES);
    // Without the event-types flag a repeat is a press and a release is silent.
    let kind = if events { ev.kind } else { KeyEventKind::Press };
    if !events && ev.kind == KeyEventKind::Release {
        return None;
    }
    let (class, form) = classify(ev.key, ev.mods)?;
    let bits = ev.mods.bits() & 0x0f;
    let escape_coded = match class {
        Class::Text => report_all || (disambiguate && ev.mods.without(Mods::SHIFT).bits() != 0),
        Class::Control => {
            report_all
                || (disambiguate
                    && !ev.mods.is_empty()
                    && !(ev.key == Key::Tab && ev.mods == Mods::SHIFT))
        }
        Class::Escape => disambiguate,
        Class::Functional => disambiguate || kind != KeyEventKind::Press,
        Class::Keypad => disambiguate,
    };
    if !escape_coded {
        // A key that stays legacy has no release form.
        return if kind == KeyEventKind::Release {
            None
        } else {
            legacy_press(ev.key, ev.mods, modes)
        };
    }

    let event = match kind {
        KeyEventKind::Press => 1,
        KeyEventKind::Repeat => 2,
        KeyEventKind::Release => 3,
    };
    let text = (flags.contains(KittyFlags::REPORT_ASSOCIATED_TEXT)
        && report_all
        && kind != KeyEventKind::Release
        && class == Class::Text)
        .then(|| associated_text(ev))
        .flatten();
    let mut out = String::from("\x1b[");
    let mods_field = |out: &mut String, force: bool| {
        if bits != 0 || kind != KeyEventKind::Press || force {
            out.push_str(&format!(";{}", 1 + bits));
            if kind != KeyEventKind::Press {
                out.push_str(&format!(":{event}"));
            }
        }
    };
    match form {
        Form::Letter(f) => {
            if bits != 0 || kind != KeyEventKind::Press {
                out.push('1');
                mods_field(&mut out, true);
            }
            out.push(f);
        }
        Form::Tilde(n) => {
            out.push_str(&n.to_string());
            mods_field(&mut out, false);
            out.push('~');
        }
        Form::U(code) => {
            out.push_str(&code.to_string());
            if flags.contains(KittyFlags::REPORT_ALTERNATE_KEYS) {
                let shifted = ev.shifted_key.filter(|_| ev.mods.contains(Mods::SHIFT));
                if shifted.is_some() || ev.base_layout_key.is_some() {
                    out.push(':');
                    if let Some(s) = shifted {
                        out.push_str(&(s as u32).to_string());
                    }
                    if let Some(b) = ev.base_layout_key {
                        out.push_str(&format!(":{}", b as u32));
                    }
                }
            }
            mods_field(&mut out, text.is_some());
            if let Some(t) = &text {
                out.push(';');
                let cps: Vec<String> = t.chars().map(|c| (c as u32).to_string()).collect();
                out.push_str(&cps.join(":"));
            }
            out.push('u');
        }
    }
    Some(out.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emulator::{AlacrittyEmulator, PaneEmulator};
    use crate::input::{TermModes, encode_key, encode_key_event};

    const NONE: Mods = Mods::NONE;
    const S: Mods = Mods::SHIFT;
    const A: Mods = Mods::ALT;
    const C: Mods = Mods::CTRL;

    fn modes(bits: u8) -> TermModes {
        TermModes {
            kitty: KittyFlags::from_bits(bits),
            ..TermModes::default()
        }
    }

    fn ev(key: Key, mods: Mods, kind: KeyEventKind) -> KeyEvent<'static> {
        KeyEvent {
            kind,
            ..KeyEvent::press(key, mods)
        }
    }

    fn enc(bits: u8, e: &KeyEvent<'_>) -> Option<String> {
        encode_key_event(e, &modes(bits)).map(|b| String::from_utf8(b).unwrap())
    }

    fn press(bits: u8, key: Key, mods: Mods) -> Option<String> {
        enc(bits, &KeyEvent::press(key, mods))
    }

    /// Flag 1 alone. Cases are the spec's encodings.
    #[test]
    fn disambiguate_table() {
        use Key::*;
        let cases: &[(Key, Mods, Option<&str>)] = &[
            // Esc and modified text keys: CSI u with the UNSHIFTED code.
            (Escape, NONE, Some("\x1b[27u")),
            (Char('c'), C, Some("\x1b[99;5u")),
            (Char('a'), A, Some("\x1b[97;3u")),
            (Char('A'), Mods::SHIFT | C, Some("\x1b[97;6u")),
            (Char('i'), Mods::SHIFT | C, Some("\x1b[105;6u")),
            (Char('!'), Mods::SHIFT | C, Some("\x1b[49;6u")),
            (Char(' '), C, Some("\x1b[32;5u")),
            (Char('x'), Mods::SUPER, Some("\x1b[120;9u")),
            // Plain and Shift-only text stays text.
            (Char('a'), NONE, Some("a")),
            (Char('A'), S, Some("A")),
            // Functional keys: `1;` and the modifier drop out when unmodified.
            (Up, NONE, Some("\x1b[A")),
            (Down, C, Some("\x1b[1;5B")),
            (Home, S, Some("\x1b[1;2H")),
            (End, NONE, Some("\x1b[F")),
            (F(1), NONE, Some("\x1b[P")),
            (F(2), A, Some("\x1b[1;3Q")),
            (F(3), NONE, Some("\x1b[13~")),
            (F(3), C, Some("\x1b[13;5~")),
            (F(4), NONE, Some("\x1b[S")),
            (F(5), NONE, Some("\x1b[15~")),
            (F(5), S, Some("\x1b[15;2~")),
            (F(12), NONE, Some("\x1b[24~")),
            (F(13), NONE, None),
            (Insert, NONE, Some("\x1b[2~")),
            (Delete, NONE, Some("\x1b[3~")),
            (PageUp, A, Some("\x1b[5;3~")),
            (PageDown, NONE, Some("\x1b[6~")),
            // Enter/Tab/Backspace keep their legacy bytes unmodified...
            (Enter, NONE, Some("\r")),
            (Tab, NONE, Some("\t")),
            (Backspace, NONE, Some("\x7f")),
            // ...and Shift+Tab stays CSI Z.
            (Tab, S, Some("\x1b[Z")),
            // Modified: CSI u (Shift+Enter is what apps key off).
            (Enter, S, Some("\x1b[13;2u")),
            (Tab, C, Some("\x1b[9;5u")),
            (Backspace, C, Some("\x1b[127;5u")),
            // Keypad keys get their own code points.
            (Keypad(KeypadKey::Digit(0)), NONE, Some("\x1b[57399u")),
            (Keypad(KeypadKey::Digit(5)), NONE, Some("\x1b[57404u")),
            (Keypad(KeypadKey::Decimal), NONE, Some("\x1b[57409u")),
            (Keypad(KeypadKey::Add), C, Some("\x1b[57413;5u")),
            (Keypad(KeypadKey::Enter), NONE, Some("\x1b[57414u")),
            (Keypad(KeypadKey::Equals), NONE, Some("\x1b[57415u")),
            (Keypad(KeypadKey::Digit(10)), NONE, None),
        ];
        for (key, mods, want) in cases {
            assert_eq!(
                press(1, *key, *mods).as_deref(),
                *want,
                "{key:?} + {mods:?}"
            );
        }
    }

    #[test]
    fn app_cursor_and_app_keypad_yield_to_the_unambiguous_forms() {
        let m = TermModes {
            app_cursor: true,
            app_keypad: true,
            kitty: KittyFlags::DISAMBIGUATE,
            ..TermModes::default()
        };
        assert_eq!(
            encode_key(Key::Up, NONE, &m).as_deref(),
            Some(&b"\x1b[A"[..])
        );
        assert_eq!(
            encode_key(Key::Keypad(KeypadKey::Digit(1)), NONE, &m).as_deref(),
            Some(&b"\x1b[57400u"[..])
        );
    }

    #[test]
    fn event_types_flag_reports_repeat_and_release() {
        use KeyEventKind::*;
        let f = 1 | 2;
        let cases: &[(Key, Mods, KeyEventKind, Option<&str>)] = &[
            (Key::Up, NONE, Release, Some("\x1b[1;1:3A")),
            (Key::Up, C, Repeat, Some("\x1b[1;5:2A")),
            (Key::Up, NONE, Press, Some("\x1b[A")),
            (Key::Delete, NONE, Release, Some("\x1b[3;1:3~")),
            (Key::Escape, NONE, Release, Some("\x1b[27;1:3u")),
            (Key::Char('a'), C, Release, Some("\x1b[97;5:3u")),
            (Key::Char('a'), C, Repeat, Some("\x1b[97;5:2u")),
            // Plain text and bare Enter/Tab/Backspace never report events.
            (Key::Char('a'), NONE, Release, None),
            (Key::Char('a'), NONE, Repeat, Some("a")),
            (Key::Enter, NONE, Release, None),
            (Key::Tab, NONE, Release, None),
            (Key::Backspace, NONE, Release, None),
        ];
        for (key, mods, kind, want) in cases {
            assert_eq!(
                enc(f, &ev(*key, *mods, *kind)).as_deref(),
                *want,
                "{key:?} {mods:?} {kind:?}"
            );
        }
        // Without flag 2 a release is silent and a repeat is a press.
        assert_eq!(enc(1, &ev(Key::Up, NONE, Release)), None);
        assert_eq!(
            enc(1, &ev(Key::Up, NONE, Repeat)).as_deref(),
            Some("\x1b[A")
        );
    }

    #[test]
    fn report_all_keys_escape_codes_everything() {
        use KeyEventKind::*;
        let f = 1 | 8;
        let cases: &[(Key, Mods, Option<&str>)] = &[
            (Key::Char('a'), NONE, Some("\x1b[97u")),
            (Key::Char('A'), S, Some("\x1b[97;2u")),
            (Key::Char('a'), C, Some("\x1b[97;5u")),
            (Key::Enter, NONE, Some("\x1b[13u")),
            (Key::Tab, NONE, Some("\x1b[9u")),
            (Key::Tab, S, Some("\x1b[9;2u")),
            (Key::Backspace, NONE, Some("\x1b[127u")),
        ];
        for (key, mods, want) in cases {
            assert_eq!(press(f, *key, *mods).as_deref(), *want, "{key:?} {mods:?}");
        }
        // With event types, Enter/Tab/Backspace and text keys report releases.
        let f = 1 | 2 | 8;
        assert_eq!(
            enc(f, &ev(Key::Enter, NONE, Release)).as_deref(),
            Some("\x1b[13;1:3u")
        );
        assert_eq!(
            enc(f, &ev(Key::Char('a'), NONE, Release)).as_deref(),
            Some("\x1b[97;1:3u")
        );
        assert_eq!(
            enc(f, &ev(Key::Char('a'), NONE, Repeat)).as_deref(),
            Some("\x1b[97;1:2u")
        );
    }

    #[test]
    fn associated_text_follows_the_spec_example() {
        let f = 1 | 8 | 16;
        // The spec: shift+a -> CSI 97 ; 2 ; 65 u.
        assert_eq!(
            press(f, Key::Char('A'), S).as_deref(),
            Some("\x1b[97;2;65u")
        );
        assert_eq!(
            press(f, Key::Char('a'), NONE).as_deref(),
            Some("\x1b[97;1;97u")
        );
        // Ctrl-modified keys produce no text; releases carry none.
        assert_eq!(press(f, Key::Char('a'), C).as_deref(), Some("\x1b[97;5u"));
        assert_eq!(
            enc(f | 2, &ev(Key::Char('a'), NONE, KeyEventKind::Release)).as_deref(),
            Some("\x1b[97;1:3u")
        );
        // Explicit multi-codepoint text (an IME commit), colon separated.
        let e = KeyEvent {
            text: Some("ab"),
            ..KeyEvent::press(Key::Char('a'), NONE)
        };
        assert_eq!(enc(f, &e).as_deref(), Some("\x1b[97;1;97:98u"));
        // Without flag 8 the text flag does nothing.
        assert_eq!(press(1 | 16, Key::Char('a'), NONE).as_deref(), Some("a"));
    }

    #[test]
    fn alternate_keys_report_shifted_and_base_layout() {
        let f = 1 | 4;
        // The spec: shifted `A`: CSI 97:65;2u (here under Ctrl so it is escape-coded).
        let e = KeyEvent {
            shifted_key: Some('A'),
            ..KeyEvent::press(Key::Char('a'), S | C)
        };
        assert_eq!(enc(f, &e).as_deref(), Some("\x1b[97:65;6u"));
        // The spec: CSI 1089::99 u (Cyrillic `с`, base layout `c`).
        let e = KeyEvent {
            base_layout_key: Some('c'),
            ..KeyEvent::press(Key::Char('\u{441}'), C)
        };
        assert_eq!(enc(f, &e).as_deref(), Some("\x1b[1089::99;5u"));
        let e = KeyEvent {
            shifted_key: Some('A'),
            base_layout_key: Some('a'),
            ..KeyEvent::press(Key::Char('a'), S | C)
        };
        assert_eq!(enc(f, &e).as_deref(), Some("\x1b[97:65:97;6u"));
        // The shifted key is only reported with Shift held.
        let e = KeyEvent {
            shifted_key: Some('A'),
            ..KeyEvent::press(Key::Char('a'), C)
        };
        assert_eq!(enc(f, &e).as_deref(), Some("\x1b[97;5u"));
        // Not at all without flag 4.
        assert_eq!(enc(1, &e).as_deref(), Some("\x1b[97;5u"));
    }

    #[test]
    fn event_types_alone_leave_ordinary_keys_legacy() {
        use KeyEventKind::*;
        assert_eq!(press(2, Key::Char('a'), NONE).as_deref(), Some("a"));
        assert_eq!(press(2, Key::Escape, NONE).as_deref(), Some("\x1b"));
        assert_eq!(press(2, Key::Up, NONE).as_deref(), Some("\x1b[A"));
        assert_eq!(press(2, Key::Up, C).as_deref(), Some("\x1b[1;5A"));
        assert_eq!(
            enc(2, &ev(Key::Up, NONE, Release)).as_deref(),
            Some("\x1b[1;1:3A")
        );
        assert_eq!(enc(2, &ev(Key::Escape, NONE, Release)), None);
    }

    /// With no flags the new entry point is the legacy encoder, byte for byte.
    #[test]
    fn empty_flags_are_exactly_legacy() {
        use Key::*;
        let keys = [
            Char('a'),
            Char('A'),
            Char('1'),
            Enter,
            Tab,
            Backspace,
            Escape,
            Up,
            Home,
            Delete,
            F(1),
            F(3),
            F(5),
            Keypad(KeypadKey::Digit(3)),
        ];
        let mods = [NONE, S, A, C, S | C, A | C, Mods::SUPER];
        for app_cursor in [false, true] {
            for app_keypad in [false, true] {
                for extended_keys in [false, true] {
                    let m = TermModes {
                        app_cursor,
                        app_keypad,
                        extended_keys,
                        ..TermModes::default()
                    };
                    for k in keys {
                        for md in mods {
                            let via_event = encode_key_event(&KeyEvent::press(k, md), &m);
                            assert_eq!(via_event, encode_key(k, md, &m));
                            let rel = ev(k, md, KeyEventKind::Release);
                            assert_eq!(encode_key_event(&rel, &m), None);
                        }
                    }
                }
            }
        }
        // A few absolute anchors so the loop above is not self-referential.
        let m = TermModes::default();
        assert_eq!(
            encode_key(Key::Escape, NONE, &m).as_deref(),
            Some(&b"\x1b"[..])
        );
        assert_eq!(
            encode_key(Key::Char('c'), C, &m).as_deref(),
            Some(&[3u8][..])
        );
        assert_eq!(
            encode_key(Key::F(1), NONE, &m).as_deref(),
            Some(&b"\x1bOP"[..])
        );
    }

    /// The emulator tracks the flags a program pushes, and `from_emulator`
    /// carries them into the encoder.
    #[test]
    fn flags_pushed_by_the_program_drive_the_encoder() {
        let mut e = AlacrittyEmulator::new(4, 20, 0);
        assert_eq!(e.kitty_flags(), KittyFlags::NONE);
        e.advance(b"\x1b[>1u");
        let m = TermModes::from_emulator(&e, false);
        assert_eq!(m.kitty, KittyFlags::DISAMBIGUATE);
        assert_eq!(
            encode_key(Key::Escape, NONE, &m).as_deref(),
            Some(&b"\x1b[27u"[..])
        );
        e.advance(b"\x1b[>11u");
        assert_eq!(
            e.kitty_flags(),
            KittyFlags::DISAMBIGUATE | KittyFlags::REPORT_EVENT_TYPES | KittyFlags::REPORT_ALL_KEYS
        );
        // Pop both pushes: back to legacy.
        e.advance(b"\x1b[<2u");
        assert_eq!(e.kitty_flags(), KittyFlags::NONE);
        let m = TermModes::from_emulator(&e, false);
        assert_eq!(
            encode_key(Key::Escape, NONE, &m).as_deref(),
            Some(&b"\x1b"[..])
        );
        // A push replaces the active set; the alternate screen has its own stack.
        e.advance(b"\x1b[>9u");
        assert_eq!(
            e.kitty_flags(),
            KittyFlags::DISAMBIGUATE | KittyFlags::REPORT_ALL_KEYS
        );
        e.advance(b"\x1b[?1049h");
        assert_eq!(e.kitty_flags(), KittyFlags::NONE);
        e.advance(b"\x1b[?1049l");
        assert_eq!(
            e.kitty_flags(),
            KittyFlags::DISAMBIGUATE | KittyFlags::REPORT_ALL_KEYS
        );
        // CSI = flags ; 2 u adds bits to the active set.
        e.advance(b"\x1b[=2;2u");
        assert!(e.kitty_flags().contains(KittyFlags::REPORT_EVENT_TYPES));
        assert!(e.kitty_flags().contains(KittyFlags::REPORT_ALL_KEYS));
    }

    #[test]
    fn us_unshift_table_is_a_consistent_pairing() {
        for (shifted, base) in [
            ('!', '1'),
            (':', ';'),
            ('"', '\''),
            ('~', '`'),
            ('?', '/'),
            ('_', '-'),
        ] {
            assert_eq!(us_unshift(shifted), Some(base));
        }
        assert_eq!(us_unshift('a'), None);
        assert_eq!(text_code('É', NONE), 'é' as u32);
    }
}
