//! State for the daemon-backed workspace search and replacement preview.

use std::collections::BTreeMap;

use thegn_proto::control_dto::{SearchReplaceReply, SearchResultRow};

use crate::ui::hash::InputHasher;
use crate::ui::text_input::TextInput;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Scope {
    #[default]
    Selected,
    All,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Mode {
    #[default]
    Search,
    Replace,
    Confirm,
    /// A confirmed replacement was applied: the per-file outcome is shown.
    Applied,
}

/// What an applied replacement did, from the daemon's per-file `files` list.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ApplyOutcome {
    /// Replacements the daemon reports written, in all.
    pub applied: usize,
    /// One entry per file: `(path, replacements written, error)`.
    pub files: Vec<(String, usize, Option<String>)>,
}

impl ApplyOutcome {
    /// From the daemon's reply to an apply.
    pub fn from_reply(reply: &SearchReplaceReply) -> Self {
        Self {
            applied: reply.applied,
            files: reply
                .files
                .iter()
                .map(|f| (f.path.clone(), f.applied, f.error.clone()))
                .collect(),
        }
    }

    /// How many files could not be written.
    pub fn failed(&self) -> usize {
        self.files.iter().filter(|f| f.2.is_some()).count()
    }

    /// The headline: what happened, in a line.
    pub fn headline(&self) -> String {
        let files = self.files.len();
        let plural = |n: usize, one: &str, many: &str| {
            if n == 1 {
                one.to_string()
            } else {
                many.to_string()
            }
        };
        if self.failed() == 0 {
            format!(
                "Applied {} {} in {files} {}",
                self.applied,
                plural(self.applied, "replacement", "replacements"),
                plural(files, "file", "files")
            )
        } else {
            format!(
                "Applied {} {}; {} of {files} {} could not be written",
                self.applied,
                plural(self.applied, "replacement", "replacements"),
                self.failed(),
                plural(files, "file", "files")
            )
        }
    }
}

#[derive(Clone, Debug)]
pub struct SearchState {
    pub query: TextInput,
    pub replacement: TextInput,
    pub include: TextInput,
    pub exclude: TextInput,
    pub regex: bool,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub scope: Scope,
    pub mode: Mode,
    pub results: Vec<SearchResultRow>,
    pub preview: Option<SearchReplaceReply>,
    /// Worktree the guarded preview plan was built against.
    pub preview_worktree: Option<String>,
    pub selected: usize,
    pub offset: usize,
    pub truncated: bool,
    pub generation: u64,
    pub in_flight: bool,
    pub apply_pending: bool,
    /// The per-file result of the last applied replacement.
    pub outcome: Option<ApplyOutcome>,
    pub stale: bool,
    pub message: Option<String>,
    /// Confirmation starts on Cancel; the user must move to Apply explicitly.
    pub confirm_apply: bool,
    pub focused_field: usize,
}

impl SearchState {
    pub fn open(mode: Mode) -> Self {
        Self {
            query: TextInput::default(),
            replacement: TextInput::default(),
            include: TextInput::default(),
            exclude: TextInput::default(),
            regex: false,
            case_sensitive: false,
            whole_word: false,
            scope: Scope::Selected,
            mode,
            results: Vec::new(),
            preview: None,
            preview_worktree: None,
            selected: 0,
            offset: 0,
            truncated: false,
            generation: 0,
            in_flight: false,
            apply_pending: false,
            outcome: None,
            stale: false,
            message: None,
            confirm_apply: false,
            focused_field: 0,
        }
    }

    /// The first thing in the fields the daemon would refuse, if any.
    pub fn problem(&self) -> Option<super::search_rules::Problem> {
        let replacement = (self.mode != Mode::Search).then(|| self.replacement.text());
        super::search_rules::check(
            self.query.text(),
            replacement,
            self.include.text(),
            self.exclude.text(),
        )
    }

    pub fn hash_into(&self, h: &mut InputHasher) {
        h.put(self.query.text())
            .put(self.replacement.text())
            .put(self.include.text())
            .put(self.exclude.text())
            .put(&self.regex)
            .put(&self.case_sensitive)
            .put(&self.whole_word)
            .put(&self.scope)
            .put(&self.mode)
            .put(&self.selected)
            .put(&self.offset)
            .put(&self.truncated)
            .put(&self.generation)
            .put(&self.in_flight)
            .put(&self.apply_pending)
            .put(&self.stale)
            .put(&self.message);
        h.put(&self.confirm_apply);
        h.put(&self.focused_field);
        h.put(&self.outcome);
        h.put(&self.preview_worktree);
        for row in &self.results {
            h.put(&row.worktree)
                .put(&row.path)
                .put(&row.line)
                .put(&row.column)
                .put(&row.preview)
                .put(&row.replacement);
        }
        if let Some(preview) = &self.preview {
            h.put(&preview.plan_id).put(&preview.applied);
            for row in &preview.replacements {
                h.put(&row.worktree)
                    .put(&row.path)
                    .put(&row.line)
                    .put(&row.preview)
                    .put(&row.replacement);
            }
        }
    }
}

