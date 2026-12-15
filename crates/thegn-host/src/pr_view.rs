//! The full-screen in-app PR workflow view. Pressing Enter on the panel's
//! `Section::Pr` opens this modal (the panel row stays the at-a-glance summary);
//! `o` still opens the browser as an escape hatch.
//!
//! Lifecycle mirrors the other loop modals ([`crate::detail::DetailOverlay`],
//! the wizards): an `Option<PrView>` slot in the loop, fed `handle_key`, painted
//! last via `render`, dismissed on Esc/q. Unlike `DetailOverlay` it is tabbed,
//! near-full-screen, receives async-loaded data (diff + conversation land after
//! open over `pr_view_tx`), and carries a text-composer sub-mode for writing
//! comments / reviews. Writes never touch the loop: `handle_key` returns a
//! [`PrViewAction`] the loop runs off-thread via `spawn_pr_action`.

use finl_unicode::grapheme_clusters::Graphemes;
use termwiz::input::{KeyCode, Modifiers};
use termwiz::surface::Surface;
use unicode_width::UnicodeWidthStr;

use crate::chrome::S;
use crate::compositor::Rect;
use crate::layer::{Anchor, LayerSpec, open_layer};
use crate::panel::{CheckLine, CheckState, PrSummary};
use crate::review_handoff::ReviewSelection;
use crate::review_rows::{
    ReviewRow, expanded_file_rows, feedback_rows, file_stat, push_wrapped_body_lines,
    render_review_row, review_state_marker, row_thread, sel_marker, trunc,
};
use crate::seg::{Line, Seg, Tok, seg, sp};
use thegn_core::forge::model::{DiffFile, DiffLineKind, PrConversation, PrDiff, ReviewState};

/// The four workflow tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrTab {
    Overview,
    Checks,
    Conversation,
    Files,
}

impl PrTab {
    const ALL: [PrTab; 4] = [
        PrTab::Overview,
        PrTab::Checks,
        PrTab::Conversation,
        PrTab::Files,
    ];
    fn label(self) -> &'static str {
        match self {
            PrTab::Overview => "Overview",
            PrTab::Checks => "Checks",
            PrTab::Conversation => "Conversation",
            PrTab::Files => "Files",
        }
    }
    fn index(self) -> usize {
        Self::ALL.iter().position(|t| *t == self).unwrap_or(0)
    }
}

/// What a composer, when submitted, produces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposerTarget {
    /// A PR-level (issue) comment.
    PrComment,
    /// A submitted review with the given state (request-changes / comment).
    Review(ReviewState),
    /// A reply to an existing review thread.
    ThreadReply { thread_id: String, label: String },
    /// An inline review comment anchored to a new-side line.
    LineComment { path: String, line: u64 },
}

impl ComposerTarget {
    fn heading(&self) -> String {
        match self {
            ComposerTarget::PrComment => "New comment".into(),
            ComposerTarget::Review(ReviewState::RequestChanges) => "Request changes".into(),
            ComposerTarget::Review(ReviewState::Comment) => "Review comment".into(),
            ComposerTarget::Review(ReviewState::Approve) => "Approve".into(),
            ComposerTarget::ThreadReply { label, .. } => format!("Reply · {label}"),
            ComposerTarget::LineComment { path, line } => format!("Comment on {path}:{line}"),
        }
    }
}

/// A tiny multi-line text editor for composing comment / review bodies. Append +
/// backspace + newline + paste; the cursor stays at the end (enough for a
/// compose box — mid-string editing can come later).
#[derive(Debug, Default, Clone)]
pub struct TextArea {
    buf: String,
}

impl TextArea {
    fn insert_char(&mut self, c: char) {
        self.buf.push(c);
    }
    /// Paste keeps newlines (a comment body is multi-line), unlike the single
    /// line picker field. Terminals commonly deliver pasted line breaks as a
    /// bare CR, so CRLF and lone CR both become one `\n`.
    fn insert_str(&mut self, s: &str) {
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\r' {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                self.buf.push('\n');
            } else {
                self.buf.push(c);
            }
        }
    }
    fn backspace(&mut self) -> bool {
        self.buf.pop().is_some()
    }
    fn as_str(&self) -> &str {
        &self.buf
    }
    fn is_blank(&self) -> bool {
        self.buf.trim().is_empty()
    }
}

/// The open composer sub-mode.
#[derive(Debug, Clone)]
pub struct Composer {
    pub target: ComposerTarget,
    pub field: TextArea,
}

/// Async-loaded data delivered over `pr_view_tx` after the view opens (or after
/// a write refresh). Stale generations are dropped by the loop.
#[derive(Debug, Clone)]
pub struct PrViewData {
    pub generation: u64,
    pub conversation: Option<PrConversation>,
    pub diff: Option<PrDiff>,
    pub review: Option<thegn_core::review::PrReviewSnapshot>,
    pub review_status: Option<String>,
}

/// What a key delivered to the view meant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrViewOutcome {
    /// Consumed; nothing else to do.
    Pending,
    /// Close the view.
    Close,
    /// Ask for a merge method and explicit confirmation.
    ConfirmMerge,
    /// Run this action off the loop (the view stays open).
    Act(PrViewAction),
    /// Open the selected review/file anchor through the host IDE seam.
    OpenInIde {
        path: Option<String>,
        line: Option<usize>,
        note: Option<String>,
    },
}

/// A side effect the loop runs off-thread (via `spawn_pr_action`) and then
/// refreshes. Each variant carries everything the executor needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrViewAction {
    /// Open the PR in the system browser.
    OpenUrl(String),
    /// Merge the PR with the selected method.
    Merge {
        method: thegn_core::forge::model::MergeMethod,
        number: u64,
        expected_head: String,
    },
    /// Approve the displayed PR head (no body).
    Approve { number: u64, expected_head: String },
    /// Re-run failed checks.
    Rerun,
    /// Post a PR-level comment.
    Comment { body: String },
    /// Submit a review against the displayed PR head with a state + body.
    Review {
        state: ReviewState,
        body: String,
        number: u64,
        expected_head: String,
    },
    /// Reply to a review thread.
    Reply { thread_id: String, body: String },
    /// Post an inline review comment.
    LineComment {
        owner: String,
        repo: String,
        number: u64,
        commit_id: String,
        path: String,
        line: u64,
        body: String,
    },
    /// Pass one selected thread or all unresolved threads to an agent.
    Handoff(ReviewSelection),
}

/// One logical conversation row (for cursor navigation + reply targeting).
#[derive(Debug, Clone, Copy)]
enum ConvRow {
    Comment(usize),
    Review(usize),
    Thread(usize),
}

/// The full-screen PR view. Identity + checks are snapshotted from the panel
/// cache at open; `conversation`/`diff` load asynchronously.
pub struct PrView {
    /// Current-branch views can write; explicit-number views are read-only.
    pub target: thegn_core::forge::PrRef,
    // identity (snapshot at open)
    pub number: u64,
    pub url: String,
    pub owner: String,
    pub repo: String,
    pub head_sha: String,
    pub title: String,
    pub state: String,
    pub is_draft: bool,
    pub branch: String,
    pub base: String,
    pub review_decision: Option<String>,
    pub mergeable: String,
    pub merge_state: String,
    pub checks: Vec<CheckLine>,
    // async-loaded
    pub conversation: Option<PrConversation>,
    pub diff: Option<PrDiff>,
    pub review: Option<thegn_core::review::PrReviewSnapshot>,
    /// The fetch generation — the loop drops data from stale generations.
    pub generation: u64,
    // ui
    tab: PrTab,
    sel: usize,
    scroll: std::cell::Cell<usize>,
    /// The expanded file in the Files tab (`None` = file list).
    open_file: Option<usize>,
    include_resolved: bool,
    thread_sel: usize,
    /// A headless handoff waiting for the confirmation menu to resolve.
    pub(crate) pending_handoff: Option<ReviewSelection>,
    composer: Option<Composer>,
    /// An inline result/status line shown in the footer.
    pub status: Option<String>,
}

impl PrView {
    /// Open the view from the panel's cached PR summary + checks. `head_oid` /
    /// `mergeable` / `merge_state` come from the panel data (they live on
    /// `PanelData`, not the compact `PrSummary`).
    pub fn open(
        pr: &PrSummary,
        checks: &[CheckLine],
        base: &str,
        head_oid: &str,
        mergeable: &str,
        merge_state: &str,
    ) -> Self {
        let (owner, repo) =
            thegn_core::forge::model::owner_repo_from_url(&pr.url).unwrap_or_default();
        PrView {
            target: thegn_core::forge::PrRef::Current,
            number: pr.number,
            url: pr.url.clone(),
            owner,
            repo,
            head_sha: head_oid.to_string(),
            title: pr.title.clone(),
            state: pr.state.clone(),
            is_draft: pr.is_draft,
            branch: String::new(),
            base: base.to_string(),
            review_decision: pr.review_decision.clone(),
            mergeable: mergeable.to_string(),
            merge_state: merge_state.to_string(),
            checks: checks.to_vec(),
            conversation: None,
            diff: None,
            review: None,
            generation: 0,
            tab: PrTab::Overview,
            sel: 0,
            scroll: std::cell::Cell::new(0),
            open_file: None,
            include_resolved: false,
            thread_sel: 0,
            pending_handoff: None,
            composer: None,
            status: None,
        }
    }

    pub fn for_number(owner: String, repo: String, number: u64, url: String) -> Self {
        PrView {
            target: thegn_core::forge::PrRef::Number(number),
            number,
            url,
            owner,
            repo,
            head_sha: String::new(),
            title: format!("Pull request #{number}"),
            state: String::new(),
            is_draft: false,
            branch: String::new(),
            base: String::new(),
            review_decision: None,
            mergeable: String::new(),
            merge_state: String::new(),
            checks: Vec::new(),
            conversation: None,
            diff: None,
            review: None,
            generation: 0,
            tab: PrTab::Overview,
            sel: 0,
            scroll: std::cell::Cell::new(0),
            open_file: None,
            include_resolved: false,
            thread_sel: 0,
            pending_handoff: None,
            composer: None,
            status: None,
        }
    }

    /// Apply an async data delivery (from `pr_view_tx`).
    pub fn apply_data(&mut self, data: PrViewData) {
        // A partial refresh (e.g. conversation fetched, diff failed, no cache)
        // replaces some halves without a fresh snapshot. The old snapshot no
        // longer matches what is shown, so drop it: the Files feedback and the
        // `p`/`P` handoff must not send feedback that misses new threads.
        if data.review.is_none() && (data.conversation.is_some() || data.diff.is_some()) {
            self.review = None;
        }
        if let Some(c) = data.conversation {
            self.conversation = Some(c);
        }
        if let Some(d) = data.diff {
            self.diff = Some(d);
        }
        if let Some(review) = data.review {
            self.conversation = Some(review.conversation.clone());
            self.diff = Some(review.diff.clone());
            self.review = Some(review);
        }
        // Every delivery carries the authoritative review-fetch state. Clear a
        // prior cached/unavailable notice once a later generation succeeds;
        // otherwise the stale error permanently replaces the view's key hints.
        self.status = data.review_status;
        self.clamp_selection();
    }

