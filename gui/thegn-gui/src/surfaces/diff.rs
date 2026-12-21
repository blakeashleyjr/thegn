//! State and pure helpers for the centered git diff surface.

use crate::ui::hash::InputHasher;
use crate::ui::list::VirtualList;
use crate::ui::text_input::TextInput;
use thegn_proto::control_dto::{
    GitDiffAgainst, GitDiffFile, GitDiffFileBody, GitDiffHunk, GitDiffLine, GitDiffLineKind,
};

/// Per-file hunk request state.
#[derive(Clone, Debug, PartialEq)]
pub enum FileLoad {
    Idle,
    Loading,
    Ready(GitDiffFileBody),
    Error(String),
    TooLarge,
}

/// The active presentation mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DiffMode {
    #[default]
    Unified,
    SideBySide,
}

/// A line pair used by the side-by-side renderer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinePair {
    pub old: Option<String>,
    pub new: Option<String>,
    /// The old side's line number (absent for padding and the daemon's gaps).
    pub old_no: Option<u64>,
    /// The new side's line number.
    pub new_no: Option<u64>,
}

/// A short status inferred from the diff summary DTO.
pub fn status_label(file: &GitDiffFile) -> &'static str {
    if file.old_path.is_some() {
        "R"
    } else if file.additions == 0 && file.deletions > 0 {
        "D"
    } else if file.deletions == 0 && file.additions > 0 {
        "A"
    } else {
        "M"
    }
}

/// [`status_label`] in words, for a screen reader.
pub fn status_word(file: &GitDiffFile) -> &'static str {
    match status_label(file) {
        "R" => "Renamed",
        "D" => "Deleted",
        "A" => "Added",
        _ => "Modified",
    }
}

/// Make an inclusive one-based line range for the daemon's stage-lines DTO.
pub fn selected_line_range(
    anchor: Option<usize>,
    selected: Option<usize>,
    line_count: usize,
) -> Option<[usize; 2]> {
    let (a, b) = (anchor?, selected?);
    if line_count == 0 || a == 0 || b == 0 || a > line_count || b > line_count {
        return None;
    }
    Some([a.min(b), a.max(b)])
}

/// What a painted diff row is, which decides its tint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowClass {
    /// Unchanged context.
    Context,
    /// Only an old-side line (a deletion).
    Del,
    /// Only a new-side line (an addition).
    Add,
    /// A deletion paired with the addition that replaces it.
    Change,
}

/// One side of a diff row: the line number and the text without its marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SideLine {
    pub no: Option<u64>,
    pub text: String,
}

/// One painted row of a hunk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffRow {
    pub class: RowClass,
    pub old: Option<SideLine>,
    pub new: Option<SideLine>,
}

/// Whether a line is drawn as unchanged context. A kind a newer daemon added
/// ([`GitDiffLineKind::Unknown`]) degrades to context.
fn is_context(kind: GitDiffLineKind) -> bool {
    matches!(kind, GitDiffLineKind::Context | GitDiffLineKind::Unknown)
}

fn old_side(line: &GitDiffLine) -> SideLine {
    SideLine {
        no: line.old_lineno,
        text: line.text.clone(),
    }
}

fn new_side(line: &GitDiffLine) -> SideLine {
    SideLine {
        no: line.new_lineno,
        text: line.text.clone(),
    }
}

/// The unified view: exactly one row per diff line, in order.
pub fn unified_rows(hunk: &GitDiffHunk) -> Vec<DiffRow> {
    hunk.lines
        .iter()
        .map(|l| match l.kind {
            // A kind this client does not know (a newer daemon) is drawn as
            // context: shown, never coloured as a change it cannot vouch for.
            GitDiffLineKind::Context | GitDiffLineKind::Unknown => DiffRow {
                class: RowClass::Context,
                old: Some(old_side(l)),
                new: Some(new_side(l)),
            },
            GitDiffLineKind::Del => DiffRow {
                class: RowClass::Del,
                old: Some(old_side(l)),
                new: None,
            },
            GitDiffLineKind::Add => DiffRow {
                class: RowClass::Add,
                old: None,
                new: Some(new_side(l)),
            },
        })
        .collect()
}

