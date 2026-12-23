//! The full-screen in-app worktree diff viewer. `Alt /` (the `Diff` action)
//! opens it when no external `diff` tool is configured; a configured tool still
//! wins so power users keep their delta/difftastic setup.
//!
//! It is a read-only slice of `crate::pr_view`'s Files tab: the same
//! file-list ↔ expanded-file navigation, the same `diff_line` renderer, the
//! same async load pattern (the diff lands over `diff_view_tx` after the modal
//! opens, so the loop never blocks on git). It shows the worktree's full delta
//! against its branch point — the exact range `thegn diff` prints — including
//! uncommitted work.
//!
//! Lifecycle mirrors [`crate::pr_view::PrView`]: an `Option<DiffView>` slot in
//! the loop, fed `handle_key`, painted last via `render`, dismissed on Esc/q.

use termwiz::input::{KeyCode, Modifiers};
use termwiz::surface::Surface;

use crate::chrome::S;
use crate::compositor::Rect;
use crate::layer::{Anchor, LayerSpec, open_layer};
use crate::review_rows::{
    ReviewRow, expanded_file_rows, feedback_rows, file_stat, render_review_row, sel_marker,
    top_level_feedback_lines,
};
use crate::seg::{Line, Tok, Under, seg};
use thegn_core::ansi_cells::StyledLine;
use thegn_core::forge::model::{DiffLine, PrDiff};

/// A structural render result: the styled lines difft produced, or a one-line
/// notice to show above the internal view when difft could not be used.
pub type StructuralResult = Result<Vec<StyledLine>, String>;

/// Async-loaded diff delivered over `diff_view_tx` after the view opens. Stale
/// generations are dropped by the loop.
#[derive(Debug, Clone)]
pub struct DiffViewData {
    pub generation: u64,
    pub diff: Option<PrDiff>,
    /// Structural (difftastic) render, when structural mode was requested:
    /// `Some(Ok(lines))` renders structurally, `Some(Err(notice))` falls back to
    /// the internal view with the notice, `None` = structural was not attempted.
    pub structural: Option<StructuralResult>,
    pub review: Option<thegn_core::review::PrReviewSnapshot>,
    pub review_status: Option<String>,
}

/// What a key delivered to the view meant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffViewOutcome {
    /// Consumed; nothing else to do.
    Pending,
    /// Close the view.
    Close,
    /// Open the selected file/new-side line through the host IDE seam.
    OpenInIde {
        path: Option<String>,
        line: Option<usize>,
        note: Option<String>,
    },
    /// A contextual action had no safe target (for example structural output).
    Status(String),
}

/// The read-only worktree diff modal.
pub struct DiffView {
    pub generation: u64,
    title: String,
    /// Async-loaded; `None` while the git diff is still being read.
    diff: Option<PrDiff>,
    /// Cursor row (index into files, or into the open file's diff lines).
    sel: usize,
    scroll: std::cell::Cell<usize>,
    /// `None` = file list; `Some(i)` = expanded file `i`.
    open_file: Option<usize>,
    /// Whether structural rendering was requested for this view (governs whether
    /// the toggle key does anything and whether "Loading…" mentions difft).
    want_structural: bool,
    /// The delivered structural render (or fallback notice); `None` until loaded.
    structural: Option<StructuralResult>,
    /// Toggle: show the structural render vs the internal unified view.
    show_structural: bool,
    /// Independent scroll for the flat structural pane.
    structural_scroll: std::cell::Cell<usize>,
    review: Option<thegn_core::review::PrReviewSnapshot>,
    review_status: Option<String>,
    source: DiffSource,
    search: Option<SearchState>,
}

/// An in-viewer `/` search: the query and whether it is still being typed.
struct SearchState {
    query: String,
    editing: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffSource {
    Worktree,
    PrReview,
}

impl DiffView {
    /// Open a view, declaring whether structural rendering was requested (so the
    /// toggle is live and the loading hint is accurate). Structural content
    /// arrives later over `apply_data`, exactly like the internal diff.
    pub fn with_structural(title: String, generation: u64, want_structural: bool) -> Self {
        Self {
            generation,
            title,
            diff: None,
            sel: 0,
            scroll: std::cell::Cell::new(0),
            open_file: None,
            want_structural,
            structural: None,
            review: None,
            review_status: None,
            // Prefer structural when it was requested; a failure flips this off.
            show_structural: want_structural,
            structural_scroll: std::cell::Cell::new(0),
            source: DiffSource::Worktree,
            search: None,
        }
    }

    /// Fold a delivered diff in (the loop guards `generation` first).
    pub fn apply_data(&mut self, data: DiffViewData) {
        let was_unavailable = self.diff.is_none() && matches!(self.structural, Some(Err(_)));
        self.diff = data.diff;
        if was_unavailable && self.diff.is_some() {
            self.structural = None;
            self.show_structural = self.want_structural;
        }
        if let Some(structural) = data.structural {
            // A structural failure falls back to the internal view; a success
            // shows structurally (respecting a user's prior toggle-off).
            if structural.is_err() {
                self.show_structural = false;
            }
            self.structural = Some(structural);
        }
        // The worktree fetch carries no review facts (`review` and
        // `review_status` both `None`); it must not erase the review status
        // seeded from the panel when the view opened.
        if let Some(review) = data.review {
            self.set_review(Some(review), data.review_status);
        } else if data.review_status.is_some() {
            self.review_status = data.review_status;
        }
        let n = self.row_count();
        if self.sel >= n {
            self.sel = n.saturating_sub(1);
        }
    }

    pub fn set_review(
        &mut self,
        review: Option<thegn_core::review::PrReviewSnapshot>,
        status: Option<String>,
    ) -> bool {
        let source_changed = review.is_none() && self.source == DiffSource::PrReview;
        let changed = self.review != review || self.review_status != status || source_changed;
        let projection_changed = self
            .review
            .as_ref()
            .map(|snapshot| (&snapshot.diff, &snapshot.conversation))
            != review
                .as_ref()
                .map(|snapshot| (&snapshot.diff, &snapshot.conversation));
        let open_path = self.open_file.and_then(|index| {
            self.review
                .as_ref()?
                .diff
                .files
                .get(index)
                .map(|file| file.path.clone())
        });
        if source_changed {
            self.source = DiffSource::Worktree;
            self.open_file = None;
            self.sel = 0;
            self.scroll.set(0);
        }
        self.review = review;
        self.review_status = status;
        if self.source == DiffSource::PrReview && projection_changed {
            // Preserve the expanded path across file removal or reordering.
            if self.open_file.is_some() {
                self.open_file = open_path.and_then(|path| {
                    self.active_diff()
                        .and_then(|diff| diff.files.iter().position(|file| file.path == path))
                });
                if self.open_file.is_none() {
                    self.sel = 0;
                    self.scroll.set(0);
                }
            }
            self.sel = self.sel.min(self.row_count().saturating_sub(1));
        }
        changed
    }

    /// Whether the structural pane is currently the active render.
    fn structural_active(&self) -> bool {
        self.show_structural && self.structural_toggle_available()
    }

    /// Whether a structural render loaded and the worktree source (the only
    /// source it describes) is selected.
    fn structural_toggle_available(&self) -> bool {
        self.source == DiffSource::Worktree && matches!(self.structural, Some(Ok(_)))
    }

    // --- navigation model --------------------------------------------------

    fn row_count(&self) -> usize {
        match self.open_file {
            None => {
                self.active_diff().map_or(0, |d| d.files.len())
                    + if self.source == DiffSource::PrReview {
                        self.anchored_review()
                            .map_or(0, |review| feedback_rows(&review, false).len())
                    } else {
                        0
                    }
            }
            Some(i) => {
                if self.source == DiffSource::PrReview {
                    self.active_diff()
                        .and_then(|d| d.files.get(i))
                        .map(|file| {
                            if file.is_submodule {
                                1
                            } else {
                                expanded_file_rows(file, self.anchored_review().as_ref(), false)
                                    .len()
                            }
                        })
                        .unwrap_or(0)
                } else {
                    self.active_diff()
                        .and_then(|d| d.files.get(i))
                        .map(|file| {
                            if file.is_submodule {
                                1
                            } else {
                                self.open_file_lines(i).len()
                            }
                        })
                        .unwrap_or(0)
                }
            }
        }
    }

    fn active_diff(&self) -> Option<&PrDiff> {
        match self.source {
            DiffSource::Worktree => self.diff.as_ref(),
            DiffSource::PrReview => self.review.as_ref().map(|r| &r.diff),
        }
    }

