//! The key-binding viewer: every binding of the keymap in force, with the
//! context it applies in, where it came from and the conflicts it is part of.
//!
//! Read-only on purpose. Editing waits for the daemon's `bindings.*`
//! capability, so that a rebinding made here is the same rebinding the TUI
//! sees; until then the viewer says where bindings are set (`gui.toml`'s
//! `[keybinds]`). The filter narrows rows by action, key, context or id.

use super::help::Out;
use super::keys::OKey;
use crate::actions::help::HelpGroup;
use crate::actions::{Conflict, ConflictKind, Keymap, fuzzy};
use crate::ui::text_input::{Edit, TextInput};

/// One row: one action in one context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyRow {
    /// What the action does.
    pub action: String,
    /// The stable id (`split-right`), when the action is bindable.
    pub id: Option<String>,
    /// The id is the TUI's own, so one `[keybinds]` line drives both.
    pub tui: bool,
    /// Where it applies (`Global`, `Sidebar`, …).
    pub context: &'static str,
    /// The triggers, as text (`Ctrl+Shift+P · F1`).
    pub keys: String,
    /// A terminal program keeps one of these chords while a pane is typing.
    pub yields: bool,
    /// One of these is the user's.
    pub user: bool,
    /// What is wrong with it, when it is part of a conflict.
    pub conflict: Option<String>,
}

/// The viewer.
#[derive(Clone, Debug)]
pub struct KeymapState {
    /// Every row.
    pub rows: Vec<KeyRow>,
    /// The conflicts, as the keymap reported them.
    pub conflicts: Vec<Conflict>,
    /// The filter line.
    pub input: TextInput,
    /// Indices of the rows the filter keeps, best first.
    pub shown: Vec<usize>,
    /// The selected row (an index into `shown`).
    pub sel: usize,
    /// The first visible row.
    pub top: usize,
    /// The keymap's leader chord, as text.
    pub leader: String,
    /// "App keys first" is on.
    pub app_first: bool,
    /// Bumps on every change the painter must see.
    pub rev: u64,
}

fn describe(c: &Conflict) -> String {
    let what = match c.kind {
        ConflictKind::Ambiguous => "runs two different actions",
        ConflictKind::Redundant => "is bound twice to the same action",
        ConflictKind::PrefixShadow => "starts a longer binding that can then never be reached",
    };
    format!("{} / {} {what}", c.first, c.second)
}

/// The rows of `groups`, with `conflicts` marked on the rows whose triggers
/// they name.
pub fn rows_of(groups: &[HelpGroup], conflicts: &[Conflict]) -> Vec<KeyRow> {
    let mut out = Vec::new();
    for g in groups {
        for e in &g.entries {
            let labels: Vec<&str> = e.keys.iter().map(|k| k.label.as_str()).collect();
            let conflict = conflicts
                .iter()
                .find(|c| {
                    labels.iter().any(|l| *l == c.first || *l == c.second)
                        && g.ctx.is_none_or(|ctx| c.contexts.contains(&ctx))
                })
                .map(describe);
            out.push(KeyRow {
                action: e.label.clone(),
                id: e.id.clone(),
                tui: e.tui,
                context: g.title,
                keys: labels.join(" \u{b7} "),
                yields: e.keys.iter().any(|k| k.yields),
                user: e.keys.iter().any(|k| k.user),
                conflict,
            });
        }
    }
    out
}

impl KeymapState {
    /// The viewer over `km`.
    pub fn open(km: &Keymap) -> Self {
        let groups = crate::actions::help::help(km);
        let conflicts = km.conflicts();
        let rows = rows_of(&groups, &conflicts);
        let shown = (0..rows.len()).collect();
        Self {
            rows,
            conflicts,
            input: TextInput::new(),
            shown,
            sel: 0,
            top: 0,
            leader: km.leader.label(),
            app_first: km.app_first,
            rev: 0,
        }
    }

    /// Refresh the displayed bindings after config reload, keeping the filter.
    pub fn refresh(&mut self, km: &Keymap) {
        let query = self.input.text().to_owned();
        *self = Self::open(km);
        self.input.set_text(&query);
        self.refilter();
    }

    /// The query text.
    pub fn query(&self) -> &str {
        self.input.text()
    }

