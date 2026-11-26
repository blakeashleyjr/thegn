//! Chords: one key press as data, plus the TUI's chord grammar.
//!
//! A [`Chord`] is the canonical form of a key press (modifiers + one key);
//! a binding's trigger is a sequence of [`Step`]s, each a chord or the
//! configured leader. [`parse`] reads the same spelling the TUI's
//! `[keybinds]` table uses (`"Ctrl Alt x"`, `"Alt Shift S"`, `"leader g"`), so
//! one user keymap can drive both frontends.

use thegn_term::input::{Key, Mods};

/// The key half of a chord: a character (letters are stored lowercase) or a
/// named key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChordKey {
    /// A character key.
    Char(char),
    /// A named key.
    Key(Key),
}

/// One key press in canonical form.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Chord {
    /// Modifiers held.
    pub mods: Mods,
    /// The key.
    pub key: ChordKey,
}

/// One step of a binding's trigger.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Step {
    /// The keymap's leader chord (see `Keymap::leader`).
    Leader,
    /// A literal chord.
    Chord(Chord),
}

fn lower(c: char) -> char {
    let mut l = c.to_lowercase();
    match (l.next(), l.next()) {
        (Some(x), None) => x,
        _ => c,
    }
}

impl Chord {
    /// A chord from its parts (letters are lowercased).
    pub fn new(mods: Mods, key: ChordKey) -> Self {
        let key = match key {
            ChordKey::Char(c) => ChordKey::Char(lower(c)),
            k => k,
        };
        Self { mods, key }
    }

    /// A chord of `mods` + the character `c`.
    pub fn ch(mods: Mods, c: char) -> Self {
        Self::new(mods, ChordKey::Char(c))
    }

    /// A chord of `mods` + the named key `k`.
    pub fn named(mods: Mods, k: Key) -> Self {
        Self::new(mods, ChordKey::Key(k))
    }

    /// The canonical chord of a key press: Shift-produced uppercase letters
    /// match their lowercase binding.
    pub fn press(key: Key, mods: Mods) -> Self {
        match key {
            Key::Char(c) => Self::ch(mods, c),
            k => Self::named(mods, k),
        }
    }

    /// This chord with Super (Cmd) read as Ctrl. `None` when it has no Super
    /// or already has Ctrl, so there is nothing to fold.
    pub fn super_as_ctrl(self) -> Option<Self> {
        (self.mods.contains(Mods::SUPER) && !self.mods.contains(Mods::CTRL)).then(|| Self {
            mods: self.mods.without(Mods::SUPER) | Mods::CTRL,
            key: self.key,
        })
    }

    /// A human label: `Ctrl+Shift+P`, `Alt+\`, `Ctrl+PageDown`, `Space`.
    pub fn label(&self) -> String {
        let mut s = String::new();
        for (m, name) in [
            (Mods::CTRL, "Ctrl"),
            (Mods::ALT, "Alt"),
            (Mods::SHIFT, "Shift"),
            (Mods::SUPER, "Super"),
        ] {
            if self.mods.contains(m) {
                s.push_str(name);
                s.push('+');
            }
        }
        match self.key {
            ChordKey::Char(' ') => s.push_str("Space"),
            ChordKey::Char('+') => s.push_str("Plus"),
            ChordKey::Char(c) => s.extend(c.to_uppercase()),
            ChordKey::Key(k) => s.push_str(&key_name(k)),
        }
        s
    }
}

/// The display name of a named key (also what [`parse`] accepts).
pub fn key_name(k: Key) -> String {
    match k {
        Key::Char(c) => c.to_string(),
        Key::Enter => "Enter".into(),
        Key::Backspace => "Backspace".into(),
        Key::Tab => "Tab".into(),
        Key::Escape => "Esc".into(),
        Key::Left => "Left".into(),
        Key::Right => "Right".into(),
        Key::Up => "Up".into(),
        Key::Down => "Down".into(),
        Key::Home => "Home".into(),
        Key::End => "End".into(),
        Key::Insert => "Insert".into(),
        Key::Delete => "Delete".into(),
        Key::PageUp => "PageUp".into(),
        Key::PageDown => "PageDown".into(),
        Key::F(n) => format!("F{n}"),
        Key::Keypad(_) => "Keypad".into(),
    }
}