/// The side-by-side view: adjacent deletions and additions are paired row by
/// row, context stays aligned on both sides, and the shorter side of a
/// change is padded with `None`.
pub fn side_rows(hunk: &GitDiffHunk) -> Vec<DiffRow> {
    let mut rows = Vec::new();
    let mut i = 0;
    while i < hunk.lines.len() {
        let line = &hunk.lines[i];
        if is_context(line.kind) {
            rows.push(DiffRow {
                class: RowClass::Context,
                old: Some(old_side(line)),
                new: Some(new_side(line)),
            });
            i += 1;
            continue;
        }
        let (mut dels, mut adds) = (Vec::new(), Vec::new());
        while let Some(l) = hunk.lines.get(i) {
            match l.kind {
                GitDiffLineKind::Del => dels.push(old_side(l)),
                GitDiffLineKind::Add => adds.push(new_side(l)),
                GitDiffLineKind::Context | GitDiffLineKind::Unknown => break,
            }
            i += 1;
        }
        for n in 0..dels.len().max(adds.len()) {
            let (old, new) = (dels.get(n).cloned(), adds.get(n).cloned());
            let class = match (&old, &new) {
                (Some(_), Some(_)) => RowClass::Change,
                (Some(_), None) => RowClass::Del,
                _ => RowClass::Add,
            };
            rows.push(DiffRow { class, old, new });
        }
    }
    rows
}

/// The rows of `hunk` in `mode`.
pub fn rows(hunk: &GitDiffHunk, mode: DiffMode) -> Vec<DiffRow> {
    match mode {
        DiffMode::Unified => unified_rows(hunk),
        DiffMode::SideBySide => side_rows(hunk),
    }
}

/// Group adjacent deletions and additions into side-by-side rows. Context
/// remains aligned on both sides; excess lines are padded with `None`.
pub fn side_by_side(hunk: &GitDiffHunk) -> Vec<LinePair> {
    side_rows(hunk)
        .into_iter()
        .map(|r| LinePair {
            old_no: r.old.as_ref().and_then(|l| l.no),
            new_no: r.new.as_ref().and_then(|l| l.no),
            old: r.old.map(|l| l.text),
            new: r.new.map(|l| l.text),
        })
        .collect()
}

/// Word spans changed between two lines. The result is a half-open UTF-8 byte
/// range; a common prefix and suffix are removed before finding the changed
/// middle. Kept deliberately small and deterministic for painting/tests.
pub fn changed_word_span(
    before: &str,
    after: &str,
) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
    let prefix = before
        .chars()
        .zip(after.chars())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum::<usize>();
    let before_tail = &before[prefix..];
    let after_tail = &after[prefix..];
    let suffix = before_tail
        .chars()
        .rev()
        .zip(after_tail.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum::<usize>();
    let mut before_start = prefix;
    let mut after_start = prefix;
    let mut before_end = before.len().saturating_sub(suffix);
    let mut after_end = after.len().saturating_sub(suffix);
    while before_start > 0
        && before[..before_start]
            .chars()
            .next_back()
            .is_some_and(is_word)
    {
        before_start -= before[..before_start]
            .chars()
            .next_back()
            .map_or(0, char::len_utf8);
    }
    while after_start > 0
        && after[..after_start]
            .chars()
            .next_back()
            .is_some_and(is_word)
    {
        after_start -= after[..after_start]
            .chars()
            .next_back()
            .map_or(0, char::len_utf8);
    }
    while before_end < before.len() && before[before_end..].chars().next().is_some_and(is_word) {
        before_end += before[before_end..]
            .chars()
            .next()
            .map_or(0, char::len_utf8);
    }
    while after_end < after.len() && after[after_end..].chars().next().is_some_and(is_word) {
        after_end += after[after_end..].chars().next().map_or(0, char::len_utf8);
    }
    (before_start..before_end, after_start..after_end)
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// What a commit would take, for the line under the message editor. `None`
/// is "not known" (no panel data); an empty set says what to do about it.
pub fn staged_summary(staged: Option<&[String]>) -> String {
    const SHOWN: usize = 3;
    match staged {
        None => "staged files: not known yet".to_string(),
        Some([]) => "nothing staged: stage files to commit".to_string(),
        Some(paths) => {
            let shown: Vec<&str> = paths.iter().take(SHOWN).map(String::as_str).collect();
            let more = paths.len().saturating_sub(SHOWN);
            let tail = if more > 0 {
                format!(", +{more} more")
            } else {
                String::new()
            };
            format!(
                "will commit {} staged file{}: {}{tail}",
                paths.len(),
                if paths.len() == 1 { "" } else { "s" },
                shown.join(", ")
            )
        }
    }
}

/// Where the user was in the diff before a refetch: the file (by path, so a
/// reordered list still lands on it), its position in the list, and the hunk.
/// A refresh the app starts itself (a stale-fingerprint refusal, the answer to
/// a stage) restores it instead of sending the user back to the top.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Place {
    /// The selected file's path.
    pub path: String,
    /// Its row in the list (used when the path is gone).
    pub index: usize,
    /// The selected hunk.
    pub hunk: usize,
}

