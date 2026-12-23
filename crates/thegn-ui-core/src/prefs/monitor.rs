//! Monitor overlay toggles (graph style, scale, window, process sort, last tab).
//!
//! The monitor's enums live in the host, so this is the host's
//! `<tab>.<field>` / `proc_sort` / `last_tab` vocabulary kept as plain
//! strings. Unknown keys survive a round trip, so a newer monitor's toggles are
//! not destroyed by an older client saving the document.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The most toggles kept. The monitor writes about 60 today.
pub const MAX_MONITOR_ENTRIES: usize = 256;
/// The longest toggle name, in bytes.
pub const MAX_MONITOR_KEY: usize = 64;
/// The longest toggle value, in bytes.
pub const MAX_MONITOR_VALUE: usize = 128;

/// The persisted monitor toggles.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MonitorPrefs {
    entries: BTreeMap<String, String>,
}

impl MonitorPrefs {
    /// Every `(key, value)` entry, in key order.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// Whether nothing is stored.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Store one toggle. Returns `false` when it is refused as malformed or
    /// because the table is full.
    pub fn set(&mut self, key: &str, value: &str) -> bool {
        if key.is_empty()
            || key.len() > MAX_MONITOR_KEY
            || value.len() > MAX_MONITOR_VALUE
            || (!self.entries.contains_key(key) && self.entries.len() >= MAX_MONITOR_ENTRIES)
        {
            return false;
        }
        self.entries.insert(key.to_string(), value.to_string());
        true
    }

    /// Drop one toggle. Returns whether it was stored.
    pub fn remove(&mut self, key: &str) -> bool {
        self.entries.remove(key).is_some()
    }

    /// Fold a snapshot of the monitor's own toggles in. Keys the snapshot
    /// does not mention are kept, so another client's toggles survive; the
    /// ones it does are overwritten.
    pub fn merge(&mut self, entries: impl IntoIterator<Item = (String, String)>) {
        for (k, v) in entries {
            self.set(&k, &v);
        }
    }

    pub(super) fn normalize(&mut self) {
        self.entries.retain(|k, v| {
            !k.is_empty() && k.len() <= MAX_MONITOR_KEY && v.len() <= MAX_MONITOR_VALUE
        });
        while self.entries.len() > MAX_MONITOR_ENTRIES {
            self.entries.pop_last();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_and_iterate() {
        let mut m = MonitorPrefs::default();
        assert!(m.is_empty());
        assert!(m.set("cpu.style", "line"));
        assert!(m.set("last_tab", "disk"));
        assert!(!m.is_empty());
        assert_eq!(
            m.entries().collect::<Vec<_>>(),
            [("cpu.style", "line"), ("last_tab", "disk")]
        );
    }

    #[test]
    fn malformed_and_surplus_entries_are_refused() {
        let mut m = MonitorPrefs::default();
        assert!(!m.set("", "x"));
        assert!(!m.set(&"k".repeat(MAX_MONITOR_KEY + 1), "x"));
        assert!(!m.set("k", &"v".repeat(MAX_MONITOR_VALUE + 1)));
        for i in 0..MAX_MONITOR_ENTRIES {
            assert!(m.set(&format!("k{i}"), "v"));
        }
        assert!(!m.set("one-too-many", "v"));
        assert!(m.set("k0", "updated"), "an existing key still updates");
    }

    #[test]
    fn merge_overwrites_known_keys_and_keeps_foreign_ones() {
        let mut m = MonitorPrefs::default();
        m.set("cpu.style", "area");
        m.set("from_a_newer_client", "keep");
        m.merge([
            ("cpu.style".to_string(), "line".to_string()),
            ("proc_desc".to_string(), "1".to_string()),
        ]);
        assert_eq!(
            m.entries().collect::<Vec<_>>(),
            [
                ("cpu.style", "line"),
                ("from_a_newer_client", "keep"),
                ("proc_desc", "1")
            ]
        );
    }

    #[test]
    fn remove_drops_only_that_key() {
        let mut m = MonitorPrefs::default();
        m.set("cpu.style", "line");
        m.set("last_tab", "disk");
        assert!(m.remove("cpu.style"));
        assert!(!m.remove("cpu.style"), "already gone");
        assert_eq!(m.entries().collect::<Vec<_>>(), [("last_tab", "disk")]);
    }

    #[test]
    fn normalize_enforces_bounds() {
        let mut m = MonitorPrefs::default();
        for i in 0..MAX_MONITOR_ENTRIES + 4 {
            m.entries.insert(format!("k{i:04}"), "v".into());
        }
        m.entries.insert(String::new(), "v".into());
        m.entries
            .insert("long".into(), "v".repeat(MAX_MONITOR_VALUE + 1));
        m.normalize();
        assert_eq!(m.entries.len(), MAX_MONITOR_ENTRIES);
        assert!(!m.entries.contains_key("long"));
    }
}