/// A label for a whole trigger: steps joined by a space (`Leader` shows as
/// `leader_label`).
pub fn steps_label(steps: &[Step], leader_label: &str) -> String {
    steps
        .iter()
        .map(|s| match s {
            Step::Leader => leader_label.to_string(),
            Step::Chord(c) => c.label(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse a chord spelling into steps, with the TUI's grammar
/// (`keymap::parse_chord`): whitespace-separated tokens, modifiers (`ctrl`,
/// `alt`/`opt`/`option`, `shift`, `super`/`cmd`/`mod`/`win`) apply to the next
/// key, `-` between word characters also separates, and **a single uppercase
/// letter token means Shift** (`"Alt W"` is Alt+Shift+w). `space` is the Space
/// key; `leader` is the keymap's leader chord (the TUI spells its Space-leader
/// the same way).
pub fn parse(spec: &str) -> Result<Vec<Step>, String> {
    let chars: Vec<char> = spec.chars().collect();
    let mut normalized = String::with_capacity(spec.len());
    for (i, c) in chars.iter().enumerate() {
        // `-` is a separator only BETWEEN word characters, so a literal `-`
        // key ("Ctrl Alt -") stays a key.
        let sep = *c == '-'
            && i > 0
            && chars[i - 1].is_ascii_alphanumeric()
            && chars.get(i + 1).is_some_and(|n| n.is_ascii_alphanumeric());
        normalized.push(if sep { ' ' } else { *c });
    }
    let toks: Vec<&str> = normalized.split_whitespace().collect();
    if toks.is_empty() {
        return Err("empty chord".into());
    }
    let mut out = Vec::new();
    let mut mods = Mods::NONE;
    for tok in toks {
        let lowered = tok.to_ascii_lowercase();
        match lowered.as_str() {
            "ctrl" | "control" => mods |= Mods::CTRL,
            "alt" | "opt" | "option" => mods |= Mods::ALT,
            "super" | "cmd" | "mod" | "win" => mods |= Mods::SUPER,
            "shift" => mods |= Mods::SHIFT,
            "leader" => {
                if !mods.is_empty() {
                    return Err(format!("modifiers before `leader` in {spec:?}"));
                }
                out.push(Step::Leader);
            }
            other => {
                let key = if tok.chars().count() == 1 {
                    let c = tok.chars().next().unwrap_or(' ');
                    if c.is_ascii_uppercase() {
                        mods |= Mods::SHIFT;
                    }
                    ChordKey::Char(c)
                } else {
                    ChordKey::Key(match other {
                        "space" => Key::Char(' '),
                        "plus" => Key::Char('+'),
                        "enter" | "return" => Key::Enter,
                        "escape" | "esc" => Key::Escape,
                        "backspace" | "bs" => Key::Backspace,
                        "tab" => Key::Tab,
                        "left" | "leftarrow" => Key::Left,
                        "right" | "rightarrow" => Key::Right,
                        "up" | "uparrow" => Key::Up,
                        "down" | "downarrow" => Key::Down,
                        "delete" | "del" => Key::Delete,
                        "insert" | "ins" => Key::Insert,
                        "pageup" | "pgup" => Key::PageUp,
                        "pagedown" | "pgdn" => Key::PageDown,
                        "home" => Key::Home,
                        "end" => Key::End,
                        _ => match other.strip_prefix('f').and_then(|d| d.parse::<u8>().ok()) {
                            Some(n) if (1..=12).contains(&n) => Key::F(n),
                            _ => return Err(format!("unknown key name {other:?}")),
                        },
                    })
                };
                let chord = match key {
                    ChordKey::Key(Key::Char(c)) => Chord::ch(mods, c),
                    k => Chord::new(mods, k),
                };
                out.push(Step::Chord(chord));
                mods = Mods::NONE;
            }
        }
    }
    if !mods.is_empty() {
        return Err(format!("dangling modifier(s) in {spec:?}"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(spec: &str) -> Vec<Step> {
        parse(spec).unwrap()
    }

    #[test]
    fn press_lowercases_letters_and_keeps_shift_in_mods() {
        assert_eq!(
            Chord::press(Key::Char('P'), Mods::CTRL | Mods::SHIFT),
            Chord::ch(Mods::CTRL | Mods::SHIFT, 'p')
        );
        assert_eq!(
            Chord::press(Key::PageUp, Mods::NONE),
            Chord::named(Mods::NONE, Key::PageUp)
        );
    }

    #[test]
    fn labels_are_human() {
        assert_eq!(
            Chord::ch(Mods::CTRL | Mods::SHIFT, 'p').label(),
            "Ctrl+Shift+P"
        );
        assert_eq!(Chord::ch(Mods::ALT, '\\').label(), "Alt+\\");
        assert_eq!(
            Chord::named(Mods::CTRL, Key::PageDown).label(),
            "Ctrl+PageDown"
        );
        assert_eq!(
            Chord::ch(Mods::CTRL | Mods::SHIFT, ' ').label(),
            "Ctrl+Shift+Space"
        );
        assert_eq!(Chord::ch(Mods::CTRL, '+').label(), "Ctrl+Plus");
        assert_eq!(Chord::named(Mods::NONE, Key::F(2)).label(), "F2");
    }

    #[test]
    fn cmd_folds_to_ctrl_only_when_ctrl_is_absent() {
        let cmd = Chord::ch(Mods::SUPER | Mods::SHIFT, 'p');
        assert_eq!(
            cmd.super_as_ctrl(),
            Some(Chord::ch(Mods::CTRL | Mods::SHIFT, 'p'))
        );
        assert_eq!(Chord::ch(Mods::CTRL, 'p').super_as_ctrl(), None);
        assert_eq!(
            Chord::ch(Mods::SUPER | Mods::CTRL, 'p').super_as_ctrl(),
            None
        );
    }

    #[test]
    fn the_tui_grammar_parses() {
        assert_eq!(
            c("Ctrl Alt x"),
            vec![Step::Chord(Chord::ch(Mods::CTRL | Mods::ALT, 'x'))]
        );
        assert_eq!(c("Ctrl-Alt-x"), c("Ctrl Alt x"));
        // Letter case means Shift: "Alt W" is Alt+Shift+w, and so is the long spelling.
        assert_eq!(
            c("Alt W"),
            vec![Step::Chord(Chord::ch(Mods::ALT | Mods::SHIFT, 'w'))]
        );
        assert_eq!(c("Alt Shift w"), c("Alt W"));
        assert_ne!(c("Alt w"), c("Alt W"));
        // A literal `-` key stays a key.
        assert_eq!(
            c("Ctrl Alt -"),
            vec![Step::Chord(Chord::ch(Mods::CTRL | Mods::ALT, '-'))]
        );
        assert_eq!(
            c("Ctrl Space"),
            vec![Step::Chord(Chord::ch(Mods::CTRL, ' '))]
        );
        assert_eq!(
            c("F5"),
            vec![Step::Chord(Chord::named(Mods::NONE, Key::F(5)))]
        );
        assert_eq!(
            c("Ctrl PgDn"),
            vec![Step::Chord(Chord::named(Mods::CTRL, Key::PageDown))]
        );
    }

    #[test]
    fn sequences_and_the_leader() {
        assert_eq!(
            c("g g"),
            vec![
                Step::Chord(Chord::ch(Mods::NONE, 'g')),
                Step::Chord(Chord::ch(Mods::NONE, 'g'))
            ]
        );
        assert_eq!(
            c("leader p"),
            vec![Step::Leader, Step::Chord(Chord::ch(Mods::NONE, 'p'))]
        );
        assert_eq!(
            steps_label(&c("leader Ctrl x"), "Ctrl+Shift+Space"),
            "Ctrl+Shift+Space Ctrl+X"
        );
    }

    #[test]
    fn malformed_specs_are_errors() {
        for bad in [
            "",
            "   ",
            "Ctrl",
            "Ctrl Alt",
            "frobnicate",
            "F13",
            "Alt leader",
        ] {
            assert!(parse(bad).is_err(), "{bad:?} should not parse");
        }
    }
}