/// The diff surface's client state.
#[derive(Clone, Debug, PartialEq)]
pub struct DiffState {
    pub worktree: String,
    pub diff_id: String,
    pub against: GitDiffAgainst,
    /// Inclusive one-based row selection within the selected hunk.
    pub line_anchor: Option<usize>,
    pub line_selected: Option<usize>,
    pub files: Vec<GitDiffFile>,
    pub selected: usize,
    pub hunk_selected: usize,
    /// First diff row in the selected hunk's viewport.
    pub line_top: usize,
    pub top: usize,
    pub mode: DiffMode,
    pub file: FileLoad,
    pub message: TextInput,
    /// Keyboard owner for the diff overlay. The message editor owns keys on
    /// open; Ctrl+G switches to diff navigation and back.
    pub focus: DiffFocus,
    /// Stops repeated Ctrl+Enter key events from issuing multiple commits.
    pub commit_key_latched: bool,
    pub rev: u64,
    pub error: Option<String>,
    pub busy: Option<String>,
    pub list: VirtualList,
    pub next_file_offset: Option<usize>,
    pub file_page_pending: bool,
    pub hunk_page_pending: bool,
    /// The place to return to once the refetch under way lands.
    pub restore: Option<Place>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DiffFocus {
    #[default]
    Editor,
    Diff,
}

impl DiffState {
    pub fn new(worktree: String) -> Self {
        let mut message = TextInput::new();
        message.set_multiline(true);
        Self {
            worktree,
            diff_id: String::new(),
            against: GitDiffAgainst::Base,
            line_anchor: None,
            line_selected: None,
            files: Vec::new(),
            selected: 0,
            hunk_selected: 0,
            line_top: 0,
            top: 0,
            mode: DiffMode::Unified,
            file: FileLoad::Idle,
            message,
            focus: DiffFocus::Editor,
            commit_key_latched: false,
            rev: 0,
            error: None,
            busy: None,
            list: VirtualList::new(),
            next_file_offset: None,
            file_page_pending: false,
            hunk_page_pending: false,
            restore: None,
        }
    }

    /// The row range (inclusive, one-based) of the selected lines, whichever
    /// way the selection was extended.
    pub fn selection(&self) -> Option<(usize, usize)> {
        let (a, b) = (self.line_anchor?, self.line_selected?);
        Some((a.min(b), a.max(b)))
    }

    /// Drop the line selection.
    pub fn clear_selection(&mut self) {
        self.line_anchor = None;
        self.line_selected = None;
    }

    /// Select diff row `line` (one-based) of a hunk of `rows` rows: alone, or,
    /// with `extend`, as the far end of a range from the row last selected.
    /// A row the hunk does not have selects nothing.
    pub fn select_line(&mut self, line: usize, rows: usize, extend: bool) {
        if line == 0 || line > rows {
            return;
        }
        if !extend || self.line_anchor.is_none() {
            self.line_anchor = Some(line);
        }
        self.line_selected = Some(line);
        self.rev = self.rev.wrapping_add(1);
    }

