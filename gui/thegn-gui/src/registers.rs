//! This client's own named registers (the TUI's `paste-register`).
//!
//! Registers are **per client**: the TUI keeps its own in its client
//! preferences, and the control API exposes none, so the GUI keeps a set in its
//! own configuration (`[registers]` in `gui.toml`, `registers` in the browser's
//! stored JSON). Same naming as the TUI: `a`-`z` and `0`-`9` are ordinary
//! stores, `"` is the default register, and `+` is the system clipboard (read
//! at paste time, never stored here).
//!
//! What goes in a register is text the user chose to keep, so it sits in the
//! config file in the clear like the rest of it. Two rules limit the exposure:
//! only the explicit "Copy selection to register" fills one (an ordinary copy
//! leaves them alone; the latest copy is the `+` entry of the paste picker),
//! and one register holds at most [`MAX_BYTES`].

use std::collections::BTreeMap;

use crate::app::dialog::{PickItem, PickValue};

/// Register contents by name.
pub type Registers = BTreeMap<char, String>;

/// The register an unnamed copy or paste uses.
pub const DEFAULT: char = '"';
/// The system clipboard: pasted from, never stored.
pub const CLIPBOARD: char = '+';
/// The most one register keeps. A bigger copy is refused, not truncated.
pub const MAX_BYTES: usize = 32 * 1024;

/// Whether `c` names a register this client stores.
pub fn is_name(c: char) -> bool {
    c == DEFAULT || c.is_ascii_alphanumeric()
}

/// Every storable name, in the order a picker lists them.
pub fn names() -> impl Iterator<Item = char> {
    std::iter::once(DEFAULT).chain('a'..='z').chain('0'..='9')
}

/// How a register is written as a config key (`"` is `default`).
pub fn key_of(name: char) -> String {
    if name == DEFAULT {
        "default".into()
    } else {
        name.to_string()
    }
}

/// The register a config key names, if it is one.
pub fn name_of(key: &str) -> Option<char> {
    if key == "default" {
        return Some(DEFAULT);
    }
    let mut cs = key.chars();
    match (cs.next(), cs.next()) {
        (Some(c), None) if is_name(c) && c != DEFAULT => Some(c),
        _ => None,
    }
}

/// Why `text` cannot be stored.
pub fn refusal(text: &str) -> Option<String> {
    if text.len() > MAX_BYTES {
        Some(format!(
            "too large for a register: {} KiB, the limit is {} KiB",
            text.len().div_ceil(1024),
            MAX_BYTES / 1024
        ))
    } else {
        None
    }
}

/// Store `text` in `name`, and in the default register too (as in vim, so an
/// unnamed paste brings back the latest copy).
pub fn yank(regs: &mut Registers, name: char, text: &str) -> Result<(), String> {
    if !is_name(name) {
        return Err(format!("`{name}` is not a register name"));
    }
    if let Some(why) = refusal(text) {
        return Err(why);
    }
    regs.insert(DEFAULT, text.to_owned());
    regs.insert(name, text.to_owned());
    Ok(())
}

/// The first line of `text`, control characters shown as spaces, cut to `max`
/// characters with an ellipsis.
pub fn preview(text: &str, max: usize) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let flat: String = line
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if flat.chars().count() > max {
        let cut: String = flat.chars().take(max.saturating_sub(1)).collect();
        format!("{cut}…")
    } else {
        flat
    }
}

fn size_hint(text: &str) -> String {
    let lines = text.lines().count().max(1);
    if lines > 1 {
        format!("{lines} lines")
    } else {
        format!("{} chars", text.chars().count())
    }
}

fn item(name: char, text: Option<&str>) -> PickItem {
    let (label, hint) = match text {
        Some(t) => (format!("{name}  {}", preview(t, 48)), size_hint(t)),
        None => (format!("{name}  (empty)"), String::new()),
    };
    PickItem {
        label,
        hint,
        value: PickValue::Register(name),
    }
}

/// What "Paste from register" offers: the filled registers, then the system
/// clipboard.
pub fn paste_items(regs: &Registers) -> Vec<PickItem> {
    let mut v: Vec<PickItem> = names()
        .filter_map(|n| {
            regs.get(&n)
                .filter(|t| !t.is_empty())
                .map(|t| item(n, Some(t)))
        })
        .collect();
    v.push(PickItem {
        label: format!("{CLIPBOARD}  System clipboard"),
        hint: "clipboard".into(),
        value: PickValue::Register(CLIPBOARD),
    });
    v
}

/// What "Copy selection to register" offers: every name, filled or not, so a
/// register can be overwritten knowingly (its old text is the preview).
pub fn yank_items(regs: &Registers) -> Vec<PickItem> {
    names()
        .map(|n| {
            item(
                n,
                regs.get(&n).filter(|t| !t.is_empty()).map(String::as_str),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_letters_digits_and_the_default() {
        assert!(is_name('a') && is_name('Z') && is_name('0') && is_name(DEFAULT));
        assert!(!is_name(CLIPBOARD), "the clipboard is read, not stored");
        assert!(!is_name(' ') && !is_name('é'));
        assert_eq!(names().count(), 1 + 26 + 10);
    }

    #[test]
    fn config_keys_round_trip_every_name() {
        for n in names() {
            assert_eq!(name_of(&key_of(n)), Some(n), "{n}");
        }
        assert_eq!(key_of(DEFAULT), "default");
        assert_eq!(name_of("ab"), None);
        assert_eq!(name_of("+"), None);
        assert_eq!(name_of(""), None);
    }

    #[test]
    fn a_yank_also_fills_the_default_register() {
        let mut r = Registers::new();
        yank(&mut r, 'k', "kept").unwrap();
        assert_eq!(r[&'k'], "kept");
        assert_eq!(r[&DEFAULT], "kept");
        yank(&mut r, DEFAULT, "newest").unwrap();
        assert_eq!(r[&'k'], "kept", "the default does not touch the named one");
    }

    #[test]
    fn a_bad_name_or_a_big_text_is_refused_and_stores_nothing() {
        let mut r = Registers::new();
        assert!(yank(&mut r, '+', "x").is_err());
        let big = "x".repeat(MAX_BYTES + 1);
        let why = yank(&mut r, 'a', &big).unwrap_err();
        assert!(why.contains("too large"), "{why}");
        assert!(r.is_empty());
    }

    #[test]
    fn previews_are_one_short_line() {
        assert_eq!(preview("\n  hello \nworld", 20), "hello");
        assert_eq!(preview("a\tb\u{1b}c", 20), "a b c");
        assert_eq!(preview(&"y".repeat(100), 10), format!("{}…", "y".repeat(9)));
        assert_eq!(preview("", 10), "");
    }

    #[test]
    fn the_paste_picker_lists_filled_registers_and_the_clipboard() {
        let mut r = Registers::new();
        yank(&mut r, 'b', "two\nlines").unwrap();
        let items = paste_items(&r);
        let values: Vec<_> = items.iter().map(|i| i.value.clone()).collect();
        assert_eq!(
            values,
            [
                PickValue::Register(DEFAULT),
                PickValue::Register('b'),
                PickValue::Register(CLIPBOARD)
            ]
        );
        assert_eq!(items[1].hint, "2 lines");
        assert!(items[1].label.starts_with("b  two"));
    }

    #[test]
    fn the_yank_picker_lists_every_name_and_never_the_clipboard() {
        let items = yank_items(&Registers::new());
        assert_eq!(items.len(), 37);
        assert!(
            items
                .iter()
                .all(|i| i.value != PickValue::Register(CLIPBOARD))
        );
        assert!(items[1].label.contains("(empty)"));
    }
}