    fn anchored_review(&self) -> Option<thegn_core::review::AnchoredReview> {
        self.review.as_ref().map(|snapshot| {
            thegn_core::review::anchor_threads(&snapshot.diff, &snapshot.conversation.threads)
        })
    }

    /// The flattened diff lines of file `i` (the open-file selectable rows).
    fn open_file_lines(&self, i: usize) -> Vec<&DiffLine> {
        self.active_diff()
            .and_then(|d| d.files.get(i))
            .filter(|f| !f.is_submodule)
            .map(|f| f.hunks.iter().flat_map(|h| &h.lines).collect())
            .unwrap_or_default()
    }

    /// Row indices matching the committed/edited query (empty without one).
    fn search_matches(&self) -> Vec<usize> {
        let Some(search) = self.search.as_ref().filter(|s| !s.query.is_empty()) else {
            return Vec::new();
        };
        let q = search.query.to_lowercase();
        let Some(diff) = self.active_diff() else {
            return Vec::new();
        };
        match self.open_file {
            None => diff
                .files
                .iter()
                .enumerate()
                .filter(|(_, f)| f.path.to_lowercase().contains(&q))
                .map(|(i, _)| i)
                .collect(),
            Some(i) => {
                let Some(file) = diff.files.get(i).filter(|f| !f.is_submodule) else {
                    return Vec::new();
                };
                if self.source == DiffSource::PrReview {
                    expanded_file_rows(file, self.anchored_review().as_ref(), false)
                        .iter()
                        .enumerate()
                        .filter(|(_, row)| {
                            matches!(row, ReviewRow::Diff(l) if l.text.to_lowercase().contains(&q))
                        })
                        .map(|(ri, _)| ri)
                        .collect()
                } else {
                    self.open_file_lines(i)
                        .iter()
                        .enumerate()
                        .filter(|(_, l)| l.text.to_lowercase().contains(&q))
                        .map(|(li, _)| li)
                        .collect()
                }
            }
        }
    }

    /// Move `sel` to the next (`forward`) or previous match, wrapping; with
    /// `include_current` a match at `sel` counts. No matches: leave `sel`.
    fn step_match(&mut self, forward: bool, include_current: bool) {
        let m = self.search_matches();
        if let Some(next) = search_target(&m, self.sel, forward, include_current) {
            self.sel = next;
        }
    }

    fn move_sel(&mut self, delta: isize) {
        let n = self.row_count();
        if n == 0 {
            return;
        }
        let cur = self.sel as isize;
        self.sel = (cur + delta).clamp(0, n as isize - 1) as usize;
    }

    /// Scroll the flat structural pane (upper bound is clamped again at render
    /// time against the visible height).
    fn scroll_structural(&self, delta: isize) -> DiffViewOutcome {
        let cur = self.structural_scroll.get() as isize;
        self.structural_scroll.set((cur + delta).max(0) as usize);
        DiffViewOutcome::Pending
    }

    fn open_in_ide_outcome(&self) -> DiffViewOutcome {
        if self.structural_active() {
            return DiffViewOutcome::Status(
                "Structural diff has no stable file selection; switch to the internal view first"
                    .into(),
            );
        }
        let Some(diff) = self.active_diff() else {
            // A failed worktree read arrives as `diff: None` with an
            // unavailable notice; it is not still loading.
            if self.source == DiffSource::Worktree && matches!(self.structural, Some(Err(_))) {
                return DiffViewOutcome::Status("Diff is unavailable; no IDE target".into());
            }
            return DiffViewOutcome::Status("Diff is still loading; no IDE target yet".into());
        };
        match self.open_file {
            None if self.sel < diff.files.len() => DiffViewOutcome::OpenInIde {
                path: Some(diff.files[self.sel].path.clone()),
                line: None,
                note: None,
            },
            None if self.source == DiffSource::PrReview => {
                let index = self.sel.saturating_sub(diff.files.len());
                let row = self
                    .anchored_review()
                    .and_then(|review| feedback_rows(&review, false).get(index).cloned());
                row.map_or_else(
                    || DiffViewOutcome::Status("Selected review row has no IDE target".into()),
                    |row| ide_outcome_for_review_row(&row, None),
                )
            }
            None => DiffViewOutcome::Status("Select a diff file first".into()),
            Some(file_index) => {
                let Some(file) = diff.files.get(file_index) else {
                    return DiffViewOutcome::Status("Selected diff file is stale".into());
                };
                if self.source == DiffSource::PrReview {
                    let row = self.anchored_review().and_then(|review| {
                        expanded_file_rows(file, Some(&review), false)
                            .get(self.sel)
                            .cloned()
                    });
                    row.map_or_else(
                        || DiffViewOutcome::Status("Selected review row is stale".into()),
                        |row| ide_outcome_for_review_row(&row, Some(&file.path)),
                    )
                } else {
                    let lines = self.open_file_lines(file_index);
                    let Some(line) = lines.get(self.sel) else {
                        return DiffViewOutcome::Status("Selected diff line is stale".into());
                    };
                    DiffViewOutcome::OpenInIde {
                        path: Some(file.path.clone()),
                        line: line.new_lineno.and_then(|line| usize::try_from(line).ok()),
                        note: line.new_lineno.is_none().then(|| {
                            "Deleted line has no new-side location; opening the file".into()
                        }),
                    }
                }
            }
        }
    }

    // --- input -------------------------------------------------------------

    pub fn handle_key(&mut self, key: &KeyCode, mods: Modifiers) -> DiffViewOutcome {
        if mods.contains(Modifiers::CTRL) && matches!(key, KeyCode::Char('c' | 'C' | 'g' | 'G')) {
            return DiffViewOutcome::Close;
        }
        if self.search.as_ref().is_some_and(|s| s.editing) {
            match key {
                KeyCode::Char(c)
                    if !mods.intersects(Modifiers::CTRL | Modifiers::ALT) && !c.is_control() =>
                {
                    if let Some(s) = self.search.as_mut()
                        && s.query.chars().count() < 128
                    {
                        s.query.push(*c);
                    }
                }
                KeyCode::Backspace => {
                    if let Some(s) = self.search.as_mut() {
                        s.query.pop();
                    }
                }
                KeyCode::Enter => {
                    if let Some(s) = self.search.as_mut() {
                        s.editing = false;
                    }
                    self.step_match(true, true);
                }
                KeyCode::Escape => self.search = None,
                _ => {}
            }
            return DiffViewOutcome::Pending;
        }
        // `t` toggles between the structural (difftastic) render and the internal
        // unified view — live only when a structural render actually loaded.
        // The render is of the worktree, so it never appears under the PR
        // review source label.
        if matches!(key, KeyCode::Char('t' | 'T')) && self.structural_toggle_available() {
            self.show_structural = !self.show_structural;
            return DiffViewOutcome::Pending;
        }
        if matches!(key, KeyCode::Char('e')) {
            return self.open_in_ide_outcome();
        }
        // Structural output is a complete rendered view of the worktree. Do
        // not let the source label switch underneath it; return to the
        // internal view first, then Tab can select the PR projection.
        if matches!(key, KeyCode::Tab) && self.review.is_some() && !self.structural_active() {
            self.source = match self.source {
                DiffSource::Worktree => DiffSource::PrReview,
                DiffSource::PrReview => DiffSource::Worktree,
            };
            self.open_file = None;
            self.sel = 0;
            self.scroll.set(0);
            return DiffViewOutcome::Pending;
        }
        // The structural pane is a flat scrollable blob: movement scrolls it, and
        // there is no file to open.
        if self.structural_active() {
            if matches!(key, KeyCode::Char('/')) {
                return DiffViewOutcome::Status("search: switch to the internal view (t)".into());
            }
            return match key {
                KeyCode::Char('q') | KeyCode::Escape => DiffViewOutcome::Close,
                KeyCode::Char('j') | KeyCode::DownArrow => self.scroll_structural(1),
                KeyCode::Char('k') | KeyCode::UpArrow => self.scroll_structural(-1),
                KeyCode::PageDown | KeyCode::Char(' ') => self.scroll_structural(10),
                KeyCode::PageUp => self.scroll_structural(-10),
                KeyCode::Char('g') => {
                    self.structural_scroll.set(0);
                    DiffViewOutcome::Pending
                }
                _ => DiffViewOutcome::Pending,
            };
        }
        match key {
            KeyCode::Char('q') => DiffViewOutcome::Close,
            KeyCode::Char('/') => {
                self.search = Some(SearchState {
                    query: String::new(),
                    editing: true,
                });
                DiffViewOutcome::Pending
            }
            KeyCode::Char(c @ ('n' | 'N')) if self.search.is_some() => {
                self.step_match(*c == 'n', false);
                DiffViewOutcome::Pending
            }
            KeyCode::Escape => {
                if self.search.take().is_some() {
                    return DiffViewOutcome::Pending;
                }
                // In an expanded file, Esc collapses back to the file list first.
                if self.open_file.take().is_some() {
                    self.sel = 0;
                    self.scroll.set(0);
                    DiffViewOutcome::Pending
                } else {
                    DiffViewOutcome::Close
                }
            }
            KeyCode::Char('j') | KeyCode::DownArrow => {
                self.move_sel(1);
                DiffViewOutcome::Pending
            }
            KeyCode::Char('k') | KeyCode::UpArrow => {
                self.move_sel(-1);
                DiffViewOutcome::Pending
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                self.move_sel(10);
                DiffViewOutcome::Pending
            }
            KeyCode::PageUp => {
                self.move_sel(-10);
                DiffViewOutcome::Pending
            }
            KeyCode::Char('g') => {
                self.sel = 0;
                self.scroll.set(0);
                DiffViewOutcome::Pending
            }
            KeyCode::Char('G') => {
                self.sel = self.row_count().saturating_sub(1);
                DiffViewOutcome::Pending
            }
            KeyCode::Enter | KeyCode::RightArrow => {
                if self.open_file.is_none()
                    && self.active_diff().is_some_and(|d| self.sel < d.files.len())
                {
                    self.open_file = Some(self.sel);
                    self.sel = 0;
                    self.scroll.set(0);
                }
                DiffViewOutcome::Pending
            }
            KeyCode::LeftArrow => {
                if self.open_file.take().is_some() {
                    self.sel = 0;
                    self.scroll.set(0);
                }
                DiffViewOutcome::Pending
            }
            _ => DiffViewOutcome::Pending,
        }
    }