    /// Move the selected end by `delta` rows (the anchor stays when `extend`),
    /// clamped to the hunk. With nothing selected it starts at the first row.
    pub fn step_line(&mut self, delta: isize, rows: usize, extend: bool) {
        if rows == 0 {
            return;
        }
        let next = match self.line_selected {
            None => 1,
            Some(now) => (now as isize + delta).clamp(1, rows as isize) as usize,
        };
        self.select_line(next, rows, extend);
    }

    /// Remember where the user is, for [`Self::restore`] to bring back.
    pub fn remember_place(&mut self) {
        self.restore = self.selected_file().map(|f| Place {
            path: f.path.clone(),
            index: self.selected,
            hunk: self.hunk_selected,
        });
    }

    /// The file row a restored place lands on in the refetched list: the same
    /// path when it is still there, else the row now where it was (the next
    /// file after the one that left), else the last.
    pub fn restored_row(&self) -> Option<usize> {
        let place = self.restore.as_ref()?;
        if self.files.is_empty() {
            return None;
        }
        Some(
            self.files
                .iter()
                .position(|f| f.path == place.path)
                .unwrap_or_else(|| place.index.min(self.files.len() - 1)),
        )
    }

    pub fn selected_file(&self) -> Option<&GitDiffFile> {
        self.files.get(self.selected)
    }

    pub fn select(&mut self, index: usize) {
        if index < self.files.len() && index != self.selected {
            self.selected = index;
            self.hunk_selected = 0;
            self.line_top = 0;
            self.line_anchor = None;
            self.line_selected = None;
            self.reveal_selected();
            self.file = FileLoad::Idle;
            self.rev = self.rev.wrapping_add(1);
        }
    }

    /// Scroll the file list so the selected row is in it.
    pub fn reveal_selected(&mut self) {
        if self.selected < self.top {
            self.top = self.selected;
        }
        if self.selected >= self.top + 18 {
            self.top = self.selected + 1 - 18;
        }
    }

    pub fn step_file(&mut self, delta: isize) {
        if self.files.is_empty() {
            return;
        }
        self.select(
            (self.selected as isize + delta).rem_euclid(self.files.len() as isize) as usize,
        );
    }

