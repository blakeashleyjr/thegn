//! The rollback / discard window (item 604): a dedicated modal listing every
//! working-tree change with a checkbox, a per-row preview of the cursor's
//! change, and a bulk-discard that partitions tracked files (restored to HEAD)
//! from untracked ones (deleted). A destructive op gets its own confirm
//! boundary, away from the interaction-dense changes panel.
//!
//! The state machine is pure and unit-tested; `render` paints a centered layer
//! and takes the cursor row's preview lines as data so the module stays
//! decoupled from the panel's hunk cache.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use termwiz::input::{KeyCode, Modifiers};

use crate::chrome::S;
use crate::layer::{Anchor, LayerSpec, open_layer};
use crate::panel::{ChangeRow, Stage};
use crate::seg::{self, Line, Tok, seg, sp};
use termwiz::surface::Surface;

use crate::compositor::Rect;

/// One selectable change in the rollback window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackRow {
    pub path: String,
    /// Porcelain status glyph ("M", "A", "?", …) for display.
    pub status: String,
    pub stage: Stage,
    /// Untracked files are *deleted* on discard (`clean -f`); tracked ones are
    /// restored from HEAD (`checkout HEAD --` — index and worktree both).
    pub untracked: bool,
    /// Whether discarding this row removes the file from disk: untracked
    /// files, and tracked rows with no HEAD version (a staged-new or
    /// intent-to-add file, including one whose worktree copy was edited
    /// since), which `discard_file` removes with `rm -f`.
    pub deletes: bool,
}

/// Discard deletes rows with no HEAD version: untracked files, and staged-new
/// or intent-to-add files (status `A`), even when edited since (porcelain `AM`).
fn deletes_on_discard(change: &ChangeRow) -> bool {
    change.stage == Stage::Untracked || change.added_in_index || change.status == "A"
}

/// What a key meant to the modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollbackOutcome {
    Pending,
    Cancel,
    /// Discard the marked rows.
    Confirm,
}

/// The rollback window's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackModal {
    pub rows: Vec<RollbackRow>,
    pub marked: BTreeSet<usize>,
    pub cursor: usize,
    worktree: PathBuf,
    selection_invalidated: bool,
}