    // --- rendering ---------------------------------------------------------

    pub fn render(&self, surface: &mut Surface, screen: Rect) {
        let cols = screen.cols.saturating_sub(8).max(24);
        let rows = screen.rows.saturating_sub(4).max(10);
        let spec = LayerSpec {
            title: self.title.clone(),
            badge: Some(" esc ".into()),
            cols,
            rows,
            anchor: Anchor::Center,
            dim: true,
            shadow: true,
            bg: Tok::Slot(S::Panel),
            border: Tok::Slot(S::Accent),
        };
        let Some(inner) = open_layer(surface, screen, &spec) else {
            return;
        };
        let pad = Tok::Slot(S::Panel);
        // Footer (last row).
        let footer_y = inner.y + inner.rows.saturating_sub(1);
        crate::seg::draw_line(surface, inner.x, footer_y, inner.cols, &self.footer(), pad);

        // Body above the footer.
        let body_rows = inner.rows.saturating_sub(1);
        if body_rows == 0 {
            return;
        }
        // Structural pane: a flat, independently-scrolled styled blob.
        if self.structural_active() {
            self.render_structural(surface, inner, body_rows, pad);
            return;
        }
        let body = self.body_lines(inner.cols);
        let sel_line = body.iter().position(|(_, s)| *s).unwrap_or(0);
        let scroll = self.clamp_scroll(sel_line, body.len(), body_rows);
        for row in 0..body_rows {
            let y = inner.y + row;
            match body.get(scroll + row) {
                Some((line, selected)) => {
                    let bg = if *selected { Tok::SelAccent } else { pad };
                    crate::seg::draw_line(surface, inner.x, y, inner.cols, line, bg);
                }
                None => crate::seg::draw_line(surface, inner.x, y, inner.cols, &Line::Blank, pad),
            }
        }
    }

    /// Render the flat structural (difftastic) pane: styled lines scrolled by
    /// `structural_scroll`, clamped against the visible height.
    fn render_structural(&self, surface: &mut Surface, inner: Rect, body_rows: usize, pad: Tok) {
        let Some(Ok(lines)) = &self.structural else {
            return;
        };
        let total = lines.len();
        let max = total.saturating_sub(body_rows);
        let scroll = self.structural_scroll.get().min(max);
        self.structural_scroll.set(scroll);
        for row in 0..body_rows {
            let y = inner.y + row;
            match lines.get(scroll + row) {
                Some(styled) => {
                    let line = structural_line(styled);
                    crate::seg::draw_line(surface, inner.x, y, inner.cols, &line, pad);
                }
                None => crate::seg::draw_line(surface, inner.x, y, inner.cols, &Line::Blank, pad),
            }
        }
    }

    /// Keep the selected line in view; returns the (persisted) scroll offset.
    fn clamp_scroll(&self, sel_line: usize, total: usize, visible: usize) -> usize {
        let mut s = self.scroll.get();
        if visible == 0 {
            return 0;
        }
        if sel_line < s {
            s = sel_line;
        } else if sel_line >= s + visible {
            s = sel_line + 1 - visible;
        }
        let max = total.saturating_sub(visible);
        s = s.min(max);
        self.scroll.set(s);
        s
    }

    fn footer(&self) -> Line {
        if let Some(search) = &self.search {
            if search.editing {
                return Line::segs(vec![seg(Tok::Slot(S::Dim), format!("/{}_", search.query))]);
            }
            let m = self.search_matches();
            let text = if m.is_empty() {
                format!("/{} no match", search.query)
            } else {
                // Only claim a position when the cursor is on a match.
                match m.iter().position(|&i| i == self.sel) {
                    Some(pos) => format!("/{} {}/{}", search.query, pos + 1, m.len()),
                    None if m.len() == 1 => format!("/{} 1 match", search.query),
                    None => format!("/{} {} matches", search.query, m.len()),
                }
            };
            return Line::segs(vec![seg(Tok::Slot(S::Dim), text)]);
        }
        // Offer the toggle only when a structural render actually loaded.
        let toggle = self.structural_toggle_available();
        let glyphs = crate::caps::active_glyphs();
        let movement = format!("{}{}", glyphs.arrow_up, glyphs.arrow_down);
        let separator = format!(" {} ", glyphs.middot);
        let hint = if self.structural_active() {
            if toggle {
                [
                    format!("{movement} scroll"),
                    "t internal".into(),
                    "q/esc close".into(),
                ]
                .join(&separator)
            } else {
                [format!("{movement} scroll"), "q/esc close".into()].join(&separator)
            }
        } else if self.open_file.is_some() {
            [
                format!("{movement} move"),
                "e IDE".into(),
                "Left back".into(),
                "/ search".into(),
                "q/esc close".into(),
            ]
            .join(&separator)
        } else {
            let mut actions = vec![
                format!("{movement} move"),
                "Enter open file".into(),
                "e IDE".into(),
            ];
            if self.review.is_some() {
                actions.push("Tab source".into());
            }
            if toggle {
                actions.push("t structural".into());
            }
            actions.push("/ search".into());
            actions.push("q/esc close".into());
            actions.join(&separator)
        };
        let source = match self.source {
            DiffSource::Worktree => "Worktree",
            DiffSource::PrReview => "PR review",
        };
        let availability = self.review_status.as_deref().unwrap_or_else(|| {
            if self.review.is_none() {
                "PR review loading or unavailable"
            } else {
                ""
            }
        });
        Line::segs(vec![seg(
            Tok::Slot(S::Dim),
            format!("{source}{separator}{hint} {availability}"),
        )])
    }

