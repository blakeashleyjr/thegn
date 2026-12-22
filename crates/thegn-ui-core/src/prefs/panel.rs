//! The right panel's presentation state: which section is open, how wide the
//! panel is, and the Files tree's collapsed directories.
//!
//! Strings that name a host enum (`open`, `tab`, `width`) are the host's own
//! keys; an unknown one is the host's to reject at load.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{Extra, MAX_KEY_LEN, MAX_KEYS, key_ok};

/// The most per-section width entries remembered (one per panel section).
pub const MAX_SECTION_WIDTHS: usize = 64;

/// The persisted panel state.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PanelPrefs {
    /// The open accordion section.
    pub open: Option<String>,
    /// The panel's width class (normal, half, wide…).
    pub width: Option<String>,
    /// A separator-dragged width in columns; wins over the config default.
    pub cols: Option<u32>,
    /// The active tab.
    pub tab: Option<String>,
    /// Directories collapsed in the Files tree.
    pub files_collapsed: BTreeSet<String>,
    /// The help page the panel last showed.
    pub help_page: Option<String>,
    /// How far that page was scrolled.
    pub help_scroll: Option<u32>,
    /// The width class remembered for each section.
    pub section_widths: BTreeMap<String, String>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl PanelPrefs {
    /// Record a Files-tree directory as collapsed or expanded (expanded is the
    /// default, so it is removed rather than stored).
    pub fn set_files_collapsed(&mut self, dir: &str, collapsed: bool) {
        if !collapsed {
            self.files_collapsed.remove(dir);
        } else if key_ok(dir)
            && (self.files_collapsed.contains(dir) || self.files_collapsed.len() < MAX_KEYS)
        {
            self.files_collapsed.insert(dir.to_string());
        }
    }

    /// Remember the width class of one section.
    pub fn set_section_width(&mut self, section: &str, width: &str) {
        if !key_ok(section) || width.is_empty() || width.len() > MAX_KEY_LEN {
            return;
        }
        if self.section_widths.contains_key(section)
            || self.section_widths.len() < MAX_SECTION_WIDTHS
        {
            self.section_widths
                .insert(section.to_string(), width.to_string());
        }
    }

    pub(super) fn normalize(&mut self) {
        self.files_collapsed.retain(|k| key_ok(k));
        while self.files_collapsed.len() > MAX_KEYS {
            self.files_collapsed.pop_last();
        }
        self.section_widths
            .retain(|k, v| key_ok(k) && !v.is_empty() && v.len() <= MAX_KEY_LEN);
        while self.section_widths.len() > MAX_SECTION_WIDTHS {
            self.section_widths.pop_last();
        }
        for field in [
            &mut self.open,
            &mut self.width,
            &mut self.tab,
            &mut self.help_page,
        ] {
            if field.as_deref().is_some_and(|v| v.len() > MAX_KEY_LEN) {
                *field = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapsed_directories_are_stored_by_presence() {
        let mut p = PanelPrefs::default();
        p.set_files_collapsed("src/a", true);
        p.set_files_collapsed("src/b", true);
        p.set_files_collapsed("src/a", false);
        assert_eq!(p.files_collapsed.iter().collect::<Vec<_>>(), ["src/b"]);
        p.set_files_collapsed("", true);
        p.set_files_collapsed(&"x".repeat(MAX_KEY_LEN + 1), true);
        assert_eq!(p.files_collapsed.len(), 1);
    }

    #[test]
    fn collapsed_directories_are_bounded() {
        let mut p = PanelPrefs::default();
        for i in 0..MAX_KEYS + 5 {
            p.set_files_collapsed(&format!("d{i}"), true);
        }
        assert_eq!(p.files_collapsed.len(), MAX_KEYS);
        p.set_files_collapsed("d0", true);
        assert_eq!(p.files_collapsed.len(), MAX_KEYS);
        p.set_files_collapsed("d0", false);
        assert_eq!(p.files_collapsed.len(), MAX_KEYS - 1);
    }

    #[test]
    fn section_widths_are_validated_and_bounded() {
        let mut p = PanelPrefs::default();
        p.set_section_width("git", "half");
        p.set_section_width("git", "normal");
        p.set_section_width("", "half");
        p.set_section_width("pr", "");
        p.set_section_width("pr", &"x".repeat(MAX_KEY_LEN + 1));
        assert_eq!(p.section_widths.len(), 1);
        assert_eq!(p.section_widths["git"], "normal");
        for i in 0..MAX_SECTION_WIDTHS + 5 {
            p.set_section_width(&format!("s{i}"), "half");
        }
        assert_eq!(p.section_widths.len(), MAX_SECTION_WIDTHS);
        p.set_section_width("git", "wide");
        assert_eq!(p.section_widths["git"], "wide");
    }

    #[test]
    fn normalize_drops_oversized_and_surplus_entries() {
        let long = "x".repeat(MAX_KEY_LEN + 1);
        let mut p = PanelPrefs {
            open: Some(long.clone()),
            width: Some("half".into()),
            tab: Some(long.clone()),
            help_page: Some(long.clone()),
            files_collapsed: (0..MAX_KEYS + 3).map(|i| format!("d{i}")).collect(),
            section_widths: (0..MAX_SECTION_WIDTHS + 3)
                .map(|i| (format!("s{i}"), "half".to_string()))
                .collect(),
            ..PanelPrefs::default()
        };
        p.files_collapsed.insert(String::new());
        p.section_widths.insert("bad".into(), String::new());
        p.normalize();
        assert_eq!(p.open, None);
        assert_eq!(p.tab, None);
        assert_eq!(p.help_page, None);
        assert_eq!(p.width.as_deref(), Some("half"));
        assert_eq!(p.files_collapsed.len(), MAX_KEYS);
        assert_eq!(p.section_widths.len(), MAX_SECTION_WIDTHS);
        assert!(!p.section_widths.contains_key("bad"));
    }
}