impl RollbackModal {
    /// Build from the changes section's rows. Conflicted entries are excluded —
    /// discarding mid-conflict is a separate, more dangerous operation.
    pub fn from_changes(changes: &[ChangeRow], worktree: PathBuf) -> Self {
        let rows = changes
            .iter()
            .filter(|c| c.stage != Stage::Conflict)
            .map(|c| RollbackRow {
                path: c.path.clone(),
                status: c.status.clone(),
                untracked: c.stage == Stage::Untracked,
                stage: c.stage,
                deletes: deletes_on_discard(c),
            })
            .collect();
        RollbackModal {
            rows,
            marked: BTreeSet::new(),
            cursor: 0,
            worktree,
            selection_invalidated: false,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Drop modal entries whose current panel state no longer matches the
    /// snapshot the user opened. Marks and cursor follow surviving row identities.
    pub fn refresh_changes(&mut self, changes: &[ChangeRow]) {
        let cursor_row = self.rows.get(self.cursor).cloned();
        let marked_rows: Vec<(String, Stage)> = self
            .marked
            .iter()
            .filter_map(|index| {
                self.rows
                    .get(*index)
                    .map(|row| (row.path.clone(), row.stage))
            })
            .collect();
        let had_marks = !self.marked.is_empty();
        let had_cursor = cursor_row.is_some();
        self.rows = self
            .rows
            .iter()
            .filter_map(|old| {
                let current = changes
                    .iter()
                    .find(|change| change.path == old.path && change.stage == old.stage)?;
                let deletes = deletes_on_discard(current);
                (current.stage == old.stage
                    && current.stage != Stage::Conflict
                    && (current.stage == Stage::Untracked) == old.untracked
                    && deletes == old.deletes)
                    .then(|| RollbackRow {
                        path: current.path.clone(),
                        status: current.status.clone(),
                        stage: current.stage,
                        untracked: current.stage == Stage::Untracked,
                        deletes,
                    })
            })
            .collect();
        self.marked = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| {
                marked_rows
                    .contains(&(row.path.clone(), row.stage))
                    .then_some(index)
            })
            .collect();
        let cursor_survived = cursor_row.as_ref().is_some_and(|cursor| {
            self.rows
                .iter()
                .any(|row| row.path == cursor.path && row.stage == cursor.stage)
        });
        self.cursor = cursor_row
            .and_then(|cursor| {
                self.rows
                    .iter()
                    .position(|row| row.path == cursor.path && row.stage == cursor.stage)
            })
            .unwrap_or_else(|| self.cursor.min(self.rows.len().saturating_sub(1)));
        let marked_survived = !self.marked.is_empty();
        if (had_marks && !marked_survived) || (!had_marks && had_cursor && !cursor_survived) {
            self.selection_invalidated = true;
        }
    }

    pub fn move_up(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
        self.selection_invalidated = false;
    }

    pub fn move_down(&mut self) {
        if self.cursor + 1 < self.rows.len() {
            self.cursor += 1;
        }
        self.selection_invalidated = false;
    }

    /// Toggle the mark on the cursor row.
    pub fn toggle(&mut self) {
        self.selection_invalidated = false;
        if self.cursor < self.rows.len() && !self.marked.remove(&self.cursor) {
            self.marked.insert(self.cursor);
        }
    }

    pub fn select_all(&mut self) {
        self.marked = (0..self.rows.len()).collect();
        self.selection_invalidated = false;
    }

    pub fn clear_marks(&mut self) {
        self.marked.clear();
        self.selection_invalidated = false;
    }

    /// The `(path, untracked)` pairs to discard — the marked rows, or (when
    /// nothing is marked) the cursor row as a convenience.
    pub fn marked_paths(&self) -> Vec<(String, bool)> {
        self.selection()
            .into_iter()
            .filter_map(|i| self.rows.get(i))
            .map(|r| (r.path.clone(), r.untracked))
            .collect()
    }

    /// Return the confirmation payload only while the modal still belongs to
    /// the active worktree.
    pub fn paths_for_worktree(&self, worktree: &Path) -> Option<Vec<(String, bool)>> {
        self.belongs_to_worktree(worktree)
            .then(|| self.marked_paths())
    }

    pub fn belongs_to_worktree(&self, worktree: &Path) -> bool {
        self.worktree.as_path() == worktree
    }

    /// The row indices the current selection covers — the marked rows, or the
    /// cursor row when nothing is marked (the same rule as `marked_paths`).
    /// Nothing once a refresh dropped every marked row.
    fn selection(&self) -> Vec<usize> {
        if self.selection_invalidated {
            Vec::new()
        } else if !self.marked.is_empty() {
            self.marked
                .iter()
                .copied()
                .filter(|i| *i < self.rows.len())
                .collect()
        } else if self.rows.is_empty() {
            Vec::new()
        } else {
            vec![self.cursor.min(self.rows.len() - 1)]
        }
    }

    /// How many files the current selection would delete from disk
    /// (untracked files plus staged-new ones, which have no HEAD version).
    pub fn deletes_in_selection(&self) -> usize {
        self.selection()
            .into_iter()
            .filter(|i| self.rows[*i].deletes)
            .count()
    }

    /// The header badge: how many files Enter would discard (the cursor row
    /// counts when nothing is marked) and how many of those it deletes.
    pub fn badge(&self) -> String {
        let n = self.selection().len();
        let deletes = self.deletes_in_selection();
        if deletes > 0 {
            format!(" {n} selected · {deletes} delete ")
        } else {
            format!(" {n} selected ")
        }
    }

    /// Build the cursor row's preview lines from the panel hunk cache. Untracked
    /// rows have no diff; tracked rows show their cached hunks (header + a few
    /// signed lines), or a "no cached diff" note when the cache is cold.
    pub fn preview_for(
        &self,
        hunks: &std::collections::HashMap<String, Vec<thegn_svc::git::Hunk>>,
    ) -> Vec<Line> {
        let Some(row) = self.rows.get(self.cursor) else {
            return Vec::new();
        };
        if row.untracked {
            return vec![Line::segs(vec![
                seg(Tok::Slot(S::Ghost2), "untracked"),
                seg(Tok::Slot(S::Ghost), " · whole file deleted"),
            ])];
        }
        match hunks.get(&row.path) {
            Some(hs) if !hs.is_empty() => {
                let mut lines = Vec::new();
                for h in hs.iter().take(2) {
                    lines.push(Line::segs(vec![seg(
                        Tok::Slot(S::Ghost2),
                        h.header.clone(),
                    )]));
                    for (origin, text) in h.lines.iter().take(4) {
                        let (tok, mark) = match origin {
                            '+' => (Tok::Hue(thegn_core::theme::Hue::Green), "+ "),
                            '-' => (Tok::Hue(thegn_core::theme::Hue::Red), "− "),
                            _ => (Tok::Slot(S::Ghost), "  "),
                        };
                        lines.push(Line::segs(vec![
                            seg(Tok::Slot(S::Ghost3), mark),
                            seg(tok, text.clone()),
                        ]));
                    }
                }
                lines
            }
            _ => vec![Line::segs(vec![seg(
                Tok::Slot(S::Ghost2),
                "no cached diff",
            )])],
        }
    }

    pub fn handle_key(&mut self, key: &KeyCode, _mods: Modifiers) -> RollbackOutcome {
        if crate::input::is_escape_key(key) {
            return RollbackOutcome::Cancel;
        }
        match key {
            KeyCode::Char('j') | KeyCode::DownArrow => {
                self.move_down();
                RollbackOutcome::Pending
            }
            KeyCode::Char('k') | KeyCode::UpArrow => {
                self.move_up();
                RollbackOutcome::Pending
            }
            KeyCode::Char(' ') => {
                self.toggle();
                RollbackOutcome::Pending
            }
            KeyCode::Char('a') => {
                self.select_all();
                RollbackOutcome::Pending
            }
            KeyCode::Char('c') => {
                self.clear_marks();
                RollbackOutcome::Pending
            }
            KeyCode::Enter => RollbackOutcome::Confirm,
            _ => RollbackOutcome::Pending,
        }
    }

    /// Paint the modal. `preview` is the pre-rendered diff preview for the
    /// cursor row (supplied by the caller from the hunk cache); empty when none.
    pub fn render(&self, surface: &mut Surface, screen: Rect, preview: &[Line]) {
        const COLS: usize = 76;
        let list_rows = self.rows.len().min(10);
        let preview_rows = preview.len().min(8);
        // Surface the irreversible part: untracked and staged-new files are
        // *deleted*, not restorable from HEAD, so call out their count.
        let badge = self.badge();
        let spec = LayerSpec {
            title: "rollback changes".into(),
            badge: Some(badge),
            cols: COLS,
            // prompt? no — header + list + rule + preview + rule + footer
            rows: list_rows + preview_rows + 4,
            anchor: Anchor::Center,
            ..LayerSpec::default()
        };
        let Some(inner) = open_layer(surface, screen, &spec) else {
            return;
        };
        let panel = Tok::Slot(S::Panel);
        let rule = Line::Fill {
            ch: '╌',
            fg: Tok::Slot(S::Ghost3),
        };
        let mut y = inner.y;
        // The layer clamps to small screens, so lay out against the interior
        // actually granted: the footer owns the last row, everything else
        // stops above it.
        let fy = inner.y + inner.rows - 1;
        let list_vis = list_rows.min(fy - inner.y);

        // Rows: checkbox + status + path; cursor row tinted. Scroll against
        // the visible row count so the cursor row is always on screen.
        let offset = self.cursor.saturating_sub(list_vis.saturating_sub(1));
        for (row, r) in self.rows.iter().enumerate().skip(offset).take(list_vis) {
            let checked = self.marked.contains(&row);
            let box_glyph = if checked { "☑ " } else { "☐ " };
            let status_tok = if r.deletes {
                Tok::Slot(S::Ghost2)
            } else {
                Tok::Slot(S::Text)
            };
            let mut segs = vec![
                sp(1),
                seg(Tok::Slot(S::Accent), box_glyph),
                seg(status_tok, format!("{:<2} ", r.status)),
                seg(Tok::Slot(S::Text), r.path.clone()),
            ];
            if r.deletes {
                segs.push(seg(Tok::Slot(S::Ghost2), "  (delete)"));
            }
            let bg = if row == self.cursor {
                Tok::SelAccent
            } else {
                panel
            };
            seg::draw_line(surface, inner.x, y, inner.cols, &Line::segs(segs), bg);
            y += 1;
        }

        if preview_rows > 0 && y + 1 < fy {
            seg::draw_line(surface, inner.x, y, inner.cols, &rule, panel);
            y += 1;
            for pl in preview.iter().take(preview_rows) {
                if y >= fy {
                    break;
                }
                seg::draw_line(surface, inner.x, y, inner.cols, pl, panel);
                y += 1;
            }
        }

        // Footer.
        let footer = Line::segs(vec![
            seg(Tok::Slot(S::Ghost2), "space"),
            seg(Tok::Slot(S::Ghost), " mark  "),
            seg(Tok::Slot(S::Ghost2), "a"),
            seg(Tok::Slot(S::Ghost), " all  "),
            seg(Tok::Slot(S::Ghost2), "c"),
            seg(Tok::Slot(S::Ghost), " clear  "),
            seg(Tok::Slot(S::Ghost2), "↵"),
            seg(Tok::Slot(S::Ghost), " discard  "),
            seg(Tok::Slot(S::Ghost2), "esc"),
            seg(Tok::Slot(S::Ghost), " cancel"),
        ]);
        seg::draw_line(surface, inner.x, fy, inner.cols, &footer, panel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(path: &str, stage: Stage) -> ChangeRow {
        ChangeRow {
            status: "M".into(),
            stage,
            added_in_index: false,
            dir: String::new(),
            name: path.into(),
            path: path.into(),
            added: 0,
            deleted: 0,
            count: thegn_svc::git::DiffCount::Exact(0),
            submodule: None,
            incoming: false,
        }
    }

    fn modal() -> RollbackModal {
        RollbackModal::from_changes(
            &[
                change("a.rs", Stage::Unstaged),
                change("b.rs", Stage::Staged),
                change("new.txt", Stage::Untracked),
                change("conflict.rs", Stage::Conflict),
            ],
            PathBuf::from("/worktree"),
        )
    }

    #[test]
    fn from_changes_excludes_conflicts_and_flags_untracked() {
        let m = modal();
        assert_eq!(m.rows.len(), 3, "conflict row dropped");
        assert!(!m.rows[0].untracked);
        assert!(m.rows[2].untracked, "new.txt is untracked");
        assert!(m.rows[2].deletes, "new.txt is deleted on discard");
    }

    #[test]
    fn from_changes_warns_that_added_then_modified_files_will_be_deleted() {
        let mut added_then_modified = change("new.rs", Stage::Unstaged);
        added_then_modified.added_in_index = true;
        let m = RollbackModal::from_changes(&[added_then_modified], PathBuf::from("/worktree"));

        assert!(!m.rows[0].untracked, "the file is now present in the index");
        assert!(m.rows[0].deletes, "there is no HEAD version to restore");
        assert_eq!(m.deletes_in_selection(), 1);
    }

    #[test]
    fn refresh_changes_drops_rows_that_changed_stage_and_preserves_survivors() {
        let mut m = modal();
        m.select_all();
        let current = [
            change("a.rs", Stage::Staged),
            change("b.rs", Stage::Staged),
            change("new.txt", Stage::Staged),
        ];

        m.refresh_changes(&current);

        assert_eq!(
            m.rows
                .iter()
                .map(|row| row.path.as_str())
                .collect::<Vec<_>>(),
            vec!["b.rs"]
        );
        assert_eq!(m.marked, BTreeSet::from([0]));
        assert_eq!(m.cursor, 0);
    }

    #[test]
    fn refresh_invalidates_marked_confirmation_when_no_marked_row_survives() {
        let mut m = RollbackModal::from_changes(
            &[
                change("new.txt", Stage::Untracked),
                change("other.rs", Stage::Unstaged),
            ],
            PathBuf::from("/worktree"),
        );
        m.toggle();
        m.move_down();

        m.refresh_changes(&[
            change("new.txt", Stage::Staged),
            change("other.rs", Stage::Unstaged),
        ]);

        assert_eq!(
            m.paths_for_worktree(Path::new("/worktree")),
            Some(Vec::new())
        );
    }

    #[test]
    fn refresh_invalidates_cursor_confirmation_when_cursor_row_disappears() {
        let mut m = RollbackModal::from_changes(
            &[
                change("new.txt", Stage::Untracked),
                change("other.rs", Stage::Unstaged),
            ],
            PathBuf::from("/worktree"),
        );

        m.refresh_changes(&[
            change("new.txt", Stage::Staged),
            change("other.rs", Stage::Unstaged),
        ]);

        assert_eq!(
            m.paths_for_worktree(Path::new("/worktree")),
            Some(Vec::new())
        );
    }

    #[test]
    fn refresh_preserves_duplicate_path_rows_by_stage() {
        let untracked = change("file", Stage::Untracked);
        let staged_delete = change("file", Stage::Staged);
        let mut m = RollbackModal::from_changes(
            &[staged_delete, untracked.clone()],
            PathBuf::from("/worktree"),
        );
        m.cursor = 1;
        m.toggle();

        m.refresh_changes(&[change("file", Stage::Staged), untracked]);

        assert_eq!(m.rows.len(), 2);
        assert_eq!(m.rows[1].stage, Stage::Untracked);
        assert_eq!(m.marked_paths(), vec![("file".into(), true)]);
    }

    #[test]
    fn confirmation_payload_is_bound_to_opening_worktree() {
        let m = modal();

        assert!(m.paths_for_worktree(Path::new("/other-worktree")).is_none());
        assert_eq!(
            m.paths_for_worktree(Path::new("/worktree")),
            Some(vec![("a.rs".into(), false)])
        );
    }

    #[test]
    fn toggle_and_select_all_and_clear() {
        let mut m = modal();
        m.toggle(); // mark row 0
        assert!(m.marked.contains(&0));
        m.toggle(); // unmark row 0
        assert!(m.marked.is_empty());
        m.select_all();
        assert_eq!(m.marked.len(), 3);
        m.clear_marks();
        assert!(m.marked.is_empty());
    }

    #[test]
    fn cursor_moves_and_clamps() {
        let mut m = modal();
        m.move_up();
        assert_eq!(m.cursor, 0, "clamps at top");
        m.move_down();
        m.move_down();
        m.move_down(); // only 3 rows → clamps at 2
        assert_eq!(m.cursor, 2);
    }

    #[test]
    fn marked_paths_partitions_tracked_and_untracked() {
        let mut m = modal();
        m.select_all();
        let paths = m.marked_paths();
        assert_eq!(paths.len(), 3);
        // a.rs/b.rs tracked (false), new.txt untracked (true).
        assert!(paths.contains(&("a.rs".to_string(), false)));
        assert!(paths.contains(&("new.txt".to_string(), true)));
        assert_eq!(m.deletes_in_selection(), 1);
    }

    #[test]
    fn marked_paths_falls_back_to_cursor_when_nothing_marked() {
        let mut m = modal();
        m.move_down(); // cursor on b.rs
        assert_eq!(m.marked_paths(), vec![("b.rs".to_string(), false)]);
    }

    #[test]
    fn staged_new_file_is_flagged_as_a_delete() {
        // `discard_file` removes a file with no HEAD version (`rm -f`), so a
        // staged-new row must be called out as a delete like an untracked one,
        // while still taking the tracked (HEAD-probing) discard path.
        let mut added = change("fresh.rs", Stage::Staged);
        added.status = "A".into();
        let m = RollbackModal::from_changes(
            &[added, change("a.rs", Stage::Unstaged)],
            PathBuf::from("/worktree"),
        );
        assert!(m.rows[0].deletes && !m.rows[0].untracked);
        assert!(!m.rows[1].deletes);
        assert_eq!(m.marked_paths(), vec![("fresh.rs".to_string(), false)]);
        assert_eq!(m.deletes_in_selection(), 1);
        assert_eq!(m.badge(), " 1 selected · 1 delete ");
    }

    #[test]
    fn badge_counts_the_cursor_row_when_nothing_is_marked() {
        // Enter with nothing marked discards the cursor row, so the badge must
        // not claim "0" files while announcing a delete.
        let mut m = modal();
        m.move_down();
        m.move_down(); // cursor on new.txt (untracked)
        assert_eq!(m.badge(), " 1 selected · 1 delete ");
        m.select_all();
        assert_eq!(m.badge(), " 3 selected · 1 delete ");
    }

    fn render_text(m: &RollbackModal, cols: usize, rows: usize) -> String {
        let mut surface = Surface::new(cols, rows);
        let screen = Rect {
            x: 0,
            y: 0,
            cols,
            rows,
        };
        let preview = m.preview_for(&std::collections::HashMap::new());
        m.render(&mut surface, screen, &preview);
        surface.screen_chars_to_string()
    }

    #[test]
    fn render_shows_a_single_line_preview() {
        // The untracked note (and "no cached diff") is one line; the preview
        // loop used to draw `len - 1` lines, so it never appeared.
        let mut m = modal();
        m.move_down();
        m.move_down(); // cursor on new.txt (untracked)
        assert!(render_text(&m, 100, 40).contains("whole file deleted"));
        m.move_up(); // b.rs: tracked, cold hunk cache
        assert!(render_text(&m, 100, 40).contains("no cached diff"));
    }

    #[test]
    fn render_keeps_the_cursor_row_visible_on_a_short_screen() {
        // The layer clamps to the screen; the list must scroll against the
        // rows actually granted, or the row Enter discards is off-screen.
        let changes: Vec<ChangeRow> = (0..20)
            .map(|i| change(&format!("f{i}.rs"), Stage::Unstaged))
            .collect();
        let mut m = RollbackModal::from_changes(&changes, PathBuf::from("/worktree"));
        for _ in 0..19 {
            m.move_down();
        }
        let text = render_text(&m, 100, 10);
        let lines: Vec<&str> = text.lines().collect();
        let at = |needle: &str| lines.iter().position(|l| l.contains(needle));
        let cursor_row = at("f19.rs").expect("cursor row drawn");
        let footer_row = at("discard").expect("footer drawn");
        // Rows past the box used to be drawn below the footer (termwiz clamps
        // them onto the last screen row), outside the modal's frame.
        assert!(
            cursor_row < footer_row,
            "cursor row inside the box:\n{text}"
        );
    }

    #[test]
    fn help_describes_the_irreversible_discard() {
        // The help pages described `rollback` as restoring "a prior
        // snapshot"; it is a permanent discard that deletes untracked and
        // newly added files.
        let page = include_str!("../../../../docs/help/git-and-diffs.md");
        let section = page
            .split("## Rollback")
            .nth(1)
            .and_then(|rest| rest.split("\n## ").next())
            .expect("rollback section");
        assert!(!section.contains("prior snapshot"));
        assert!(section.contains("permanent") && section.contains("**deleted**"));
        let quick = include_str!("../../../../docs/help/quick-reference.md");
        let row = quick
            .lines()
            .find(|l| l.contains("`rollback` (palette)"))
            .expect("quick-reference row");
        assert!(!row.contains("snapshot") && row.contains("deleted"));
        assert!(row.contains("cursor file when nothing is marked"));
    }

    #[test]
    fn keys_drive_the_state_machine() {
        let mut m = modal();
        assert_eq!(
            m.handle_key(&KeyCode::Char(' '), Modifiers::NONE),
            RollbackOutcome::Pending
        );
        assert!(m.marked.contains(&0));
        assert_eq!(
            m.handle_key(&KeyCode::Enter, Modifiers::NONE),
            RollbackOutcome::Confirm
        );
        assert_eq!(
            m.handle_key(&KeyCode::Escape, Modifiers::NONE),
            RollbackOutcome::Cancel
        );
    }
}