    /// How many rows carry a conflict.
    pub fn conflict_rows(&self) -> usize {
        self.rows.iter().filter(|r| r.conflict.is_some()).count()
    }

    /// The row at position `i` of the filtered list.
    pub fn row(&self, i: usize) -> Option<&KeyRow> {
        self.shown.get(i).and_then(|r| self.rows.get(*r))
    }

    fn refilter(&mut self) {
        let q = self.input.text().trim().to_string();
        if q.is_empty() {
            self.shown = (0..self.rows.len()).collect();
        } else {
            let mut scored: Vec<(i32, usize)> = self
                .rows
                .iter()
                .enumerate()
                .filter_map(|(i, r)| {
                    let hay = format!(
                        "{} {} {} {}",
                        r.action,
                        r.keys,
                        r.context,
                        r.id.as_deref().unwrap_or("")
                    );
                    fuzzy(&q, &r.action)
                        .map(|s| (s + 100, i))
                        .or_else(|| fuzzy(&q, &hay).map(|s| (s, i)))
                })
                .collect();
            scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            self.shown = scored.into_iter().map(|(_, i)| i).collect();
        }
        self.sel = 0;
        self.top = 0;
        self.rev += 1;
    }

    fn keep_visible(&mut self, rows: usize) {
        let rows = rows.max(1);
        if self.sel < self.top {
            self.top = self.sel;
        } else if self.sel >= self.top + rows {
            self.top = self.sel + 1 - rows;
        }
        self.top = self.top.min(self.shown.len().saturating_sub(rows));
        self.rev += 1;
    }

    /// Move the selection by `delta`, clamped.
    pub fn move_sel(&mut self, delta: isize, rows: usize) {
        if self.shown.is_empty() {
            return;
        }
        self.sel = (self.sel as isize + delta).clamp(0, self.shown.len() as isize - 1) as usize;
        self.keep_visible(rows);
    }

    /// Scroll the list by `rows` without moving the selection (the wheel).
    pub fn scroll(&mut self, delta: isize, visible: usize) {
        let max = self.shown.len().saturating_sub(visible.max(1));
        self.top = (self.top as isize + delta).clamp(0, max as isize) as usize;
        self.rev += 1;
    }

    /// Insert text into the filter.
    pub fn insert(&mut self, text: &str) {
        self.edit(Edit::Insert(text.to_string()));
    }

    /// Paste into the filter.
    pub fn paste(&mut self, text: &str) {
        self.edit(Edit::Paste(text.to_string()));
    }

    fn edit(&mut self, e: Edit) -> Out {
        let out = self.input.apply(e);
        if out.changed {
            self.refilter();
        }
        self.rev += 1;
        out.clipboard.map_or(Out::None, Out::Clipboard)
    }

    /// One key; `rows` is how many rows are visible.
    pub fn key(&mut self, k: OKey, rows: usize) -> Out {
        match k {
            OKey::Close if !self.input.text().is_empty() => {
                self.input.set_text("");
                self.refilter();
                Out::None
            }
            OKey::Close => Out::Close,
            OKey::Up => {
                self.move_sel(-1, rows);
                Out::None
            }
            OKey::Down | OKey::Tab => {
                self.move_sel(1, rows);
                Out::None
            }
            OKey::BackTab => {
                self.move_sel(-1, rows);
                Out::None
            }
            OKey::PageUp => {
                self.move_sel(-(rows as isize), rows);
                Out::None
            }
            OKey::PageDown => {
                self.move_sel(rows as isize, rows);
                Out::None
            }
            OKey::Top => {
                self.sel = 0;
                self.keep_visible(rows);
                Out::None
            }
            OKey::Bottom => {
                self.sel = self.shown.len().saturating_sub(1);
                self.keep_visible(rows);
                Out::None
            }
            OKey::Paste => Out::Paste,
            OKey::Space => self.edit(Edit::Insert(" ".into())),
            OKey::Left => self.edit(Edit::Left {
                word: false,
                extend: false,
            }),
            OKey::Right => self.edit(Edit::Right {
                word: false,
                extend: false,
            }),
            OKey::Edit(e) => self.edit(e),
            OKey::Enter | OKey::Back | OKey::Forward => Out::None,
        }
    }

