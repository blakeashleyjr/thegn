//! Sidebar view state: what is collapsed, pinned, sorted and how wide.
//!
//! The sidebar is one global tree over every workspace, so this state is per
//! seat, not per workspace. Row keys are the sidebar's stable identities
//! (`slug`, `slug/branch`, `slug/folder:<id>`, `terminals/host:<key>`).
//!
//! Boolean state is stored by presence: a key that returns to its default is
//! removed, never kept as a "false" tombstone. The exception is `other_open`,
//! which is a tri-state override of a config default and so keeps both values.
//!
//! Values that name a host enum (`sort`, `mode`, `focus_detail`) are kept as
//! the host's own canonical strings; this crate does not know the enums, and an
//! unknown string is the host's to reject at load, never an error here.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{Extra, MAX_KEY_LEN, MAX_KEYS, key_ok};

/// The persisted sidebar view state.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SidebarPrefs {
    /// Collapsed row keys.
    pub collapsed: BTreeSet<String>,
    /// Pinned row keys, in the order the user pinned them.
    pub pins: Vec<String>,
    /// Sort mode (the host's canonical string). `None` = the default.
    pub sort: Option<String>,
    /// Dragged or nudged width in columns. `None` = the layout default.
    pub cols: Option<u32>,
    /// The wide (`e`) toggle.
    pub expanded: bool,
    /// Display mode (full, rail, hidden), as the host's key string.
    pub mode: Option<String>,
    /// Flat (ungrouped) layout.
    pub flat: bool,
    /// Runtime override of the per-row detail mode. `None` = follow config.
    pub focus_detail: Option<String>,
    /// Per-project override of the derived "Other" group's open state.
    pub other_open: BTreeMap<String, bool>,
    /// Groups expanded past their row limit.
    pub more_open: BTreeSet<String>,
    /// Batch rows (`batch:{slug}/{token}`) the user opened; absent = collapsed.
    pub batch_open: BTreeSet<String>,
    /// Per-workspace "Clear finished" cut-off (epoch ms): pipeline lanes that
    /// finished by then are hidden.
    pub finished_cleared: BTreeMap<String, i64>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl SidebarPrefs {
    /// Apply one entry in the sidebar's key vocabulary (`collapse:<key>`,
    /// `pin:<key>`, `sort_mode`, `sidebar_cols`, `sidebar_expanded`,
    /// `sidebar_mode`, `sidebar_flat`, `sidebar_focus_detail`,
    /// `other_open:<slug>`, `more_open:<key>`, `batch_open:<key>`,
    /// `finished_cleared:<slug>`).
    ///
    /// The vocabulary is the one the sidebar's handlers already speak, so they
    /// keep calling it unchanged, and a one-time import of an older store can
    /// replay its rows through here. Legacy `"0"` tombstones for the boolean
    /// keys are treated as a removal. A `pin:` value may also be the older
    /// store's `order:<n>`, which pins (the caller replays pins in that order).
    /// Returns whether the key was recognised.
    pub fn set_key(&mut self, key: &str, value: &str) -> bool {
        let on = value == "1";
        if let Some(k) = key.strip_prefix("collapse:") {
            set_member(&mut self.collapsed, k, on);
        } else if let Some(k) = key.strip_prefix("pin:") {
            self.set_pinned(k, on || pin_order(value).is_some());
        } else if let Some(k) = key.strip_prefix("finished_cleared:") {
            match value.parse::<i64>() {
                Ok(cut)
                    if key_ok(k)
                        && (self.finished_cleared.contains_key(k)
                            || self.finished_cleared.len() < MAX_KEYS) =>
                {
                    self.finished_cleared.insert(k.to_string(), cut);
                }
                Ok(_) => {}
                Err(_) => {
                    self.finished_cleared.remove(k);
                }
            }
        } else if let Some(k) = key.strip_prefix("more_open:") {
            set_member(&mut self.more_open, k, on);
        } else if let Some(k) = key.strip_prefix("batch_open:") {
            set_member(&mut self.batch_open, k, on);
        } else if let Some(k) = key.strip_prefix("other_open:") {
            match value {
                "1" | "0" => {
                    if key_ok(k)
                        && (self.other_open.contains_key(k) || self.other_open.len() < MAX_KEYS)
                    {
                        self.other_open.insert(k.to_string(), on);
                    }
                }
                _ => {
                    self.other_open.remove(k);
                }
            }
        } else {
            match key {
                "sort_mode" => self.sort = bounded(value),
                "sidebar_cols" => self.cols = value.parse().ok(),
                "sidebar_expanded" => self.expanded = on,
                "sidebar_flat" => self.flat = on,
                "sidebar_focus_detail" => self.focus_detail = bounded(value),
                "sidebar_mode" => self.mode = bounded(value),
                _ => return false,
            }
        }
        true
    }

    /// Return one key of the vocabulary to its default state.
    pub fn clear_key(&mut self, key: &str) {
        if let Some(k) = key.strip_prefix("collapse:") {
            self.collapsed.remove(k);
        } else if let Some(k) = key.strip_prefix("pin:") {
            self.set_pinned(k, false);
        } else if let Some(k) = key.strip_prefix("more_open:") {
            self.more_open.remove(k);
        } else if let Some(k) = key.strip_prefix("batch_open:") {
            self.batch_open.remove(k);
        } else if let Some(k) = key.strip_prefix("other_open:") {
            self.other_open.remove(k);
        } else if let Some(k) = key.strip_prefix("finished_cleared:") {
            self.finished_cleared.remove(k);
        } else {
            match key {
                "sort_mode" => self.sort = None,
                "sidebar_cols" => self.cols = None,
                "sidebar_expanded" => self.expanded = false,
                "sidebar_flat" => self.flat = false,
                "sidebar_focus_detail" => self.focus_detail = None,
                "sidebar_mode" => self.mode = None,
                _ => {}
            }
        }
    }

    /// Drop a removed entity's `collapse:` or `pin:` state: the exact key
    /// `<prefix>:<name>` and everything under `<prefix>:<name>/`.
    ///
    /// Segment-anchored on purpose: a raw string prefix would also wipe an
    /// unrelated sibling (`myrepo/fix` must not take `myrepo/fixup` with it),
    /// and a folder key `…/folder:1` is a strict prefix of `…/folder:10`.
    pub fn clear_segment(&mut self, prefix: &str, name: &str) {
        let under = format!("{name}/");
        let doomed = |k: &str| k == name || k.starts_with(&under);
        match prefix {
            "collapse" => self.collapsed.retain(|k| !doomed(k)),
            "pin" => self.pins.retain(|k| !doomed(k)),
            "more_open" => self.more_open.retain(|k| !doomed(k)),
            "batch_open" => self.batch_open.retain(|k| !doomed(k)),
            "other_open" => self.other_open.retain(|k, _| !doomed(k)),
            "finished_cleared" => self.finished_cleared.retain(|k, _| !doomed(k)),
            _ => {}
        }
    }

    fn set_pinned(&mut self, key: &str, pinned: bool) {
        let at = self.pins.iter().position(|k| k == key);
        match (pinned, at) {
            (true, None) if key_ok(key) && self.pins.len() < MAX_KEYS => {
                self.pins.push(key.to_string());
            }
            (false, Some(i)) => {
                self.pins.remove(i);
            }
            _ => {}
        }
    }

    /// Replace the pinned keys in one pass, preserving order while enforcing
    /// the same key-validity, uniqueness and size bounds as [`Self::set_key`].
    /// Used by bulk pin updates so they do not rebuild the list with one
    /// linear scan per key.
    pub fn replace_pins(&mut self, pins: impl IntoIterator<Item = String>) {
        let mut seen = BTreeSet::new();
        let mut kept = Vec::new();
        for key in pins {
            if !key_ok(&key) || !seen.insert(key.clone()) {
                continue;
            }
            kept.push(key);
            if kept.len() == MAX_KEYS {
                break;
            }
        }
        self.pins = kept;
    }

    /// Enforce the size bounds on a document that came from outside (a file
    /// edited by hand, or written by another version).
    pub(super) fn normalize(&mut self) {
        retain_bounded_set(&mut self.collapsed);
        retain_bounded_set(&mut self.more_open);
        retain_bounded_set(&mut self.batch_open);
        let mut seen = BTreeSet::new();
        self.pins.retain(|k| key_ok(k) && seen.insert(k.clone()));
        self.pins.truncate(MAX_KEYS);
        self.other_open.retain(|k, _| key_ok(k));
        while self.other_open.len() > MAX_KEYS {
            self.other_open.pop_last();
        }
        self.finished_cleared.retain(|k, _| key_ok(k));
        while self.finished_cleared.len() > MAX_KEYS {
            self.finished_cleared.pop_last();
        }
        self.sort = self.sort.take().and_then(|v| bounded(&v));
        self.mode = self.mode.take().and_then(|v| bounded(&v));
        self.focus_detail = self.focus_detail.take().and_then(|v| bounded(&v));
    }
}

