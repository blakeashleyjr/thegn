//! Command-palette usage, for frecency ranking of the empty-query view.
//!
//! How often and how recently *this seat's user* picked a command is a
//! property of the seat: a second client attached to the same workspace ranks
//! by its own habits. The record is `(count, last_used)` per palette key; the
//! host turns it into a score (frequency times recency decay).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{Extra, MAX_KEY_LEN};

/// The most palette keys remembered. Past it the stalest entry is evicted.
pub const MAX_USAGE_ENTRIES: usize = 512;

/// One command's usage. Unknown fields round-trip like everywhere else.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    /// Times chosen. Saturates rather than wrapping.
    pub count: u32,
    /// Epoch seconds of the latest choice.
    pub last_used: i64,
    #[serde(flatten)]
    pub extra: Extra,
}

/// The persisted palette state.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PalettePrefs {
    /// Usage by palette key.
    pub usage: BTreeMap<String, Usage>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl PalettePrefs {
    /// Record that `key` was chosen at `now` (epoch seconds).
    ///
    /// When the table is full and `key` is new, the entry with the oldest
    /// `last_used` (ties: the fewest picks, then the smallest key) is evicted
    /// first: a command not used for months is the cheapest thing to forget.
    pub fn bump(&mut self, key: &str, now: i64) {
        if key.is_empty() || key.len() > MAX_KEY_LEN {
            return;
        }
        if !self.usage.contains_key(key) && self.usage.len() >= MAX_USAGE_ENTRIES {
            self.evict_stalest();
        }
        let entry = self.usage.entry(key.to_string()).or_default();
        entry.count = entry.count.saturating_add(1);
        entry.last_used = now;
    }

    /// Every entry as `(key, count, last_used)` — the shape the palette's
    /// frecency ordering consumes.
    pub fn ranked(&self) -> Vec<(String, i64, i64)> {
        self.usage
            .iter()
            .map(|(k, u)| (k.clone(), i64::from(u.count), u.last_used))
            .collect()
    }

    fn evict_stalest(&mut self) {
        let stalest = self
            .usage
            .iter()
            .min_by_key(|(k, u)| (u.last_used, u.count, (*k).clone()))
            .map(|(k, _)| k.clone());
        if let Some(k) = stalest {
            self.usage.remove(&k);
        }
    }

    pub(super) fn normalize(&mut self) {
        self.usage
            .retain(|k, _| !k.is_empty() && k.len() <= MAX_KEY_LEN);
        while self.usage.len() > MAX_USAGE_ENTRIES {
            self.evict_stalest();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bump_counts_and_stamps() {
        let mut p = PalettePrefs::default();
        p.bump("open-panel", 100);
        p.bump("open-panel", 250);
        p.bump("quit", 300);
        assert_eq!(
            p.usage["open-panel"],
            Usage {
                count: 2,
                last_used: 250,
                ..Usage::default()
            }
        );
        let mut ranked = p.ranked();
        ranked.sort();
        assert_eq!(
            ranked,
            [("open-panel".into(), 2, 250), ("quit".into(), 1, 300)]
        );
    }

    #[test]
    fn count_saturates() {
        let mut p = PalettePrefs::default();
        p.usage.insert(
            "k".into(),
            Usage {
                count: u32::MAX,
                last_used: 1,
                ..Usage::default()
            },
        );
        p.bump("k", 2);
        assert_eq!(p.usage["k"].count, u32::MAX);
        assert_eq!(p.usage["k"].last_used, 2);
    }

    #[test]
    fn empty_and_oversized_keys_are_ignored() {
        let mut p = PalettePrefs::default();
        p.bump("", 1);
        p.bump(&"x".repeat(MAX_KEY_LEN + 1), 1);
        assert!(p.usage.is_empty());
    }

    #[test]
    fn eviction_drops_the_stalest_then_least_used_then_smallest_key() {
        let mut p = PalettePrefs::default();
        for i in 0..MAX_USAGE_ENTRIES {
            p.bump(&format!("k{i:04}"), 1_000 + i as i64);
        }
        // Make k0000 the stalest by age; a newcomer must evict exactly it.
        p.bump("newcomer", 9_000);
        assert_eq!(p.usage.len(), MAX_USAGE_ENTRIES);
        assert!(!p.usage.contains_key("k0000"));
        assert!(p.usage.contains_key("k0001"));
        assert!(p.usage.contains_key("newcomer"));

        // Ties on age fall to the fewest picks, then the smallest key.
        let mut t = PalettePrefs::default();
        for i in 0..MAX_USAGE_ENTRIES {
            t.usage.insert(
                format!("k{i:04}"),
                Usage {
                    count: if i == 7 { 1 } else { 5 },
                    last_used: 10,
                    ..Usage::default()
                },
            );
        }
        t.bump("fresh", 20);
        assert!(!t.usage.contains_key("k0007"), "fewest picks goes first");
        t.usage.get_mut("k0000").unwrap().count = 5;
        t.bump("fresher", 30);
        assert!(!t.usage.contains_key("k0000"), "then the smallest key");
    }

    #[test]
    fn bumping_an_existing_key_at_the_cap_evicts_nothing() {
        let mut p = PalettePrefs::default();
        for i in 0..MAX_USAGE_ENTRIES {
            p.bump(&format!("k{i}"), 10);
        }
        p.bump("k0", 99);
        assert_eq!(p.usage.len(), MAX_USAGE_ENTRIES);
        assert_eq!(p.usage["k0"].count, 2);
    }

    #[test]
    fn normalize_trims_an_oversized_document() {
        let mut p = PalettePrefs::default();
        for i in 0..MAX_USAGE_ENTRIES + 20 {
            p.usage.insert(
                format!("k{i:04}"),
                Usage {
                    count: 1,
                    last_used: i as i64,
                    ..Usage::default()
                },
            );
        }
        p.usage.insert(String::new(), Usage::default());
        p.usage
            .insert("y".repeat(MAX_KEY_LEN + 1), Usage::default());
        p.normalize();
        assert_eq!(p.usage.len(), MAX_USAGE_ENTRIES);
        assert!(!p.usage.contains_key("k0000"), "stalest were dropped");
        assert!(p.usage.contains_key("k0531"));
    }
}