    /// Whether the diff + conversation are still loading.
    fn loading(&self) -> bool {
        self.conversation.is_none() || self.diff.is_none()
    }

    // --- navigation model --------------------------------------------------

    /// The number of selectable rows in the current tab.
    fn row_count(&self) -> usize {
        match self.tab {
            PrTab::Overview => 0,
            PrTab::Checks => self.checks.len(),
            PrTab::Conversation => self.conv_rows().len(),
            PrTab::Files => match self.open_file {
                None => {
                    self.diff.as_ref().map_or(0, |d| d.files.len())
                        + self.files_feedback_rows().len()
                }
                Some(i) => self.open_file_rows(i).len(),
            },
        }
    }

    /// The logical rows of the Conversation tab (timeline then threads).
    fn conv_rows(&self) -> Vec<ConvRow> {
        let mut rows = Vec::new();
        if let Some(c) = &self.conversation {
            for i in 0..c.comments.len() {
                rows.push(ConvRow::Comment(i));
            }
            for i in 0..c.reviews.len() {
                rows.push(ConvRow::Review(i));
            }
            for (i, thread) in c.threads.iter().enumerate() {
                if self.include_resolved || !thread.resolved {
                    rows.push(ConvRow::Thread(i));
                }
            }
        }
        rows
    }

    fn anchored_review(&self) -> Option<thegn_core::review::AnchoredReview> {
        self.review.as_ref().map(|snapshot| {
            thegn_core::review::anchor_threads(&snapshot.diff, &snapshot.conversation.threads)
        })
    }

    fn open_file_rows(&self, i: usize) -> Vec<ReviewRow> {
        let Some(diff) = &self.diff else {
            return Vec::new();
        };
        let Some(file) = diff.files.get(i) else {
            return Vec::new();
        };
        if file.is_submodule {
            // A gitlink is one atomic pointer row. The Files renderer replaces
            // this non-commentable sentinel with the pointer presentation.
            return vec![ReviewRow::Hunk(String::new())];
        }
        expanded_file_rows(file, self.anchored_review().as_ref(), self.include_resolved)
    }

    fn files_feedback_rows(&self) -> Vec<ReviewRow> {
        self.anchored_review()
            .map(|review| feedback_rows(&review, self.include_resolved))
            .unwrap_or_default()
    }