    pub fn hash_into(&self, h: &mut InputHasher) {
        h.put(&self.worktree)
            .put(&self.diff_id)
            .put(&format!("{:?}", self.against))
            .put(&self.line_anchor)
            .put(&self.line_selected)
            .put(&self.selected)
            .put(&self.hunk_selected)
            .put(&self.line_top)
            .put(&self.top)
            .put(&self.rev)
            .put(&format!("{:?}", self.mode));
        h.put(self.message.text())
            .put(&self.error)
            .put(&self.busy)
            .put(&self.next_file_offset)
            .put(&self.file_page_pending)
            .put(&self.hunk_page_pending)
            .put(&self.restore);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_range_is_inclusive_one_based_and_rejects_missing_or_out_of_bounds() {
        assert_eq!(selected_line_range(Some(4), Some(2), 5), Some([2, 4]));
        assert_eq!(selected_line_range(Some(1), Some(1), 1), Some([1, 1]));
        assert_eq!(selected_line_range(Some(0), Some(1), 2), None);
        assert_eq!(selected_line_range(Some(1), Some(3), 2), None);
        assert_eq!(selected_line_range(None, Some(1), 2), None);
    }
    fn hunk(kinds: &[(GitDiffLineKind, &str)]) -> GitDiffHunk {
        GitDiffHunk {
            header: "@@".into(),
            lines: kinds
                .iter()
                .map(|(kind, text)| GitDiffLine {
                    kind: *kind,
                    text: (*text).into(),
                    old_lineno: None,
                    new_lineno: None,
                })
                .collect(),
            truncated: false,
        }
    }

    #[test]
    fn groups_replacements_and_context_for_split_view() {
        assert_eq!(
            side_by_side(&hunk(&[
                (GitDiffLineKind::Context, "one"),
                (GitDiffLineKind::Del, "old"),
                (GitDiffLineKind::Add, "new"),
                (GitDiffLineKind::Context, "end")
            ])),
            vec![
                LinePair {
                    old: Some("one".into()),
                    new: Some("one".into()),
                    old_no: None,
                    new_no: None,
                },
                LinePair {
                    old: Some("old".into()),
                    new: Some("new".into()),
                    old_no: None,
                    new_no: None,
                },
                LinePair {
                    old: Some("end".into()),
                    new: Some("end".into()),
                    old_no: None,
                    new_no: None,
                },
            ]
        );
    }

    #[test]
    fn split_rows_carry_each_sides_line_number() {
        let mut h = hunk(&[
            (GitDiffLineKind::Context, "a"),
            (GitDiffLineKind::Del, "b"),
            (GitDiffLineKind::Add, "c"),
            (GitDiffLineKind::Add, "d"),
        ]);
        let numbers = [
            (Some(4), Some(4)),
            (Some(5), None),
            (None, Some(5)),
            (None, Some(6)),
        ];
        for (line, (old, new)) in h.lines.iter_mut().zip(numbers) {
            line.old_lineno = old;
            line.new_lineno = new;
        }
        let rows = side_by_side(&h);
        let got: Vec<_> = rows.iter().map(|r| (r.old_no, r.new_no)).collect();
        // The replacement pairs the deletion with the first addition; the
        // second addition has no old side.
        assert_eq!(
            got,
            vec![(Some(4), Some(4)), (Some(5), Some(5)), (None, Some(6))]
        );
    }

    #[test]
    fn the_unified_view_keeps_one_classified_row_per_line() {
        let h = hunk(&[
            (GitDiffLineKind::Context, "one"),
            (GitDiffLineKind::Del, "old"),
            (GitDiffLineKind::Add, "new"),
        ]);
        let rows = unified_rows(&h);
        let classes: Vec<_> = rows.iter().map(|r| r.class).collect();
        assert_eq!(classes, [RowClass::Context, RowClass::Del, RowClass::Add]);
        assert!(rows[1].new.is_none() && rows[2].old.is_none());
    }

    #[test]
    fn the_split_view_classes_pairs_and_leftovers() {
        let h = hunk(&[
            (GitDiffLineKind::Del, "a"),
            (GitDiffLineKind::Del, "b"),
            (GitDiffLineKind::Add, "c"),
            (GitDiffLineKind::Context, "end"),
            (GitDiffLineKind::Add, "tail"),
        ]);
        let classes: Vec<_> = side_rows(&h).iter().map(|r| r.class).collect();
        assert_eq!(
            classes,
            [
                RowClass::Change,
                RowClass::Del,
                RowClass::Context,
                RowClass::Add
            ]
        );
    }

    #[test]
    fn changed_span_uses_utf8_boundaries() {
        assert_eq!(changed_word_span("foo bar", "foo baz"), (4..7, 4..7));
        assert_eq!(changed_word_span("café old", "café new"), (6..9, 6..9));
    }

    #[test]
    fn status_is_inferred_from_counts_and_rename_metadata() {
        let file = |old_path, additions, deletions| GitDiffFile {
            path: "x".into(),
            old_path,
            is_submodule: false,
            additions,
            deletions,
            hunks: 0,
            blob: String::new(),
        };
        assert_eq!(status_label(&file(None, 2, 0)), "A");
        assert_eq!(status_label(&file(None, 0, 2)), "D");
        assert_eq!(status_label(&file(None, 2, 2)), "M");
        assert_eq!(status_label(&file(Some("old".into()), 2, 2)), "R");
    }

    #[test]
    fn the_staged_summary_names_what_a_commit_takes_and_what_to_do_when_it_takes_nothing() {
        let paths = |n: usize| -> Vec<String> { (1..=n).map(|i| format!("f{i}.rs")).collect() };
        assert_eq!(staged_summary(None), "staged files: not known yet");
        assert_eq!(
            staged_summary(Some(&[])),
            "nothing staged: stage files to commit"
        );
        assert_eq!(
            staged_summary(Some(&paths(1))),
            "will commit 1 staged file: f1.rs"
        );
        assert_eq!(
            staged_summary(Some(&paths(5))),
            "will commit 5 staged files: f1.rs, f2.rs, f3.rs, +2 more"
        );
    }
}