    fn body_lines(&self, cols: usize) -> Vec<(Line, bool)> {
        let hits: Vec<usize> = self.search_matches();
        let query = self
            .search
            .as_ref()
            .filter(|_| !hits.is_empty())
            .map(|s| s.query.clone())
            .unwrap_or_default();
        let hl = |line: Line, row: usize| -> Line {
            if !query.is_empty() && hits.contains(&row) {
                emphasise_line(line, &query)
            } else {
                line
            }
        };
        let mut out = vec![(Line::Blank, false)];
        // A structural failure shows the internal view under a one-line notice.
        if self.source == DiffSource::Worktree
            && let Some(Err(notice)) = &self.structural
        {
            out.push((
                Line::segs(vec![seg(
                    Tok::Hue(thegn_core::theme::Hue::Amber),
                    notice.clone(),
                )]),
                false,
            ));
            out.push((Line::Blank, false));
            if self.diff.is_none() {
                return out;
            }
        }
        let Some(diff) = self.active_diff() else {
            let msg = if self.want_structural && self.structural.is_none() {
                "Loading structural diff…"
            } else {
                "Loading diff…"
            };
            out.push((Line::segs(vec![seg(Tok::Slot(S::Dim), msg)]), false));
            return out;
        };
        if diff.files.is_empty() {
            out.push((
                Line::segs(vec![seg(
                    Tok::Slot(S::Dim),
                    "No changes against the branch point.",
                )]),
                false,
            ));
            if self.source == DiffSource::Worktree {
                return out;
            }
        } else {
            match self.open_file {
                None => {
                    for (i, f) in diff.files.iter().enumerate() {
                        let selected = i == self.sel;
                        if f.is_submodule {
                            out.push((
                                Line::split(
                                    vec![
                                        seg(Tok::Slot(S::Faint), sel_marker(selected)),
                                        seg(Tok::Slot(S::Text), f.path.clone()),
                                    ],
                                    vec![seg(
                                        Tok::Slot(S::Dim),
                                        format!(
                                            "{} pointer",
                                            crate::caps::active_glyphs().submodule
                                        ),
                                    )],
                                ),
                                selected,
                            ));
                        } else {
                            let (adds, dels) = file_stat(f);
                            out.push((
                                hl(
                                    Line::split(
                                        vec![
                                            seg(Tok::Slot(S::Faint), sel_marker(selected)),
                                            seg(Tok::Slot(S::Text), f.path.clone()),
                                        ],
                                        vec![
                                            seg(
                                                Tok::Hue(thegn_core::theme::Hue::Green),
                                                format!("+{adds} "),
                                            ),
                                            seg(
                                                Tok::Hue(thegn_core::theme::Hue::Red),
                                                format!("-{dels}"),
                                            ),
                                        ],
                                    ),
                                    i,
                                ),
                                selected,
                            ));
                        }
                    }
                }
                Some(fi) => {
                    if let Some(f) = diff.files.get(fi) {
                        out.push((
                            Line::segs(vec![seg(Tok::Slot(S::Text), f.path.clone()).bold()]),
                            false,
                        ));
                        if self.source == DiffSource::PrReview && f.is_submodule {
                            let selected = self.sel == 0;
                            out.push((crate::pr_view::submodule_line(f, selected, cols), selected));
                        } else if self.source == DiffSource::PrReview {
                            let review = self.anchored_review();
                            for (ri, row) in expanded_file_rows(f, review.as_ref(), false)
                                .into_iter()
                                .enumerate()
                            {
                                let selected = ri == self.sel;
                                out.extend(
                                    crate::review_rows::render_review_row(&row, selected, cols)
                                        .into_iter()
                                        .map(|(l, s)| (hl(l, ri), s)),
                                );
                            }
                        } else if f.is_submodule {
                            let selected = self.sel == 0;
                            out.push((crate::pr_view::submodule_line(f, selected, cols), selected));
                        } else {
                            // Hunk headers render, but only diff lines consume
                            // cursor indices in the worktree view.
                            let mut line_index = 0usize;
                            for hunk in &f.hunks {
                                out.extend(crate::review_rows::render_review_row(
                                    &ReviewRow::Hunk(hunk.header.clone()),
                                    false,
                                    cols,
                                ));
                                for line in &hunk.lines {
                                    let selected = line_index == self.sel;
                                    out.extend(
                                        crate::review_rows::render_review_row(
                                            &ReviewRow::Diff(line.clone()),
                                            selected,
                                            cols,
                                        )
                                        .into_iter()
                                        .map(|(l, s)| (hl(l, line_index), s)),
                                    );
                                    line_index += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        if self.source == DiffSource::PrReview {
            let snapshot = self.review.as_ref();
            if let Some(snapshot) = snapshot {
                out.extend(top_level_feedback_lines(&snapshot.conversation, cols));
            }
            if self.open_file.is_none() {
                for (i, row) in self
                    .anchored_review()
                    .map_or_else(Vec::new, |review| feedback_rows(&review, false))
                    .into_iter()
                    .enumerate()
                {
                    let selected = self
                        .active_diff()
                        .is_some_and(|diff| diff.files.len() + i == self.sel);
                    out.extend(render_review_row(&row, selected, cols));
                }
            }
        }
        out
    }
}

/// Select a wrapped search result from an ordered set of row indices.
pub(crate) fn search_target(
    matches: &[usize],
    selected: usize,
    forward: bool,
    include_current: bool,
) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    Some(if forward {
        matches
            .iter()
            .copied()
            .find(|&index| {
                if include_current {
                    index >= selected
                } else {
                    index > selected
                }
            })
            .unwrap_or(matches[0])
    } else {
        matches
            .iter()
            .rev()
            .copied()
            .find(|&index| index < selected)
            .unwrap_or(matches[matches.len() - 1])
    })
}

/// Bold the case-insensitive occurrences of `query` inside a line's segs
/// (left cluster of a split row). Lines it cannot split safely pass through.
pub(crate) fn emphasise_line(line: Line, query: &str) -> Line {
    match line {
        Line::Segs(segs) => Line::Segs(emphasise_segs(segs, query)),
        Line::Split { l, r } => Line::Split {
            l: emphasise_segs(l, query),
            r,
        },
        other => other,
    }
}

fn emphasise_segs(segs: Vec<crate::seg::Seg>, query: &str) -> Vec<crate::seg::Seg> {
    let q = query.to_lowercase();
    if q.is_empty() {
        return segs;
    }
    let mut out = Vec::with_capacity(segs.len());
    for s in segs {
        let lower = s.text.to_lowercase();
        let Some(lower_start) = lower.find(&q) else {
            out.push(s);
            continue;
        };
        let lower_end = lower_start + q.len();
        let mut lower_offset = 0;
        let mut source_start = None;
        let mut source_end = None;
        for (source_offset, character) in s.text.char_indices() {
            let lowered: String = character.to_lowercase().collect();
            let next_lower_offset = lower_offset + lowered.len();
            if source_start.is_none()
                && lower_offset <= lower_start
                && lower_start < next_lower_offset
            {
                source_start = Some(source_offset);
            }
            if lower_offset < lower_end && lower_end <= next_lower_offset {
                source_end = Some(source_offset + character.len_utf8());
            }
            lower_offset = next_lower_offset;
        }
        let (Some(a), Some(b)) = (source_start, source_end) else {
            out.push(s);
            continue;
        };
        if a > 0 {
            let mut before = s.clone();
            before.text = s.text[..a].to_string();
            out.push(before);
        }
        let mut mid = s.clone();
        mid.text = s.text[a..b].to_string();
        mid.bold = true;
        out.push(mid);
        if b < s.text.len() {
            let mut after = s.clone();
            after.text = s.text[b..].to_string();
            out.push(after);
        }
    }
    out
}

fn ide_outcome_for_review_row(row: &ReviewRow, file_path: Option<&str>) -> DiffViewOutcome {
    match row {
        ReviewRow::Diff(line) => DiffViewOutcome::OpenInIde {
            path: file_path.map(str::to_string),
            line: line.new_lineno.and_then(|line| usize::try_from(line).ok()),
            note: line
                .new_lineno
                .is_none()
                .then(|| "Deleted line has no new-side location; opening the file".into()),
        },
        ReviewRow::Thread(thread) => DiffViewOutcome::OpenInIde {
            path: (!thread.path.is_empty()).then(|| thread.path.clone()),
            line: thread.line.and_then(|line| usize::try_from(line).ok()),
            note: None,
        },
        ReviewRow::Outdated(thread) => DiffViewOutcome::OpenInIde {
            path: (!thread.path.is_empty()).then(|| thread.path.clone()),
            line: None,
            note: Some(
                "Outdated review thread has no exact new-side line; opening its file".into(),
            ),
        },
        ReviewRow::General(_) => DiffViewOutcome::OpenInIde {
            path: None,
            line: None,
            note: Some("Review item has no file anchor; opening the worktree".into()),
        },
        ReviewRow::Hunk(_) => DiffViewOutcome::OpenInIde {
            path: file_path.map(str::to_string),
            line: None,
            note: Some("Hunk header has no exact new-side line; opening the file".into()),
        },
    }
}

/// Convert one parsed structural line (SGR runs resolved to RGB) into a
/// compositor [`Line`]. Colours ride as `Tok::Rgb` — composed truecolor and
/// quantized once at the `wire.rs` chokepoint, so no colour literal at a draw
/// site. A run with no fg inherits the surface text colour.
fn structural_line(styled: &StyledLine) -> Line {
    if styled.is_empty() {
        return Line::Blank;
    }
    let segs: Vec<crate::seg::Seg> = styled
        .iter()
        .map(|run| {
            let fg = run
                .style
                .fg
                .map(|c| Tok::Rgb(c.r, c.g, c.b))
                .unwrap_or(Tok::Slot(S::Text));
            let mut s = seg(fg, run.text.clone());
            if let Some(bg) = run.style.bg {
                s = s.bg(Tok::Rgb(bg.r, bg.g, bg.b));
            }
            if run.style.bold {
                s = s.bold();
            }
            if run.style.italic {
                s = s.italic();
            }
            if run.style.underline {
                s = s.under(Under::Single);
            }
            s
        })
        .collect();
    Line::segs(segs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::forge::model::{
        DiffFile, DiffHunk, DiffLineKind, PrComment, PrConversation, PrReview, ReviewThread,
    };

    fn line(kind: DiffLineKind, text: &str) -> DiffLine {
        DiffLine {
            kind,
            text: text.into(),
            new_lineno: Some(1),
            old_lineno: Some(1),
        }
    }

    fn sample() -> PrDiff {
        PrDiff {
            files: vec![
                DiffFile {
                    path: "a.rs".into(),
                    old_path: None,
                    is_submodule: false,
                    hunks: vec![DiffHunk {
                        header: "@@ -1 +1 @@".into(),
                        lines: vec![
                            line(DiffLineKind::Context, " ctx"),
                            line(DiffLineKind::Add, "+new"),
                        ],
                    }],
                },
                DiffFile {
                    path: "b.rs".into(),
                    old_path: None,
                    is_submodule: false,
                    hunks: vec![],
                },
            ],
        }
    }

    #[test]
    fn navigation_enters_and_leaves_a_file() {
        let mut v = DiffView::with_structural("t".into(), 1, false);
        v.apply_data(DiffViewData {
            generation: 1,
            diff: Some(sample()),
            structural: None,
            review: None,
            review_status: None,
        });
        // File list: two files.
        assert_eq!(v.row_count(), 2);
        // Enter opens file 0 → its two diff lines become the rows.
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        assert_eq!(v.open_file, Some(0));
        assert_eq!(v.row_count(), 2);
        // Left collapses back to the file list.
        v.handle_key(&KeyCode::LeftArrow, Modifiers::NONE);
        assert_eq!(v.open_file, None);
        assert_eq!(v.row_count(), 2);
    }

    #[test]
    fn ide_handoff_uses_new_side_line_and_degrades_deleted_lines() {
        let mut diff = sample();
        diff.files[0].hunks[0].lines[0].new_lineno = Some(9);
        diff.files[0].hunks[0].lines[1].new_lineno = None;
        diff.files[0].hunks[0].lines[1].kind = DiffLineKind::Del;
        let mut view = DiffView::with_structural("t".into(), 1, false);
        view.apply_data(DiffViewData {
            generation: 1,
            diff: Some(diff),
            structural: None,
            review: None,
            review_status: None,
        });
        view.handle_key(&KeyCode::Enter, Modifiers::NONE);
        assert_eq!(
            view.handle_key(&KeyCode::Char('e'), Modifiers::NONE),
            DiffViewOutcome::OpenInIde {
                path: Some("a.rs".into()),
                line: Some(9),
                note: None,
            }
        );
        view.handle_key(&KeyCode::DownArrow, Modifiers::NONE);
        assert!(matches!(
            view.handle_key(&KeyCode::Char('e'), Modifiers::NONE),
            DiffViewOutcome::OpenInIde {
                path: Some(path),
                line: None,
                note: Some(_),
            } if path == "a.rs"
        ));
    }

    #[test]
    fn structural_diff_refuses_to_invent_a_file_target() {
        let mut view = DiffView::with_structural("t".into(), 1, true);
        view.apply_data(DiffViewData {
            generation: 1,
            diff: Some(sample()),
            structural: Some(Ok(vec![])),
            review: None,
            review_status: None,
        });
        assert!(matches!(
            view.handle_key(&KeyCode::Char('e'), Modifiers::NONE),
            DiffViewOutcome::Status(message) if message.contains("no stable file")
        ));
    }

    #[test]
    fn esc_collapses_then_closes() {
        let mut v = DiffView::with_structural("t".into(), 1, false);
        v.apply_data(DiffViewData {
            generation: 1,
            diff: Some(sample()),
            structural: None,
            review: None,
            review_status: None,
        });
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        assert_eq!(v.open_file, Some(0));
        // First Esc collapses the open file…
        assert_eq!(
            v.handle_key(&KeyCode::Escape, Modifiers::NONE),
            DiffViewOutcome::Pending
        );
        // …second Esc closes.
        assert_eq!(
            v.handle_key(&KeyCode::Escape, Modifiers::NONE),
            DiffViewOutcome::Close
        );
    }

    use thegn_core::ansi_cells::{CellStyle, Rgb, StyledRun};

    fn styled(text: &str) -> StyledLine {
        vec![StyledRun {
            text: text.into(),
            style: CellStyle {
                fg: Some(Rgb::new(1, 2, 3)),
                ..CellStyle::default()
            },
        }]
    }

    #[test]
    fn structural_render_and_toggle() {
        let mut v = DiffView::with_structural("t".into(), 1, true);
        v.apply_data(DiffViewData {
            generation: 1,
            diff: Some(sample()),
            structural: Some(Ok(vec![styled("fn add"), styled("fn sub")])),
            review: None,
            review_status: None,
        });
        // Requested + loaded ⇒ structural is the active render.
        assert!(v.structural_active());
        // `t` toggles to the internal view and back.
        v.handle_key(&KeyCode::Char('t'), Modifiers::NONE);
        assert!(!v.structural_active(), "toggled to internal");
        v.handle_key(&KeyCode::Char('t'), Modifiers::NONE);
        assert!(v.structural_active(), "toggled back to structural");
        // In the flat pane, `j` scrolls rather than moving a file selection.
        assert_eq!(v.sel, 0);
        v.handle_key(&KeyCode::Char('j'), Modifiers::NONE);
        assert_eq!(v.sel, 0, "structural pane scrolls, not selects");
    }

    #[test]
    fn structural_failure_falls_back_with_notice() {
        let mut v = DiffView::with_structural("t".into(), 1, true);
        v.apply_data(DiffViewData {
            generation: 1,
            diff: Some(sample()),
            structural: Some(Err("difft timed out".into())),
            review: None,
            review_status: None,
        });
        // A failure never leaves the view structural — the internal view renders.
        assert!(!v.structural_active());
        // The notice is present in the body.
        let body = v.body_lines(40);
        let has_notice = body
            .iter()
            .any(|(l, _)| format!("{l:?}").contains("difft timed out"));
        assert!(has_notice, "fallback notice should render");
        // The toggle is inert (no structural render to switch to).
        v.handle_key(&KeyCode::Char('t'), Modifiers::NONE);
        assert!(!v.structural_active());
    }

    #[test]
    fn unavailable_diff_shows_reason_instead_of_loading_or_head() {
        let mut v = DiffView::with_structural("t".into(), 1, false);
        v.apply_data(DiffViewData {
            generation: 1,
            diff: None,
            structural: Some(Err("unavailable: could not read origin HEAD".into())),
            review: None,
            review_status: None,
        });
        let body = format!("{:?}", v.body_lines(40));
        assert!(body.contains("unavailable: could not read origin HEAD"));
        assert!(!body.contains("Loading diff"));
        assert!(!body.contains("HEAD-only"));

        v.apply_data(DiffViewData {
            generation: 1,
            diff: Some(thegn_core::forge::model::parse_unified_diff("")),
            structural: None,
            review: None,
            review_status: None,
        });
        let body = format!("{:?}", v.body_lines(40));
        assert!(!body.contains("unavailable:"));
    }

    #[test]
    fn submodule_file_is_one_atomic_pointer_row() {
        let mut v = DiffView::with_structural("t".into(), 1, false);
        v.apply_data(DiffViewData {
            generation: 1,
            diff: Some(PrDiff {
                files: vec![DiffFile {
                    path: "vendor/lib".into(),
                    old_path: Some("vendor/lib".into()),
                    is_submodule: true,
                    hunks: vec![DiffHunk {
                        header: "@@ -1 +1 @@".into(),
                        lines: vec![
                            line(DiffLineKind::Del, "Subproject commit aaaaaaa"),
                            line(DiffLineKind::Add, "Subproject commit bbbbbbb"),
                        ],
                    }],
                }],
            }),
            structural: None,
            review: None,
            review_status: None,
        });
        assert_eq!(v.row_count(), 1);
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        assert_eq!(v.row_count(), 1);
        let body = v.body_lines(80);
        let rendered = body
            .iter()
            .map(|(line, _)| format!("{line:?}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("vendor/lib"));
        assert!(rendered.contains("aaaaaaa"));
        assert!(rendered.contains("bbbbbbb"));
        assert!(!rendered.contains("Subproject commit"));
    }

    #[test]
    fn pr_review_submodule_file_is_one_atomic_pointer_row() {
        let diff = PrDiff {
            files: vec![DiffFile {
                path: "vendor/lib".into(),
                old_path: Some("vendor/lib".into()),
                is_submodule: true,
                hunks: vec![DiffHunk {
                    header: "@@ -1 +1 @@".into(),
                    lines: vec![
                        line(DiffLineKind::Del, "Subproject commit aaaaaaa"),
                        line(DiffLineKind::Add, "Subproject commit bbbbbbb"),
                    ],
                }],
            }],
        };
        let mut v = DiffView::with_structural("t".into(), 1, false);
        v.apply_data(DiffViewData {
            generation: 1,
            diff: Some(diff.clone()),
            structural: None,
            review: Some(thegn_core::review::PrReviewSnapshot {
                diff,
                ..Default::default()
            }),
            review_status: None,
        });
        v.handle_key(&KeyCode::Tab, Modifiers::NONE);
        assert_eq!(v.row_count(), 1);
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        assert_eq!(v.row_count(), 1);
        let rendered = v
            .body_lines(80)
            .iter()
            .map(|(line, _)| format!("{line:?}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("vendor/lib"));
        assert!(rendered.contains("aaaaaaa"));
        assert!(rendered.contains("bbbbbbb"));
        assert!(!rendered.contains("Subproject commit"));
    }

    #[test]
    fn structural_mode_keeps_the_worktree_source_label_pair() {
        let mut v = DiffView::with_structural("t".into(), 1, true);
        v.apply_data(DiffViewData {
            generation: 1,
            diff: Some(sample()),
            structural: Some(Ok(vec![styled("fn add")])),
            review: Some(thegn_core::review::PrReviewSnapshot {
                diff: sample(),
                ..Default::default()
            }),
            review_status: None,
        });

        assert!(v.structural_active());
        v.handle_key(&KeyCode::Tab, Modifiers::NONE);
        assert_eq!(v.source, DiffSource::Worktree);
        assert!(v.structural_active());
        assert!(format!("{:?}", v.footer()).contains("Worktree"));

        v.handle_key(&KeyCode::Char('t'), Modifiers::NONE);
        v.handle_key(&KeyCode::Tab, Modifiers::NONE);
        assert_eq!(v.source, DiffSource::PrReview);
        assert!(!v.structural_active());
        assert!(format!("{:?}", v.footer()).contains("PR review"));
    }

    #[test]
    fn structural_toggle_is_inert_under_the_pr_review_source() {
        // Previously `t` re-enabled the worktree's structural render after Tab
        // selected PR review, so worktree output appeared under that label.
        let mut v = DiffView::with_structural("t".into(), 1, true);
        v.apply_data(DiffViewData {
            generation: 1,
            diff: Some(sample()),
            structural: Some(Ok(vec![styled("fn add")])),
            review: Some(thegn_core::review::PrReviewSnapshot {
                diff: sample(),
                ..Default::default()
            }),
            review_status: None,
        });
        v.handle_key(&KeyCode::Char('t'), Modifiers::NONE);
        v.handle_key(&KeyCode::Tab, Modifiers::NONE);
        assert_eq!(v.source, DiffSource::PrReview);
        assert!(!format!("{:?}", v.footer()).contains("t structural"));

        v.handle_key(&KeyCode::Char('t'), Modifiers::NONE);
        assert!(
            !v.structural_active(),
            "PR review never shows worktree difft"
        );
        assert!(!format!("{:?}", v.footer()).contains("t internal"));
        v.handle_key(&KeyCode::Char('j'), Modifiers::NONE);
        assert_eq!(v.sel, 1, "PR review rows stay navigable");

        v.handle_key(&KeyCode::Tab, Modifiers::NONE);
        assert_eq!(v.source, DiffSource::Worktree);
        assert!(!v.structural_active(), "the earlier toggle-off is kept");
        v.handle_key(&KeyCode::Char('t'), Modifiers::NONE);
        assert!(v.structural_active());
    }

    #[test]
    fn ide_key_after_failed_load_reports_unavailable_not_loading() {
        let mut v = DiffView::with_structural("t".into(), 1, false);
        assert_eq!(
            v.handle_key(&KeyCode::Char('e'), Modifiers::NONE),
            DiffViewOutcome::Status("Diff is still loading; no IDE target yet".into())
        );
        v.apply_data(DiffViewData {
            generation: 1,
            diff: None,
            structural: Some(Err("unavailable: could not read origin HEAD".into())),
            review: None,
            review_status: None,
        });
        assert_eq!(
            v.handle_key(&KeyCode::Char('e'), Modifiers::NONE),
            DiffViewOutcome::Status("Diff is unavailable; no IDE target".into())
        );
    }

    #[test]
    fn late_review_delivery_can_switch_an_already_open_view() {
        let review_diff = sample();
        let mut v = DiffView::with_structural("t".into(), 1, false);
        v.apply_data(DiffViewData {
            generation: 1,
            diff: Some(sample()),
            structural: None,
            review: None,
            review_status: None,
        });
        assert_eq!(v.row_count(), 2, "the worktree diff is available first");
        let unavailable = format!("{:?}", v.footer());
        assert!(unavailable.contains("PR review loading or unavailable"));
        assert!(!unavailable.contains("Tab source"));

        assert!(v.set_review(
            Some(thegn_core::review::PrReviewSnapshot {
                diff: review_diff,
                ..Default::default()
            }),
            None,
        ));
        assert!(format!("{:?}", v.footer()).contains("Tab source"));
        v.handle_key(&KeyCode::Tab, Modifiers::NONE);

        assert_eq!(v.source, DiffSource::PrReview);
        assert_eq!(
            v.row_count(),
            2,
            "the PR diff arrived without losing the view"
        );
    }

    #[test]
    fn stale_review_delivery_clears_the_pr_source_and_keeps_worktree_diff() {
        let mut v = DiffView::with_structural("t".into(), 1, false);
        v.apply_data(DiffViewData {
            generation: 1,
            diff: Some(sample()),
            structural: None,
            review: Some(thegn_core::review::PrReviewSnapshot {
                diff: sample(),
                ..Default::default()
            }),
            review_status: None,
        });
        v.handle_key(&KeyCode::Tab, Modifiers::NONE);
        assert_eq!(v.source, DiffSource::PrReview);

        assert!(v.set_review(None, Some("stale PR review snapshot".into())));
        assert_eq!(v.source, DiffSource::Worktree);
        assert_eq!(v.row_count(), 2, "the local diff remains available");
        assert!(format!("{:?}", v.footer()).contains("stale PR review snapshot"));
    }

    #[test]
    fn worktree_rows_stay_file_only_and_pr_rows_have_no_invisible_feedback() {
        let diff = sample();
        let snapshot = thegn_core::review::PrReviewSnapshot {
            diff: diff.clone(),
            conversation: PrConversation {
                threads: vec![ReviewThread {
                    id: "general".into(),
                    comments: vec![PrComment {
                        author: "reviewer".into(),
                        body: "general body".into(),
                        ..PrComment::default()
                    }],
                    ..ReviewThread::default()
                }],
                ..PrConversation::default()
            },
            ..Default::default()
        };
        let mut v = DiffView::with_structural("t".into(), 1, false);
        v.apply_data(DiffViewData {
            generation: 1,
            diff: Some(diff),
            structural: None,
            review: Some(snapshot),
            review_status: None,
        });

        assert_eq!(v.row_count(), 2, "Worktree has only its two file rows");
        let worktree_body = format!("{:?}", v.body_lines(80));
        assert!(!worktree_body.contains("general body"));

        v.handle_key(&KeyCode::Tab, Modifiers::NONE);
        assert_eq!(
            v.row_count(),
            3,
            "PR list has two files plus one feedback row"
        );
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        assert_eq!(v.open_file, Some(0));
        assert_eq!(v.row_count(), 4, "expanded PR rows match their renderer");
        let expanded_body = format!("{:?}", v.body_lines(80));
        assert!(expanded_body.contains("general body"));
    }

    #[test]
    fn worktree_hunk_headers_do_not_shift_the_diff_line_selection() {
        let mut v = DiffView::with_structural("t".into(), 1, false);
        v.apply_data(DiffViewData {
            generation: 1,
            diff: Some(sample()),
            structural: None,
            review: None,
            review_status: None,
        });
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);

        let first = format!(
            "{:?}",
            v.body_lines(80)
                .into_iter()
                .find(|(_, selected)| *selected)
                .map(|(line, _)| line)
        );
        assert!(first.contains("ctx"));
        assert!(!first.contains("@@"));

        v.handle_key(&KeyCode::Char('G'), Modifiers::NONE);
        let last = format!(
            "{:?}",
            v.body_lines(80)
                .into_iter()
                .find(|(_, selected)| *selected)
                .map(|(line, _)| line)
        );
        assert!(last.contains("new"));
    }

    #[test]
    fn empty_pr_diff_still_renders_top_level_and_general_feedback() {
        let mut v = DiffView::with_structural("t".into(), 1, false);
        v.apply_data(DiffViewData {
            generation: 1,
            diff: Some(sample()),
            structural: None,
            review: Some(thegn_core::review::PrReviewSnapshot {
                diff: PrDiff::default(),
                conversation: PrConversation {
                    comments: vec![PrComment {
                        author: "commenter".into(),
                        body: "top-level body".into(),
                        ..PrComment::default()
                    }],
                    threads: vec![ReviewThread {
                        id: "general".into(),
                        comments: vec![PrComment {
                            author: "reviewer".into(),
                            body: "general body".into(),
                            ..PrComment::default()
                        }],
                        ..ReviewThread::default()
                    }],
                    ..PrConversation::default()
                },
                ..Default::default()
            }),
            review_status: None,
        });
        v.handle_key(&KeyCode::Tab, Modifiers::NONE);

        assert_eq!(v.row_count(), 1);
        let body = format!("{:?}", v.body_lines(80));
        assert!(body.contains("top-level body"));
        assert!(body.contains("general body"));
    }

    #[test]
    fn pr_review_diff_renders_comments_and_submitted_reviews() {
        let mut v = DiffView::with_structural("t".into(), 1, false);
        v.apply_data(DiffViewData {
            generation: 1,
            diff: Some(sample()),
            structural: None,
            review: Some(thegn_core::review::PrReviewSnapshot {
                diff: sample(),
                conversation: PrConversation {
                    comments: vec![PrComment {
                        author: "commenter".into(),
                        body: "top-level comment".into(),
                        ..PrComment::default()
                    }],
                    reviews: vec![PrReview {
                        author: "approver".into(),
                        state: "APPROVED".into(),
                        body: "submitted review".into(),
                        ..PrReview::default()
                    }],
                    ..PrConversation::default()
                },
                ..Default::default()
            }),
            review_status: None,
        });
        v.handle_key(&KeyCode::Tab, Modifiers::NONE);

        let rendered = format!("{:?}", v.body_lines(80));
        assert!(rendered.contains("top-level comment"));
        assert!(rendered.contains("submitted review"));
    }

    #[test]
    fn pr_review_projection_renders_every_comment_in_a_thread() {
        let thread = ReviewThread {
            id: "thread".into(),
            path: "a.rs".into(),
            line: Some(1),
            comments: vec![
                PrComment {
                    author: "alice".into(),
                    body: "first body".into(),
                    ..PrComment::default()
                },
                PrComment {
                    author: "bob".into(),
                    body: "second body".into(),
                    ..PrComment::default()
                },
            ],
            ..ReviewThread::default()
        };
        let diff = PrDiff {
            files: vec![DiffFile {
                path: "a.rs".into(),
                old_path: None,
                is_submodule: false,
                hunks: vec![DiffHunk {
                    header: "@@ -1 +1 @@".into(),
                    lines: vec![line(DiffLineKind::Add, "new")],
                }],
            }],
        };
        let mut v = DiffView::with_structural("t".into(), 1, false);
        v.apply_data(DiffViewData {
            generation: 1,
            diff: None,
            structural: None,
            review: Some(thegn_core::review::PrReviewSnapshot {
                diff,
                conversation: PrConversation {
                    threads: vec![thread],
                    ..PrConversation::default()
                },
                ..Default::default()
            }),
            review_status: None,
        });
        v.handle_key(&KeyCode::Tab, Modifiers::NONE);
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);

        let rendered = format!("{:?}", v.body_lines(80));
        assert!(rendered.contains("first body"));
        assert!(rendered.contains("second body"));
    }

    fn loaded() -> DiffView {
        let mut v = DiffView::with_structural("t".into(), 1, false);
        v.apply_data(DiffViewData {
            generation: 1,
            diff: Some(sample()),
            structural: None,
            review: None,
            review_status: None,
        });
        v
    }

    fn type_str(v: &mut DiffView, s: &str) {
        for c in s.chars() {
            v.handle_key(&KeyCode::Char(c), Modifiers::NONE);
        }
    }

    fn footer_text(v: &DiffView) -> String {
        match v.footer() {
            Line::Segs(segs) => segs.iter().map(|s| s.text.clone()).collect(),
            other => panic!("unexpected footer {other:?}"),
        }
    }

    #[test]
    fn search_edit_commit_cancel_state_machine() {
        let mut v = loaded();
        v.handle_key(&KeyCode::Char('/'), Modifiers::NONE);
        assert!(v.search.as_ref().unwrap().editing);
        // `q` is typed into the query, not a close.
        let out = v.handle_key(&KeyCode::Char('q'), Modifiers::NONE);
        assert_eq!(out, DiffViewOutcome::Pending);
        assert_eq!(v.search.as_ref().unwrap().query, "q");
        v.handle_key(&KeyCode::Backspace, Modifiers::NONE);
        assert_eq!(v.search.as_ref().unwrap().query, "");
        // Esc cancels and clears.
        v.handle_key(&KeyCode::Escape, Modifiers::NONE);
        assert!(v.search.is_none());
        // Enter commits.
        v.handle_key(&KeyCode::Char('/'), Modifiers::NONE);
        type_str(&mut v, "b.rs");
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        assert!(!v.search.as_ref().unwrap().editing);
        assert_eq!(v.sel, 1);
    }

    #[test]
    fn file_list_matches_path_case_insensitively() {
        let mut v = loaded();
        v.handle_key(&KeyCode::Char('/'), Modifiers::NONE);
        type_str(&mut v, "B.RS");
        assert_eq!(v.search_matches(), vec![1]);
    }

    #[test]
    fn open_file_matches_diff_lines_and_n_wraps() {
        let mut v = loaded();
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        v.handle_key(&KeyCode::Char('/'), Modifiers::NONE);
        type_str(&mut v, "c");
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        // " ctx" is row 0; "+new" has no `c`.
        assert_eq!(v.search_matches(), vec![0]);
        v.handle_key(&KeyCode::Char('j'), Modifiers::NONE);
        v.handle_key(&KeyCode::Char('n'), Modifiers::NONE);
        assert_eq!(v.sel, 0, "n wraps to the first match");
        v.handle_key(&KeyCode::Char('N'), Modifiers::NONE);
        assert_eq!(v.sel, 0, "N wraps back onto the only match");
    }

    #[test]
    fn n_and_big_n_cycle_with_wrap() {
        let mut v = loaded();
        v.handle_key(&KeyCode::Char('/'), Modifiers::NONE);
        type_str(&mut v, ".rs");
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        assert_eq!(v.sel, 0);
        v.handle_key(&KeyCode::Char('n'), Modifiers::NONE);
        assert_eq!(v.sel, 1);
        v.handle_key(&KeyCode::Char('n'), Modifiers::NONE);
        assert_eq!(v.sel, 0);
        v.handle_key(&KeyCode::Char('N'), Modifiers::NONE);
        assert_eq!(v.sel, 1);
    }

    #[test]
    fn no_match_keeps_selection() {
        let mut v = loaded();
        v.handle_key(&KeyCode::Char('j'), Modifiers::NONE);
        v.handle_key(&KeyCode::Char('/'), Modifiers::NONE);
        type_str(&mut v, "zzz");
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        assert_eq!(v.sel, 1);
        v.handle_key(&KeyCode::Char('n'), Modifiers::NONE);
        assert_eq!(v.sel, 1);
        assert!(footer_text(&v).starts_with("/zzz no match"));
    }

    #[test]
    fn structural_pane_refuses_search_with_status() {
        let mut v = DiffView::with_structural("t".into(), 1, true);
        v.apply_data(DiffViewData {
            generation: 1,
            diff: Some(sample()),
            structural: Some(Ok(vec![])),
            review: None,
            review_status: None,
        });
        assert!(v.structural_active());
        assert_eq!(
            v.handle_key(&KeyCode::Char('/'), Modifiers::NONE),
            DiffViewOutcome::Status("search: switch to the internal view (t)".into())
        );
        assert!(v.search.is_none());
    }

    #[test]
    fn esc_clears_search_before_collapsing_file() {
        let mut v = loaded();
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        v.handle_key(&KeyCode::Char('/'), Modifiers::NONE);
        type_str(&mut v, "new");
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        assert_eq!(
            v.handle_key(&KeyCode::Escape, Modifiers::NONE),
            DiffViewOutcome::Pending
        );
        assert!(v.search.is_none());
        assert_eq!(v.open_file, Some(0), "file still open");
        v.handle_key(&KeyCode::Escape, Modifiers::NONE);
        assert_eq!(v.open_file, None);
    }

    #[test]
    fn footer_text_in_each_search_state() {
        let mut v = loaded();
        assert!(footer_text(&v).contains("/ search"));
        v.handle_key(&KeyCode::Char('/'), Modifiers::NONE);
        type_str(&mut v, "rs");
        assert_eq!(footer_text(&v), "/rs_");
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        assert!(footer_text(&v).starts_with("/rs 1/2"));
        v.handle_key(&KeyCode::Char('n'), Modifiers::NONE);
        assert!(footer_text(&v).starts_with("/rs 2/2"));
    }

    #[test]
    fn search_footer_does_not_claim_a_match_position_off_match() {
        let mut v = loaded();
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        v.handle_key(&KeyCode::Char('/'), Modifiers::NONE);
        type_str(&mut v, "ctx");
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        assert!(footer_text(&v).starts_with("/ctx 1/1"));
        // Moving onto "+new" leaves the only match behind.
        v.handle_key(&KeyCode::Char('j'), Modifiers::NONE);
        assert_eq!(v.sel, 1);
        let footer = footer_text(&v);
        assert!(!footer.contains("1/1"), "footer claimed a match: {footer}");
        assert!(footer.starts_with("/ctx 1 match"));
    }

    #[test]
    fn worktree_delivery_keeps_the_review_status_seeded_at_open() {
        let mut v = DiffView::with_structural("t".into(), 1, false);
        // `open_diff_view` seeds the panel's review facts before the fetch.
        v.set_review(None, Some("stale PR review snapshot".into()));
        // `spawn_diff_view_fetch` never carries review facts.
        v.apply_data(DiffViewData {
            generation: 1,
            diff: Some(sample()),
            structural: None,
            review: None,
            review_status: None,
        });
        assert_eq!(v.review_status.as_deref(), Some("stale PR review snapshot"));
        assert!(footer_text(&v).contains("stale PR review snapshot"));
    }

    #[test]
    fn refreshed_review_with_fewer_files_does_not_strand_the_open_file() {
        let mut v = DiffView::with_structural("t".into(), 1, false);
        v.set_review(
            Some(thegn_core::review::PrReviewSnapshot {
                diff: sample(),
                ..Default::default()
            }),
            None,
        );
        v.handle_key(&KeyCode::Tab, Modifiers::NONE);
        v.handle_key(&KeyCode::Char('j'), Modifiers::NONE);
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        assert_eq!(v.open_file, Some(1));
        let mut shorter = sample();
        shorter.files.truncate(1);
        assert!(v.set_review(
            Some(thegn_core::review::PrReviewSnapshot {
                diff: shorter.clone(),
                ..Default::default()
            }),
            None,
        ));
        assert_eq!(v.open_file, None, "file 1 no longer exists");
        assert!(v.sel < v.row_count());
        // A shrinking expanded file clamps the cursor onto a real row.
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        v.handle_key(&KeyCode::Char('G'), Modifiers::NONE);
        assert_eq!(v.sel, v.row_count() - 1, "cursor on the last diff line");
        shorter.files[0].hunks[0].lines.truncate(1);
        v.set_review(
            Some(thegn_core::review::PrReviewSnapshot {
                diff: shorter,
                ..Default::default()
            }),
            None,
        );
        assert_eq!(v.open_file, Some(0));
        assert_eq!(v.sel, v.row_count() - 1, "clamped onto the surviving line");
        assert!(matches!(
            v.handle_key(&KeyCode::Char('e'), Modifiers::NONE),
            DiffViewOutcome::OpenInIde { line: Some(1), .. }
        ));
    }

    #[test]
    fn refreshed_review_collapses_when_the_expanded_path_disappears() {
        let mut v = DiffView::with_structural("t".into(), 1, false);
        v.set_review(
            Some(thegn_core::review::PrReviewSnapshot {
                diff: sample(),
                ..Default::default()
            }),
            None,
        );
        v.handle_key(&KeyCode::Tab, Modifiers::NONE);
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        assert_eq!(v.open_file, Some(0));

        let mut remaining = sample();
        remaining.files.remove(0);
        v.set_review(
            Some(thegn_core::review::PrReviewSnapshot {
                diff: remaining,
                ..Default::default()
            }),
            None,
        );

        assert_eq!(v.open_file, None);
        assert!(format!("{:?}", v.body_lines(80)).contains("b.rs"));
    }

    #[test]
    fn refreshed_review_keeps_the_expanded_path_when_files_reorder() {
        let mut v = DiffView::with_structural("t".into(), 1, false);
        v.set_review(
            Some(thegn_core::review::PrReviewSnapshot {
                diff: sample(),
                ..Default::default()
            }),
            None,
        );
        v.handle_key(&KeyCode::Tab, Modifiers::NONE);
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        assert_eq!(v.open_file, Some(0));

        let mut reordered = sample();
        reordered.files.reverse();
        v.set_review(
            Some(thegn_core::review::PrReviewSnapshot {
                diff: reordered,
                ..Default::default()
            }),
            None,
        );

        assert_eq!(v.open_file, Some(1));
        // The cursor is still on the hunk header of the same file (`a.rs`).
        let outcome = v.handle_key(&KeyCode::Char('e'), Modifiers::NONE);
        assert!(
            matches!(&outcome, DiffViewOutcome::OpenInIde { path: Some(path), .. } if path == "a.rs"),
            "{outcome:?}"
        );
    }

    #[test]
    fn worktree_failure_does_not_hide_pr_review_source() {
        let mut v = DiffView::with_structural("t".into(), 1, false);
        v.apply_data(DiffViewData {
            generation: 1,
            diff: None,
            structural: Some(Err("unavailable: branch-point diff failed".into())),
            review: None,
            review_status: None,
        });
        v.set_review(
            Some(thegn_core::review::PrReviewSnapshot {
                diff: sample(),
                ..Default::default()
            }),
            None,
        );
        v.handle_key(&KeyCode::Tab, Modifiers::NONE);

        let rendered = format!("{:?}", v.body_lines(80));
        assert!(rendered.contains("a.rs"));
        assert!(!rendered.contains("branch-point diff failed"));
    }

    #[test]
    fn status_only_review_update_does_not_recount_or_clamp_rows() {
        let mut v = DiffView::with_structural("t".into(), 1, false);
        let review = thegn_core::review::PrReviewSnapshot {
            diff: sample(),
            ..Default::default()
        };
        v.set_review(Some(review.clone()), None);
        v.handle_key(&KeyCode::Tab, Modifiers::NONE);
        v.sel = 17;

        assert!(v.set_review(Some(review), Some("refreshing".into())));
        assert_eq!(v.sel, 17);
    }

    #[test]
    fn search_query_is_capped() {
        let mut v = loaded();
        v.handle_key(&KeyCode::Char('/'), Modifiers::NONE);
        type_str(&mut v, &"x".repeat(200));
        assert_eq!(v.search.as_ref().unwrap().query.chars().count(), 128);
    }

    #[test]
    fn emphasis_splits_matching_span() {
        let l = emphasise_line(
            Line::segs(vec![seg(Tok::Slot(S::Text), "foo.RS bar")]),
            "rs",
        );
        let Line::Segs(segs) = l else { panic!() };
        let texts: Vec<_> = segs.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, vec!["foo.", "RS", " bar"]);
        assert!(segs[1].bold && !segs[0].bold);
    }
}