/// Hit codes (`SurfaceHit::Action`) of the option buttons.
pub mod option {
    /// Regular expression on or off.
    pub const REGEX: u8 = 30;
    /// Case sensitivity.
    pub const CASE: u8 = 31;
    /// Whole words only.
    pub const WORD: u8 = 32;
    /// Selected worktree or all of them.
    pub const SCOPE: u8 = 33;
}

/// What fits in the search box under its query field. The box is one column of
/// optional parts around a list that must keep at least one row, so a short
/// window drops, in this order, the option buttons, the field labels, the glob
/// fields and finally the replacement field. Heights are logical px.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    /// A caption above each field.
    pub labels: bool,
    /// The replacement field (replace mode).
    pub replacement: bool,
    /// The include and exclude glob fields.
    pub globs: bool,
    /// The regex / case / whole word / scope buttons.
    pub options: bool,
}

impl Plan {
    /// The text fields that can be reached, in Tab order: the query is always
    /// there; the rest only while they are drawn.
    pub fn fields(&self) -> Vec<usize> {
        use super::search_rules::{EXCLUDE, INCLUDE, QUERY, REPLACEMENT};
        let mut out = vec![QUERY];
        if self.replacement {
            out.push(REPLACEMENT);
        }
        if self.globs {
            out.extend([INCLUDE, EXCLUDE]);
        }
        out
    }
}

/// Heights of the box's parts (logical px).
pub mod rows {
    use crate::ui::tokens::{Type, size, space};

    /// The status line.
    pub const STATUS: f32 = Type::Caption.spec().line + space::XS;
    /// The option buttons.
    pub const OPTIONS: f32 = size::CONTROL_H + space::SM;
    /// The confirmation text and its two buttons.
    pub const CONFIRM: f32 = Type::Body.spec().line + space::SM + size::CONTROL_H + space::SM;
    /// One text field, with its caption when `labels`.
    pub const fn field(labels: bool) -> f32 {
        (if labels {
            Type::Caption.spec().line
        } else {
            0.0
        }) + size::CONTROL_H
            + space::SM
    }
}

/// The parts that fit in a body `body_h` logical px tall.
pub fn plan(body_h: f32, mode: Mode) -> Plan {
    let wants_replacement = mode == Mode::Replace;
    let wants_globs = matches!(mode, Mode::Search | Mode::Replace);
    let confirm = if mode == Mode::Confirm {
        rows::CONFIRM
    } else {
        0.0
    };
    let candidates = [
        (true, true, true, true),
        (true, true, true, false),
        (false, true, true, false),
        (false, true, false, false),
        (false, false, false, false),
    ];
    let mut last = Plan {
        labels: false,
        replacement: false,
        globs: false,
        options: false,
    };
    for (labels, replacement, globs, options) in candidates {
        let plan = Plan {
            labels,
            replacement: replacement && wants_replacement,
            globs: globs && wants_globs,
            options: options && wants_globs,
        };
        let used = rows::STATUS
            + confirm
            + crate::surfaces::geom::TWO_LINE_ROW_H
            + if plan.options { rows::OPTIONS } else { 0.0 }
            + if plan.replacement {
                rows::field(plan.labels)
            } else {
                0.0
            }
            + if plan.globs {
                rows::field(plan.labels)
            } else {
                0.0
            };
        last = plan;
        if used <= body_h {
            return plan;
        }
    }
    last
}

/// The byte range of `preview` to highlight as the match. `column` is the
/// daemon's 1-based BYTE column in the full line; the preview is clipped, so a
/// column past its end (or inside a character) falls back to looking for the
/// query. A regex's match length is not known: the run of word characters at
/// the column stands in for it.
pub fn highlight(preview: &str, query: &str, regex: bool, column: usize) -> Option<(usize, usize)> {
    if query.is_empty() {
        return None;
    }
    let at = column
        .checked_sub(1)
        .filter(|c| *c < preview.len() && preview.is_char_boundary(*c));
    if regex {
        let start = at?;
        let rest = &preview[start..];
        let first = rest.chars().next()?;
        if !(first.is_alphanumeric() || first == '_') {
            return Some((start, start + first.len_utf8()));
        }
        let len = rest
            .char_indices()
            .find(|(i, c)| *i > 0 && !(c.is_alphanumeric() || *c == '_'))
            .map_or(rest.len(), |(i, _)| i);
        return Some((start, start + len));
    }
    if let Some(start) = at {
        let end = start + query.len();
        if preview.is_char_boundary(end.min(preview.len()))
            && end <= preview.len()
            && preview[start..end].eq_ignore_ascii_case(query)
        {
            return Some((start, end));
        }
    }
    preview
        .to_ascii_lowercase()
        .find(&query.to_ascii_lowercase())
        .map(|start| (start, start + query.len()))
}

/// The status line's words for a list that was asked for: how many rows, in
/// how many files, and that the daemon's cap hid more.
pub fn summary(rows: &[SearchResultRow], one: &str, many: &str, truncated: bool) -> Option<String> {
    if rows.is_empty() {
        return None;
    }
    let files = groups(rows).len();
    let plural = |n: usize, one: &str, many: &str| {
        if n == 1 {
            one.to_string()
        } else {
            many.to_string()
        }
    };
    let mut line = format!(
        "{} {} in {} {}",
        rows.len(),
        plural(rows.len(), one, many),
        files,
        plural(files, "file", "files")
    );
    if truncated {
        line.push_str(" (the daemon stops at 2,000 rows)");
    }
    Some(line)
}