    fn visible_threads(&self) -> Vec<thegn_core::forge::model::ReviewThread> {
        if let Some(review) = self.anchored_review() {
            return thegn_core::review::visible_threads(&review, self.include_resolved);
        }
        // No review snapshot (a read-only by-number view, or a partial fetch
        // with no cache): only the Conversation tab lists these fetched
        // threads. Files navigation needs anchored review rows.
        if self.tab != PrTab::Conversation {
            return Vec::new();
        }
        let mut threads: Vec<_> = self
            .conversation
            .as_ref()
            .map(|c| {
                c.threads
                    .iter()
                    .filter(|t| self.include_resolved || !t.resolved)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        threads.sort_by_key(|t| t.resolved);
        threads
    }

    fn switch_tab(&mut self, tab: PrTab) {
        self.tab = tab;
        self.sel = 0;
        self.scroll.set(0);
        self.status = None;
    }

    /// Keep cursor/open-file state valid when a refresh or the resolved toggle
    /// changes the current projection beneath the view.
    fn clamp_selection(&mut self) {
        if self.open_file.is_some_and(|file| {
            self.diff
                .as_ref()
                .is_some_and(|diff| file >= diff.files.len())
        }) {
            self.open_file = None;
            self.scroll.set(0);
        }
        let rows = self.row_count();
        if self.sel >= rows {
            self.sel = rows.saturating_sub(1);
        }
    }

    // --- input -------------------------------------------------------------

    pub fn handle_key(&mut self, key: &KeyCode, mods: Modifiers) -> PrViewOutcome {
        if self.composer.is_some() {
            return self.composer_key(key, mods);
        }
        let ctrl = mods.contains(Modifiers::CTRL);
        if ctrl && matches!(key, KeyCode::Char('c' | 'C' | 'g' | 'G')) {
            return PrViewOutcome::Close;
        }
        match key {
            KeyCode::Char('q') => return PrViewOutcome::Close,
            KeyCode::Escape => {
                // In an expanded file, Esc collapses back to the file list first.
                if self.tab == PrTab::Files && self.open_file.take().is_some() {
                    self.sel = 0;
                    self.scroll.set(0);
                    return PrViewOutcome::Pending;
                }
                return PrViewOutcome::Close;
            }
            // Tab switching.
            KeyCode::Tab => {
                let next = (self.tab.index() + 1) % PrTab::ALL.len();
                self.switch_tab(PrTab::ALL[next]);
                return PrViewOutcome::Pending;
            }
            KeyCode::Char(c @ '1'..='4') => {
                let idx = (*c as usize) - ('1' as usize);
                self.switch_tab(PrTab::ALL[idx]);
                return PrViewOutcome::Pending;
            }
            KeyCode::Char('o') => {
                return PrViewOutcome::Act(PrViewAction::OpenUrl(self.url.clone()));
            }
            // Navigation.
            KeyCode::Char('j') | KeyCode::DownArrow => {
                self.move_sel(1);
                return PrViewOutcome::Pending;
            }
            KeyCode::Char('k') | KeyCode::UpArrow => {
                self.move_sel(-1);
                return PrViewOutcome::Pending;
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                self.move_sel(10);
                return PrViewOutcome::Pending;
            }
            KeyCode::PageUp => {
                self.move_sel(-10);
                return PrViewOutcome::Pending;
            }
            KeyCode::Char('g') => {
                self.sel = 0;
                self.scroll.set(0);
                return PrViewOutcome::Pending;
            }
            KeyCode::Char('G') => {
                self.sel = self.row_count().saturating_sub(1);
                return PrViewOutcome::Pending;
            }
            KeyCode::Char('n') => {
                self.move_thread(1);
                return PrViewOutcome::Pending;
            }
            KeyCode::Char('N') => {
                self.move_thread(-1);
                return PrViewOutcome::Pending;
            }
            KeyCode::Char('v') => {
                self.include_resolved = !self.include_resolved;
                self.thread_sel = 0;
                self.clamp_selection();
                self.status = Some(
                    if self.include_resolved {
                        "showing resolved review threads"
                    } else {
                        "showing unresolved review threads"
                    }
                    .into(),
                );
                return PrViewOutcome::Pending;
            }
            KeyCode::Char('p') => return self.handoff_selected(),
            KeyCode::Char('P') => {
                return PrViewOutcome::Act(PrViewAction::Handoff(ReviewSelection::AllUnresolved));
            }
            KeyCode::Char('e') => return self.open_in_ide_outcome(),
            _ => {}
        }
        // Global write/action keys (available from any tab where the PR exists).
        match key {
            KeyCode::Char('M') => return PrViewOutcome::ConfirmMerge,
            KeyCode::Char('A') => {
                return PrViewOutcome::Act(PrViewAction::Approve {
                    number: self.number,
                    expected_head: self.head_sha.clone(),
                });
            }
            KeyCode::Char('R') => {
                self.open_composer(ComposerTarget::Review(ReviewState::RequestChanges));
                return PrViewOutcome::Pending;
            }
            KeyCode::Char('C') => {
                self.open_composer(ComposerTarget::Review(ReviewState::Comment));
                return PrViewOutcome::Pending;
            }
            // 'c' is a PR comment everywhere EXCEPT inside an expanded file,
            // where it means "comment on this line" (handled by `files_key`).
            KeyCode::Char('c') if !(self.tab == PrTab::Files && self.open_file.is_some()) => {
                self.open_composer(ComposerTarget::PrComment);
                return PrViewOutcome::Pending;
            }
            _ => {}
        }
        // Per-tab actions.
        match self.tab {
            PrTab::Checks => self.checks_key(key),
            PrTab::Conversation => self.conversation_key(key),
            PrTab::Files => self.files_key(key),
            PrTab::Overview => PrViewOutcome::Pending,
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

    fn move_thread(&mut self, delta: isize) {
        let threads = self.visible_threads();
        if threads.is_empty() {
            self.status = Some("no review threads".into());
            return;
        }
        self.thread_sel =
            (self.thread_sel as isize + delta).rem_euclid(threads.len() as isize) as usize;
        let target = &threads[self.thread_sel];
        match self.tab {
            PrTab::Conversation => {
                if let Some(i) = self.conv_rows().iter().position(|row| {
                    matches!(row, ConvRow::Thread(i) if self.conversation.as_ref().is_some_and(|c| c.threads[*i].id == target.id))
                }) {
                    self.sel = i;
                }
            }
            PrTab::Files => {
                if let Some(fi) = self.diff.as_ref().and_then(|d| d.files.iter().position(|f| f.path == target.path)) {
                    self.open_file = Some(fi);
                    self.sel = self
                        .open_file_rows(fi)
                        .iter()
                        .position(|row| row_thread(row).is_some_and(|thread| thread.id == target.id))
                        .unwrap_or(0);
                } else if let Some(i) = self
                    .files_feedback_rows()
                    .iter()
                    .position(|row| row_thread(row).is_some_and(|thread| thread.id == target.id))
                {
                    self.open_file = None;
                    self.sel = self.diff.as_ref().map_or(0, |d| d.files.len()) + i;
                    self.scroll.set(0);
                }
            }
            _ => {}
        }
    }

    fn handoff_selected(&mut self) -> PrViewOutcome {
        let thread_id = match self.tab {
            PrTab::Conversation => match self.conv_rows().get(self.sel) {
                Some(ConvRow::Thread(i)) => self
                    .conversation
                    .as_ref()
                    .and_then(|c| c.threads.get(*i))
                    .map(|thread| thread.id.clone()),
                _ => None,
            },
            PrTab::Files => {
                let row = self.selected_files_row();
                row.and_then(|row| row_thread(&row).map(|thread| thread.id.clone()))
            }
            _ => None,
        };
        let Some(thread_id) = thread_id else {
            self.status = Some("select a review thread row first".into());
            return PrViewOutcome::Pending;
        };
        PrViewOutcome::Act(PrViewAction::Handoff(ReviewSelection::Selected(thread_id)))
    }

    fn open_in_ide_outcome(&self) -> PrViewOutcome {
        let project = |note: &str| PrViewOutcome::OpenInIde {
            path: None,
            line: None,
            note: Some(note.into()),
        };
        match self.tab {
            PrTab::Overview | PrTab::Checks => {
                project("This PR row has no file anchor; opening the worktree")
            }
            PrTab::Conversation => match self.conv_rows().get(self.sel).copied() {
                Some(ConvRow::Thread(index)) => self
                    .conversation
                    .as_ref()
                    .and_then(|conversation| conversation.threads.get(index))
                    .map_or_else(
                        || project("Selected review thread is stale; opening the worktree"),
                        |thread| {
                            let anchored = self.anchored_review().is_some_and(|review| {
                                review.files.iter().any(|file| {
                                    file.threads.iter().any(|row| row.thread.id == thread.id)
                                })
                            });
                            PrViewOutcome::OpenInIde {
                                path: (!thread.path.is_empty()).then(|| thread.path.clone()),
                                line: anchored
                                    .then_some(thread.line)
                                    .flatten()
                                    .and_then(|line| usize::try_from(line).ok()),
                                note: (!anchored).then(|| {
                                    if thread.path.is_empty() {
                                        "Review thread has no file anchor; opening the worktree"
                                    } else {
                                        "Outdated review thread has no exact new-side line; opening its file"
                                    }
                                    .into()
                                }),
                            }
                        },
                    ),
                _ => project("Selected conversation item has no file anchor; opening the worktree"),
            },
            PrTab::Files => match self.open_file {
                None if self
                    .diff
                    .as_ref()
                    .is_some_and(|diff| self.sel < diff.files.len()) =>
                {
                    PrViewOutcome::OpenInIde {
                        path: self
                            .diff
                            .as_ref()
                            .and_then(|diff| diff.files.get(self.sel))
                            .map(|file| file.path.clone()),
                        line: None,
                        note: None,
                    }
                }
                _ => self.selected_files_row().map_or_else(
                    || project("Selected PR row has no file anchor; opening the worktree"),
                    |row| pr_ide_outcome_for_row(&row, self.open_file.and_then(|index| {
                        self.diff
                            .as_ref()
                            .and_then(|diff| diff.files.get(index))
                            .map(|file| file.path.as_str())
                    })),
                ),
            },
        }
    }

    fn checks_key(&mut self, key: &KeyCode) -> PrViewOutcome {
        match key {
            KeyCode::Char('r') => PrViewOutcome::Act(PrViewAction::Rerun),
            KeyCode::Enter => match self
                .checks
                .get(self.sel)
                .and_then(|c| c.details_url.clone())
            {
                Some(u) if !u.is_empty() => PrViewOutcome::Act(PrViewAction::OpenUrl(u)),
                _ => PrViewOutcome::Pending,
            },
            _ => PrViewOutcome::Pending,
        }
    }

    fn conversation_key(&mut self, key: &KeyCode) -> PrViewOutcome {
        match key {
            KeyCode::Char('r') => {
                // Reply to the selected thread (if the cursor is on one).
                if let Some(ConvRow::Thread(i)) = self.conv_rows().get(self.sel).copied()
                    && let Some(t) = self.conversation.as_ref().and_then(|c| c.threads.get(i))
                {
                    let label = format!(
                        "{}:{}",
                        t.path,
                        t.line.map(|l| l.to_string()).unwrap_or_default()
                    );
                    self.open_composer(ComposerTarget::ThreadReply {
                        thread_id: t.id.clone(),
                        label,
                    });
                }
                PrViewOutcome::Pending
            }
            KeyCode::Enter => {
                let Some(ConvRow::Thread(i)) = self.conv_rows().get(self.sel).copied() else {
                    self.status = Some("no diff anchor".into());
                    return PrViewOutcome::Pending;
                };
                let Some(thread) = self.conversation.as_ref().and_then(|c| c.threads.get(i)) else {
                    return PrViewOutcome::Pending;
                };
                let Some(fi) = self
                    .diff
                    .as_ref()
                    .and_then(|d| d.files.iter().position(|f| f.path == thread.path))
                else {
                    self.status = Some("no diff anchor".into());
                    return PrViewOutcome::Pending;
                };
                if thread.line.is_none() {
                    self.status = Some("no diff anchor".into());
                    return PrViewOutcome::Pending;
                }
                let Some(row) = self.open_file_rows(fi).iter().position(
                    |row| matches!(row, ReviewRow::Thread(candidate) if candidate.id == thread.id),
                ) else {
                    self.status = Some("no diff anchor".into());
                    return PrViewOutcome::Pending;
                };
                self.tab = PrTab::Files;
                self.open_file = Some(fi);
                self.sel = row;
                self.scroll.set(0);
                PrViewOutcome::Pending
            }
            _ => PrViewOutcome::Pending,
        }
    }

    fn files_key(&mut self, key: &KeyCode) -> PrViewOutcome {
        match self.open_file {
            None => match key {
                KeyCode::Enter | KeyCode::RightArrow => {
                    if self.diff.as_ref().is_some_and(|d| self.sel < d.files.len()) {
                        self.open_file = Some(self.sel);
                        self.sel = 0;
                        self.scroll.set(0);
                    } else if self
                        .files_feedback_rows()
                        .get(
                            self.sel
                                .saturating_sub(self.diff.as_ref().map_or(0, |d| d.files.len())),
                        )
                        .is_some()
                    {
                        self.status = Some("no diff anchor".into());
                    }
                    PrViewOutcome::Pending
                }
                KeyCode::Char('r') => self.reply_to_files_row(None),
                _ => PrViewOutcome::Pending,
            },
            Some(fi) => match key {
                KeyCode::LeftArrow => {
                    self.open_file = None;
                    self.sel = 0;
                    self.scroll.set(0);
                    PrViewOutcome::Pending
                }
                KeyCode::Char('c') => {
                    // 'c' is claimed globally as PR-comment above; only reached
                    // for line comments when a file is open. Anchor to the
                    // selected new-side line.
                    if self
                        .diff
                        .as_ref()
                        .and_then(|d| d.files.get(fi))
                        .is_some_and(|f| f.is_submodule)
                    {
                        self.status = Some("submodule pointers are atomic".into());
                        return PrViewOutcome::Pending;
                    }
                    let rows = self.open_file_rows(fi);
                    let path = self
                        .diff
                        .as_ref()
                        .and_then(|d| d.files.get(fi))
                        .map(|f| f.path.clone());
                    if let (Some(path), Some(line)) = (
                        path,
                        rows.get(self.sel).and_then(|row| match row {
                            ReviewRow::Diff(line) => line.new_lineno,
                            _ => None,
                        }),
                    ) {
                        self.open_composer(ComposerTarget::LineComment { path, line });
                    } else {
                        self.status = Some("select an added/context line to comment".into());
                    }
                    PrViewOutcome::Pending
                }
                KeyCode::Char('r') => self.reply_to_files_row(Some(fi)),
                KeyCode::Enter => {
                    if let Some(row) = self.open_file_rows(fi).get(self.sel)
                        && matches!(row, ReviewRow::Outdated(_) | ReviewRow::General(_))
                    {
                        self.status = Some("no diff anchor".into());
                    }
                    PrViewOutcome::Pending
                }
                _ => PrViewOutcome::Pending,
            },
        }
    }

    fn reply_to_files_row(&mut self, file: Option<usize>) -> PrViewOutcome {
        let row = file
            .map(|i| self.open_file_rows(i).get(self.sel).cloned())
            .unwrap_or_else(|| self.selected_files_row());
        if let Some(thread) = row.as_ref().and_then(row_thread) {
            let label = format!(
                "{}:{}",
                thread.path,
                thread.line.map(|line| line.to_string()).unwrap_or_default()
            );
            self.open_composer(ComposerTarget::ThreadReply {
                thread_id: thread.id.clone(),
                label,
            });
        } else {
            self.status = Some("select a review thread row first".into());
        }
        PrViewOutcome::Pending
    }

    fn selected_files_row(&self) -> Option<ReviewRow> {
        match self.open_file {
            Some(file) => self.open_file_rows(file).get(self.sel).cloned(),
            None => {
                let file_count = self.diff.as_ref().map_or(0, |diff| diff.files.len());
                (self.sel >= file_count)
                    .then(|| {
                        self.files_feedback_rows()
                            .get(self.sel - file_count)
                            .cloned()
                    })
                    .flatten()
            }
        }
    }

    fn open_composer(&mut self, target: ComposerTarget) {
        self.composer = Some(Composer {
            target,
            field: TextArea::default(),
        });
        self.status = None;
    }

    pub(crate) fn start_comment(&mut self) {
        self.open_composer(ComposerTarget::PrComment);
    }

    pub fn handle_paste(&mut self, s: &str) {
        if let Some(c) = self.composer.as_mut() {
            c.field.insert_str(s);
        }
    }

    fn composer_key(&mut self, key: &KeyCode, mods: Modifiers) -> PrViewOutcome {
        let ctrl = mods.contains(Modifiers::CTRL);
        // Submit: Ctrl-D / Ctrl-S.
        if ctrl && matches!(key, KeyCode::Char('d' | 'D' | 's' | 'S')) {
            return self.submit_composer();
        }
        if ctrl && matches!(key, KeyCode::Char('c' | 'C')) {
            self.composer = None;
            return PrViewOutcome::Pending;
        }
        match key {
            KeyCode::Escape => {
                self.composer = None;
                PrViewOutcome::Pending
            }
            KeyCode::Enter => {
                if let Some(c) = self.composer.as_mut() {
                    c.field.insert_char('\n');
                }
                PrViewOutcome::Pending
            }
            KeyCode::Backspace => {
                if let Some(c) = self.composer.as_mut() {
                    c.field.backspace();
                }
                PrViewOutcome::Pending
            }
            KeyCode::Char(ch) if !ctrl && !mods.contains(Modifiers::ALT) => {
                if let Some(c) = self.composer.as_mut() {
                    c.field.insert_char(*ch);
                }
                PrViewOutcome::Pending
            }
            _ => PrViewOutcome::Pending,
        }
    }

    fn submit_composer(&mut self) -> PrViewOutcome {
        let Some(comp) = self.composer.take() else {
            return PrViewOutcome::Pending;
        };
        if comp.field.is_blank() {
            self.status = Some("empty — nothing sent".into());
            return PrViewOutcome::Pending;
        }
        let body = comp.field.as_str().to_string();
        let action = match comp.target {
            ComposerTarget::PrComment => PrViewAction::Comment { body },
            ComposerTarget::Review(state) => PrViewAction::Review {
                state,
                body,
                number: self.number,
                expected_head: self.head_sha.clone(),
            },
            ComposerTarget::ThreadReply { thread_id, .. } => {
                PrViewAction::Reply { thread_id, body }
            }
            ComposerTarget::LineComment { path, line } => PrViewAction::LineComment {
                owner: self.owner.clone(),
                repo: self.repo.clone(),
                number: self.number,
                commit_id: self.head_sha.clone(),
                path,
                line,
                body,
            },
        };
        PrViewOutcome::Act(action)
    }

    // --- rendering ---------------------------------------------------------

    pub fn render(&self, surface: &mut Surface, screen: Rect) {
        let cols = screen.cols.saturating_sub(8).max(24);
        let rows = screen.rows.saturating_sub(4).max(10);
        let draft = if self.is_draft { " · draft" } else { "" };
        let spec = LayerSpec {
            title: format!("PR #{} · {}{}", self.number, self.title, draft),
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
        // Tab bar (row 0).
        crate::seg::draw_line(surface, inner.x, inner.y, inner.cols, &self.tab_bar(), pad);
        // Footer (last row).
        let footer_y = inner.y + inner.rows.saturating_sub(1);
        crate::seg::draw_line(surface, inner.x, footer_y, inner.cols, &self.footer(), pad);

        // Body region between the tab bar and footer.
        let body_top = inner.y + 1;
        let body_rows = inner.rows.saturating_sub(2);
        if body_rows == 0 {
            return;
        }

        // Composer, when open, takes the bottom half of the body.
        let (list_rows, comp_rows) = match &self.composer {
            Some(_) => {
                let c = (body_rows / 2)
                    .clamp(4, 12)
                    .min(body_rows.saturating_sub(1));
                (body_rows - c, c)
            }
            None => (body_rows, 0),
        };

        let body = self.body_lines(inner.cols);
        let sel_line = body.iter().position(|(_, s)| *s).unwrap_or(0);
        let scroll = self.clamp_scroll(sel_line, body.len(), list_rows);
        for row in 0..list_rows {
            let y = body_top + row;
            match body.get(scroll + row) {
                Some((line, selected)) => {
                    let bg = if *selected { Tok::SelAccent } else { pad };
                    crate::seg::draw_line(surface, inner.x, y, inner.cols, line, bg);
                }
                None => crate::seg::draw_line(surface, inner.x, y, inner.cols, &Line::Blank, pad),
            }
        }
        if let Some(comp) = &self.composer {
            let rect = Rect {
                x: inner.x,
                y: body_top + list_rows,
                cols: inner.cols,
                rows: comp_rows,
            };
            self.render_composer(surface, rect, comp);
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

    fn tab_bar(&self) -> Line {
        let mut segs: Vec<Seg> = Vec::new();
        for (i, t) in PrTab::ALL.iter().enumerate() {
            if i > 0 {
                segs.push(seg(Tok::Slot(S::Ghost3), "  "));
            }
            let label = format!(" {} ", t.label());
            if *t == self.tab {
                segs.push(Seg::chip(Tok::Slot(S::Accent), label));
            } else {
                segs.push(seg(Tok::Slot(S::Dim), label));
            }
        }
        Line::segs(segs)
    }

    fn footer(&self) -> Line {
        if let Some(c) = &self.composer {
            return Line::segs(vec![
                seg(Tok::Slot(S::Accent), c.target.heading()),
                seg(
                    Tok::Slot(S::Dim),
                    "   Ctrl-D send · Enter newline · Esc cancel",
                ),
            ]);
        }
        if let Some(s) = &self.status {
            return Line::segs(vec![seg(Tok::Slot(S::Accent), s.clone())]);
        }
        let glyphs = crate::caps::active_glyphs();
        let movement = format!("{}{} move", glyphs.arrow_up, glyphs.arrow_down);
        let actions: &[&str] = match self.tab {
            PrTab::Overview => &[
                "M merge",
                "A approve",
                "R request-changes",
                "C review",
                "c comment",
                "o browser",
                "e IDE",
            ],
            PrTab::Checks => &["Enter open", "r re-run failed", "c comment", "e IDE"],
            PrTab::Conversation => &[
                "n/N thread",
                "Enter jump",
                "r reply",
                "p/P pass",
                "v resolved",
                "e IDE",
            ],
            PrTab::Files => &[
                "n/N thread",
                "Enter jump",
                "p/P pass",
                "v resolved",
                "c comment line",
                "e IDE",
            ],
        };
        let separator = format!(" {} ", glyphs.middot);
        let hint = if self.tab == PrTab::Overview {
            actions.join(&separator)
        } else {
            std::iter::once(movement.as_str())
                .chain(actions.iter().copied())
                .collect::<Vec<_>>()
                .join(&separator)
        };
        Line::segs(vec![
            seg(
                Tok::Slot(S::Faint),
                format!("Tab switch {} ", glyphs.middot),
            ),
            seg(Tok::Slot(S::Dim), hint),
        ])
    }

    fn body_lines(&self, cols: usize) -> Vec<(Line, bool)> {
        match self.tab {
            PrTab::Overview => self.overview_lines(),
            PrTab::Checks => self.checks_body(),
            PrTab::Conversation => self.conversation_body(cols),
            PrTab::Files => self.files_body(cols),
        }
    }

    fn overview_lines(&self) -> Vec<(Line, bool)> {
        let t = Tok::Slot(S::Text);
        let d = Tok::Slot(S::Dim);
        let kv = |k: &str, v: String| {
            (
                Line::segs(vec![seg(d, format!("{k:<10}")), seg(t, v)]),
                false,
            )
        };
        let (pass, fail, pend) = self.check_counts();
        let review = self.review_decision.clone().unwrap_or_else(|| "—".into());
        vec![
            (Line::Blank, false),
            kv(
                "state",
                format!(
                    "{}{}",
                    self.state,
                    if self.is_draft { " (draft)" } else { "" }
                ),
            ),
            kv(
                "branch",
                format!("{} → {}", self.branch_or_head(), self.base),
            ),
            kv("review", review),
            kv(
                "mergeable",
                format!("{} · {}", self.mergeable, self.merge_state),
            ),
            kv(
                "checks",
                format!("{pass} ok · {fail} failed · {pend} pending"),
            ),
            (Line::Blank, false),
            (
                Line::segs(vec![seg(
                    d,
                    if self.loading() {
                        "loading conversation + diff…"
                    } else {
                        "Tab → Checks · Conversation · Files"
                    },
                )]),
                false,
            ),
        ]
    }

    fn branch_or_head(&self) -> String {
        if self.branch.is_empty() {
            "HEAD".into()
        } else {
            self.branch.clone()
        }
    }

    fn check_counts(&self) -> (usize, usize, usize) {
        let mut pass = 0;
        let mut fail = 0;
        let mut pend = 0;
        for c in &self.checks {
            match c.state {
                CheckState::Pass => pass += 1,
                CheckState::Fail => fail += 1,
                CheckState::Pending => pend += 1,
            }
        }
        (pass, fail, pend)
    }

    fn checks_body(&self) -> Vec<(Line, bool)> {
        let mut out = vec![(Line::Blank, false)];
        if self.checks.is_empty() {
            out.push((
                Line::segs(vec![seg(Tok::Slot(S::Dim), "No checks reported.")]),
                false,
            ));
            return out;
        }
        for (i, c) in self.checks.iter().enumerate() {
            let selected = i == self.sel;
            let (glyph, tone) = match c.state {
                CheckState::Pass => ("✓", Tok::Hue(thegn_core::theme::Hue::Green)),
                CheckState::Fail => ("✗", Tok::Hue(thegn_core::theme::Hue::Red)),
                CheckState::Pending => ("•", Tok::Hue(thegn_core::theme::Hue::Amber)),
            };
            let marker = if selected { "❯ " } else { "  " };
            let dur = c.duration_secs.map(|s| format!("{s}s")).unwrap_or_default();
            out.push((
                Line::split(
                    vec![
                        seg(Tok::Slot(S::Faint), marker),
                        seg(tone, format!("{glyph} ")),
                        seg(Tok::Slot(S::Text), c.name.clone()),
                    ],
                    vec![seg(Tok::Slot(S::Dim), dur)],
                ),
                selected,
            ));
        }
        out
    }

    fn conversation_body(&self, cols: usize) -> Vec<(Line, bool)> {
        let mut out = vec![(Line::Blank, false)];
        let Some(conv) = &self.conversation else {
            out.push((
                Line::segs(vec![seg(Tok::Slot(S::Dim), "Loading conversation…")]),
                false,
            ));
            return out;
        };
        let rows = self.conv_rows();
        if rows.is_empty() {
            out.push((
                Line::segs(vec![seg(Tok::Slot(S::Dim), "No comments yet.")]),
                false,
            ));
            return out;
        }
        for (ri, row) in rows.iter().enumerate() {
            let selected = ri == self.sel;
            match row {
                ConvRow::Comment(i) => {
                    let c = &conv.comments[*i];
                    self.push_comment_block(&mut out, &c.author, &c.body, "💬", selected, cols);
                }
                ConvRow::Review(i) => {
                    let r = &conv.reviews[*i];
                    let (glyph, tone) = review_state_marker(&r.state);
                    out.push((
                        Line::segs(vec![
                            seg(Tok::Slot(S::Faint), sel_marker(selected)),
                            seg(tone, format!("{} ", glyph)),
                            seg(Tok::Slot(S::Text), r.author.clone()).bold(),
                            seg(tone, format!("  {}", r.state)),
                        ]),
                        selected,
                    ));
                    self.push_body_lines(&mut out, &r.body, cols);
                }
                ConvRow::Thread(i) => {
                    let t = &conv.threads[*i];
                    let head = format!(
                        "{}:{}{}",
                        t.path,
                        t.line.map(|l| l.to_string()).unwrap_or_default(),
                        if t.resolved { " (resolved)" } else { "" }
                    );
                    out.push((
                        Line::segs(vec![
                            seg(Tok::Slot(S::Faint), sel_marker(selected)),
                            seg(Tok::Hue(thegn_core::theme::Hue::Blue), "▚ "),
                            seg(Tok::Slot(S::Dim), head),
                        ]),
                        selected,
                    ));
                    for c in &t.comments {
                        self.push_comment_block(&mut out, &c.author, &c.body, "  ↳", false, cols);
                    }
                }
            }
            out.push((Line::Blank, false));
        }
        out
    }

    fn push_comment_block(
        &self,
        out: &mut Vec<(Line, bool)>,
        author: &str,
        body: &str,
        glyph: &str,
        selected: bool,
        cols: usize,
    ) {
        out.push((
            Line::segs(vec![
                seg(Tok::Slot(S::Faint), sel_marker(selected)),
                seg(Tok::Slot(S::Accent), format!("{glyph} ")),
                seg(Tok::Slot(S::Text), author.to_string()).bold(),
            ]),
            selected,
        ));
        self.push_body_lines(out, body, cols);
    }

    /// Wrap + push a comment body as dim indented lines.
    fn push_body_lines(&self, out: &mut Vec<(Line, bool)>, body: &str, cols: usize) {
        push_wrapped_body_lines(out, body, cols);
    }

    fn files_body(&self, cols: usize) -> Vec<(Line, bool)> {
        let mut out = vec![(Line::Blank, false)];
        let Some(diff) = &self.diff else {
            out.push((
                Line::segs(vec![seg(Tok::Slot(S::Dim), "Loading diff…")]),
                false,
            ));
            return out;
        };
        if diff.files.is_empty() {
            out.push((
                Line::segs(vec![seg(Tok::Slot(S::Dim), "No file changes.")]),
                false,
            ));
        } else {
            match self.open_file {
                None => {
                    let review = self.anchored_review();
                    for (i, f) in diff.files.iter().enumerate() {
                        let selected = i == self.sel;
                        let stats = if f.is_submodule {
                            vec![seg(
                                Tok::Slot(S::Dim),
                                format!("{} pointer", crate::caps::active_glyphs().submodule),
                            )]
                        } else {
                            let (adds, dels) = file_stat(f);
                            let unresolved = review
                                .as_ref()
                                .and_then(|r| r.files.get(i))
                                .map(|r| {
                                    r.threads.iter().filter(|t| !t.thread.resolved).count()
                                        + r.outdated.iter().filter(|t| !t.resolved).count()
                                })
                                .unwrap_or(0);
                            let mut stats = vec![
                                seg(Tok::Hue(thegn_core::theme::Hue::Green), format!("+{adds} ")),
                                seg(Tok::Hue(thegn_core::theme::Hue::Red), format!("-{dels}")),
                            ];
                            if unresolved > 0 {
                                stats.push(seg(
                                    Tok::Slot(S::Accent),
                                    format!(
                                        " {} {unresolved} unresolved",
                                        crate::caps::active_glyphs().middot
                                    ),
                                ));
                            }
                            stats
                        };
                        out.push((
                            Line::split(
                                vec![
                                    seg(Tok::Slot(S::Faint), sel_marker(selected)),
                                    seg(Tok::Slot(S::Text), f.path.clone()),
                                ],
                                stats,
                            ),
                            selected,
                        ));
                    }
                }
                Some(fi) => {
                    if let Some(f) = diff.files.get(fi) {
                        out.push((
                            Line::segs(vec![seg(Tok::Slot(S::Text), f.path.clone()).bold()]),
                            false,
                        ));
                        if f.is_submodule {
                            let selected = self.sel == 0;
                            out.push((submodule_line(f, selected, cols), selected));
                        } else {
                            for (ri, row) in self.open_file_rows(fi).into_iter().enumerate() {
                                let selected = ri == self.sel;
                                out.extend(render_review_row(&row, selected, cols));
                            }
                        }
                    }
                }
            }
        }
        if self.open_file.is_none() {
            for (i, row) in self.files_feedback_rows().into_iter().enumerate() {
                let selected = self
                    .diff
                    .as_ref()
                    .is_some_and(|diff| diff.files.len() + i == self.sel);
                out.extend(render_review_row(&row, selected, cols));
            }
        }
        out
    }

    fn render_composer(&self, surface: &mut Surface, rect: Rect, comp: &Composer) {
        if rect.rows == 0 {
            return;
        }
        let bg = Tok::Slot(S::Bg1);
        // Header rule.
        crate::seg::draw_line(
            surface,
            rect.x,
            rect.y,
            rect.cols,
            &Line::segs(vec![
                seg(Tok::Slot(S::Accent), "▐ "),
                seg(Tok::Slot(S::Text), comp.target.heading()).bold(),
            ]),
            bg,
        );
        // Body: the text field, split into lines, cursor bar on the last. The
        // bar is its own seg rather than a char pushed onto the string so it
        // can claim the real terminal cursor (see `crate::caret`).
        let inner_w = rect.cols.saturating_sub(2);
        let window = composer_window(comp.field.as_str(), rect.rows - 1, inner_w);
        for row in 1..rect.rows {
            let y = rect.y + row;
            let line = match window.get(row - 1) {
                Some((s, true)) => Line::segs(vec![
                    sp(1),
                    seg(Tok::Slot(S::Text), s.clone()),
                    crate::seg::caret(),
                ]),
                Some((s, false)) => Line::segs(vec![sp(1), seg(Tok::Slot(S::Text), s.clone())]),
                None => Line::Blank,
            };
            crate::seg::draw_line(surface, rect.x, y, rect.cols, &line, bg);
        }
    }
}

pub(crate) fn pr_view_write_refusal(view: &PrView) -> Option<&'static str> {
    (view.target != thegn_core::forge::PrRef::Current)
        .then_some("read-only: open the PR's worktree (w) to act")
}

/// Why the view must not run `action`, if anything. Adds a head guard on top of
/// `pr_view_write_refusal`: Approve, Review and LineComment pin the displayed
/// PR head (`expected_head` / `commit_id`), and no fetch fills `head_sha` for a
/// view that opened without it, so an empty head is refused rather than sent.
pub(crate) fn pr_view_action_refusal(view: &PrView, action: &PrViewAction) -> Option<&'static str> {
    if matches!(action, PrViewAction::OpenUrl(_)) {
        return None;
    }
    if let Some(message) = pr_view_write_refusal(view) {
        return Some(message);
    }
    let head = match action {
        PrViewAction::Approve { expected_head, .. }
        | PrViewAction::Review { expected_head, .. } => expected_head,
        PrViewAction::LineComment { commit_id, .. } => commit_id,
        _ => return None,
    };
    head.trim()
        .is_empty()
        .then_some("PR head is still loading; refresh the panel and reopen the PR view")
}

// --- free helpers ----------------------------------------------------------

/// The composer body rows to paint in `visible` rows of `width` cells: the
/// tail of the text, so the caret line (flagged `true`) is always on screen.
/// The caret line keeps its end (where typing happens) and reserves one cell
/// for the caret; earlier lines keep their start.
fn composer_window(text: &str, visible: usize, width: usize) -> Vec<(String, bool)> {
    if visible == 0 {
        return Vec::new();
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let start = lines.len().saturating_sub(visible);
    let last = lines.len() - 1;
    lines
        .iter()
        .enumerate()
        .skip(start)
        .map(|(i, s)| {
            if i == last {
                (trunc_head(s, width.saturating_sub(1)), true)
            } else {
                (trunc(s, width), false)
            }
        })
        .collect()
}

/// Keep the END of `s` within `max` terminal cells, with a leading ellipsis
/// when cut. Grapheme clusters and display width match `seg::draw_line`.
fn trunc_head(s: &str, max: usize) -> String {
    let width = |text: &str| {
        Graphemes::new(text)
            .map(|grapheme| UnicodeWidthStr::width(grapheme))
            .sum::<usize>()
    };
    if width(s) <= max {
        return s.to_string();
    }
    let ellipsis = crate::caps::active_glyphs().ellipsis;
    let ellipsis_width = width(ellipsis);
    if max <= ellipsis_width {
        return crate::seg::take_cols(ellipsis, max).to_string();
    }
    let suffix_budget = max - ellipsis_width;
    let mut start = s.len();
    let mut used = 0;
    let graphemes: Vec<&str> = Graphemes::new(s).collect();
    for grapheme in graphemes.into_iter().rev() {
        let grapheme_width = width(grapheme);
        if used + grapheme_width > suffix_budget {
            break;
        }
        used += grapheme_width;
        start -= grapheme.len();
    }
    format!("{ellipsis}{}", &s[start..])
}

fn submodule_diff(f: &DiffFile) -> thegn_core::submodule::SubmoduleDiff {
    let mut old_sha = String::new();
    let mut new_sha = String::new();
    for line in f.hunks.iter().flat_map(|h| &h.lines) {
        let Some(sha) = line.text.strip_prefix("Subproject commit ") else {
            continue;
        };
        match line.kind {
            DiffLineKind::Del => old_sha = sha.trim().to_string(),
            DiffLineKind::Add => new_sha = sha.trim().to_string(),
            DiffLineKind::Context => {}
        }
    }
    let kind = if old_sha.is_empty() {
        thegn_core::submodule::SubmoduleDiffKind::Added
    } else if new_sha.is_empty() {
        thegn_core::submodule::SubmoduleDiffKind::Deleted
    } else {
        thegn_core::submodule::SubmoduleDiffKind::Changed
    };
    thegn_core::submodule::SubmoduleDiff {
        path: f.path.clone(),
        old_sha,
        new_sha,
        kind,
    }
}

pub(crate) fn submodule_line(f: &DiffFile, selected: bool, cols: usize) -> Line {
    let diff = submodule_diff(f);
    let text = thegn_core::submodule::SubmoduleRowPolicy::format_pointer(
        crate::caps::active_glyphs().submodule,
        crate::caps::active_glyphs().arrow_right,
        &diff,
        None,
        None,
    );
    Line::segs(vec![
        seg(Tok::Slot(S::Faint), sel_marker(selected)),
        seg(Tok::Slot(S::Text), trunc(&text, cols)),
    ])
}

fn pr_ide_outcome_for_row(row: &ReviewRow, file_path: Option<&str>) -> PrViewOutcome {
    match row {
        ReviewRow::Diff(line) => PrViewOutcome::OpenInIde {
            path: file_path.map(str::to_string),
            line: line.new_lineno.and_then(|line| usize::try_from(line).ok()),
            note: line
                .new_lineno
                .is_none()
                .then(|| "Deleted line has no new-side location; opening the file".into()),
        },
        ReviewRow::Thread(thread) => PrViewOutcome::OpenInIde {
            path: (!thread.path.is_empty()).then(|| thread.path.clone()),
            line: thread.line.and_then(|line| usize::try_from(line).ok()),
            note: None,
        },
        ReviewRow::Outdated(thread) => PrViewOutcome::OpenInIde {
            path: (!thread.path.is_empty()).then(|| thread.path.clone()),
            line: None,
            note: Some(
                "Outdated review thread has no exact new-side line; opening its file".into(),
            ),
        },
        ReviewRow::General(_) => PrViewOutcome::OpenInIde {
            path: None,
            line: None,
            note: Some("Review item has no file anchor; opening the worktree".into()),
        },
        ReviewRow::Hunk(_) => PrViewOutcome::OpenInIde {
            path: file_path.map(str::to_string),
            line: None,
            note: Some("Hunk header has no exact new-side line; opening the file".into()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review_rows::wrap;
    use thegn_core::forge::model::{DiffFile, DiffLine, DiffLineKind, PrComment, ReviewThread};
    use thegn_core::review::PrReviewSnapshot;

    fn sample() -> PrView {
        let pr = PrSummary {
            number: 42,
            title: "Add thing".into(),
            state: "OPEN".into(),
            url: "https://github.com/acme/widget/pull/42".into(),
            is_draft: false,
            review_decision: Some("APPROVED".into()),
        };
        let checks = vec![
            CheckLine {
                name: "build".into(),
                state: CheckState::Pass,
                duration_secs: Some(12),
                details_url: Some("https://ci/build".into()),
            },
            CheckLine {
                name: "test".into(),
                state: CheckState::Fail,
                duration_secs: Some(30),
                details_url: None,
            },
        ];
        PrView::open(&pr, &checks, "main", "deadbeef", "MERGEABLE", "CLEAN")
    }

    #[test]
    fn open_derives_owner_repo_and_sha() {
        let v = sample();
        assert_eq!(v.owner, "acme");
        assert_eq!(v.repo, "widget");
        assert_eq!(v.head_sha, "deadbeef");
        assert_eq!(v.tab, PrTab::Overview);
    }

    #[test]
    fn by_number_view_refuses_writes() {
        assert_eq!(
            pr_view_write_refusal(&PrView::for_number(
                "acme".into(),
                "widget".into(),
                42,
                "https://github.com/acme/widget/pull/42".into()
            )),
            Some("read-only: open the PR's worktree (w) to act")
        );
        assert_eq!(pr_view_write_refusal(&sample()), None);
    }

    #[test]
    fn partial_refresh_drops_the_stale_review_snapshot() {
        let mut v = sample();
        let old = PrConversation::default();
        v.apply_data(PrViewData {
            generation: 1,
            conversation: Some(old.clone()),
            diff: Some(PrDiff::default()),
            review: Some(PrReviewSnapshot {
                conversation: old,
                ..PrReviewSnapshot::default()
            }),
            review_status: None,
        });
        assert!(v.review.is_some());

        // A total failure changes nothing shown, so the snapshot still matches.
        v.apply_data(PrViewData {
            generation: 2,
            conversation: None,
            diff: None,
            review: None,
            review_status: Some("PR review unavailable or unsupported".into()),
        });
        assert!(v.review.is_some());

        // Conversation refetched (with a new thread), diff failed, no cache.
        let fresh = PrConversation {
            threads: vec![ReviewThread {
                id: "new-thread".into(),
                ..ReviewThread::default()
            }],
            ..PrConversation::default()
        };
        v.apply_data(PrViewData {
            generation: 3,
            conversation: Some(fresh),
            diff: None,
            review: None,
            review_status: Some("PR review unavailable or unsupported".into()),
        });
        assert_eq!(v.conversation.as_ref().unwrap().threads.len(), 1);
        assert!(
            v.review.is_none(),
            "a snapshot missing the new thread must not stay available for handoff"
        );
    }

    #[test]
    fn head_pinned_writes_refuse_an_empty_head() {
        let mut v = PrView::for_number(
            "acme".into(),
            "widget".into(),
            42,
            "https://github.com/acme/widget/pull/42".into(),
        );
        assert_eq!(v.head_sha, "");
        let approve = PrViewAction::Approve {
            number: 42,
            expected_head: v.head_sha.clone(),
        };
        assert_eq!(
            pr_view_action_refusal(&v, &approve),
            Some("read-only: open the PR's worktree (w) to act")
        );
        // Even if a by-number (or not-yet-hydrated) view becomes writable, an
        // empty head must not be sent as expected_head / commit_id.
        v.target = thegn_core::forge::PrRef::Current;
        let head_msg = Some("PR head is still loading; refresh the panel and reopen the PR view");
        assert_eq!(pr_view_action_refusal(&v, &approve), head_msg);
        let review = PrViewAction::Review {
            state: ReviewState::Comment,
            body: "x".into(),
            number: 42,
            expected_head: String::new(),
        };
        assert_eq!(pr_view_action_refusal(&v, &review), head_msg);
        let line = PrViewAction::LineComment {
            owner: "acme".into(),
            repo: "widget".into(),
            number: 42,
            commit_id: String::new(),
            path: "a".into(),
            line: 1,
            body: "x".into(),
        };
        assert_eq!(pr_view_action_refusal(&v, &line), head_msg);
        let comment = PrViewAction::Comment { body: "x".into() };
        assert_eq!(pr_view_action_refusal(&v, &comment), None);
        assert_eq!(
            pr_view_action_refusal(
                &sample(),
                &PrViewAction::Approve {
                    number: 42,
                    expected_head: "deadbeef".into(),
                }
            ),
            None
        );
        assert_eq!(
            pr_view_action_refusal(
                &PrView::for_number("acme".into(), "widget".into(), 42, String::new()),
                &PrViewAction::OpenUrl("u".into())
            ),
            None
        );
    }

    #[test]
    fn dispatch_refuses_inline_comment_with_empty_head_before_running_action() {
        let mut view = sample();
        view.head_sha.clear();
        view.composer = Some(Composer {
            target: ComposerTarget::LineComment {
                path: "src/lib.rs".into(),
                line: 4,
            },
            field: TextArea::default(),
        });
        view.composer.as_mut().unwrap().field.insert_str("comment");
        let mut view = Some(view);
        let mut session = crate::session::Session::default();
        let (pane_tx, _pane_rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(pane_tx);
        let mut focus = crate::focus::FocusState::default();
        let cfg = thegn_core::config::Config::default();
        let (refresh_tx, _refresh_rx) = tokio::sync::mpsc::unbounded_channel();
        let (waker, _waker_fixture) = crate::platform::sound_process::test_support::test_waker();
        let mut model = crate::chrome::FrameModel::default();
        let mut active_menu = None;
        let (ide_tx, _ide_rx) = tokio::sync::mpsc::unbounded_channel();

        crate::actions::dispatch_pr_view_key(
            &mut view,
            &termwiz::input::KeyCode::Char('d'),
            termwiz::input::Modifiers::CTRL,
            &mut session,
            &mut panes,
            &mut focus,
            &cfg,
            &refresh_tx,
            &waker,
            &mut model,
            &mut active_menu,
            &ide_tx,
        );

        assert_eq!(
            model.status,
            "PR head is still loading; refresh the panel and reopen the PR view"
        );
        assert!(view.as_ref().unwrap().composer.is_none());

        let mut view = Some(sample());
        let mut model = crate::chrome::FrameModel::default();
        crate::actions::dispatch_pr_view_key(
            &mut view,
            &termwiz::input::KeyCode::Char('P'),
            termwiz::input::Modifiers::NONE,
            &mut session,
            &mut panes,
            &mut focus,
            &cfg,
            &refresh_tx,
            &waker,
            &mut model,
            &mut active_menu,
            &ide_tx,
        );
        assert!(active_menu.is_none());
        assert_eq!(
            view.as_ref().unwrap().status.as_deref(),
            Some("review feedback is still loading")
        );
    }

    #[test]
    fn successful_refresh_clears_an_earlier_review_fetch_notice() {
        let mut v = sample();
        v.apply_data(PrViewData {
            generation: 1,
            conversation: None,
            diff: None,
            review: None,
            review_status: Some("PR review unavailable or unsupported".into()),
        });
        assert!(v.status.is_some());

        v.apply_data(PrViewData {
            generation: 2,
            conversation: Some(PrConversation::default()),
            diff: Some(PrDiff::default()),
            review: None,
            review_status: None,
        });
        assert_eq!(v.status, None);
        assert!(!v.loading());
    }

    #[test]
    fn tab_cycles_and_resets_selection() {
        let mut v = sample();
        v.sel = 1;
        assert_eq!(
            v.handle_key(&KeyCode::Tab, Modifiers::NONE),
            PrViewOutcome::Pending
        );
        assert_eq!(v.tab, PrTab::Checks);
        assert_eq!(v.sel, 0);
        // Digit jump.
        v.handle_key(&KeyCode::Char('4'), Modifiers::NONE);
        assert_eq!(v.tab, PrTab::Files);
    }

    #[test]
    fn ide_handoff_uses_the_existing_anchored_review_line() {
        let mut view = sample();
        let diff = PrDiff {
            files: vec![DiffFile {
                path: "src/lib.rs".into(),
                old_path: None,
                is_submodule: false,
                hunks: vec![thegn_core::forge::model::DiffHunk {
                    header: "@@ -1 +12 @@".into(),
                    lines: vec![DiffLine {
                        kind: DiffLineKind::Add,
                        text: "new".into(),
                        old_lineno: None,
                        new_lineno: Some(12),
                    }],
                }],
            }],
        };
        let thread = ReviewThread {
            id: "thread-1".into(),
            path: "src/lib.rs".into(),
            line: Some(12),
            ..ReviewThread::default()
        };
        let conversation = PrConversation {
            threads: vec![thread],
            ..PrConversation::default()
        };
        view.apply_data(PrViewData {
            generation: 1,
            conversation: Some(conversation.clone()),
            diff: Some(diff.clone()),
            review: Some(PrReviewSnapshot {
                diff,
                conversation,
                ..PrReviewSnapshot::default()
            }),
            review_status: None,
        });
        view.switch_tab(PrTab::Conversation);
        assert_eq!(
            view.handle_key(&KeyCode::Char('e'), Modifiers::NONE),
            PrViewOutcome::OpenInIde {
                path: Some("src/lib.rs".into()),
                line: Some(12),
                note: None,
            }
        );
    }

    #[test]
    fn checks_navigation_and_open_url() {
        let mut v = sample();
        v.switch_tab(PrTab::Checks);
        // Move down to the second check (has no url → Pending).
        v.handle_key(&KeyCode::Char('j'), Modifiers::NONE);
        assert_eq!(v.sel, 1);
        assert_eq!(
            v.handle_key(&KeyCode::Enter, Modifiers::NONE),
            PrViewOutcome::Pending
        );
        // First check has a url → OpenUrl.
        v.handle_key(&KeyCode::Char('k'), Modifiers::NONE);
        assert_eq!(
            v.handle_key(&KeyCode::Enter, Modifiers::NONE),
            PrViewOutcome::Act(PrViewAction::OpenUrl("https://ci/build".into()))
        );
        // 'r' re-runs.
        assert_eq!(
            v.handle_key(&KeyCode::Char('r'), Modifiers::NONE),
            PrViewOutcome::Act(PrViewAction::Rerun)
        );
    }

    #[test]
    fn global_actions_and_composer_flow() {
        let mut v = sample();
        // Merge requires a method choice; approve remains immediate.
        assert_eq!(
            v.handle_key(&KeyCode::Char('M'), Modifiers::NONE),
            PrViewOutcome::ConfirmMerge
        );
        assert_eq!(
            v.handle_key(&KeyCode::Char('A'), Modifiers::NONE),
            PrViewOutcome::Act(PrViewAction::Approve {
                number: 42,
                expected_head: "deadbeef".into(),
            })
        );
        // 'c' opens a comment composer; typing then Ctrl-D submits.
        v.handle_key(&KeyCode::Char('c'), Modifiers::NONE);
        assert!(v.composer.is_some());
        for ch in "hi".chars() {
            v.handle_key(&KeyCode::Char(ch), Modifiers::NONE);
        }
        let out = v.handle_key(&KeyCode::Char('d'), Modifiers::CTRL);
        assert_eq!(
            out,
            PrViewOutcome::Act(PrViewAction::Comment { body: "hi".into() })
        );
        assert!(v.composer.is_none());
    }

    #[test]
    fn review_composer_carries_number_and_head() {
        let mut v = sample();
        v.handle_key(&KeyCode::Char('R'), Modifiers::NONE);
        for ch in "no".chars() {
            v.handle_key(&KeyCode::Char(ch), Modifiers::NONE);
        }
        assert_eq!(
            v.handle_key(&KeyCode::Char('d'), Modifiers::CTRL),
            PrViewOutcome::Act(PrViewAction::Review {
                state: ReviewState::RequestChanges,
                body: "no".into(),
                number: 42,
                expected_head: "deadbeef".into(),
            })
        );
    }

    #[test]
    fn empty_composer_submits_nothing() {
        let mut v = sample();
        v.handle_key(&KeyCode::Char('c'), Modifiers::NONE);
        let out = v.handle_key(&KeyCode::Char('d'), Modifiers::CTRL);
        assert_eq!(out, PrViewOutcome::Pending);
        assert!(v.status.is_some());
    }

    #[test]
    fn files_expand_and_line_comment() {
        let mut v = sample();
        v.diff = Some(PrDiff {
            files: vec![DiffFile {
                path: "src/x.rs".into(),
                old_path: Some("src/x.rs".into()),
                is_submodule: false,
                hunks: vec![thegn_core::forge::model::DiffHunk {
                    header: "@@ -1,2 +1,3 @@".into(),
                    lines: vec![
                        DiffLine {
                            kind: DiffLineKind::Context,
                            text: "ctx".into(),
                            old_lineno: Some(1),
                            new_lineno: Some(1),
                        },
                        DiffLine {
                            kind: DiffLineKind::Add,
                            text: "added".into(),
                            old_lineno: None,
                            new_lineno: Some(2),
                        },
                    ],
                }],
            }],
        });
        v.switch_tab(PrTab::Files);
        // Expand the file.
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        assert_eq!(v.open_file, Some(0));
        // Skip the hunk header, then select the added line and comment on it.
        v.handle_key(&KeyCode::Char('j'), Modifiers::NONE);
        v.handle_key(&KeyCode::Char('j'), Modifiers::NONE);
        v.handle_key(&KeyCode::Char('c'), Modifiers::NONE);
        assert!(matches!(
            v.composer.as_ref().map(|c| &c.target),
            Some(ComposerTarget::LineComment { line: 2, .. })
        ));
        // Type + submit → a fully-specified line comment.
        for ch in "nit".chars() {
            v.handle_key(&KeyCode::Char(ch), Modifiers::NONE);
        }
        let out = v.handle_key(&KeyCode::Char('d'), Modifiers::CTRL);
        assert_eq!(
            out,
            PrViewOutcome::Act(PrViewAction::LineComment {
                owner: "acme".into(),
                repo: "widget".into(),
                number: 42,
                commit_id: "deadbeef".into(),
                path: "src/x.rs".into(),
                line: 2,
                body: "nit".into(),
            })
        );
        // Esc from the file list closes the view; Esc in a file collapses first.
        v.switch_tab(PrTab::Files);
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        assert_eq!(
            v.handle_key(&KeyCode::Escape, Modifiers::NONE),
            PrViewOutcome::Pending
        );
        assert_eq!(v.open_file, None);
        assert_eq!(
            v.handle_key(&KeyCode::Escape, Modifiers::NONE),
            PrViewOutcome::Close
        );
    }

    #[test]
    fn outdated_files_row_is_selectable_for_handoff_and_reply() {
        let thread = ReviewThread {
            id: "outdated".into(),
            path: "src/old.rs".into(),
            line: Some(9),
            comments: vec![PrComment {
                author: "reviewer".into(),
                body: "please revisit".into(),
                ..PrComment::default()
            }],
            ..ReviewThread::default()
        };
        let diff = PrDiff {
            files: vec![DiffFile {
                path: "src/current.rs".into(),
                old_path: None,
                is_submodule: false,
                hunks: vec![],
            }],
        };
        let mut v = sample();
        v.diff = Some(diff.clone());
        v.review = Some(PrReviewSnapshot {
            diff,
            conversation: PrConversation {
                threads: vec![thread],
                ..PrConversation::default()
            },
            ..PrReviewSnapshot::default()
        });
        v.switch_tab(PrTab::Files);
        v.handle_key(&KeyCode::Char('j'), Modifiers::NONE);

        assert_eq!(v.row_count(), 2);
        assert_eq!(
            v.handle_key(&KeyCode::Enter, Modifiers::NONE),
            PrViewOutcome::Pending
        );
        assert_eq!(v.status.as_deref(), Some("no diff anchor"));
        assert_eq!(
            v.handle_key(&KeyCode::Char('p'), Modifiers::NONE),
            PrViewOutcome::Act(PrViewAction::Handoff(ReviewSelection::Selected(
                "outdated".into()
            )))
        );
        v.handle_key(&KeyCode::Char('r'), Modifiers::NONE);
        assert!(matches!(
            v.composer.as_ref().map(|composer| &composer.target),
            Some(ComposerTarget::ThreadReply { thread_id, .. }) if thread_id == "outdated"
        ));
    }

    #[test]
    fn conversation_enter_rejects_an_outdated_thread_in_the_same_file() {
        let thread = ReviewThread {
            id: "outdated".into(),
            path: "src/current.rs".into(),
            line: Some(99),
            comments: vec![PrComment {
                author: "reviewer".into(),
                body: "please revisit".into(),
                ..PrComment::default()
            }],
            ..ReviewThread::default()
        };
        let diff = PrDiff {
            files: vec![DiffFile {
                path: "src/current.rs".into(),
                old_path: None,
                is_submodule: false,
                hunks: vec![],
            }],
        };
        let conversation = PrConversation {
            threads: vec![thread],
            ..PrConversation::default()
        };
        let mut v = sample();
        v.diff = Some(diff.clone());
        v.conversation = Some(conversation.clone());
        v.review = Some(PrReviewSnapshot {
            diff,
            conversation,
            ..PrReviewSnapshot::default()
        });
        v.switch_tab(PrTab::Conversation);

        assert_eq!(
            v.handle_key(&KeyCode::Enter, Modifiers::NONE),
            PrViewOutcome::Pending
        );
        assert_eq!(v.tab, PrTab::Conversation);
        assert_eq!(v.open_file, None);
        assert_eq!(v.status.as_deref(), Some("no diff anchor"));
    }

    #[test]
    fn expanded_feedback_rows_share_scope_with_selection_and_rendering() {
        let threads = vec![
            ReviewThread {
                id: "outdated".into(),
                path: "src/current.rs".into(),
                line: Some(99),
                comments: vec![PrComment {
                    author: "reviewer".into(),
                    body: "outdated body".into(),
                    ..PrComment::default()
                }],
                ..ReviewThread::default()
            },
            ReviewThread {
                id: "general".into(),
                comments: vec![PrComment {
                    author: "reviewer".into(),
                    body: "general body".into(),
                    ..PrComment::default()
                }],
                ..ReviewThread::default()
            },
            ReviewThread {
                id: "other-file".into(),
                path: "src/other.rs".into(),
                line: Some(99),
                ..ReviewThread::default()
            },
        ];
        let diff = PrDiff {
            files: vec![
                DiffFile {
                    path: "src/current.rs".into(),
                    old_path: None,
                    is_submodule: false,
                    hunks: vec![],
                },
                DiffFile {
                    path: "src/other.rs".into(),
                    old_path: None,
                    is_submodule: false,
                    hunks: vec![],
                },
            ],
        };
        let mut v = sample();
        v.diff = Some(diff.clone());
        v.review = Some(PrReviewSnapshot {
            diff,
            conversation: PrConversation {
                threads,
                ..PrConversation::default()
            },
            ..PrReviewSnapshot::default()
        });
        v.switch_tab(PrTab::Files);
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);

        // The open file has its own outdated row and the general row, but not
        // the other file's outdated row. The renderer and cursor share this
        // exact two-row model.
        assert_eq!(v.row_count(), 2);
        let body = format!("{:?}", v.files_body(80));
        assert!(body.contains("outdated body"));
        assert!(body.contains("general body"));
        assert!(!body.contains("other-file"));

        assert_eq!(
            v.handle_key(&KeyCode::Char('p'), Modifiers::NONE),
            PrViewOutcome::Act(PrViewAction::Handoff(ReviewSelection::Selected(
                "outdated".into(),
            )))
        );
        v.handle_key(&KeyCode::Char('r'), Modifiers::NONE);
        assert!(matches!(
            v.composer.as_ref().map(|composer| &composer.target),
            Some(ComposerTarget::ThreadReply { thread_id, .. }) if thread_id == "outdated"
        ));
        v.composer = None;

        v.handle_key(&KeyCode::Char('j'), Modifiers::NONE);
        assert_eq!(
            v.handle_key(&KeyCode::Char('p'), Modifiers::NONE),
            PrViewOutcome::Act(PrViewAction::Handoff(ReviewSelection::Selected(
                "general".into(),
            )))
        );
        v.handle_key(&KeyCode::Char('r'), Modifiers::NONE);
        assert!(matches!(
            v.composer.as_ref().map(|composer| &composer.target),
            Some(ComposerTarget::ThreadReply { thread_id, .. }) if thread_id == "general"
        ));
        v.composer = None;
        assert_eq!(
            v.handle_key(&KeyCode::Enter, Modifiers::NONE),
            PrViewOutcome::Pending
        );
        assert_eq!(v.status.as_deref(), Some("no diff anchor"));
    }

    #[test]
    fn handoff_uses_the_cursor_thread_not_the_thread_navigation_cursor() {
        let mut v = sample();
        let threads = vec![
            ReviewThread {
                id: "first".into(),
                path: "src/lib.rs".into(),
                line: Some(1),
                comments: vec![PrComment {
                    author: "alice".into(),
                    body: "first".into(),
                    ..PrComment::default()
                }],
                ..ReviewThread::default()
            },
            ReviewThread {
                id: "second".into(),
                path: "src/lib.rs".into(),
                line: Some(2),
                comments: vec![PrComment {
                    author: "bob".into(),
                    body: "second".into(),
                    ..PrComment::default()
                }],
                ..ReviewThread::default()
            },
        ];
        v.apply_data(PrViewData {
            generation: 0,
            conversation: None,
            diff: None,
            review: Some(PrReviewSnapshot {
                conversation: PrConversation {
                    threads,
                    ..PrConversation::default()
                },
                diff: PrDiff {
                    files: vec![DiffFile {
                        path: "src/lib.rs".into(),
                        old_path: None,
                        is_submodule: false,
                        hunks: vec![thegn_core::forge::model::DiffHunk {
                            header: "@@ -1,2 +1,2 @@".into(),
                            lines: vec![
                                DiffLine {
                                    kind: DiffLineKind::Context,
                                    text: "one".into(),
                                    old_lineno: Some(1),
                                    new_lineno: Some(1),
                                },
                                DiffLine {
                                    kind: DiffLineKind::Context,
                                    text: "two".into(),
                                    old_lineno: Some(2),
                                    new_lineno: Some(2),
                                },
                            ],
                        }],
                    }],
                },
                ..PrReviewSnapshot::default()
            }),
            review_status: None,
        });
        v.switch_tab(PrTab::Conversation);
        v.handle_key(&KeyCode::Char('j'), Modifiers::NONE);

        assert_eq!(
            v.handle_key(&KeyCode::Char('p'), Modifiers::NONE),
            PrViewOutcome::Act(PrViewAction::Handoff(ReviewSelection::Selected(
                "second".into(),
            )))
        );
    }

    #[test]
    fn handoff_rejects_a_non_thread_row() {
        let mut v = sample();
        v.conversation = Some(PrConversation {
            comments: vec![PrComment {
                author: "alice".into(),
                body: "top-level".into(),
                ..PrComment::default()
            }],
            ..PrConversation::default()
        });
        v.switch_tab(PrTab::Conversation);

        assert_eq!(
            v.handle_key(&KeyCode::Char('p'), Modifiers::NONE),
            PrViewOutcome::Pending
        );
        assert_eq!(
            v.status.as_deref(),
            Some("select a review thread row first")
        );
    }

    #[test]
    fn files_projection_renders_every_comment_in_a_thread() {
        let thread = ReviewThread {
            id: "thread".into(),
            path: "src/lib.rs".into(),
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
                path: "src/lib.rs".into(),
                old_path: None,
                is_submodule: false,
                hunks: vec![thegn_core::forge::model::DiffHunk {
                    header: "@@ -1 +1 @@".into(),
                    lines: vec![DiffLine {
                        kind: DiffLineKind::Add,
                        text: "new".into(),
                        old_lineno: None,
                        new_lineno: Some(1),
                    }],
                }],
            }],
        };
        let mut v = sample();
        v.diff = Some(diff.clone());
        v.review = Some(PrReviewSnapshot {
            diff,
            conversation: PrConversation {
                threads: vec![thread],
                ..PrConversation::default()
            },
            ..PrReviewSnapshot::default()
        });
        v.switch_tab(PrTab::Files);
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);

        let rendered = format!("{:?}", v.files_body(80));
        assert!(rendered.contains("first body"));
        assert!(rendered.contains("second body"));
    }

    #[test]
    fn empty_pr_diff_still_renders_general_feedback() {
        let mut v = sample();
        v.diff = Some(PrDiff::default());
        v.review = Some(PrReviewSnapshot {
            diff: PrDiff::default(),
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
            ..PrReviewSnapshot::default()
        });
        v.switch_tab(PrTab::Files);

        assert_eq!(v.row_count(), 1);
        assert!(format!("{:?}", v.files_body(80)).contains("general body"));
    }

    #[test]
    fn submodule_file_is_one_atomic_non_commentable_row() {
        let mut v = sample();
        v.diff = Some(PrDiff {
            files: vec![DiffFile {
                path: "vendor/lib".into(),
                old_path: Some("vendor/lib".into()),
                is_submodule: true,
                hunks: vec![thegn_core::forge::model::DiffHunk {
                    header: "@@ -1 +1 @@".into(),
                    lines: vec![
                        DiffLine {
                            kind: DiffLineKind::Del,
                            text: "Subproject commit aaaaaaa".into(),
                            old_lineno: None,
                            new_lineno: None,
                        },
                        DiffLine {
                            kind: DiffLineKind::Add,
                            text: "Subproject commit bbbbbbb".into(),
                            old_lineno: None,
                            new_lineno: None,
                        },
                    ],
                }],
            }],
        });
        v.switch_tab(PrTab::Files);
        assert_eq!(v.row_count(), 1);
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        assert_eq!(v.row_count(), 1);
        let rendered = v
            .files_body(80)
            .iter()
            .map(|(line, _)| format!("{line:?}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("vendor/lib"));
        assert!(rendered.contains("aaaaaaa"));
        assert!(rendered.contains("bbbbbbb"));
        assert!(!rendered.contains("Subproject commit"));
        assert_eq!(
            v.handle_key(&KeyCode::Char('c'), Modifiers::NONE),
            PrViewOutcome::Pending
        );
        assert_eq!(v.status.as_deref(), Some("submodule pointers are atomic"));
        assert!(v.composer.is_none());
    }

    #[test]
    fn hiding_resolved_threads_clamps_an_expanded_file_cursor() {
        let threads = vec![
            ReviewThread {
                id: "open".into(),
                path: "src/lib.rs".into(),
                line: Some(1),
                ..ReviewThread::default()
            },
            ReviewThread {
                id: "resolved".into(),
                path: "src/lib.rs".into(),
                line: Some(1),
                resolved: true,
                ..ReviewThread::default()
            },
        ];
        let diff = PrDiff {
            files: vec![DiffFile {
                path: "src/lib.rs".into(),
                old_path: None,
                is_submodule: false,
                hunks: vec![thegn_core::forge::model::DiffHunk {
                    header: "@@ -1 +1 @@".into(),
                    lines: vec![DiffLine {
                        kind: DiffLineKind::Add,
                        text: "new".into(),
                        old_lineno: None,
                        new_lineno: Some(1),
                    }],
                }],
            }],
        };
        let mut v = sample();
        v.diff = Some(diff.clone());
        v.review = Some(PrReviewSnapshot {
            diff,
            conversation: PrConversation {
                threads,
                ..PrConversation::default()
            },
            ..PrReviewSnapshot::default()
        });
        v.switch_tab(PrTab::Files);
        v.handle_key(&KeyCode::Enter, Modifiers::NONE);
        v.handle_key(&KeyCode::Char('v'), Modifiers::NONE);
        v.handle_key(&KeyCode::Char('G'), Modifiers::NONE);
        assert_eq!(v.sel, v.row_count() - 1);

        v.handle_key(&KeyCode::Char('v'), Modifiers::NONE);

        assert_eq!(v.sel, v.row_count() - 1);
        assert!(v.files_body(80).iter().any(|(_, selected)| *selected));
    }

    #[test]
    fn composer_paste_turns_bare_cr_line_breaks_into_newlines() {
        let mut v = sample();
        v.start_comment();
        v.handle_paste("first\rsecond\r\nthird\nfourth");
        let body = v.composer.as_ref().unwrap().field.as_str().to_string();
        assert_eq!(body, "first\nsecond\nthird\nfourth");
    }

    #[test]
    fn composer_window_keeps_the_caret_line_visible() {
        let text = (1..=10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let window = composer_window(&text, 3, 40);
        assert_eq!(
            window,
            vec![
                ("line 8".to_string(), false),
                ("line 9".to_string(), false),
                ("line 10".to_string(), true),
            ]
        );
        // A caret line wider than the box keeps its typed end, not its start.
        let long = format!("{}TAIL", "x".repeat(50));
        let window = composer_window(&long, 3, 12);
        assert_eq!(window.len(), 1);
        let (shown, caret) = &window[0];
        assert!(*caret);
        assert!(shown.ends_with("TAIL"), "{shown}");
        assert!(shown.chars().count() <= 11, "{shown}");
        assert!(composer_window("", 0, 10).is_empty());
        assert_eq!(composer_window("", 2, 10), vec![(String::new(), true)]);
    }

    #[test]
    fn composer_render_keeps_wide_suffix_and_caret_visible_after_vertical_overflow() {
        let view = sample();
        let mut composer = Composer {
            target: ComposerTarget::PrComment,
            field: TextArea::default(),
        };
        composer
            .field
            .insert_str(&format!("hidden\nsecond\nthird\n{}TAIL", "界".repeat(20)));
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 24,
            rows: 4,
        };
        let mut surface = Surface::new(rect.cols, rect.rows);

        crate::caret::begin_frame();
        view.render_composer(&mut surface, rect, &composer);

        let final_row = surface.screen_cells()[3]
            .iter()
            .map(|cell| cell.str())
            .collect::<String>();
        assert!(final_row.contains("TAIL"), "{final_row:?}");
        assert_eq!(crate::caret::resolve_frame(None), Some((22, 3)));
    }

    #[test]
    fn thread_navigation_walks_conversation_threads_without_a_review_snapshot() {
        let mut v = PrView::for_number(
            "acme".into(),
            "widget".into(),
            42,
            "https://github.com/acme/widget/pull/42".into(),
        );
        v.apply_data(PrViewData {
            generation: 0,
            conversation: Some(PrConversation {
                comments: vec![PrComment::default()],
                threads: vec![
                    ReviewThread {
                        id: "t1".into(),
                        path: "src/a.rs".into(),
                        line: Some(3),
                        ..ReviewThread::default()
                    },
                    ReviewThread {
                        id: "t2".into(),
                        path: "src/b.rs".into(),
                        line: Some(9),
                        ..ReviewThread::default()
                    },
                ],
                ..PrConversation::default()
            }),
            diff: Some(PrDiff {
                files: vec![DiffFile {
                    path: "src/a.rs".into(),
                    ..DiffFile::default()
                }],
                ..PrDiff::default()
            }),
            review: None,
            review_status: None,
        });
        v.switch_tab(PrTab::Conversation);
        v.handle_key(&KeyCode::Char('n'), Modifiers::NONE);
        assert_eq!(v.status, None);
        // Rows: comment(0), thread t1(1), thread t2(2). `n` from thread 0 steps to t2.
        assert_eq!(v.sel, 2);
        v.handle_key(&KeyCode::Char('n'), Modifiers::NONE);
        assert_eq!(v.sel, 1);

        v.switch_tab(PrTab::Files);
        v.handle_key(&KeyCode::Char('n'), Modifiers::NONE);
        assert_eq!(v.open_file, None);
        assert_eq!(v.status.as_deref(), Some("no review threads"));
    }

    #[test]
    fn wrap_splits_long_words_and_never_empty() {
        assert_eq!(wrap("a b c", 3), vec!["a b".to_string(), "c".to_string()]);
        assert_eq!(wrap("", 5), vec![String::new()]);
        let w = wrap("supercalifragilistic", 5);
        assert!(w.iter().all(|l| l.chars().count() <= 5));
    }
}