/// The position an older store recorded for a pin (`order:<n>`).
pub fn pin_order(value: &str) -> Option<usize> {
    value.strip_prefix("order:")?.parse().ok()
}

fn bounded(value: &str) -> Option<String> {
    (!value.is_empty() && value.len() <= MAX_KEY_LEN).then(|| value.to_string())
}

fn set_member(set: &mut BTreeSet<String>, key: &str, on: bool) {
    if !on {
        set.remove(key);
    } else if key_ok(key) && (set.contains(key) || set.len() < MAX_KEYS) {
        set.insert(key.to_string());
    }
}

fn retain_bounded_set(set: &mut BTreeSet<String>) {
    set.retain(|k| key_ok(k));
    while set.len() > MAX_KEYS {
        set.pop_last();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boolean_keys_are_stored_by_presence() {
        let mut s = SidebarPrefs::default();
        assert!(s.set_key("collapse:app", "1"));
        assert!(s.set_key("more_open:app/folder:3", "1"));
        assert!(s.set_key("sidebar_flat", "1"));
        assert!(s.set_key("sidebar_expanded", "1"));
        assert!(s.collapsed.contains("app"));
        assert!(s.more_open.contains("app/folder:3"));
        assert!(s.flat && s.expanded);

        s.clear_key("collapse:app");
        s.clear_key("more_open:app/folder:3");
        s.clear_key("sidebar_flat");
        s.clear_key("sidebar_expanded");
        assert_eq!(s, SidebarPrefs::default());
    }

    #[test]
    fn legacy_zero_tombstones_remove_instead_of_storing() {
        let mut s = SidebarPrefs::default();
        s.set_key("collapse:a", "1");
        s.set_key("pin:a", "1");
        s.set_key("more_open:a", "1");
        s.set_key("collapse:a", "0");
        s.set_key("pin:a", "0");
        s.set_key("more_open:a", "0");
        s.set_key("sidebar_expanded", "0");
        assert_eq!(s, SidebarPrefs::default());
    }

    #[test]
    fn pins_keep_the_users_order_and_do_not_duplicate() {
        let mut s = SidebarPrefs::default();
        for k in ["b", "a", "c", "a"] {
            s.set_key(&format!("pin:{k}"), "1");
        }
        assert_eq!(s.pins, ["b", "a", "c"]);
        s.clear_key("pin:a");
        assert_eq!(s.pins, ["b", "c"]);
        s.clear_key("pin:never-pinned");
        assert_eq!(s.pins, ["b", "c"]);
    }

    #[test]
    fn replace_pins_keeps_order_bounds_and_drops_duplicates() {
        let mut s = SidebarPrefs::default();
        s.replace_pins(
            ["b", "a", "b", "", "c"]
                .into_iter()
                .map(str::to_string),
        );
        assert_eq!(s.pins, ["b", "a", "c"]);

        let long = "x".repeat(MAX_KEY_LEN + 1);
        s.replace_pins(
            std::iter::once(long).chain((0..MAX_KEYS + 5).map(|i| format!("p{i}"))),
        );
        assert_eq!(s.pins.len(), MAX_KEYS);
        assert_eq!(s.pins[0], "p0");
    }

    #[test]
    fn ordered_pins_and_finished_cut_offs_round_trip() {
        let mut s = SidebarPrefs::default();
        assert!(s.set_key("pin:app/zeta", "order:0"));
        assert!(s.set_key("pin:app/junk", "order:x"));
        assert_eq!(s.pins, ["app/zeta"]);
        assert!(s.set_key("finished_cleared:app", "1234"));
        assert_eq!(s.finished_cleared.get("app"), Some(&1234));
        s.set_key("finished_cleared:app", "soon");
        assert!(s.finished_cleared.is_empty());
        s.set_key("finished_cleared:app/x", "5");
        s.clear_segment("finished_cleared", "app");
        assert!(s.finished_cleared.is_empty());
    }

    #[test]
    fn other_open_is_a_tri_state_override() {
        let mut s = SidebarPrefs::default();
        s.set_key("other_open:app", "1");
        s.set_key("other_open:lib", "0");
        assert_eq!(s.other_open.get("app"), Some(&true));
        assert_eq!(s.other_open.get("lib"), Some(&false));
        // Junk is an unreadable row: dropped, not misread as either value.
        s.set_key("other_open:app", "maybe");
        assert_eq!(s.other_open.get("app"), None);
        s.clear_key("other_open:lib");
        assert!(s.other_open.is_empty());
    }

    #[test]
    fn scalar_keys_round_trip_and_clear() {
        let mut s = SidebarPrefs::default();
        s.set_key("sort_mode", "attention");
        s.set_key("sidebar_cols", "42");
        s.set_key("sidebar_mode", "rail");
        s.set_key("sidebar_focus_detail", "cursor");
        assert_eq!(s.sort.as_deref(), Some("attention"));
        assert_eq!(s.cols, Some(42));
        assert_eq!(s.mode.as_deref(), Some("rail"));
        assert_eq!(s.focus_detail.as_deref(), Some("cursor"));

        // An unparseable width means "no override", exactly as before.
        s.set_key("sidebar_cols", "wide");
        assert_eq!(s.cols, None);
        // An empty value is no value.
        s.set_key("sort_mode", "");
        assert_eq!(s.sort, None);

        s.set_key("sidebar_mode", "rail");
        s.set_key("sidebar_focus_detail", "off");
        s.clear_key("sidebar_mode");
        s.clear_key("sidebar_focus_detail");
        s.clear_key("sort_mode");
        s.clear_key("sidebar_cols");
        assert_eq!(s, SidebarPrefs::default());
    }

    #[test]
    fn unknown_keys_are_reported_and_change_nothing() {
        let mut s = SidebarPrefs::default();
        assert!(!s.set_key("not_a_sidebar_key", "1"));
        s.clear_key("not_a_sidebar_key");
        assert_eq!(s, SidebarPrefs::default());
    }

    #[test]
    fn clear_segment_is_anchored_to_whole_path_segments() {
        let mut s = SidebarPrefs::default();
        for k in [
            "api",
            "api/main",
            "api/main/folder:3",
            "api-v2",
            "api-v2/main",
            "apix",
        ] {
            s.set_key(&format!("pin:{k}"), "1");
            s.set_key(&format!("collapse:{k}"), "1");
            s.set_key(&format!("more_open:{k}"), "1");
            s.set_key(&format!("other_open:{k}"), "1");
        }
        for prefix in ["pin", "collapse", "more_open", "other_open", "bogus"] {
            s.clear_segment(prefix, "api");
        }
        assert_eq!(s.pins, ["api-v2", "api-v2/main", "apix"]);
        let keep: Vec<&str> = s.collapsed.iter().map(String::as_str).collect();
        assert_eq!(keep, ["api-v2", "api-v2/main", "apix"]);
        assert_eq!(s.more_open.len(), 3);
        assert_eq!(s.other_open.len(), 3);
    }

    #[test]
    fn folder_one_does_not_take_folder_ten() {
        let mut s = SidebarPrefs::default();
        s.set_key("pin:app/folder:1", "1");
        s.set_key("pin:app/folder:10", "1");
        s.clear_segment("pin", "app/folder:1");
        assert_eq!(s.pins, ["app/folder:10"]);
    }

    #[test]
    fn sets_are_bounded_and_refuse_oversized_keys() {
        let mut s = SidebarPrefs::default();
        for i in 0..MAX_KEYS + 10 {
            s.set_key(&format!("collapse:k{i}"), "1");
            s.set_key(&format!("pin:k{i}"), "1");
            s.set_key(&format!("other_open:k{i}"), "1");
        }
        assert_eq!(s.collapsed.len(), MAX_KEYS);
        assert_eq!(s.pins.len(), MAX_KEYS);
        assert_eq!(s.other_open.len(), MAX_KEYS);
        // An existing key stays updatable at the cap, and can be removed.
        s.set_key("other_open:k0", "0");
        assert_eq!(s.other_open.get("k0"), Some(&false));
        s.set_key("collapse:k0", "1");
        s.clear_key("collapse:k0");
        assert_eq!(s.collapsed.len(), MAX_KEYS - 1);

        let long = "x".repeat(MAX_KEY_LEN + 1);
        let before = s.clone();
        s.set_key(&format!("collapse:{long}"), "1");
        s.set_key(&format!("pin:{long}"), "1");
        s.set_key(&format!("other_open:{long}"), "1");
        s.set_key("collapse:", "1");
        s.set_key("sort_mode", &long);
        assert_eq!(s, before);
    }

    #[test]
    fn normalize_repairs_a_hand_edited_document() {
        let long = "x".repeat(MAX_KEY_LEN + 1);
        let mut s = SidebarPrefs {
            collapsed: [long.clone(), String::new(), "ok".into()].into(),
            pins: vec!["a".into(), "a".into(), long.clone(), "b".into()],
            sort: Some(long.clone()),
            mode: Some(String::new()),
            focus_detail: Some("cursor".into()),
            other_open: [(long.clone(), true), ("p".into(), false)].into(),
            more_open: (0..MAX_KEYS + 5).map(|i| format!("m{i}")).collect(),
            ..SidebarPrefs::default()
        };
        s.pins.extend((0..MAX_KEYS + 5).map(|i| format!("p{i}")));
        s.other_open
            .extend((0..MAX_KEYS + 5).map(|i| (format!("o{i}"), true)));
        s.normalize();
        assert_eq!(s.collapsed.len(), 1);
        assert_eq!(s.pins.len(), MAX_KEYS);
        assert_eq!(&s.pins[..2], ["a", "b"]);
        assert_eq!(s.sort, None);
        assert_eq!(s.mode, None);
        assert_eq!(s.focus_detail.as_deref(), Some("cursor"));
        assert_eq!(s.other_open.len(), MAX_KEYS);
        assert_eq!(s.more_open.len(), MAX_KEYS);
    }
}