    /// Hash everything the painter shows.
    pub fn hash_into(&self, h: &mut crate::ui::hash::InputHasher) {
        h.put(&self.rev)
            .put(&self.sel)
            .put(&self.top)
            .put(&self.input.text())
            .put(&self.input.caret())
            .put(&self.input.selection());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_cover_every_context_and_name_their_keys() {
        let s = KeymapState::open(&Keymap::new());
        assert!(s.rows.len() > 60, "{}", s.rows.len());
        let palette = s
            .rows
            .iter()
            .find(|r| r.action == "Command palette" && r.context == "Global")
            .expect("palette row");
        assert_eq!(palette.id.as_deref(), Some("palette"));
        assert!(
            palette.tui
                && palette.keys.contains("Ctrl+Shift+P")
                && palette.keys.contains("Ctrl+Space")
        );
        assert!(
            palette.yields,
            "Ctrl+Space is a program's while it is typing"
        );
        for ctx in ["Global", "Sidebar", "Command palette"] {
            assert!(s.rows.iter().any(|r| r.context == ctx), "{ctx}");
        }
        assert_eq!(s.conflict_rows(), 0, "the shipped keymap has no conflicts");
        assert_eq!(s.leader, "Ctrl+Shift+Space");
    }

    #[test]
    fn a_conflict_is_flagged_on_the_rows_it_names_and_user_bindings_are_marked() {
        let mut km = Keymap::new();
        // Two actions on one trigger: the user's wins at run time, but the viewer says so.
        km.apply_overrides(&[
            ("toggle-sidebar", "Ctrl Alt q"),
            ("toggle-panel", "Ctrl Alt q"),
        ]);
        let s = KeymapState::open(&km);
        let bad: Vec<&KeyRow> = s.rows.iter().filter(|r| r.conflict.is_some()).collect();
        assert!(bad.len() >= 2, "{bad:?}");
        assert!(
            bad.iter().any(|r| r.action == "Toggle sidebar")
                && bad.iter().any(|r| r.action == "Toggle right panel")
        );
        assert!(
            bad[0]
                .conflict
                .as_deref()
                .is_some_and(|c| c.contains("Ctrl+Alt+Q") && c.contains("two different actions")),
            "{:?}",
            bad[0].conflict
        );
        assert!(
            s.rows
                .iter()
                .any(|r| r.user && r.action == "Toggle sidebar")
        );
    }

    #[test]
    fn the_filter_matches_action_key_context_and_id_and_restores_on_clear() {
        let mut s = KeymapState::open(&Keymap::new());
        let all = s.shown.len();
        s.insert("split");
        assert!(!s.shown.is_empty() && s.shown.len() < all);
        assert!(
            s.row(0)
                .is_some_and(|r| r.action.to_lowercase().contains("split")),
            "an action-name match ranks first"
        );
        s.key(OKey::Close, 10);
        assert_eq!(s.shown.len(), all, "Esc clears the filter first");
        s.insert("ctrl+shift+p");
        assert!(
            s.shown
                .iter()
                .filter_map(|i| s.rows.get(*i))
                .any(|r| r.keys.contains("Ctrl+Shift+P")),
            "a key search finds the row"
        );
        s.key(OKey::Close, 10);
        assert_eq!(s.key(OKey::Close, 10), Out::Close, "and only then closes");
        s.insert("zzzzqqqq");
        assert!(s.shown.is_empty(), "nothing matches");
        s.key(OKey::Down, 10);
        assert_eq!(s.sel, 0, "no rows: the selection stays");
    }

    #[test]
    fn the_selection_clamps_and_the_window_follows_it() {
        let mut s = KeymapState::open(&Keymap::new());
        let n = s.shown.len();
        s.key(OKey::Bottom, 8);
        assert_eq!((s.sel, s.top), (n - 1, n - 8));
        s.key(OKey::Down, 8);
        assert_eq!(s.sel, n - 1);
        s.key(OKey::PageUp, 8);
        assert_eq!(s.sel, n - 9);
        s.key(OKey::Top, 8);
        assert_eq!((s.sel, s.top), (0, 0));
        s.scroll(5, 8);
        assert_eq!(
            (s.sel, s.top),
            (0, 5),
            "the wheel moves the window, not the selection"
        );
        s.scroll(-50, 8);
        assert_eq!(s.top, 0);
    }
}
