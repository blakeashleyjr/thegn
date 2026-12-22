//! Yank registers (`"a`–`"z`, `"0`–`"9`, the default `"`): vim-style text
//! slots that survive a restart.
//!
//! They hold what *this seat* yanked, so they are per client, not per
//! workspace. The host's register file owns the naming rules and the
//! default/clipboard semantics; this document only stores the persisted slots.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::Extra;

/// The most registers kept. The named set is a-z plus 0-9 plus the default.
pub const MAX_REGISTERS: usize = 64;
/// The longest text kept per register, in bytes. A longer yank is truncated at
/// a character boundary: a document-sized yank must not bloat a file the
/// client reads before its first frame.
pub const MAX_REGISTER_BYTES: usize = 64 * 1024;

/// The persisted registers, keyed by their one-character name.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RegisterPrefs {
    pub values: BTreeMap<String, String>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl RegisterPrefs {
    /// Store `text` in register `name`. Returns `false` when the register is
    /// refused (a new name past [`MAX_REGISTERS`]).
    pub fn set(&mut self, name: char, text: &str) -> bool {
        let key = name.to_string();
        if !self.values.contains_key(&key) && self.values.len() >= MAX_REGISTERS {
            return false;
        }
        self.values.insert(key, truncate(text).to_string());
        true
    }

    /// The text in register `name`.
    pub fn get(&self, name: char) -> Option<&str> {
        self.values.get(&name.to_string()).map(String::as_str)
    }

    /// Every register as `(name, text)`. Entries whose key is not exactly one
    /// character (a hand-edited or newer-version file) are skipped.
    pub fn pairs(&self) -> Vec<(char, String)> {
        self.values
            .iter()
            .filter_map(|(k, v)| {
                let mut chars = k.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) => Some((c, v.clone())),
                    _ => None,
                }
            })
            .collect()
    }

    pub(super) fn normalize(&mut self) {
        while self.values.len() > MAX_REGISTERS {
            self.values.pop_last();
        }
        for v in self.values.values_mut() {
            if v.len() > MAX_REGISTER_BYTES {
                let cut = truncate(v).len();
                v.truncate(cut);
            }
        }
    }
}

fn truncate(text: &str) -> &str {
    if text.len() <= MAX_REGISTER_BYTES {
        return text;
    }
    let mut end = MAX_REGISTER_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_and_get_round_trip() {
        let mut r = RegisterPrefs::default();
        assert!(r.set('a', "hello"));
        assert!(r.set('"', "default"));
        assert_eq!(r.get('a'), Some("hello"));
        assert_eq!(r.get('b'), None);
        assert_eq!(
            r.pairs(),
            [('"', "default".to_string()), ('a', "hello".to_string())]
        );
    }

    #[test]
    fn long_text_is_truncated_on_a_char_boundary() {
        let mut r = RegisterPrefs::default();
        // 3-byte characters: the limit falls mid-character.
        let text = "€".repeat(MAX_REGISTER_BYTES);
        assert!(r.set('a', &text));
        let kept = r.get('a').unwrap();
        assert!(kept.len() <= MAX_REGISTER_BYTES);
        assert!(kept.len() > MAX_REGISTER_BYTES - 3);
        assert!(kept.chars().all(|c| c == '€'));
        // Under the limit is untouched.
        r.set('b', "short");
        assert_eq!(r.get('b'), Some("short"));
    }

    #[test]
    fn a_new_name_past_the_cap_is_refused_but_existing_ones_update() {
        let mut r = RegisterPrefs::default();
        for i in 0..MAX_REGISTERS {
            let c = char::from_u32(0x100 + i as u32).unwrap();
            assert!(r.set(c, "v"));
        }
        assert!(!r.set('z', "no room"));
        assert_eq!(r.get('z'), None);
        let first = char::from_u32(0x100).unwrap();
        assert!(r.set(first, "updated"));
        assert_eq!(r.get(first), Some("updated"));
    }

    #[test]
    fn pairs_skips_malformed_names() {
        let mut r = RegisterPrefs::default();
        r.values.insert("ab".into(), "x".into());
        r.values.insert(String::new(), "x".into());
        r.values.insert("c".into(), "ok".into());
        assert_eq!(r.pairs(), [('c', "ok".to_string())]);
    }

    #[test]
    fn normalize_enforces_both_bounds() {
        let mut r = RegisterPrefs::default();
        for i in 0..MAX_REGISTERS + 3 {
            r.values.insert(format!("n{i:03}"), "v".into());
        }
        r.values.insert("a".into(), "€".repeat(MAX_REGISTER_BYTES));
        r.normalize();
        assert_eq!(r.values.len(), MAX_REGISTERS);
        assert!(r.values["a"].len() <= MAX_REGISTER_BYTES);
        let mut big = RegisterPrefs::default();
        big.values
            .insert("a".into(), "€".repeat(MAX_REGISTER_BYTES));
        big.normalize();
        assert!(big.values["a"].len() <= MAX_REGISTER_BYTES);
        assert!(big.values["a"].chars().all(|c| c == '€'));
    }
}