pub fn groups(rows: &[SearchResultRow]) -> Vec<(String, Vec<&SearchResultRow>)> {
    let mut grouped: BTreeMap<String, Vec<&SearchResultRow>> = BTreeMap::new();
    for row in rows {
        let key = format!("{} · {}", row.worktree, row.path);
        grouped.entry(key).or_default().push(row);
    }
    grouped.into_iter().collect()
}

pub fn sort_rows(rows: &mut [SearchResultRow]) {
    rows.sort_by(|a, b| {
        a.worktree
            .cmp(&b.worktree)
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.column.cmp(&b.column))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(path: &str, line: usize) -> SearchResultRow {
        SearchResultRow {
            path: path.into(),
            line,
            column: 1,
            preview: "match".into(),
            replacement: None,
            worktree: "/repo".into(),
        }
    }

    #[test]
    fn a_short_box_drops_its_options_then_labels_then_globs_and_keeps_the_list() {
        let full = plan(900.0, Mode::Replace);
        assert_eq!(
            (full.labels, full.replacement, full.globs, full.options),
            (true, true, true, true)
        );
        assert_eq!(full.fields().len(), 4);
        let search = plan(900.0, Mode::Search);
        assert_eq!(
            (search.replacement, search.globs, search.options),
            (false, true, true),
            "search mode has no replacement field"
        );
        assert_eq!(search.fields(), [0, 2, 3]);
        // Each plan leaves a list row.
        let mut last = plan(900.0, Mode::Replace);
        for h in (0..900).rev().step_by(10) {
            let p = plan(h as f32, Mode::Replace);
            let count = |p: Plan| {
                [p.labels, p.replacement, p.globs, p.options]
                    .iter()
                    .filter(|b| **b)
                    .count()
            };
            assert!(
                count(p) <= count(last),
                "{h}: parts only go as the box shrinks"
            );
            last = p;
        }
        let tiny = plan(99.0, Mode::Replace);
        assert!(!tiny.options && !tiny.labels, "{tiny:?}");
        assert_eq!(plan(10.0, Mode::Replace).fields(), [0]);
        // A confirmation takes its own room before anything else is kept.
        let confirm = plan(200.0, Mode::Confirm);
        assert!(!confirm.replacement && !confirm.globs && !confirm.options);
        assert!(plan(900.0, Mode::Applied).fields() == [0]);
    }

    #[test]
    fn the_highlight_uses_the_daemons_column_then_falls_back_to_the_text() {
        assert_eq!(highlight("let main = 1;", "main", false, 5), Some((4, 8)));
        assert_eq!(
            highlight("let Main = 1;", "main", false, 5),
            Some((4, 8)),
            "case is not significant"
        );
        // A column past the clipped preview, or inside a character, finds the text.
        assert_eq!(highlight("let main = 1;", "main", false, 900), Some((4, 8)));
        assert_eq!(highlight("é main", "main", false, 2), Some((3, 7)));
        assert_eq!(highlight("nothing here", "main", false, 1), None);
        assert_eq!(highlight("abc", "", false, 1), None);
        // A regex's length is unknown: the word at the column.
        assert_eq!(highlight("let main_fn(x)", "ma.n", true, 5), Some((4, 11)));
        assert_eq!(highlight("let", "x", true, 99), None);
        assert_eq!(
            highlight("a-b", "-", true, 2),
            Some((1, 2)),
            "a non-word character is a run of one"
        );
    }

    #[test]
    fn the_summary_counts_rows_and_files_and_says_when_the_cap_hid_more() {
        let rows = vec![
            SearchResultRow {
                path: "a.rs".into(),
                line: 1,
                column: 1,
                preview: String::new(),
                replacement: None,
                worktree: "/w".into(),
            },
            SearchResultRow {
                path: "a.rs".into(),
                line: 2,
                column: 1,
                preview: String::new(),
                replacement: None,
                worktree: "/w".into(),
            },
        ];
        assert_eq!(
            summary(&rows, "match", "matches", false).as_deref(),
            Some("2 matches in 1 file")
        );
        assert_eq!(
            summary(&rows[..1], "replacement", "replacements", true).as_deref(),
            Some("1 replacement in 1 file (the daemon stops at 2,000 rows)")
        );
        assert_eq!(summary(&[], "match", "matches", false), None);
    }

    #[test]
    fn results_are_grouped_by_file_even_when_interleaved() {
        let rows = vec![row("a.rs", 2), row("b.rs", 1), row("a.rs", 9)];
        let grouped = groups(&rows);
        assert_eq!(grouped.len(), 2);
        assert_eq!(grouped[0].0, "/repo · a.rs");
        assert_eq!(grouped[0].1.len(), 2);
        assert_eq!(grouped[1].0, "/repo · b.rs");
    }
}
