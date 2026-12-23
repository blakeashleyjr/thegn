//! Search Everywhere — the palette's multi-mode async search layer.
//!
//! The command palette (Ctrl+Space) gains search modes selected by a leading
//! prefix character in the query:
//!
//!   (none)  All       — existing palette items + recent files
//!   `~`     Worktrees — workspaces + worktrees, frecency-ranked opener
//!   `>`     Files     — gitignore-respecting file index, nucleo fuzzy
//!   `/`     Content   — grep-searcher streaming, 20-result batches
//!   `@`     Git       — branches, commits (recent), stashes, tags
//!   `#`     Symbols   — pattern grep filtered by language extension
//!   `:`     Actions   — actions only
//!   `?`     Help      — help topics only
//!   `=`     Settings  — settings only
//!   `^`     PRs / CI  — pull requests and CI only
//!   `&`     Issues    — issues only
//!   `|`     Terminal  — terminal output only
//!   `h:`    History   — local Atuin history (opt-in)
//!
//! Tab cycles modes. A mode chip appears in the header.
//!
//! All I/O runs on `spawn_blocking`; results flow back through a tokio mpsc
//! channel owned by `PaletteSession`. `search_gen` increments on every
//! keystroke; stale results are silently discarded by generation comparison.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use thegn_svc::lsp::{CancelToken, SymbolInfo};

/// Maximum visible rows for async-mode result lists (Files/Content/Git/Symbols).
const MAX_ASYNC_ITEMS: usize = 8;

fn history_has_status_row(has_hint: bool, commands_empty: bool, searching: bool) -> bool {
    has_hint || (commands_empty && !searching)
}

fn history_command_rows(rows_avail: usize, has_status_row: bool) -> usize {
    rows_avail.saturating_sub(usize::from(has_status_row))
}

fn async_range(offset: usize, rendered: usize, total: usize) -> String {
    if rendered == 0 {
        format!("0/{total}")
    } else {
        format!(
            "{}-{}/{}",
            offset + 1,
            (offset + rendered).min(total),
            total
        )
    }
}
const FILE_SEARCH_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(150);

use termwiz::surface::Surface;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::chrome::S;
use crate::compositor::Rect;
use crate::layer::{Anchor, LayerSpec, open_layer};
use crate::palette::PaletteItem;
use crate::seg::{self, Line, Tok, seg, sp};

// ── Mode ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteMode {
    All,
    /// `~` — workspaces + worktrees, frecency-ranked (the fast opener).
    Worktrees,
    Files,
    Content,
    Git,
    Symbols,
    /// `!` — runnable tasks (item 523).
    Tasks,
    /// `$` — diagnostics / problems (item 523).
    Problems,
    /// `%` — discovered tests (item 523).
    Tests,
    /// `:` — palette actions only.
    Actions,
    /// `?` — help topics only.
    Help,
    /// `=` — settings only.
    Settings,
    /// `^` — pull requests and CI only.
    PullRequests,
    /// `&` — issues only.
    Issues,
    /// `|` — terminal output only.
    TerminalOutput,
    /// `h:` — local Atuin history, inserted into the focused prompt.
    History,
}

impl PaletteMode {
    /// Split a raw query string into (mode, query_without_prefix).
    pub fn parse(raw: &str) -> (Self, &str) {
        match raw.chars().next() {
            Some('~') => (PaletteMode::Worktrees, raw[1..].trim_start()),
            Some('>') => (PaletteMode::Files, raw[1..].trim_start()),
            Some('/') => (PaletteMode::Content, raw[1..].trim_start()),
            Some('@') => (PaletteMode::Git, raw[1..].trim_start()),
            Some('#') => (PaletteMode::Symbols, raw[1..].trim_start()),
            Some('!') => (PaletteMode::Tasks, raw[1..].trim_start()),
            Some('$') => (PaletteMode::Problems, raw[1..].trim_start()),
            Some('%') => (PaletteMode::Tests, raw[1..].trim_start()),
            Some(':') => (PaletteMode::Actions, raw[1..].trim_start()),
            Some('?') => (PaletteMode::Help, raw[1..].trim_start()),
            Some('=') => (PaletteMode::Settings, raw[1..].trim_start()),
            Some('^') => (PaletteMode::PullRequests, raw[1..].trim_start()),
            Some('&') => (PaletteMode::Issues, raw[1..].trim_start()),
            Some('|') => (PaletteMode::TerminalOutput, raw[1..].trim_start()),
            Some('h') if raw.starts_with("h:") => (PaletteMode::History, raw[2..].trim_start()),
            _ => (PaletteMode::All, raw),
        }
    }

    pub fn prefix(self) -> &'static str {
        match self {
            PaletteMode::All => "",
            PaletteMode::Worktrees => "~",
            PaletteMode::Files => ">",
            PaletteMode::Content => "/",
            PaletteMode::Git => "@",
            PaletteMode::Symbols => "#",
            PaletteMode::Tasks => "!",
            PaletteMode::Problems => "$",
            PaletteMode::Tests => "%",
            PaletteMode::Actions => ":",
            PaletteMode::Help => "?",
            PaletteMode::Settings => "=",
            PaletteMode::PullRequests => "^",
            PaletteMode::Issues => "&",
            PaletteMode::TerminalOutput => "|",
            PaletteMode::History => "h:",
        }
    }

    fn source(self) -> Option<thegn_core::palette_search::Source> {
        use thegn_core::palette_search::Source;
        match self {
            PaletteMode::Actions => Some(Source::Actions),
            PaletteMode::Help => Some(Source::Help),
            PaletteMode::Settings => Some(Source::Settings),
            PaletteMode::PullRequests => Some(Source::PullRequests),
            PaletteMode::Issues => Some(Source::Issues),
            PaletteMode::TerminalOutput => Some(Source::TerminalOutput),
            _ => None,
        }
    }

    pub fn chip_label(self) -> String {
        match self {
            PaletteMode::Actions => format!(
                " {} ",
                crate::i18n_surface::palette(crate::i18n_surface::PaletteText::ModeActions)
            ),
            PaletteMode::Help => format!(
                " {} ",
                crate::i18n_surface::palette(crate::i18n_surface::PaletteText::ModeHelp)
            ),
            PaletteMode::Settings => format!(
                " {} ",
                crate::i18n_surface::palette(crate::i18n_surface::PaletteText::ModeSettings)
            ),
            PaletteMode::PullRequests => format!(
                " {} ",
                crate::i18n_surface::palette(crate::i18n_surface::PaletteText::ModePullRequests)
            ),
            PaletteMode::Issues => format!(
                " {} ",
                crate::i18n_surface::palette(crate::i18n_surface::PaletteText::ModeIssues)
            ),
            PaletteMode::TerminalOutput => format!(
                " {} ",
                crate::i18n_surface::palette(crate::i18n_surface::PaletteText::ModeTerminalOutput)
            ),
            PaletteMode::History => " history ".into(),
            PaletteMode::All => " all ".into(),
            PaletteMode::Worktrees => " worktrees ".into(),
            PaletteMode::Files => " files ".into(),
            PaletteMode::Content => " content ".into(),
            PaletteMode::Git => " git ".into(),
            PaletteMode::Symbols => " symbols ".into(),
            PaletteMode::Tasks => " tasks ".into(),
            PaletteMode::Problems => " problems ".into(),
            PaletteMode::Tests => " tests ".into(),
        }
    }

    /// Whether this mode's results are filled synchronously from in-memory
    /// state or a palette snapshot rather than via async workers.
    pub fn is_local(self) -> bool {
        matches!(
            self,
            PaletteMode::Worktrees
                | PaletteMode::Tasks
                | PaletteMode::Problems
                | PaletteMode::Tests
                | PaletteMode::Actions
                | PaletteMode::Help
                | PaletteMode::Settings
                | PaletteMode::PullRequests
                | PaletteMode::Issues
                | PaletteMode::TerminalOutput
        )
    }

    #[must_use]
    pub fn cycle(self) -> Self {
        match self {
            PaletteMode::All => PaletteMode::Actions,
            PaletteMode::Actions => PaletteMode::Worktrees,
            PaletteMode::Worktrees => PaletteMode::Files,
            PaletteMode::Files => PaletteMode::Content,
            PaletteMode::Content => PaletteMode::Git,
            PaletteMode::Git => PaletteMode::Symbols,
            PaletteMode::Symbols => PaletteMode::Tasks,
            PaletteMode::Tasks => PaletteMode::Tests,
            PaletteMode::Tests => PaletteMode::Problems,
            PaletteMode::Problems => PaletteMode::Help,
            PaletteMode::Help => PaletteMode::Settings,
            PaletteMode::Settings => PaletteMode::PullRequests,
            PaletteMode::PullRequests => PaletteMode::Issues,
            PaletteMode::Issues => PaletteMode::TerminalOutput,
            PaletteMode::TerminalOutput => PaletteMode::History,
            PaletteMode::History => PaletteMode::All,
        }
    }
}

// ── File index ───────────────────────────────────────────────────────────────

/// A readiness marker: the cached path snapshot for `root` has been built and
/// is ready to serve fuzzy file searches. The fields here are vestigial
/// signalling state; the host backend owns the actual path cache.
#[derive(Clone)]
#[allow(dead_code)]
pub struct FileIndex {
    pub paths: Arc<Vec<Arc<str>>>,
    pub root: PathBuf,
    pub generation: u64,
}

// ── Async result types ────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct FileMatch {
    pub path: Arc<str>,
    pub rel_path: PathBuf,
    pub score: u32,
}

#[derive(Debug, Clone)]
pub struct ContentMatch {
    pub path: String,
    pub rel_path: PathBuf,
    pub line_no: u64,
    pub line_text: String,
}

#[derive(Debug, Clone)]
pub struct GitRefMatch {
    pub kind: GitRefKind,
    pub name: String,
    pub extra: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitRefKind {
    Branch,
    RemoteBranch,
    Tag,
    Commit,
    Stash,
}

#[derive(Debug, Clone)]
pub struct SymbolMatch {
    pub path: String,
    pub line_no: u64,
    pub symbol: String,
    /// Short kind label ("fn", "struct", …) — from LSP when available, else the
    /// matched keyword. `None` falls back to "fn" in the UI.
    pub kind: Option<String>,
}

/// A workspace/worktree navigation match (`~` mode). `key` is an existing
/// palette dispatch key (`tab:…` / `wt:…` / `repo:…`), so selection rides the
/// same switch + frecency-bump path as an All-mode pick.
#[derive(Debug, Clone)]
pub struct WorktreeNavMatch {
    pub key: String,
    pub label: String,
}

/// A runnable task match (item 523, `!` mode).
#[derive(Debug, Clone)]
pub struct TaskMatch {
    pub name: String,
    /// Short kind label ("test", "build", …) for the row glyph/context.
    pub kind: String,
}

/// A diagnostic match (item 523, `$` mode).
#[derive(Debug, Clone)]
pub struct ProblemMatch {
    pub file: String,
    pub line: u64,
    /// "error" | "warning" | "info" | "hint".
    pub severity: String,
    pub message: String,
}

/// A discovered-test match (item 523, `%` mode).
#[derive(Debug, Clone)]
pub struct TestMatch {
    pub label: String,
    /// File + line to jump to; empty path means "no location" (not jumpable).
    pub path: String,
    pub line: u64,
    /// "pass" | "fail" | "running" | "skip" | "" for the row glyph.
    pub state: String,
}

pub enum AsyncSearchResult {
    FileIndexReady {
        sg: u64,
        index: Arc<Vec<Arc<str>>>,
        root: PathBuf,
    },
    FileMatches {
        sg: u64,
        matches: Vec<FileMatch>,
    },
    ProviderPartial {
        sg: u64,
        source: thegn_core::palette_search::Source,
    },
    ContentMatches {
        sg: u64,
        matches: Vec<ContentMatch>,
        done: bool,
        truncated: bool,
    },
    GitMatches {
        sg: u64,
        matches: Vec<GitRefMatch>,
    },
    SymbolMatches {
        sg: u64,
        matches: Vec<SymbolMatch>,
    },
    HistoryMatches {
        sg: u64,
        commands: Vec<String>,
        hint: Option<String>,
        known_busy: bool,
    },
}

// ── AsyncResults — collected results per mode ─────────────────────────────────

#[derive(Default)]
pub struct AsyncResults {
    pub files: Vec<FileMatch>,
    pub partial_sources: Vec<thegn_core::palette_search::Source>,
    pub content: Vec<ContentMatch>,
    pub content_done: bool,
    pub content_truncated: bool,
    pub git: Vec<GitRefMatch>,
    pub symbols: Vec<SymbolMatch>,
    // Synchronous (local) providers — filled from panel state (item 523).
    pub tasks: Vec<TaskMatch>,
    pub problems: Vec<ProblemMatch>,
    pub tests: Vec<TestMatch>,
    /// Synchronous: filled from the palette's own item list (`~` mode).
    pub worktrees: Vec<WorktreeNavMatch>,
    pub history: Vec<String>,
    pub history_hint: Option<String>,
    pub history_known_busy: bool,
}

impl AsyncResults {
    pub fn clear(&mut self) {
        self.files.clear();
        self.partial_sources.clear();
        self.content.clear();
        self.content_done = false;
        self.content_truncated = false;
        self.git.clear();
        self.symbols.clear();
        self.tasks.clear();
        self.problems.clear();
        self.tests.clear();
        self.worktrees.clear();
        self.history.clear();
        self.history_hint = None;
        self.history_known_busy = false;
    }
}

// ── PaletteSession ────────────────────────────────────────────────────────────

/// Replaces `Option<crate::palette::Palette>` in the event loop. Holds the
/// async channel and carries the inner `Palette` for All-mode.
pub struct PaletteSession {
    pub raw_query: String,
    pub mode: PaletteMode,
    /// All-mode static items (built once on open, re-sorted by query).
    pub palette: crate::palette::Palette,
    pub async_results: AsyncResults,
    pub selected: usize,
    /// True when this session is the profile switcher, which supports reordering
    /// the highlighted profile with the move-item chord (Ctrl+Alt+↑/↓). Off for
    /// every other palette. See `crate::palette::build_profile_palette`.
    pub profile_reorder: bool,
    /// Scroll offset for async-mode result lists (All-mode uses the inner
    /// Palette's own scroll_offset).
    pub scroll_offset: usize,
    pub result_rx: UnboundedReceiver<AsyncSearchResult>,
    pub result_tx: UnboundedSender<AsyncSearchResult>,
    pub search_gen: u64,
    pub(crate) symbol_search: CancelOnDrop,
    pub(crate) file_search: CancelOnDrop,
    /// Cancels the in-flight content grep when a newer query supersedes it.
    pub(crate) content_search: CancelOnDrop,
    pub(crate) history_search: CancelOnDrop,
    pub(crate) history_target: Option<(u32, PathBuf)>,
    pub searching: bool,
    pub(crate) db_pending: bool,
    pub(crate) db_key: Option<String>,
    pub(crate) db_generation: u64,
    /// True while a file-index build is in flight (cold picker). Guards against
    /// spawning one full worktree scan per keystroke: `file_index` stays `None`
    /// until the loop installs it, so without this flag every keystroke typed
    /// during a cold build re-spawns another scan of the same root.
    index_building: bool,
    /// Absolute deadline captured when the current file query is dispatched.
    /// Cold index preparation and time spent queued count against this budget.
    file_deadline: Option<std::time::Instant>,
    focused_file_root: Option<PathBuf>,
    /// Set by `kick_palette_search` so `drain_results` can pulse the loop after
    /// re-queueing a `FileIndexReady` it can't apply itself (the loop owns
    /// `file_index`). Without a wake the re-queued event would sit in the
    /// channel until some other producer happens to wake the loop.
    waker: Option<termwiz::terminal::TerminalWaker>,
}

pub(crate) struct CancelOnDrop(pub(crate) CancelToken);

impl CancelOnDrop {
    pub(crate) fn replace(&mut self) -> CancelToken {
        self.0.cancel();
        self.0 = CancelToken::new();
        self.0.clone()
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl PaletteSession {
    pub fn new(items: Vec<PaletteItem>) -> Self {
        Self::new_with_ranking(items, false)
    }

    pub fn new_main(items: Vec<PaletteItem>) -> Self {
        Self::new_with_ranking(items, true)
    }

    pub(crate) fn file_index_ready_for_focused_root(&mut self, root: &std::path::Path) -> bool {
        self.index_building = false;
        self.focused_file_root.as_deref() == Some(root)
    }

    pub(crate) fn file_search_deadline(&self) -> Option<std::time::Instant> {
        self.file_deadline
    }

    fn new_with_ranking(items: Vec<PaletteItem>, rank_actions: bool) -> Self {
        let (tx, rx) = unbounded_channel();
        PaletteSession {
            raw_query: String::new(),
            mode: PaletteMode::All,
            palette: if rank_actions {
                crate::palette::Palette::new(items)
            } else {
                crate::palette::Palette::new_picker(items)
            },
            async_results: AsyncResults::default(),
            selected: 0,
            profile_reorder: false,
            scroll_offset: 0,
            result_rx: rx,
            result_tx: tx,
            search_gen: 0,
            symbol_search: CancelOnDrop(CancelToken::new()),
            file_search: CancelOnDrop(CancelToken::new()),
            content_search: CancelOnDrop(CancelToken::new()),
            history_search: CancelOnDrop(CancelToken::new()),
            history_target: None,
            searching: false,
            db_pending: false,
            db_key: None,
            db_generation: 0,
            index_building: false,
            file_deadline: None,
            focused_file_root: None,
            waker: None,
        }
    }

    pub(crate) fn mark_db_pending(&mut self, key: String, generation: u64) {
        self.db_key = Some(key);
        self.db_generation = generation;
        self.db_pending = true;
    }

    pub(crate) fn apply_db_items(
        &mut self,
        key: &str,
        generation: u64,
        mut items: Vec<crate::palette::PaletteItem>,
    ) -> bool {
        if !self.db_pending
            || self.db_key.as_deref() != Some(key)
            || self.db_generation != generation
        {
            return false;
        }
        items.extend(
            self.palette
                .items()
                .iter()
                .filter(|item| item.key.starts_with("plugin:"))
                .cloned(),
        );
        self.palette.replace_items(items);
        self.selected = self.palette.selected_idx();
        self.db_pending = false;
        true
    }

    pub(crate) fn clear_db_pending(&mut self, key: &str, generation: u64) {
        if self.db_key.as_deref() == Some(key) && self.db_generation == generation {
            self.db_pending = false;
        }
    }

    /// Append a character, detect mode from the prefix, reset selection.
    /// Returns (new_mode, query_without_prefix).
    pub fn push_char(&mut self, c: char) -> (PaletteMode, String) {
        self.raw_query.push(c);
        self.apply_query()
    }

    /// Remove the last character, re-detect mode.
    pub fn backspace(&mut self) -> (PaletteMode, String) {
        if self.mode != PaletteMode::All && self.raw_query == self.mode.prefix() {
            self.raw_query.clear();
        } else {
            self.raw_query.pop();
        }
        self.apply_query()
    }

    pub fn escape_empty_prefix(&mut self) -> Option<(PaletteMode, String)> {
        if self.mode != PaletteMode::All && self.raw_query == self.mode.prefix() {
            self.raw_query.clear();
            Some(self.apply_query())
        } else {
            None
        }
    }

    /// Cycle to the next mode, updating the raw_query prefix.
    pub fn cycle_mode(&mut self) -> (PaletteMode, String) {
        let next = if self.palette.is_main() {
            self.mode.cycle()
        } else {
            match self.mode {
                PaletteMode::All => PaletteMode::Worktrees,
                PaletteMode::Worktrees => PaletteMode::Files,
                PaletteMode::Files => PaletteMode::Content,
                PaletteMode::Content => PaletteMode::Git,
                PaletteMode::Git => PaletteMode::Symbols,
                PaletteMode::Symbols => PaletteMode::Tasks,
                PaletteMode::Tasks => PaletteMode::Tests,
                PaletteMode::Tests => PaletteMode::Problems,
                PaletteMode::Problems => PaletteMode::All,
                _ => PaletteMode::All,
            }
        };
        // Strip the old prefix and prepend the new one.
        let (_, inner) = PaletteMode::parse(&self.raw_query);
        self.raw_query = format!("{}{}", next.prefix(), inner);
        self.apply_query()
    }

    fn apply_query(&mut self) -> (PaletteMode, String) {
        let (parsed_mode, parsed_inner) = PaletteMode::parse(&self.raw_query);
        let (mode, inner) = if !self.palette.is_main()
            && (parsed_mode.source().is_some() || parsed_mode == PaletteMode::History)
        {
            (PaletteMode::All, self.raw_query.as_str())
        } else {
            (parsed_mode, parsed_inner)
        };
        if mode != self.mode {
            self.mode = mode;
            self.async_results.clear();
        }
        if mode == PaletteMode::Content && inner.is_empty() {
            self.async_results.content.clear();
            self.async_results.content_done = true;
        }
        self.selected = 0;
        self.scroll_offset = 0;
        self.search_gen += 1;
        self.async_results.history.clear();
        self.async_results.history_hint = None;
        self.async_results.history_known_busy = false;
        self.async_results.files.clear();
        self.async_results
            .partial_sources
            .retain(|source| *source != thegn_core::palette_search::Source::Files);
        self.file_search.0.cancel();
        // Every keystroke supersedes the previous content grep.
        self.content_search.0.cancel();
        self.history_search.0.cancel();
        self.file_deadline = None;
        // The spinner is only for the async workers. `All` resolves in-place
        // here; the local providers (tasks/tests/problems) resolve synchronously
        // in `kick_palette_search`, which always runs this turn — so neither
        // should flash a spinner.
        self.searching = !(mode.is_local() || mode == PaletteMode::Content && inner.is_empty());
        if mode == PaletteMode::All {
            self.palette.set_query(inner.to_string());
            self.searching = false;
        } else if let Some(source) = mode.source() {
            self.palette.set_source_query(source, inner.to_string());
            self.searching = false;
        } else if inner.is_empty()
            && matches!(
                mode,
                PaletteMode::Files | PaletteMode::Content | PaletteMode::Symbols
            )
        {
            // `kick_palette_search` spawns no worker for an empty query in these
            // modes, so nothing would ever clear the spinner, and the previous
            // query's rows would stay on screen (and selectable).
            self.async_results.content.clear();
            self.async_results.content_done = true;
            self.async_results.content_truncated = false;
            self.async_results.symbols.clear();
            self.searching = false;
        }
        (mode, inner.to_string())
    }

    pub fn move_up(&mut self) {
        if self.mode == PaletteMode::All || self.mode.source().is_some() {
            // Delegate to inner palette so selected_item() stays in sync.
            self.palette.move_up();
            self.selected = self.palette.selected_idx();
        } else {
            self.selected = self.selected.saturating_sub(1);
            self.clamp_scroll(self.async_visible_rows());
        }
    }

    pub fn move_down(&mut self) {
        if self.mode == PaletteMode::All || self.mode.source().is_some() {
            // Delegate to inner palette so selected_item() stays in sync.
            self.palette.move_down();
            self.selected = self.palette.selected_idx();
        } else {
            let total = self.visible_count();
            if total > 0 {
                self.selected = (self.selected + 1).min(total - 1);
                self.clamp_scroll(self.async_visible_rows());
            }
        }
    }

    fn clamp_scroll(&mut self, visible: usize) {
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + visible {
            self.scroll_offset = self.selected + 1 - visible;
        }
    }

    fn async_visible_rows(&self) -> usize {
        if self.mode == PaletteMode::History
            && history_has_status_row(
                self.async_results.history_hint.is_some(),
                self.async_results.history.is_empty(),
                self.searching,
            )
        {
            MAX_ASYNC_ITEMS.saturating_sub(1)
        } else {
            MAX_ASYNC_ITEMS
        }
    }

    pub(crate) fn visible_count(&self) -> usize {
        match self.mode {
            PaletteMode::All
            | PaletteMode::Actions
            | PaletteMode::Help
            | PaletteMode::Settings
            | PaletteMode::PullRequests
            | PaletteMode::Issues
            | PaletteMode::TerminalOutput => self.palette.matches().len(),
            PaletteMode::History => self
                .async_results
                .history
                .len()
                .max(usize::from(self.async_results.history_hint.is_some())),
            PaletteMode::Worktrees => self.async_results.worktrees.len(),
            PaletteMode::Files => self.async_results.files.len(),
            PaletteMode::Content => self.async_results.content.len(),
            PaletteMode::Git => self.async_results.git.len(),
            PaletteMode::Symbols => self.async_results.symbols.len(),
            PaletteMode::Tasks => self.async_results.tasks.len(),
            PaletteMode::Problems => self.async_results.problems.len(),
            PaletteMode::Tests => self.async_results.tests.len(),
        }
    }

    /// The dispatch key for the currently selected item, or `None`.
    pub fn selected_key(&self) -> Option<String> {
        match self.mode {
            PaletteMode::All
            | PaletteMode::Actions
            | PaletteMode::Help
            | PaletteMode::Settings
            | PaletteMode::PullRequests
            | PaletteMode::Issues
            | PaletteMode::TerminalOutput => self.palette.selected_item().map(|i| i.key.clone()),
            PaletteMode::History => self
                .async_results
                .history
                .get(self.selected)
                .map(|_| format!("atuin-history:{}", self.selected)),
            PaletteMode::Worktrees => self
                .async_results
                .worktrees
                .get(self.selected)
                .map(|m| m.key.clone()),
            PaletteMode::Files => self
                .async_results
                .files
                .get(self.selected)
                .map(|_| "open-file-selected:1".to_string()),
            PaletteMode::Content => self
                .async_results
                .content
                .get(self.selected)
                .map(|m| format!("open-file-selected:{}", m.line_no)),
            PaletteMode::Git => self
                .async_results
                .git
                .get(self.selected)
                .map(|m| match m.kind {
                    GitRefKind::Branch => format!("git-branch:{}", m.name),
                    GitRefKind::RemoteBranch => format!("git-remote-branch:{}", m.extra),
                    GitRefKind::Tag => format!("git-tag:{}", m.name),
                    GitRefKind::Commit => format!("git-commit:{}", m.name),
                    GitRefKind::Stash => format!("git-stash:{}", m.extra),
                }),
            PaletteMode::Symbols => self
                .async_results
                .symbols
                .get(self.selected)
                .map(|m| format!("open-file:{}:{}", m.path, m.line_no)),
            PaletteMode::Tasks => self
                .async_results
                .tasks
                .get(self.selected)
                .map(|m| format!("run-task:{}", m.name)),
            PaletteMode::Problems => self
                .async_results
                .problems
                .get(self.selected)
                .map(|m| format!("open-file:{}:{}", m.file, m.line)),
            PaletteMode::Tests => self.async_results.tests.get(self.selected).and_then(|m| {
                // Only jumpable tests (with a location) dispatch; others are
                // inert rows.
                (!m.path.is_empty()).then(|| format!("open-file:{}:{}", m.path, m.line))
            }),
        }
    }

    /// Exact selected file target for Files and Content modes. The display
    /// string can be lossy, so dispatch uses the retained OS path instead.
    pub(crate) fn selected_file(&self) -> Option<(&Path, u64)> {
        match self.mode {
            PaletteMode::Files => self
                .async_results
                .files
                .get(self.selected)
                .map(|m| (m.rel_path.as_path(), 1)),
            PaletteMode::Content => self
                .async_results
                .content
                .get(self.selected)
                .map(|m| (m.rel_path.as_path(), m.line_no)),
            _ => None,
        }
    }

    /// Fill the `~` Worktrees mode synchronously from the palette's own item
    /// list: the workspace/worktree/tab rows (`tab:` / `wt:` / `repo:` keys)
    /// that `build_palette` already assembled in frecency order. An empty
    /// query keeps that frecency order; a non-empty query nucleo-filters the
    /// labels (the sort is stable, so equal-score matches stay
    /// frecency-ordered). No I/O, no worker.
    pub fn fill_worktree_matches(&mut self, query: &str) {
        let candidates = self.palette.items().iter().filter(|i| {
            i.key.starts_with("tab:") || i.key.starts_with("wt:") || i.key.starts_with("repo:")
        });
        if query.is_empty() {
            self.async_results.worktrees = candidates
                .map(|i| WorktreeNavMatch {
                    key: i.key.clone(),
                    label: i.label.clone(),
                })
                .collect();
            return;
        }
        let items: Vec<WorktreeNavMatch> = candidates
            .map(|i| WorktreeNavMatch {
                key: i.key.clone(),
                label: i.label.clone(),
            })
            .collect();
        let labels: Vec<&str> = items.iter().map(|m| m.label.as_str()).collect();
        // neo_frizbee fuzzy rank (best-first); stable so equal scores keep the
        // caller's frecency order.
        self.async_results.worktrees = crate::fff_backend::fuzzy_rank(query, &labels)
            .into_iter()
            .map(|(idx, _)| items[idx].clone())
            .collect();
    }

    /// Drain the async result channel. Returns `true` if any new results arrived.
    pub fn drain_results(&mut self) -> bool {
        let sg = self.search_gen;
        let mut dirty = false;
        // `FileIndexReady` is installed by the event loop (it owns `file_index`),
        // not here. Earlier this method re-queued a `FileIndexReady` and `break`ed
        // ("caller drains again") — but the loop's own peel pass mirrors that for
        // non-ready results, so a real result queued *ahead* of a `FileIndexReady`
        // wedged the channel forever (each wake just permuted [result, ready] back
        // to itself, applying nothing). Instead: buffer any `FileIndexReady`,
        // keep draining every other result in one pass, then re-queue the ready
        // event(s) and wake the loop to install them.
        let mut deferred_ready: Vec<AsyncSearchResult> = Vec::new();
        while let Ok(result) = self.result_rx.try_recv() {
            match result {
                AsyncSearchResult::FileIndexReady { .. } => {
                    // A build finished; clear the in-flight guard so a later cold
                    // search can rebuild if needed. The loop installs the index.
                    self.index_building = false;
                    deferred_ready.push(result);
                }
                AsyncSearchResult::FileMatches { sg: g, matches } if g == sg => {
                    self.async_results.files = matches;
                    self.async_results
                        .partial_sources
                        .retain(|source| *source != thegn_core::palette_search::Source::Files);
                    self.file_search.0.cancel();
                    self.searching = false;
                    dirty = true;
                }
                AsyncSearchResult::ProviderPartial { sg: g, source } if g == sg => {
                    if !self.async_results.partial_sources.contains(&source) {
                        self.async_results.partial_sources.push(source);
                    }
                    self.searching = false;
                    dirty = true;
                }
                AsyncSearchResult::ContentMatches {
                    sg: g,
                    matches,
                    done,
                    truncated,
                } if g == sg => {
                    self.async_results.content.extend(matches);
                    self.async_results.content_truncated |= truncated;
                    if done {
                        self.async_results.content_done = true;
                        self.searching = false;
                    }
                    dirty = true;
                }
                AsyncSearchResult::GitMatches { sg: g, matches } if g == sg => {
                    self.async_results.git = matches;
                    self.searching = false;
                    dirty = true;
                }
                AsyncSearchResult::SymbolMatches { sg: g, matches } if g == sg => {
                    self.async_results.symbols = matches;
                    self.searching = false;
                    dirty = true;
                }
                AsyncSearchResult::HistoryMatches {
                    sg: g,
                    commands,
                    hint,
                    known_busy,
                } if g == sg => {
                    self.async_results.history = commands;
                    self.async_results.history_hint = hint;
                    self.async_results.history_known_busy = known_busy;
                    self.searching = false;
                    dirty = true;
                }
                _ => {} // stale generation — discard
            }
        }
        // Re-queue any buffered readiness signal(s) for the loop's peel pass and
        // wake it — the channel is now drained of everything else, so there is no
        // result left to ping-pong against.
        if !deferred_ready.is_empty() {
            for ev in deferred_ready {
                let _ = self.result_tx.send(ev); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
            }
            if let Some(w) = &self.waker {
                let _ = w.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
            }
        }
        dirty
    }

    /// Whether the prompt has no query text beyond the mode prefix. Only the
    /// one leading prefix character is stripped, so `///` (Content mode,
    /// query `//`) is not mistaken for an empty prompt.
    fn query_is_empty(&self) -> bool {
        if self.mode == PaletteMode::All {
            self.raw_query.is_empty()
        } else {
            PaletteMode::parse(&self.raw_query).1.is_empty()
        }
    }

    /// Draw the palette layer. Two-line rows for content/symbol/file matches.
    pub fn render(&self, surface: &mut Surface, screen: Rect) {
        const COLS: usize = 72;
        const MAX_ITEMS: usize = crate::palette::LIVE_VISIBLE_ROWS;
        let shown = self.visible_count().min(MAX_ITEMS);
        let sectioned = self.mode == PaletteMode::All && self.palette.is_main();
        let all_sections = if sectioned {
            let matches = self.palette.matches();
            let sources = [
                thegn_core::palette_search::Source::Actions,
                thegn_core::palette_search::Source::Worktrees,
                thegn_core::palette_search::Source::Files,
                thegn_core::palette_search::Source::TerminalOutput,
                thegn_core::palette_search::Source::PullRequests,
                thegn_core::palette_search::Source::Issues,
                thegn_core::palette_search::Source::Settings,
                thegn_core::palette_search::Source::Help,
            ];
            sources
                .into_iter()
                .filter_map(|source| {
                    let rows = matches
                        .iter()
                        .copied()
                        .enumerate()
                        .filter(|(_, item)| crate::palette::palette_item_source(item) == source)
                        .collect::<Vec<_>>();
                    (!rows.is_empty()).then_some((source, rows))
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        // Two-line modes need 2 rows per item.
        let item_rows = match self.mode {
            PaletteMode::Content | PaletteMode::Symbols => shown * 2,
            PaletteMode::History => shown.max(usize::from(history_has_status_row(
                self.async_results.history_hint.is_some(),
                self.async_results.history.is_empty(),
                self.searching,
            ))),
            PaletteMode::All if sectioned => shown + all_sections.len(),
            PaletteMode::Files
                if self
                    .async_results
                    .partial_sources
                    .contains(&thegn_core::palette_search::Source::Files) =>
            {
                (shown + 1).max(2)
            }
            _ => shown,
        };
        let spec = LayerSpec {
            title: "jump".into(),
            badge: Some(self.mode.chip_label()),
            cols: COLS,
            rows: item_rows + 4, // prompt + rule + items + rule + footer
            anchor: Anchor::TopThird,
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

        // Prompt row: mode-aware prefix chip + query.
        let mut prompt = vec![seg(Tok::Slot(S::Accent), "❯ ").bold()];
        let display_query = if self.mode == PaletteMode::All {
            self.raw_query.clone()
        } else {
            // Strip mode prefix from display
            let (_, inner) = PaletteMode::parse(&self.raw_query);
            format!("{}{}", self.mode.prefix(), inner)
        };
        // The palette draws no caret bar of its own, but it still wants the real
        // terminal cursor in the field rather than parked in the pane behind
        // (see `crate::caret`). Marking an existing cell as the caret claims it
        // without changing the layout: the placeholder's first cell when empty,
        // otherwise a trailing space that lands where padding already was.
        if self.query_is_empty() {
            prompt.push(seg(Tok::Slot(S::Ghost3), "type to search…").into_caret());
        } else {
            prompt.push(seg(Tok::Slot(S::Text), display_query));
            prompt.push(seg(Tok::Slot(S::Text), " ").into_caret());
        }
        if self.searching {
            prompt.push(seg(Tok::Slot(S::Ghost2), "  …"));
        }
        if self.db_pending {
            prompt.push(seg(
                Tok::Slot(S::Ghost2),
                format!("  {}", crate::caps::active_glyphs().ellipsis),
            ));
        }
        seg::draw_line(
            surface,
            inner.x,
            inner.y,
            inner.cols,
            &Line::segs(prompt),
            panel,
        );

        if inner.rows < 2 {
            return;
        }
        seg::draw_line(surface, inner.x, inner.y + 1, inner.cols, &rule, panel);

        let rows_avail = inner.rows.saturating_sub(4);
        let mut row_y = inner.y + 2;
        let mut rendered_hit_count = 0usize;
        let mut all_offset = self.palette.scroll_offset();
        if sectioned && rows_avail > 0 {
            let selected = self.palette.selected_idx();
            loop {
                let visible_end = selected
                    .saturating_add(1)
                    .min(all_offset.saturating_add(MAX_ITEMS));
                let visible_headers = all_sections
                    .iter()
                    .filter(|(_, rows)| {
                        rows.iter()
                            .any(|(index, _)| *index >= all_offset && *index < visible_end)
                    })
                    .count();
                let needed_rows = visible_end
                    .saturating_sub(all_offset)
                    .saturating_add(visible_headers);
                if needed_rows <= rows_avail || all_offset >= selected {
                    break;
                }
                all_offset += 1;
            }
        }

        match self.mode {
            PaletteMode::All if sectioned => {
                // Headers are presentation rows only; selection remains indexed
                // over Palette matches so navigation never lands on a header.
                let selected_idx = self.palette.selected_idx();
                let offset = all_offset;
                'sections: for (source, rows) in &all_sections {
                    let visible_rows = rows
                        .iter()
                        .filter(|(match_idx, _)| *match_idx >= offset)
                        .collect::<Vec<_>>();
                    if visible_rows.is_empty() {
                        continue;
                    }
                    if rendered_hit_count >= MAX_ITEMS || row_y + 1 >= inner.y + 2 + rows_avail {
                        break;
                    }
                    let title = palette_section_label(*source);
                    let header = seg(Tok::Slot(S::Ghost2), title).bold();
                    seg::draw_line(
                        surface,
                        inner.x,
                        row_y,
                        inner.cols,
                        &Line::segs(vec![sp(1), header]),
                        panel,
                    );
                    row_y += 1;
                    for (match_idx, item) in visible_rows {
                        if rendered_hit_count >= MAX_ITEMS || row_y >= inner.y + 2 + rows_avail {
                            break 'sections;
                        }
                        draw_single_line_item(
                            surface,
                            inner.x,
                            row_y,
                            inner.cols,
                            &item.label,
                            *match_idx == selected_idx,
                        );
                        row_y += 1;
                        rendered_hit_count += 1;
                    }
                }
            }
            PaletteMode::All
            | PaletteMode::Actions
            | PaletteMode::Help
            | PaletteMode::Settings
            | PaletteMode::PullRequests
            | PaletteMode::Issues
            | PaletteMode::TerminalOutput => {
                // A short terminal can expose fewer rows than the normal
                // keyboard window. Keep the selected item inside what this
                // layer actually drew, even before another key press clamps it.
                let selected = self.palette.selected_idx();
                let offset = self
                    .palette
                    .scroll_offset()
                    .max(selected.saturating_add(1).saturating_sub(rows_avail));
                for (row, item) in self
                    .palette
                    .matches()
                    .into_iter()
                    .enumerate()
                    .skip(offset)
                    .take(rows_avail)
                {
                    draw_single_line_item(
                        surface,
                        inner.x,
                        row_y,
                        inner.cols,
                        &item.label,
                        row == self.palette.selected_idx(),
                    );
                    row_y += 1;
                    rendered_hit_count += 1;
                }
            }
            PaletteMode::History => {
                let has_hint = history_has_status_row(
                    self.async_results.history_hint.is_some(),
                    self.async_results.history.is_empty(),
                    self.searching,
                );
                let command_rows = history_command_rows(rows_avail, has_hint);
                for (row, command) in self
                    .async_results
                    .history
                    .iter()
                    .enumerate()
                    .skip(self.scroll_offset)
                    .take(command_rows)
                {
                    let display = thegn_core::log_redact::redact_text_line(command);
                    draw_single_line_item(
                        surface,
                        inner.x,
                        row_y,
                        inner.cols,
                        &display,
                        row == self.selected,
                    );
                    row_y += 1;
                    rendered_hit_count += 1;
                }
                if let Some(hint) = &self.async_results.history_hint {
                    let hint = seg(Tok::Slot(S::Ghost2), hint.clone());
                    seg::draw_line(
                        surface,
                        inner.x,
                        row_y,
                        inner.cols,
                        &Line::segs(vec![sp(1), hint]),
                        panel,
                    );
                } else if self.async_results.history.is_empty() && !self.searching {
                    let msg = seg(Tok::Slot(S::Ghost2), "No history matches");
                    seg::draw_line(
                        surface,
                        inner.x,
                        row_y,
                        inner.cols,
                        &Line::segs(vec![sp(1), msg]),
                        panel,
                    );
                }
            }
            PaletteMode::Worktrees => {
                let offset = self.scroll_offset;
                for (row, m) in self
                    .async_results
                    .worktrees
                    .iter()
                    .enumerate()
                    .skip(offset)
                    .take(rows_avail)
                {
                    let selected = row == self.selected;
                    draw_single_line_item(surface, inner.x, row_y, inner.cols, &m.label, selected);
                    row_y += 1;
                }
                if self.async_results.worktrees.is_empty() {
                    let msg = seg(Tok::Slot(S::Ghost2), "No workspaces or worktrees matched");
                    seg::draw_line(
                        surface,
                        inner.x,
                        row_y,
                        inner.cols,
                        &Line::segs(vec![sp(1), msg]),
                        panel,
                    );
                }
            }
            PaletteMode::Files => {
                let offset = self.scroll_offset;
                let partial = self
                    .async_results
                    .partial_sources
                    .contains(&thegn_core::palette_search::Source::Files);
                for (row, m) in self
                    .async_results
                    .files
                    .iter()
                    .enumerate()
                    .skip(offset)
                    .take(rows_avail.saturating_sub(if partial { 1 } else { 0 }))
                {
                    let selected = row == self.selected;
                    draw_single_line_item(surface, inner.x, row_y, inner.cols, &m.path, selected);
                    row_y += 1;
                }
                if self.async_results.files.is_empty() && !self.searching {
                    let msg = seg(Tok::Slot(S::Ghost2), "No files matched");
                    seg::draw_line(
                        surface,
                        inner.x,
                        row_y,
                        inner.cols,
                        &Line::segs(vec![sp(1), msg]),
                        panel,
                    );
                    if partial {
                        row_y += 1;
                    }
                }
                if partial {
                    let msg = seg(Tok::Slot(S::Ghost2), "partial");
                    seg::draw_line(
                        surface,
                        inner.x,
                        row_y,
                        inner.cols,
                        &Line::segs(vec![sp(1), msg]),
                        panel,
                    );
                }
            }
            PaletteMode::Content => {
                let items_avail = rows_avail / 2;
                let offset = self.scroll_offset;
                for (row, m) in self
                    .async_results
                    .content
                    .iter()
                    .enumerate()
                    .skip(offset)
                    .take(items_avail)
                {
                    let selected = row == self.selected;
                    let primary = format!("{}:{}", m.path, m.line_no);
                    let context = m.line_text.trim().chars().take(60).collect::<String>();
                    draw_two_line_item(
                        surface, inner.x, row_y, inner.cols, &primary, &context, selected,
                    );
                    row_y += 2;
                }
                if self.async_results.content.is_empty() && !self.searching {
                    let msg = seg(Tok::Slot(S::Ghost2), "No matches");
                    seg::draw_line(
                        surface,
                        inner.x,
                        row_y,
                        inner.cols,
                        &Line::segs(vec![sp(1), msg]),
                        panel,
                    );
                }
            }
            PaletteMode::Git => {
                let offset = self.scroll_offset;
                for (row, m) in self
                    .async_results
                    .git
                    .iter()
                    .enumerate()
                    .skip(offset)
                    .take(rows_avail)
                {
                    let selected = row == self.selected;
                    let glyph = match m.kind {
                        GitRefKind::Branch | GitRefKind::RemoteBranch => "⎇ ",
                        GitRefKind::Tag => "⌖ ",
                        GitRefKind::Commit => "● ",
                        GitRefKind::Stash => "⟳ ",
                    };
                    let label = if m.kind == GitRefKind::RemoteBranch {
                        format!("{glyph}{} (remote)", m.name)
                    } else {
                        format!("{glyph}{}", m.name)
                    };
                    draw_single_line_item(surface, inner.x, row_y, inner.cols, &label, selected);
                    row_y += 1;
                }
                if self.async_results.git.is_empty() && !self.searching {
                    let msg = seg(Tok::Slot(S::Ghost2), "No git refs matched");
                    seg::draw_line(
                        surface,
                        inner.x,
                        row_y,
                        inner.cols,
                        &Line::segs(vec![sp(1), msg]),
                        panel,
                    );
                }
            }
            PaletteMode::Symbols => {
                let items_avail = rows_avail / 2;
                let offset = self.scroll_offset;
                for (row, m) in self
                    .async_results
                    .symbols
                    .iter()
                    .enumerate()
                    .skip(offset)
                    .take(items_avail)
                {
                    let selected = row == self.selected;
                    let primary = format!("{} {}", m.kind.as_deref().unwrap_or("fn"), m.symbol);
                    let context = format!("{}:{}", m.path, m.line_no);
                    draw_two_line_item(
                        surface, inner.x, row_y, inner.cols, &primary, &context, selected,
                    );
                    row_y += 2;
                }
                if self.async_results.symbols.is_empty() && !self.searching {
                    let msg = seg(Tok::Slot(S::Ghost2), "No symbols matched");
                    seg::draw_line(
                        surface,
                        inner.x,
                        row_y,
                        inner.cols,
                        &Line::segs(vec![sp(1), msg]),
                        panel,
                    );
                }
            }
            PaletteMode::Tasks => {
                let offset = self.scroll_offset;
                for (row, m) in self
                    .async_results
                    .tasks
                    .iter()
                    .enumerate()
                    .skip(offset)
                    .take(rows_avail)
                {
                    let selected = row == self.selected;
                    let label = format!("▸ {}  ({})", m.name, m.kind);
                    draw_single_line_item(surface, inner.x, row_y, inner.cols, &label, selected);
                    row_y += 1;
                }
                if self.async_results.tasks.is_empty() {
                    let msg = seg(Tok::Slot(S::Ghost2), "No tasks");
                    seg::draw_line(
                        surface,
                        inner.x,
                        row_y,
                        inner.cols,
                        &Line::segs(vec![sp(1), msg]),
                        panel,
                    );
                }
            }
            PaletteMode::Problems => {
                let offset = self.scroll_offset;
                for (row, m) in self
                    .async_results
                    .problems
                    .iter()
                    .enumerate()
                    .skip(offset)
                    .take(rows_avail)
                {
                    let selected = row == self.selected;
                    let glyph = match m.severity.as_str() {
                        "error" => "✖ ",
                        "warning" => "▲ ",
                        "info" => "ℹ ",
                        _ => "· ",
                    };
                    let msg = m.message.chars().take(48).collect::<String>();
                    let label = format!("{glyph}{}:{}  {msg}", m.file, m.line);
                    draw_single_line_item(surface, inner.x, row_y, inner.cols, &label, selected);
                    row_y += 1;
                }
                if self.async_results.problems.is_empty() {
                    let msg = seg(Tok::Slot(S::Ghost2), "No problems");
                    seg::draw_line(
                        surface,
                        inner.x,
                        row_y,
                        inner.cols,
                        &Line::segs(vec![sp(1), msg]),
                        panel,
                    );
                }
            }
            PaletteMode::Tests => {
                let offset = self.scroll_offset;
                for (row, m) in self
                    .async_results
                    .tests
                    .iter()
                    .enumerate()
                    .skip(offset)
                    .take(rows_avail)
                {
                    let selected = row == self.selected;
                    let glyph = match m.state.as_str() {
                        "pass" => "✓ ",
                        "fail" => "✗ ",
                        "running" => "… ",
                        "skip" => "○ ",
                        _ => "• ",
                    };
                    let label = format!("{glyph}{}", m.label);
                    draw_single_line_item(surface, inner.x, row_y, inner.cols, &label, selected);
                    row_y += 1;
                }
                if self.async_results.tests.is_empty() {
                    let msg = seg(Tok::Slot(S::Ghost2), "No tests");
                    seg::draw_line(
                        surface,
                        inner.x,
                        row_y,
                        inner.cols,
                        &Line::segs(vec![sp(1), msg]),
                        panel,
                    );
                }
            }
        }

        // Footer: navigation hints + match count with scroll position.
        if inner.rows >= 4 {
            let fy = inner.y + inner.rows - 2;
            seg::draw_line(surface, inner.x, fy, inner.cols, &rule, panel);
            let total = self.visible_count();
            let count_str = if sectioned {
                let offset = all_offset;
                if rendered_hit_count == 0 {
                    if total == 0 {
                        "0 matches".to_string()
                    } else {
                        async_range(offset, 0, total)
                    }
                } else {
                    async_range(offset, rendered_hit_count, total)
                }
            } else if total > MAX_ASYNC_ITEMS {
                let offset = if self.mode == PaletteMode::All || self.mode.source().is_some() {
                    all_offset
                } else {
                    self.scroll_offset
                };
                async_range(offset, rendered_hit_count, total)
            } else if self.mode == PaletteMode::Content
                && (!self.async_results.content_done || self.async_results.content_truncated)
            {
                format!("{total}+ matches")
            } else {
                format!("{total} matches")
            };
            let footer = Line::split(
                vec![
                    seg(Tok::Slot(S::Ghost2), "↑↓"),
                    seg(Tok::Slot(S::Ghost), " move   "),
                    seg(Tok::Slot(S::Ghost2), "↵"),
                    seg(Tok::Slot(S::Ghost), " open   "),
                    seg(Tok::Slot(S::Ghost2), "tab"),
                    seg(Tok::Slot(S::Ghost), " mode   "),
                    seg(Tok::Slot(S::Ghost2), "esc"),
                    seg(Tok::Slot(S::Ghost), " close"),
                ],
                vec![seg(Tok::Slot(S::Ghost3), count_str)],
            );
            seg::draw_line(surface, inner.x, fy + 1, inner.cols, &footer, panel);
        }
    }
}

fn palette_section_label(source: thegn_core::palette_search::Source) -> String {
    let text = match source {
        thegn_core::palette_search::Source::Actions => {
            crate::i18n_surface::PaletteText::SectionActions
        }
        thegn_core::palette_search::Source::Worktrees => {
            crate::i18n_surface::PaletteText::SectionWorktrees
        }
        thegn_core::palette_search::Source::Files => crate::i18n_surface::PaletteText::SectionFiles,
        thegn_core::palette_search::Source::TerminalOutput => {
            crate::i18n_surface::PaletteText::SectionTerminalOutput
        }
        thegn_core::palette_search::Source::PullRequests => {
            crate::i18n_surface::PaletteText::SectionPullRequests
        }
        thegn_core::palette_search::Source::Issues => {
            crate::i18n_surface::PaletteText::SectionIssues
        }
        thegn_core::palette_search::Source::Settings => {
            crate::i18n_surface::PaletteText::SectionSettings
        }
        thegn_core::palette_search::Source::Help => crate::i18n_surface::PaletteText::SectionHelp,
    };
    crate::i18n_surface::palette(text)
}

fn draw_single_line_item(
    surface: &mut Surface,
    x: usize,
    y: usize,
    cols: usize,
    label: &str,
    selected: bool,
) {
    let panel = Tok::Slot(S::Panel);
    let pad = if selected { Tok::SelAccent } else { panel };
    let name = if selected {
        seg(Tok::Slot(S::Text), label.to_string()).bold()
    } else {
        seg(Tok::Slot(S::Dim), label.to_string())
    };
    seg::draw_line(surface, x, y, cols, &Line::segs(vec![sp(1), name]), pad);
}

fn draw_two_line_item(
    surface: &mut Surface,
    x: usize,
    y: usize,
    cols: usize,
    primary: &str,
    secondary: &str,
    selected: bool,
) {
    let panel = Tok::Slot(S::Panel);
    let pad = if selected { Tok::SelAccent } else { panel };
    let name = if selected {
        seg(Tok::Slot(S::Text), primary.to_string()).bold()
    } else {
        seg(Tok::Slot(S::Dim), primary.to_string())
    };
    let ctx = seg(Tok::Slot(S::Ghost2), format!("  {secondary}"));
    seg::draw_line(surface, x, y, cols, &Line::segs(vec![sp(1), name]), pad);
    seg::draw_line(surface, x, y + 1, cols, &Line::segs(vec![ctx]), pad);
}

// ── Worker spawn functions ────────────────────────────────────────────────────

pub fn spawn_file_index_build(
    root: PathBuf,
    sg: u64,
    tx: UnboundedSender<AsyncSearchResult>,
    waker: termwiz::terminal::TerminalWaker,
    include_hidden: bool,
) {
    // The in-tree walker includes dotfiles and applies gitignore rules.
    let _ = include_hidden;
    tokio::task::spawn_blocking(move || {
        // Build the synchronous path snapshot for this worktree.
        crate::fff_backend::rebuild(&root);
        // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
        let _ = tx.send(AsyncSearchResult::FileIndexReady {
            sg,
            index: Arc::new(Vec::new()),
            root,
        });
        let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
    });
}

pub(crate) fn spawn_file_search_cancellable(
    job: FileSearchJob,
    waker: termwiz::terminal::TerminalWaker,
) {
    spawn_file_search_with(
        job,
        move || {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        },
        |root, query, max| {
            crate::fff_backend::file_search(&root, &query, max)
                .into_iter()
                .map(|hit| FileMatch {
                    path: hit.path.into(),
                    rel_path: hit.rel_path,
                    score: hit.score,
                })
                .collect()
        },
    );
}

fn spawn_file_deadline<W>(
    deadline: std::time::Instant,
    sg: u64,
    tx: UnboundedSender<AsyncSearchResult>,
    wake: W,
    cancel: CancelToken,
) where
    W: Fn() + Send + 'static,
{
    tokio::spawn(async move {
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        let _cancel_registration = if let Ok(registration) = cancel.on_cancel(move || {
            // Best effort: the receiver may already have completed.
            let _ = cancel_tx.send(());
        }) {
            registration
        } else {
            return;
        };
        tokio::select! {
            () = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                cancel.cancel();
                let _ = tx.send(AsyncSearchResult::ProviderPartial {
                    sg,
                    source: thegn_core::palette_search::Source::Files,
                });
                wake();
            }
            _ = cancel_rx => {}
        }
    });
}

pub(crate) struct FileSearchJob {
    pub(crate) root: PathBuf,
    pub(crate) query: String,
    pub(crate) sg: u64,
    pub(crate) max_results: usize,
    pub(crate) tx: UnboundedSender<AsyncSearchResult>,
    pub(crate) cancel: CancelToken,
    pub(crate) deadline: std::time::Instant,
}

fn spawn_file_search_with<F, W>(job: FileSearchJob, wake: W, search: F)
where
    F: FnOnce(PathBuf, String, usize) -> Vec<FileMatch> + Send + 'static,
    W: Fn() + Send + 'static,
{
    spawn_file_search_with_wake(job, wake, search);
}

fn spawn_file_search_with_wake<F, W>(job: FileSearchJob, wake: W, search: F)
where
    F: FnOnce(PathBuf, String, usize) -> Vec<FileMatch> + Send + 'static,
    W: Fn() + Send + 'static,
{
    let FileSearchJob {
        root,
        query,
        sg,
        max_results,
        tx,
        cancel,
        deadline,
    } = job;
    let worker_cancel = cancel.clone();
    let worker = tokio::task::spawn_blocking(move || {
        if worker_cancel.is_cancelled() {
            return None;
        }
        let matches = search(root, query, max_results);
        (!worker_cancel.is_cancelled()).then_some(matches)
    });
    tokio::spawn(async move {
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        let _cancel_registration = if let Ok(registration) = cancel.on_cancel(move || {
            // Best effort: the receiver may already have completed.
            let _ = cancel_tx.send(());
        }) {
            registration
        } else {
            return;
        };
        let completed = tokio::select! {
            result = tokio::time::timeout(
                deadline.saturating_duration_since(std::time::Instant::now()),
                worker,
            ) => Some(result),
            _ = cancel_rx => None,
        };
        let Some(completed) = completed else {
            return;
        };
        let result = match completed {
            Ok(Ok(Some(matches))) => AsyncSearchResult::FileMatches { sg, matches },
            _ => {
                cancel.cancel();
                AsyncSearchResult::ProviderPartial {
                    sg,
                    source: thegn_core::palette_search::Source::Files,
                }
            }
        };
        let _ = tx.send(result); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
        wake();
    });
}

/// Inputs for one content (grep) query; see `spawn_content_search`.
pub(crate) struct ContentSearchJob {
    pub(crate) root: PathBuf,
    pub(crate) query: String,
    pub(crate) sg: u64,
    pub(crate) max_results: usize,
    /// `[palette] content_search_hidden`: walk dotfiles too.
    pub(crate) include_hidden: bool,
    /// Cancelled when a newer query supersedes this one; the walk stops and
    /// nothing is sent.
    pub(crate) cancel: CancelToken,
}

pub(crate) fn spawn_content_search(
    job: ContentSearchJob,
    tx: UnboundedSender<AsyncSearchResult>,
    waker: termwiz::terminal::TerminalWaker,
) {
    let ContentSearchJob {
        root,
        query,
        sg,
        max_results,
        include_hidden,
        cancel,
    } = job;
    tokio::task::spawn_blocking(move || {
        if cancel.is_cancelled() {
            return;
        }
        // Publish bounded batches as the walk finds them, polling cancellation
        // between files. The generation check drops superseded batches.
        let is_cancelled = || cancel.is_cancelled();
        let mut published = 0usize;
        // Ask for one sentinel hit past the cap so `truncated` means a match
        // was actually omitted; batches never publish past the cap.
        let hits = crate::fff_backend::content_search_with_batches(
            &root,
            &query,
            max_results.saturating_add(1),
            include_hidden,
            &is_cancelled,
            |mut batch| {
                if cancel.is_cancelled() {
                    return;
                }
                batch.truncate(max_results.saturating_sub(published));
                if batch.is_empty() {
                    return;
                }
                published += batch.len();
                let matches = batch
                    .into_iter()
                    .map(|hit| ContentMatch {
                        path: hit.path,
                        rel_path: hit.rel_path,
                        line_no: hit.line_no,
                        line_text: hit.line_text,
                    })
                    .collect();
                // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                let _ = tx.send(AsyncSearchResult::ContentMatches {
                    sg,
                    matches,
                    done: false,
                    truncated: false,
                });
                let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
            },
        );
        if cancel.is_cancelled() {
            // Superseded: drain_results would discard the stale generation.
            return;
        }
        let truncated = hits.len() > max_results;
        let matches = hits
            .into_iter()
            .take(max_results)
            .skip(published)
            .map(|hit| ContentMatch {
                path: hit.path,
                rel_path: hit.rel_path,
                line_no: hit.line_no,
                line_text: hit.line_text,
            })
            .collect();
        // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
        let _ = tx.send(AsyncSearchResult::ContentMatches {
            sg,
            matches,
            done: true,
            truncated,
        });
        let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
    });
}

// off-loop: the entire body runs inside spawn_blocking.
pub fn spawn_git_search(
    root: PathBuf,
    query: String,
    sg: u64,
    tx: UnboundedSender<AsyncSearchResult>,
    waker: termwiz::terminal::TerminalWaker,
) {
    tokio::task::spawn_blocking(move || {
        let matches = collect_git_matches(&root, &query);
        let _ = tx.send(AsyncSearchResult::GitMatches { sg, matches }); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
        let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
    });
}

/// Shell line that pops the stash a `git-stash:<idx>` palette key names.
///
/// Plain `pop` (no `--index`): `--index` refuses the whole pop when the
/// stash's index cannot be reapplied cleanly, where plain `pop` succeeds. The
/// stash is named explicitly as `stash@{N}`. `None` when `idx` is not a stash
/// number, so nothing from the key reaches the shell unvalidated.
pub(crate) fn stash_pop_command(worktree: &std::path::Path, idx: &str) -> Option<String> {
    if idx.is_empty() || !idx.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(format!(
        "git -C {} stash pop {}\n",
        thegn_core::util::sh_quote(&worktree.display().to_string()),
        thegn_core::util::sh_quote(&format!("stash@{{{idx}}}")),
    ))
}

#[expect(clippy::disallowed_methods)]
fn collect_git_matches(root: &std::path::Path, query: &str) -> Vec<GitRefMatch> {
    let mut matches: Vec<GitRefMatch> = Vec::new();
    let q_lower = query.to_ascii_lowercase();

    // Full ref names preserve their namespace through classification and dispatch.
    if let Ok(out) = thegn_core::util::git_cmd(root)
        .args([
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads/",
            "refs/remotes/",
            "refs/tags/",
        ])
        .output()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let full = line.trim();
            let Some((kind, name)) = classify_ref(full) else {
                continue;
            };
            let name_lower = name.to_ascii_lowercase();
            if !q_lower.is_empty() && !name_lower.contains(&q_lower) {
                continue;
            }
            matches.push(GitRefMatch {
                kind,
                name: name.to_string(),
                extra: full.to_string(),
            });
            if matches.len() >= 100 {
                break;
            }
        }
    }

    // Recent commits (last 50)
    if let Ok(out) = thegn_core::util::git_cmd(root)
        .args(["log", "--oneline", "-50", "--no-decorate"])
        .output()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some((sha, msg)) = line.split_once(' ') {
                let haystack = format!("{sha} {msg}").to_ascii_lowercase();
                if !q_lower.is_empty() && !haystack.contains(&q_lower) {
                    continue;
                }
                matches.push(GitRefMatch {
                    kind: GitRefKind::Commit,
                    name: format!("{sha} {msg}"),
                    extra: sha.to_string(),
                });
            }
        }
    }

    // Stash list
    if let Ok(out) = thegn_core::util::git_cmd(root)
        .args(["stash", "list"])
        .output()
    {
        for (idx, line) in String::from_utf8_lossy(&out.stdout).lines().enumerate() {
            let line_lower = line.to_ascii_lowercase();
            if !q_lower.is_empty() && !line_lower.contains(&q_lower) {
                continue;
            }
            // line format: "stash@{0}: ..."
            let name = line
                .split_once(": ")
                .map(|x| x.1)
                .unwrap_or(line)
                .to_string();
            matches.push(GitRefMatch {
                kind: GitRefKind::Stash,
                name,
                extra: idx.to_string(),
            });
        }
    }
    matches
}

/// Classify a full ref name (`refs/heads/…`, `refs/remotes/…`, `refs/tags/…`)
/// by its namespace and return the short name. Lightweight tags point straight
/// at a commit, so the object type cannot tell a tag from a branch; and local
/// branches may contain `/`. Anything outside the three namespaces (e.g.
/// `refs/stash`, listed separately) yields `None`.
fn classify_ref(full: &str) -> Option<(GitRefKind, &str)> {
    let (kind, name) = if let Some(n) = full.strip_prefix("refs/heads/") {
        (GitRefKind::Branch, n)
    } else if let Some(n) = full.strip_prefix("refs/remotes/") {
        (GitRefKind::RemoteBranch, n)
    } else {
        (GitRefKind::Tag, full.strip_prefix("refs/tags/")?)
    };
    (!name.is_empty()).then_some((kind, name))
}

pub(crate) struct SymbolSearchContext {
    tx: UnboundedSender<AsyncSearchResult>,
    waker: termwiz::terminal::TerminalWaker,
    cancel: CancelToken,
}

pub(crate) fn spawn_symbol_search(
    root: PathBuf,
    query: String,
    sg: u64,
    max_results: usize,
    lsp: std::sync::Arc<crate::lsp::LspInner>,
    context: SymbolSearchContext,
) {
    tokio::task::spawn_blocking(move || {
        let SymbolSearchContext { tx, waker, cancel } = context;
        // 1. Fast path (LSP-less): the tree-sitter entity index, ahead of the
        //    regex sweep, so a worktree crawled by the index answers structurally
        //    before the coarse grep — then the regex sweep fills any gaps. Both
        //    always run (the fallbacks when no server is available) and the merged
        //    result is sent immediately so the palette shows results without
        //    waiting on a language server.
        let (regex_hits, keys) = regex_symbol_sweep(&lsp, &root, &query, max_results);
        let index_hits = index_symbol_matches(&root, &query, max_results);
        let non_lsp = merge_symbol_hits(
            index_hits.into_iter().chain(regex_hits.iter().cloned()),
            max_results,
        );
        // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
        let _ = tx.send(AsyncSearchResult::SymbolMatches {
            sg,
            matches: non_lsp.clone(),
        });
        let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path

        // 2. Upgrade: query each present language's already-running server (never
        //    starting one) for workspace symbols, and re-send LSP-first results
        //    when richer.
        if cancel.is_cancelled() {
            return;
        }
        let lsp_hits = lsp_workspace_symbols(&lsp, &root, &query, &keys, &cancel);
        if !lsp_hits.is_empty() {
            let merged = merge_symbol_hits(lsp_hits.into_iter().chain(non_lsp), max_results);
            // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
            let _ = tx.send(AsyncSearchResult::SymbolMatches {
                sg,
                matches: merged,
            });
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });
}

/// A regex symbol sweep over the worktree's code files. Returns the matches plus
/// the set of LSP **registry keys** encountered (to drive the LSP upgrade) —
/// resolved through the registry, so an arbitrary registered language (`zig`,
/// `clangd`, …) drives the upgrade the same as a built-in.
fn regex_symbol_sweep(
    lsp: &crate::lsp::LspInner,
    root: &std::path::Path,
    query: &str,
    max_results: usize,
) -> (Vec<SymbolMatch>, std::collections::HashSet<String>) {
    let code_exts = &[
        "rs", "py", "ts", "tsx", "js", "jsx", "go", "c", "cpp", "h", "java", "kt", "swift", "rb",
        "php", "cs", "zig", "ex", "exs",
    ];

    // Embed the (escaped) query directly into the declaration regex so the
    // grep returns only definitions whose name contains the query — far fewer
    // matches to sift than grepping every definition. Case-insensitive; group 3
    // is the identifier.
    let ident = if query.is_empty() {
        r"\w+".to_string()
    } else {
        format!(r"\w*{}\w*", regex::escape(query))
    };
    let sym_pat = format!(
        r"(?i)^\s*(pub\s+)?(async\s+)?(?:fn|def|class|func|function|struct|impl|type|interface|enum)\s+({ident})"
    );
    let Ok(re) = regex::Regex::new(&sym_pat) else {
        return (Vec::new(), std::collections::HashSet::new());
    };

    let mut all: Vec<SymbolMatch> = Vec::new();
    let mut keys = std::collections::HashSet::new();
    // Overscan a little (grep caps by match count, not by relevance) then trim.
    for (rel, line_no, line) in crate::fff_backend::regex_grep(root, &sym_pat, max_results * 4) {
        if all.len() >= max_results {
            break;
        }
        let ext = std::path::Path::new(&rel)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !code_exts.contains(&ext.as_str()) {
            continue;
        }
        let Some(caps) = re.captures(&line) else {
            continue;
        };
        let symbol = caps
            .get(3)
            .map(|m| m.as_str())
            .unwrap_or("")
            .trim_matches('{')
            .to_string();
        if symbol.is_empty() {
            continue;
        }
        if let Some(k) = lsp.resolve_key(&rel) {
            keys.insert(k);
        }
        let hit = caps.get(0).map(|m| m.as_str()).unwrap_or(&line);
        all.push(SymbolMatch {
            path: rel,
            line_no,
            symbol,
            kind: keyword_kind(hit),
        });
    }
    all.truncate(max_results);
    (all, keys)
}

/// Consult the worktree entity index (tree-sitter, LSP-less) for symbols whose
/// name contains `query`. Empty when the index has not been built (no crawl /
/// `[semantic] worktree_index = false`), so it never fabricates. Off the loop
/// like the rest of `spawn_symbol_search`.
fn index_symbol_matches(
    root: &std::path::Path,
    query: &str,
    max_results: usize,
) -> Vec<SymbolMatch> {
    let Ok(db) = thegn_core::db::Db::open() else {
        return Vec::new();
    };
    crate::repo_index::index_symbol_matches(root, query, max_results, &db)
        .into_iter()
        .map(|(path, line_no, symbol, kind)| SymbolMatch {
            path,
            line_no,
            symbol,
            kind: Some(kind.to_string()),
        })
        .collect()
}

/// Merge symbol hits from several sources in priority order (first wins on a
/// `(path, line)` collision), capped at `max_results`.
fn merge_symbol_hits(
    hits: impl IntoIterator<Item = SymbolMatch>,
    max_results: usize,
) -> Vec<SymbolMatch> {
    let mut seen: std::collections::HashSet<(String, u64)> = std::collections::HashSet::new();
    let mut out = Vec::new();
    for m in hits {
        if out.len() >= max_results {
            break;
        }
        if seen.insert((m.path.clone(), m.line_no)) {
            out.push(m);
        }
    }
    out
}

/// Map the matched declaration keyword to a short kind label.
fn keyword_kind(hit: &str) -> Option<String> {
    let kw = hit.split_whitespace().find(|w| {
        matches!(
            *w,
            "fn" | "def"
                | "class"
                | "func"
                | "function"
                | "struct"
                | "impl"
                | "type"
                | "interface"
                | "enum"
        )
    })?;
    Some(
        match kw {
            "struct" => "struct",
            "class" => "class",
            "impl" => "impl",
            "type" => "type",
            "interface" => "interface",
            "enum" => "enum",
            _ => "fn",
        }
        .to_string(),
    )
}

/// Query the already-live server of each present language for workspace symbols,
/// in parallel. Never starts a server.
pub(crate) fn lsp_workspace_symbols(
    lsp: &crate::lsp::LspInner,
    root: &std::path::Path,
    query: &str,
    keys: &std::collections::HashSet<String>,
    cancel: &CancelToken,
) -> Vec<SymbolMatch> {
    // Sorted, so the merged order does not depend on hash iteration.
    let mut keys: Vec<&String> = keys.iter().collect();
    keys.sort_unstable();
    let per_key: Vec<Vec<SymbolInfo>> = std::thread::scope(|scope| {
        // Each thread takes its own admission permit: one thread collecting
        // them all would wait on permits it holds itself past the per-root cap.
        let handles: Vec<_> = keys
            .into_iter()
            .filter_map(|key| {
                std::thread::Builder::new()
                    .name("thegn-lsp-sym".into())
                    .spawn_scoped(scope, move || {
                        if cancel.is_cancelled() {
                            return Vec::new();
                        }
                        let Ok(Some(client)) = lsp.live_client(root, key, Some(cancel)) else {
                            return Vec::new();
                        };
                        client
                            .workspace_symbols_with(query, cancel)
                            .unwrap_or_default()
                    })
                    .ok() // best-effort: a failed spawn only loses this key's upgrade
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|handle| handle.join().ok())
            .collect()
    });
    let mut hits = Vec::new();
    for s in per_key.into_iter().flatten() {
        let path = s
            .location
            .path
            .strip_prefix(root)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| s.location.path.to_string_lossy().into_owned());
        hits.push(SymbolMatch {
            path,
            line_no: s.location.line_1based() as u64,
            symbol: s.name,
            kind: Some(s.kind.label().to_string()),
        });
    }
    hits
}

// ── Search dispatch ───────────────────────────────────────────────────────────

/// Map a `TaskKind` to the short label shown in the Tasks search rows.
fn task_kind_str(k: &thegn_core::config::TaskKind) -> &'static str {
    use thegn_core::config::TaskKind::{Build, Custom, Lint, Run, Test};
    match k {
        Custom => "custom",
        Test => "test",
        Build => "build",
        Lint => "lint",
        Run => "run",
    }
}

/// Severity → the lowercase tag the Problems search rows key their glyph on.
fn severity_str(s: crate::panel::Severity) -> &'static str {
    use crate::panel::Severity::{Error, Hint, Info, Warning};
    match s {
        Error => "error",
        Warning => "warning",
        Info => "info",
        Hint => "hint",
    }
}

/// TestState → the lowercase tag the Tests search rows key their glyph on.
fn test_state_str(s: &crate::panel::TestState) -> &'static str {
    use crate::panel::TestState::{Fail, Pass, Running, Skip, Unknown};
    match s {
        Pass => "pass",
        Fail => "fail",
        Skip => "skip",
        Running => "running",
        Unknown => "",
    }
}

/// Dispatch a search query to the right provider based on the current palette
/// mode. Local tasks/problems/tests remain synchronous; All, worktrees and
/// other providers dispatch bounded workers that wake the loop on completion.
/// (Extracted from `run.rs` — god-file ratchet.)
#[allow(clippy::too_many_arguments)]
pub fn kick_palette_search(
    session: &mut PaletteSession,
    mode: PaletteMode,
    file_index: Option<&FileIndex>,
    worktree_root: PathBuf,
    cfg: &thegn_core::config::Config,
    remote_or_stream: bool,
    target_pane: u32,
    foreground_pid: Option<u32>,
    sealed: bool,
    lsp: std::sync::Arc<crate::lsp::LspInner>,
    panel: &crate::panel::PanelData,
    tests: &crate::panel::TestPanelState,
    waker: &termwiz::terminal::TerminalWaker,
) {
    // Remember a waker so `drain_results` can pulse the loop after re-queueing a
    // `FileIndexReady` it can't apply itself.
    session.waker = Some(waker.clone());
    let (_, inner_query) = PaletteMode::parse(&session.raw_query);
    let query = inner_query.to_string();
    let sg = session.search_gen;
    let tx = session.result_tx.clone();
    let max_content = cfg.palette.content_max_results;
    let max_file = cfg.palette.file_max_results;
    let max_sym = cfg.palette.symbol_max_results;
    let hidden = cfg.palette.content_search_hidden;

    if mode != PaletteMode::Symbols {
        session.symbol_search.0.cancel();
    }
    if mode != PaletteMode::Files {
        session.file_search.0.cancel();
    }
    if mode != PaletteMode::Content {
        session.content_search.0.cancel();
    }
    if mode != PaletteMode::History {
        session.history_search.0.cancel();
    }

    match mode {
        PaletteMode::All => {
            // Already updated synchronously in apply_query; nothing to do.
        }
        PaletteMode::Actions
        | PaletteMode::Help
        | PaletteMode::Settings
        | PaletteMode::PullRequests
        | PaletteMode::Issues
        | PaletteMode::TerminalOutput => {
            // These modes filter the main palette's in-memory source snapshot.
        }
        PaletteMode::History => {
            session.history_target = Some((target_pane, worktree_root.clone()));
            let all_history = query.starts_with('*');
            let query = query.strip_prefix('*').unwrap_or(&query).to_owned();
            if let Some(hint) =
                crate::atuin_history::state_hint(cfg.palette.atuin_history, false, true)
            {
                session.async_results.history_hint = Some(hint.to_owned());
                session.searching = false;
                return;
            }
            session.async_results.history_hint = None;
            let cancel = session.history_search.replace();
            crate::atuin_history::spawn_search(crate::atuin_history::SearchRequest {
                query,
                cwd: worktree_root,
                all_history,
                remote_or_stream,
                sealed: sealed || cfg.sandbox.profile.hides_home(),
                foreground_pid,
                sg,
                tx,
                waker: waker.clone(),
                cancel,
                deadline: std::time::Instant::now() + std::time::Duration::from_millis(300),
            });
        }
        // The frecency opener: filled synchronously from the palette's own
        // frecency-ordered item list — no I/O, no worker.
        PaletteMode::Worktrees => {
            session.fill_worktree_matches(&query);
        }
        PaletteMode::Files => {
            if query.is_empty() {
                return;
            }
            let deadline = std::time::Instant::now() + FILE_SEARCH_TIMEOUT;
            session.file_deadline = Some(deadline);
            session.focused_file_root = Some(worktree_root.clone());
            let cancel = session.file_search.replace();
            let deadline_waker = waker.clone();
            spawn_file_deadline(
                deadline,
                sg,
                tx.clone(),
                move || {
                    let _ = deadline_waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
                },
                cancel.clone(),
            );
            session
                .async_results
                .partial_sources
                .retain(|source| *source != thegn_core::palette_search::Source::Files);
            match file_index {
                Some(_idx) => {
                    // The path snapshot is ready; file_search rebuilds if its
                    // cache does not contain the current root.
                    spawn_file_search_cancellable(
                        FileSearchJob {
                            root: worktree_root,
                            query,
                            sg,
                            max_results: max_file,
                            tx,
                            cancel,
                            deadline,
                        },
                        waker.clone(),
                    );
                }
                None if session.index_building => {
                    // A build is already in flight; the FileIndexReady handler
                    // re-kicks the current query once it lands, so don't spawn a
                    // second full worktree scan for this keystroke.
                }
                None => {
                    // Build the snapshot first. Guard against spawning another
                    // scan per keystroke until this one lands.
                    session.index_building = true;
                    spawn_file_index_build(worktree_root, sg, tx, waker.clone(), hidden);
                }
            }
        }
        PaletteMode::Content => {
            if query.is_empty() {
                return;
            }
            session.async_results.content.clear();
            session.async_results.content_done = false;
            let cancel = session.content_search.replace();
            session.async_results.content_truncated = false;
            spawn_content_search(
                ContentSearchJob {
                    root: worktree_root,
                    query,
                    sg,
                    max_results: max_content,
                    include_hidden: hidden,
                    cancel,
                },
                tx,
                waker.clone(),
            );
        }
        PaletteMode::Git => {
            spawn_git_search(worktree_root, query, sg, tx, waker.clone());
        }
        PaletteMode::Symbols => {
            let cancel = session.symbol_search.replace();
            if query.is_empty() {
                return;
            }
            spawn_symbol_search(
                worktree_root,
                query,
                sg,
                max_sym,
                lsp,
                SymbolSearchContext {
                    tx,
                    waker: waker.clone(),
                    cancel,
                },
            );
        }
        // Local providers (item 523): filtered synchronously from in-memory
        // panel state — no async worker, no generation tag.
        PaletteMode::Tasks => {
            let q = query.to_lowercase();
            session.async_results.tasks = panel
                .task_specs
                .iter()
                .filter(|t| q.is_empty() || t.name.to_lowercase().contains(&q))
                .map(|t| TaskMatch {
                    name: t.name.clone(),
                    kind: task_kind_str(&t.kind).to_string(),
                })
                .collect();
        }
        PaletteMode::Problems => {
            let q = query.to_lowercase();
            session.async_results.problems = panel
                .diagnostics
                .iter()
                .filter(|d| {
                    q.is_empty()
                        || d.message.to_lowercase().contains(&q)
                        || d.file.to_lowercase().contains(&q)
                })
                .map(|d| ProblemMatch {
                    file: d.file.clone(),
                    line: d.line,
                    severity: severity_str(d.severity).to_string(),
                    message: d.message.clone(),
                })
                .collect();
        }
        PaletteMode::Tests => {
            let q = query.to_lowercase();
            session.async_results.tests = tests
                .nodes
                .iter()
                .filter(|n| n.kind == crate::panel::TestNodeKind::Test && !n.placeholder)
                .filter(|n| q.is_empty() || n.label.to_lowercase().contains(&q))
                .map(|n| {
                    let (path, line) = n
                        .location
                        .as_ref()
                        .map(|l| (l.path.clone(), l.line as u64))
                        .unwrap_or_default();
                    TestMatch {
                        label: n.label.clone(),
                        path,
                        line,
                        state: test_state_str(&n.state).to_string(),
                    }
                })
                .collect();
        }
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_parse_all() {
        let (mode, inner) = PaletteMode::parse("hello");
        assert_eq!(mode, PaletteMode::All);
        assert_eq!(inner, "hello");
    }

    #[test]
    fn mode_parse_files() {
        let (mode, inner) = PaletteMode::parse(">foo");
        assert_eq!(mode, PaletteMode::Files);
        assert_eq!(inner, "foo");
    }

    #[test]
    fn mode_parse_content() {
        let (mode, inner) = PaletteMode::parse("/ error");
        assert_eq!(mode, PaletteMode::Content);
        assert_eq!(inner, "error");
    }

    #[test]
    fn mode_parse_git() {
        let (mode, inner) = PaletteMode::parse("@main");
        assert_eq!(mode, PaletteMode::Git);
        assert_eq!(inner, "main");
    }

    #[test]
    fn mode_parse_symbols() {
        let (mode, inner) = PaletteMode::parse("#fn_name");
        assert_eq!(mode, PaletteMode::Symbols);
        assert_eq!(inner, "fn_name");
    }

    #[test]
    fn history_prefix_reset_clears_both_characters() {
        // `h:` is a main-palette prefix; a scoped palette keeps it as text.
        let mut session = PaletteSession::new_main(Vec::new());
        session.push_char('h');
        let (mode, query) = session.push_char(':');
        assert_eq!(mode, PaletteMode::History);
        assert!(query.is_empty());
        let (mode, query) = session.backspace();
        assert_eq!((mode, query.as_str()), (PaletteMode::All, ""));

        session.push_char('h');
        session.push_char(':');
        let reset = session.escape_empty_prefix();
        assert_eq!(reset, Some((PaletteMode::All, String::new())));
    }

    #[test]
    fn history_hints_keep_a_row_and_scrolled_ranges_count_commands() {
        assert!(history_has_status_row(true, true, false));
        assert!(history_has_status_row(false, true, false));
        assert!(!history_has_status_row(false, false, false));
        assert_eq!(history_command_rows(8, true), 7);
        assert_eq!(history_command_rows(8, false), 8);
        assert_eq!(async_range(4, 8, 50), "5-12/50");
    }

    #[test]
    fn mode_parse_table_covers_all_prefixes_and_literal_leading_text() {
        let cases = [
            ("~value", PaletteMode::Worktrees, "value"),
            (">value", PaletteMode::Files, "value"),
            ("/ value", PaletteMode::Content, "value"),
            ("@value", PaletteMode::Git, "value"),
            ("#value", PaletteMode::Symbols, "value"),
            ("!value", PaletteMode::Tasks, "value"),
            ("$value", PaletteMode::Problems, "value"),
            ("%value", PaletteMode::Tests, "value"),
            (":value", PaletteMode::Actions, "value"),
            ("?value", PaletteMode::Help, "value"),
            ("=value", PaletteMode::Settings, "value"),
            ("^value", PaletteMode::PullRequests, "value"),
            ("&value", PaletteMode::Issues, "value"),
            ("|value", PaletteMode::TerminalOutput, "value"),
            ("h:value", PaletteMode::History, "value"),
        ];
        for (raw, expected_mode, expected_query) in cases {
            assert_eq!(
                PaletteMode::parse(raw),
                (expected_mode, expected_query),
                "{raw}"
            );
            assert_eq!(
                PaletteMode::parse(&format!("{}{}", expected_mode.prefix(), expected_query)).0,
                expected_mode
            );
        }
        assert_eq!(PaletteMode::parse(" :value"), (PaletteMode::All, " :value"));
        assert_eq!(PaletteMode::parse("*value"), (PaletteMode::All, "*value"));
    }

    #[test]
    fn every_palette_mode_prefix_is_documented_ratchet() {
        let docs = include_str!("../../../docs/help/command-palette.md");
        let (_, body) = thegn_core::help::frontmatter::parse(docs).expect("valid help frontmatter");
        let blocks = thegn_core::help::markdown::parse(body);
        let rows = blocks
            .iter()
            .find_map(|block| match block {
                thegn_core::help::Block::Table { rows, .. } => Some(rows),
                _ => None,
            })
            .expect("prefix table parses as embedded help Markdown");
        let modes = [
            PaletteMode::All,
            PaletteMode::Actions,
            PaletteMode::Worktrees,
            PaletteMode::Files,
            PaletteMode::Content,
            PaletteMode::Git,
            PaletteMode::Symbols,
            PaletteMode::Tasks,
            PaletteMode::Problems,
            PaletteMode::Tests,
            PaletteMode::Help,
            PaletteMode::Settings,
            PaletteMode::PullRequests,
            PaletteMode::Issues,
            PaletteMode::TerminalOutput,
            PaletteMode::History,
        ];
        for mode in modes {
            let expected_prefix = match mode {
                PaletteMode::All => "",
                PaletteMode::Actions => ":",
                PaletteMode::Worktrees => "~",
                PaletteMode::Files => ">",
                PaletteMode::Content => "/",
                PaletteMode::Git => "@",
                PaletteMode::Symbols => "#",
                PaletteMode::Tasks => "!",
                PaletteMode::Problems => "$",
                PaletteMode::Tests => "%",
                PaletteMode::Help => "?",
                PaletteMode::Settings => "=",
                PaletteMode::PullRequests => "^",
                PaletteMode::Issues => "&",
                PaletteMode::TerminalOutput => "|",
                PaletteMode::History => "h:",
            };
            let prefix = mode.prefix();
            assert_eq!(prefix, expected_prefix, "update this ratchet for {mode:?}");
            let expected_cell = if prefix.is_empty() {
                thegn_core::help::Inline::Italic("(none)".to_string())
            } else {
                thegn_core::help::Inline::Code(prefix.to_string())
            };
            let documented = rows.iter().any(|row| {
                row.first()
                    .is_some_and(|cell| cell.as_slice() == std::slice::from_ref(&expected_cell))
            });
            assert!(
                documented,
                "palette prefix {prefix:?} for {mode:?} is missing from command-palette.md"
            );
        }
    }

    #[test]
    fn mode_cycle() {
        // Actions follow All, then the frecency worktree opener.
        assert_eq!(PaletteMode::All.cycle(), PaletteMode::Actions);
        assert_eq!(PaletteMode::Actions.cycle(), PaletteMode::Worktrees);
        assert_eq!(PaletteMode::Worktrees.cycle(), PaletteMode::Files);
        // Symbols leads into the local providers before wrapping to All.
        assert_eq!(PaletteMode::Symbols.cycle(), PaletteMode::Tasks);
        assert_eq!(PaletteMode::Tasks.cycle(), PaletteMode::Tests);
        assert_eq!(PaletteMode::Tests.cycle(), PaletteMode::Problems);
        assert_eq!(PaletteMode::Problems.cycle(), PaletteMode::Help);
        assert_eq!(PaletteMode::TerminalOutput.cycle(), PaletteMode::History);
        assert_eq!(PaletteMode::History.cycle(), PaletteMode::All);
        // The full cycle visits every mode exactly once and returns home.
        let mut seen = vec![PaletteMode::All];
        let mut m = PaletteMode::All;
        for _ in 0..16 {
            m = m.cycle();
            seen.push(m);
        }
        assert_eq!(seen.first(), seen.last());
        assert_eq!(seen.len(), 17, "16 modes + wrap");
        for (index, mode) in seen[..16].iter().enumerate() {
            assert!(!seen[..index].contains(mode), "duplicate mode {mode:?}");
        }
    }

    #[test]
    fn mode_parse_worktrees() {
        let (mode, inner) = PaletteMode::parse("~api");
        assert_eq!(mode, PaletteMode::Worktrees);
        assert_eq!(inner, "api");
        assert!(PaletteMode::Worktrees.is_local());
    }

    #[test]
    fn worktrees_mode_filters_palette_nav_items_by_frecency_order() {
        use crate::palette::PaletteItem;
        // build_palette hands items over already frecency-ordered; the mode
        // must keep that order for an empty query and drop non-nav rows.
        let mut s = PaletteSession::new(vec![
            PaletteItem::new("wt:/repo\trepo/feat", "⎇ feat"),
            PaletteItem::new("new-worktree", "New worktree"),
            PaletteItem::new("tab:repo/home", "→ repo/home"),
            PaletteItem::new("repo:/other", "✦ other"),
        ]);
        s.mode = PaletteMode::Worktrees;
        s.fill_worktree_matches("");
        let keys: Vec<&str> = s
            .async_results
            .worktrees
            .iter()
            .map(|m| m.key.as_str())
            .collect();
        assert_eq!(
            keys,
            vec!["wt:/repo\trepo/feat", "tab:repo/home", "repo:/other"]
        );
        // The dispatch key is the item key itself — the existing switch path.
        assert_eq!(s.selected_key(), Some("wt:/repo\trepo/feat".into()));
        // A query nucleo-filters the labels.
        s.fill_worktree_matches("other");
        let keys: Vec<&str> = s
            .async_results
            .worktrees
            .iter()
            .map(|m| m.key.as_str())
            .collect();
        assert_eq!(keys, vec!["repo:/other"]);
        // No match: empty, and selection dispatches nothing.
        s.fill_worktree_matches("zzz-no-match");
        assert!(s.async_results.worktrees.is_empty());
        assert_eq!(s.selected_key(), None);
    }

    #[test]
    fn mode_parse_local_providers() {
        // Item 523: the three new prefixes.
        assert_eq!(PaletteMode::parse("!build").0, PaletteMode::Tasks);
        assert_eq!(PaletteMode::parse("!build").1, "build");
        assert_eq!(PaletteMode::parse("$err").0, PaletteMode::Problems);
        assert_eq!(PaletteMode::parse("%my_test").0, PaletteMode::Tests);
        assert!(PaletteMode::Tasks.is_local());
        assert!(PaletteMode::Problems.is_local());
        assert!(PaletteMode::Tests.is_local());
        assert!(!PaletteMode::Files.is_local());
    }

    #[test]
    fn selected_key_local_providers() {
        let mut s = PaletteSession::new(vec![]);
        s.mode = PaletteMode::Tasks;
        s.async_results.tasks.push(TaskMatch {
            name: "test".into(),
            kind: "test".into(),
        });
        assert_eq!(s.selected_key(), Some("run-task:test".into()));

        s.mode = PaletteMode::Problems;
        s.async_results.problems.push(ProblemMatch {
            file: "src/a.rs".into(),
            line: 12,
            severity: "error".into(),
            message: "boom".into(),
        });
        assert_eq!(s.selected_key(), Some("open-file:src/a.rs:12".into()));

        s.mode = PaletteMode::Tests;
        s.async_results.tests.push(TestMatch {
            label: "it_works".into(),
            path: "tests/x.rs".into(),
            line: 7,
            state: "pass".into(),
        });
        assert_eq!(s.selected_key(), Some("open-file:tests/x.rs:7".into()));
        // A test with no location is inert (no dispatch key).
        s.async_results.tests.clear();
        s.async_results.tests.push(TestMatch {
            label: "no_loc".into(),
            path: String::new(),
            line: 0,
            state: "fail".into(),
        });
        assert_eq!(s.selected_key(), None);
    }

    #[test]
    fn palette_session_push_char_detects_mode() {
        let mut s = PaletteSession::new(vec![]);
        let (mode, inner) = s.push_char('>');
        assert_eq!(mode, PaletteMode::Files);
        assert_eq!(inner, "");
    }

    #[test]
    fn palette_session_backspace_restores_all() {
        let mut s = PaletteSession::new(vec![]);
        s.push_char('>');
        let (mode, _) = s.backspace();
        assert_eq!(mode, PaletteMode::All);
    }

    #[test]
    fn escape_and_backspace_on_prefix_only_restore_all_before_dismissal() {
        let mut session = PaletteSession::new_main(vec![crate::palette::PaletteItem::new(
            "new-pane", "New pane",
        )]);
        session.push_char('?');
        assert_eq!(
            session.escape_empty_prefix(),
            Some((PaletteMode::All, String::new()))
        );
        assert_eq!(session.mode, PaletteMode::All);

        session.push_char(':');
        assert_eq!(session.backspace(), (PaletteMode::All, String::new()));
        assert_eq!(session.mode, PaletteMode::All);
        assert_eq!(session.escape_empty_prefix(), None);
    }

    #[test]
    fn source_prefix_lifts_all_mode_section_cap() {
        let items = (0..7)
            .map(|index| {
                crate::palette::PaletteItem::new(format!("action-{index}"), "Needle action")
            })
            .collect();
        let mut session = PaletteSession::new_main(items);
        for ch in "needle".chars() {
            session.push_char(ch);
        }
        assert_eq!(session.visible_count(), 6);
        session.raw_query.insert(0, ':');
        session.apply_query();
        assert_eq!(session.mode, PaletteMode::Actions);
        assert_eq!(session.visible_count(), 7);
        session.move_down();
        assert_eq!(session.selected_key().as_deref(), Some("action-1"));
    }

    #[test]
    fn stash_pop_command_names_the_stash_without_index() {
        // Regression (THE-3535): the stash row ran `git stash pop --index N`,
        // which refuses stashes whose index can't be reapplied cleanly.
        let cmd = stash_pop_command(std::path::Path::new("/wt/my repo"), "2").unwrap();
        assert_eq!(cmd, "git -C '/wt/my repo' stash pop 'stash@{2}'\n");
        assert!(!cmd.contains("--index"));
        assert_eq!(
            stash_pop_command(std::path::Path::new("/wt"), "1; rm -rf ~"),
            None
        );
        assert_eq!(stash_pop_command(std::path::Path::new("/wt"), ""), None);
    }

    #[test]
    fn content_keystroke_cancels_the_superseded_grep() {
        // Regression (THE-3535): content greps had no cancel token, so every
        // superseded keystroke's walk ran to completion on the blocking pool.
        let mut session = PaletteSession::new_main(vec![]);
        for ch in "/ne".chars() {
            session.push_char(ch);
        }
        let in_flight = session.content_search.replace();
        session.push_char('e');
        assert!(in_flight.is_cancelled());
        let next = session.content_search.replace();
        assert!(!next.is_cancelled());
        drop(session);
        assert!(next.is_cancelled());
    }

    #[test]
    fn content_backspace_to_prefix_clears_results_and_finishes_search() {
        let mut session = PaletteSession::new_main(vec![]);
        session.mode = PaletteMode::Content;
        session.raw_query = "/x".into();
        session.searching = true;
        let sg = session.search_gen;
        session
            .result_tx
            .send(AsyncSearchResult::ContentMatches {
                sg,
                matches: vec![ContentMatch {
                    path: "src/old.rs".into(),
                    rel_path: "src/old.rs".into(),
                    line_no: 1,
                    line_text: "x".into(),
                }],
                done: true,
                truncated: false,
            })
            .unwrap();
        assert!(session.drain_results());
        assert_eq!(session.async_results.content.len(), 1);

        let (mode, query) = session.backspace();

        assert_eq!(mode, PaletteMode::Content);
        assert!(query.is_empty());
        assert!(session.async_results.content.is_empty());
        assert!(session.async_results.content_done);
        assert!(!session.searching);
        assert_eq!(session.selected_key(), None);
    }

    #[test]
    fn content_batches_stream_and_discard_superseded_generation() {
        let mut session = PaletteSession::new_main(vec![]);
        session.mode = PaletteMode::Content;
        session.search_gen = 2;
        session.searching = true;
        let content_match = |path: &str| ContentMatch {
            path: path.into(),
            rel_path: path.into(),
            line_no: 1,
            line_text: "needle".into(),
        };
        session
            .result_tx
            .send(AsyncSearchResult::ContentMatches {
                sg: 1,
                matches: vec![content_match("stale.rs")],
                done: false,
                truncated: false,
            })
            .unwrap();
        session
            .result_tx
            .send(AsyncSearchResult::ContentMatches {
                sg: 2,
                matches: vec![content_match("first.rs")],
                done: false,
                truncated: false,
            })
            .unwrap();
        assert!(session.drain_results());
        assert_eq!(session.async_results.content.len(), 1);
        assert_eq!(session.async_results.content[0].path, "first.rs");
        assert!(!session.async_results.content_done);
        assert!(session.searching);

        session
            .result_tx
            .send(AsyncSearchResult::ContentMatches {
                sg: 2,
                matches: vec![content_match("last.rs")],
                done: true,
                truncated: false,
            })
            .unwrap();
        assert!(session.drain_results());
        assert_eq!(session.async_results.content.len(), 2);
        assert!(session.async_results.content_done);
        assert!(!session.searching);
    }

    #[test]
    fn palette_session_cycle_mode_updates_prefix() {
        let mut s = PaletteSession::new_main(vec![]);
        let (mode, _) = s.cycle_mode();
        assert_eq!(mode, PaletteMode::Actions);
        assert!(s.raw_query.starts_with(':'));
        let (mode, _) = s.cycle_mode();
        assert_eq!(mode, PaletteMode::Worktrees);
        assert!(s.raw_query.starts_with('~'));
        let (mode, _) = s.cycle_mode();
        assert_eq!(mode, PaletteMode::Files);
        assert!(s.raw_query.starts_with('>'));
    }

    #[test]
    fn selected_key_file_mode() {
        let mut s = PaletteSession::new(vec![]);
        s.mode = PaletteMode::Files;
        s.async_results.files.push(FileMatch {
            path: "src/main.rs".into(),
            rel_path: PathBuf::from("src/main.rs"),
            score: 100,
        });
        assert_eq!(s.selected_key(), Some("open-file-selected:1".into()));
        assert_eq!(s.selected_file(), Some((Path::new("src/main.rs"), 1)));
    }

    #[test]
    fn selected_key_content_mode() {
        let mut s = PaletteSession::new(vec![]);
        s.mode = PaletteMode::Content;
        s.async_results.content.push(ContentMatch {
            path: "src/lib.rs".into(),
            rel_path: PathBuf::from("src/lib.rs"),
            line_no: 42,
            line_text: "let x = 1;".into(),
        });
        assert_eq!(s.selected_key(), Some("open-file-selected:42".into()));
        assert_eq!(s.selected_file(), Some((Path::new("src/lib.rs"), 42)));
    }

    #[cfg(unix)]
    #[test]
    fn selected_non_utf8_file_and_content_rows_keep_distinct_paths() {
        use std::os::unix::ffi::OsStringExt;
        let exact = PathBuf::from(std::ffi::OsString::from_vec(b"caf\xe9.txt".to_vec()));
        let collision = PathBuf::from("caf\u{FFFD}.txt");

        let mut files = PaletteSession::new(vec![]);
        files.mode = PaletteMode::Files;
        files.async_results.files.push(FileMatch {
            path: "caf\u{FFFD}.txt".into(),
            rel_path: exact.clone(),
            score: 2,
        });
        files.async_results.files.push(FileMatch {
            path: "caf\u{FFFD}.txt".into(),
            rel_path: collision.clone(),
            score: 1,
        });
        assert_eq!(files.selected_key(), Some("open-file-selected:1".into()));
        assert_eq!(files.selected_file(), Some((exact.as_path(), 1)));
        let launched = thegn_core::editor::EditorTarget::file(
            "/work/tree",
            files.selected_file().unwrap().0,
            Some(1),
            None,
        )
        .unwrap();
        assert_eq!(launched.relative_file(), Some(exact.as_path()));
        files.move_down();
        assert_eq!(files.selected_file(), Some((collision.as_path(), 1)));

        let mut content = PaletteSession::new(vec![]);
        content.mode = PaletteMode::Content;
        content.async_results.content.push(ContentMatch {
            path: "caf\u{FFFD}.txt".into(),
            rel_path: exact.clone(),
            line_no: 8,
            line_text: "needle".into(),
        });
        assert_eq!(content.selected_key(), Some("open-file-selected:8".into()));
        assert_eq!(content.selected_file(), Some((exact.as_path(), 8)));
        let launched = thegn_core::editor::EditorTarget::file(
            "/work/tree",
            content.selected_file().unwrap().0,
            Some(8),
            None,
        )
        .unwrap();
        assert_eq!(launched.relative_file(), Some(exact.as_path()));
    }

    #[test]
    fn selected_key_git_branch() {
        let mut s = PaletteSession::new(vec![]);
        s.mode = PaletteMode::Git;
        s.async_results.git.push(GitRefMatch {
            kind: GitRefKind::Branch,
            name: "main".into(),
            extra: String::new(),
        });
        assert_eq!(s.selected_key(), Some("git-branch:main".into()));
    }

    // Mirror of the run.rs peel pass: install any FileIndexReady, re-queue the
    // first non-ready result and stop (the loop drains its own channel once per
    // wake). Returns whether a ready was installed this pass.
    fn peel_like_loop(s: &mut PaletteSession) -> bool {
        let mut installed = false;
        loop {
            match s.result_rx.try_recv() {
                Ok(AsyncSearchResult::FileIndexReady { .. }) => installed = true,
                Ok(other) => {
                    let _ = s.result_tx.send(other); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                    break;
                }
                Err(_) => break,
            }
        }
        installed
    }

    #[test]
    fn drain_consumes_result_queued_ahead_of_file_index_ready() {
        // Regression: the channel holds a real result AHEAD of a FileIndexReady
        // ([FileMatches, FileIndexReady]). The old smuggle-and-requeue protocol
        // permuted that state back to itself on every wake — the FileMatches was
        // never applied and the spinner never cleared. Now one drain consumes it.
        let mut s = PaletteSession::new(vec![]);
        s.mode = PaletteMode::Files;
        let sg = s.search_gen;
        s.searching = true;

        s.result_tx
            .send(AsyncSearchResult::FileMatches {
                sg,
                matches: vec![FileMatch {
                    path: "src/run.rs".into(),
                    rel_path: PathBuf::from("src/run.rs"),
                    score: 10,
                }],
            })
            .unwrap();
        s.result_tx
            .send(AsyncSearchResult::FileIndexReady {
                sg,
                index: Arc::new(Vec::new()),
                root: PathBuf::from("/repo"),
            })
            .unwrap();

        // One wake cycle: loop's peel pass, then drain_results.
        peel_like_loop(&mut s);
        let dirty = s.drain_results();

        assert!(dirty, "the queued FileMatches must be applied in one drain");
        assert_eq!(s.async_results.files.len(), 1);
        assert!(!s.searching, "spinner clears once results land");

        // The FileIndexReady was re-queued for the loop; the next peel installs
        // it and the channel then drains clean (no perpetual ping-pong).
        assert!(
            peel_like_loop(&mut s),
            "FileIndexReady survives for the loop to install"
        );
        assert!(
            !s.drain_results(),
            "channel is empty after the ready is peeled"
        );
    }

    #[test]
    fn drain_discards_stale_provider_timeout_and_marks_current_timeout_partial() {
        let mut session = PaletteSession::new(vec![]);
        session.search_gen = 2;
        session.searching = true;
        session
            .result_tx
            .send(AsyncSearchResult::ProviderPartial {
                sg: 1,
                source: thegn_core::palette_search::Source::Files,
            })
            .unwrap();
        assert!(!session.drain_results());
        assert!(session.async_results.partial_sources.is_empty());
        session
            .result_tx
            .send(AsyncSearchResult::ProviderPartial {
                sg: 2,
                source: thegn_core::palette_search::Source::Files,
            })
            .unwrap();
        assert!(session.drain_results());
        assert_eq!(
            session.async_results.partial_sources,
            vec![thegn_core::palette_search::Source::Files]
        );
        assert!(!session.searching);
    }

    #[test]
    fn editing_a_file_query_clears_previous_rows_and_partial_state() {
        let mut session = PaletteSession::new(vec![]);
        session.mode = PaletteMode::Files;
        session.raw_query = ">previous".into();
        let old_generation = session.search_gen;
        session
            .result_tx
            .send(AsyncSearchResult::FileMatches {
                sg: old_generation,
                matches: vec![FileMatch {
                    path: "src/previous.rs".into(),
                    rel_path: PathBuf::from("src/previous.rs"),
                    score: 1,
                }],
            })
            .unwrap();
        assert!(session.drain_results());
        assert_eq!(session.async_results.files.len(), 1);
        session.push_char('x');
        assert!(session.async_results.files.is_empty());
        assert!(session.async_results.partial_sources.is_empty());
        session
            .result_tx
            .send(AsyncSearchResult::ProviderPartial {
                sg: session.search_gen,
                source: thegn_core::palette_search::Source::Files,
            })
            .unwrap();
        assert!(session.drain_results());
        assert!(session.async_results.files.is_empty());
        assert_eq!(
            session.async_results.partial_sources,
            vec![thegn_core::palette_search::Source::Files]
        );
    }

    #[tokio::test]
    async fn cold_file_index_budget_expires_before_index_readiness() {
        let (tx, mut rx) = unbounded_channel();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(10);
        spawn_file_deadline(deadline, 7, tx, || {}, CancelToken::new());
        let result = tokio::time::timeout(std::time::Duration::from_millis(100), rx.recv())
            .await
            .expect("cold index deadline should expire")
            .expect("provider result channel stays open");
        assert!(matches!(
            result,
            AsyncSearchResult::ProviderPartial {
                sg: 7,
                source: thegn_core::palette_search::Source::Files,
            }
        ));
    }

    #[tokio::test]
    async fn slow_file_provider_does_not_delay_action_rows_and_times_out_partial() {
        let session = PaletteSession::new_main(vec![crate::palette::PaletteItem::new(
            "new-pane", "New pane",
        )]);
        let (tx, mut rx) = unbounded_channel();
        let started = std::time::Instant::now();
        spawn_file_search_with_wake(
            FileSearchJob {
                root: PathBuf::from("/repo"),
                query: "needle".into(),
                sg: 0,
                max_results: 8,
                tx,
                cancel: CancelToken::new(),
                deadline: std::time::Instant::now() + FILE_SEARCH_TIMEOUT,
            },
            || {},
            |_root, _query, _max| {
                std::thread::sleep(std::time::Duration::from_millis(300));
                Vec::new()
            },
        );

        assert!(started.elapsed() < std::time::Duration::from_millis(100));
        assert_eq!(
            session.visible_count(),
            1,
            "the action row is ready immediately"
        );
        let result = tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv())
            .await
            .expect("provider timeout should arrive")
            .expect("provider result channel stays open");
        assert!(matches!(
            result,
            AsyncSearchResult::ProviderPartial {
                source: thegn_core::palette_search::Source::Files,
                ..
            }
        ));
    }

    #[test]
    fn cold_index_build_spawns_once_across_keystrokes() {
        // Regression: with a cold picker (`file_index == None`), each keystroke
        // used to spawn another full worktree scan. The in-flight guard must let
        // exactly one build spawn until FileIndexReady lands. We assert the guard
        // flag directly (spawning real tokio tasks needs a runtime).
        let mut s = PaletteSession::new(vec![]);
        assert!(!s.index_building);

        // First cold keystroke spawns a build: mark in-flight.
        s.index_building = true;
        // Subsequent keystrokes see the guard and must skip re-spawning. We model
        // the kick_palette_search decision: spawn only if !index_building.
        let would_spawn_again = !s.index_building;
        assert!(
            !would_spawn_again,
            "no second scan while a build is in flight"
        );

        // When the build's FileIndexReady drains, the guard clears.
        s.result_tx
            .send(AsyncSearchResult::FileIndexReady {
                sg: s.search_gen,
                index: Arc::new(Vec::new()),
                root: PathBuf::from("/repo"),
            })
            .unwrap();
        s.drain_results();
        assert!(!s.index_building, "guard clears once the build lands");
    }

    #[test]
    fn a_file_index_for_an_old_root_does_not_restart_the_focused_query() {
        let mut session = PaletteSession::new(vec![]);
        session.focused_file_root = Some(PathBuf::from("/repo/focused"));
        session.index_building = true;

        assert!(!session.file_index_ready_for_focused_root(std::path::Path::new("/repo/old")));
        assert!(
            !session.index_building,
            "an old-root completion must release the single-build guard"
        );
        assert!(session.file_index_ready_for_focused_root(std::path::Path::new("/repo/focused")));
    }

    #[test]
    fn render_does_not_panic_on_small_surface() {
        let mut s = PaletteSession::new(vec![]);
        s.push_char('>');
        let mut surface = Surface::new(40, 12);
        s.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 40,
                rows: 12,
            },
        );
        // no panic = pass
    }

    #[test]
    fn all_mode_renders_only_hit_sections_in_source_order() {
        let session = PaletteSession::new_main(vec![
            crate::palette::PaletteItem::new("issue:THE-1", "THE-1 Fix palette"),
            crate::palette::PaletteItem::new("open-file:src/main.rs:1", "📄 src/main.rs"),
            crate::palette::PaletteItem::new("repo:/repo", "✦ repo"),
            crate::palette::PaletteItem::new("new-pane", "New pane"),
        ]);
        let mut surface = Surface::new(90, 30);
        session.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 90,
                rows: 30,
            },
        );

        let text = surface.screen_chars_to_string();
        let actions = text.find("Actions").expect("actions section rendered");
        let worktrees = text
            .find("Worktrees and tabs")
            .expect("worktrees section rendered");
        let files = text.find("Files").expect("files section rendered");
        let issues = text.find("Issues").expect("issues section rendered");
        assert!(
            actions < worktrees && worktrees < files && files < issues,
            "{text}"
        );
        assert!(
            !text.contains("Terminal output"),
            "empty sections are omitted: {text}"
        );
        assert!(
            !text.contains("Settings"),
            "empty sections are omitted: {text}"
        );
        assert!(!text.contains("Help"), "empty sections are omitted: {text}");
    }

    #[test]
    fn settings_section_and_prefix_are_visible_in_palette_frames() {
        let settings =
            crate::palette::PaletteItem::new("help:config-reference", "file_max_results")
                .with_source(thegn_core::palette_search::Source::Settings);
        let mut session = PaletteSession::new_main(vec![settings]);
        let mut surface = Surface::new(90, 30);
        session.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 90,
                rows: 30,
            },
        );
        assert!(surface.screen_chars_to_string().contains("Settings"));

        for ch in "=file_max_results".chars() {
            session.push_char(ch);
        }
        let mut surface = Surface::new(90, 30);
        session.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 90,
                rows: 30,
            },
        );
        let text = surface.screen_chars_to_string().to_lowercase();
        assert!(text.contains(&PaletteMode::Settings.chip_label().trim().to_lowercase()));
    }

    #[test]
    fn all_mode_scrolls_hits_across_sections_without_orphan_headers() {
        let mut items = (0..6)
            .map(|index| {
                crate::palette::PaletteItem::new(
                    format!("action-{index}"),
                    format!("Action {index}"),
                )
            })
            .collect::<Vec<_>>();
        items.extend((0..4).map(|index| {
            crate::palette::PaletteItem::new(
                format!("tab:worktree-{index}"),
                format!("Worktree {index}"),
            )
        }));
        items.extend((0..4).map(|index| {
            crate::palette::PaletteItem::new(
                format!("open-file:file-{index}:1"),
                format!("File {index}"),
            )
        }));
        let mut session = PaletteSession::new_main(items);
        for _ in 0..8 {
            session.move_down();
        }
        assert_eq!(session.selected_key().as_deref(), Some("tab:worktree-2"));
        let mut surface = Surface::new(90, 30);
        session.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 90,
                rows: 30,
            },
        );
        let text = surface.screen_chars_to_string();
        assert!(
            text.contains("Worktree 2"),
            "selected row is in the viewport: {text}"
        );

        for _ in 0..5 {
            session.move_down();
        }
        assert_eq!(
            session.selected_key().as_deref(),
            Some("open-file:file-3:1")
        );
        let mut surface = Surface::new(90, 30);
        session.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 90,
                rows: 30,
            },
        );
        let text = surface.screen_chars_to_string();
        assert!(
            text.contains("File 3"),
            "selected dispatch row is rendered: {text}"
        );
        assert!(
            !text.contains("Actions"),
            "fully scrolled sections have no orphan header: {text}"
        );
    }

    #[test]
    fn dedicated_picker_keeps_mixed_source_draw_and_selection_order() {
        let mut session = PaletteSession::new(vec![
            crate::palette::PaletteItem::new("profile:first", "First profile"),
            crate::palette::PaletteItem::new("tab:second", "Second worktree"),
            crate::palette::PaletteItem::new("open-file:third.rs:1", "Third file"),
        ]);
        assert_eq!(session.selected_key().as_deref(), Some("profile:first"));
        session.move_down();
        assert_eq!(session.selected_key().as_deref(), Some("tab:second"));
        let mut surface = Surface::new(90, 24);
        session.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 90,
                rows: 24,
            },
        );
        let text = surface.screen_chars_to_string();
        let first = text
            .find("First profile")
            .expect("first picker row rendered");
        let second = text
            .find("Second worktree")
            .expect("second picker row rendered");
        let third = text.find("Third file").expect("third picker row rendered");
        assert!(
            first < second && second < third,
            "picker keeps its original order: {text}"
        );
    }

    #[test]
    fn result_keeps_query_and_selected_key() {
        let key = "Main:session";
        let mut session = PaletteSession::new(vec![
            crate::palette::PaletteItem::new("alpha", "Alpha"),
            crate::palette::PaletteItem::new("beta", "Beta"),
        ]);
        session.push_char('a');
        session.palette.move_down();
        session.selected = session.palette.selected_idx();
        let selected = session.palette.selected_item().unwrap().key.clone();
        session.mark_db_pending(key.into(), 7);
        assert!(session.apply_db_items(
            key,
            7,
            vec![
                crate::palette::PaletteItem::new("beta", "Beta refreshed"),
                crate::palette::PaletteItem::new("alpha", "Alpha refreshed"),
            ],
        ));
        assert_eq!(session.palette.query(), "a");
        assert_eq!(session.palette.selected_item().unwrap().key, selected);
        assert!(!session.db_pending);
    }

    #[test]
    fn late_main_palette_source_keeps_selected_row_and_visible_position() {
        let mut items = (0..5)
            .map(|index| {
                crate::palette::PaletteItem::new(
                    format!("action-{index}"),
                    format!("Action {index}"),
                )
            })
            .collect::<Vec<_>>();
        items.extend((0..4).map(|index| {
            crate::palette::PaletteItem::new(
                format!("tab:worktree-{index}"),
                format!("Worktree {index}"),
            )
        }));
        items.extend((0..4).map(|index| {
            crate::palette::PaletteItem::new(
                format!("open-file:file-{index}:1"),
                format!("File {index}"),
            )
        }));
        items.push(crate::palette::PaletteItem::new(
            "issue:selected",
            "Selected issue",
        ));
        let mut session = PaletteSession::new_main(items.clone());
        for _ in 0..13 {
            session.move_down();
        }
        let selected_key = session.selected_key();
        let visible_row = session.palette.selected_idx() - session.palette.scroll_offset();
        session.mark_db_pending("main".into(), 2);
        items.push(crate::palette::PaletteItem::new(
            "late-action",
            "Late action",
        ));
        assert!(session.apply_db_items("main", 2, items));
        assert_eq!(session.selected_key(), selected_key);
        assert_eq!(
            session.palette.selected_idx() - session.palette.scroll_offset(),
            visible_row
        );
    }

    #[test]
    fn dedicated_picker_keeps_legacy_fuzzy_order_for_equal_rows() {
        let mut session = PaletteSession::new(vec![
            crate::palette::PaletteItem::new("tab:first", "New pane"),
            crate::palette::PaletteItem::new("new-pane", "New pane"),
        ]);
        for ch in "new pane".chars() {
            session.push_char(ch);
        }
        assert_eq!(session.selected_key().as_deref(), Some("tab:first"));
    }

    #[test]
    fn dropped_job_fallback_clears_pending() {
        let key = "Main:session";
        let mut session = PaletteSession::new(Vec::new());
        session.mark_db_pending(key.into(), 9);
        session.clear_db_pending(key, 9);
        assert!(!session.db_pending);
    }

    #[test]
    fn content_batch_with_done_marks_content_done() {
        let mut s = PaletteSession::new_main(vec![]);
        for c in "/needle".chars() {
            s.push_char(c);
        }
        let _ = s.result_tx.send(AsyncSearchResult::ContentMatches {
            sg: s.search_gen,
            matches: vec![ContentMatch {
                path: "src/a.rs".into(),
                rel_path: "src/a.rs".into(),
                line_no: 3,
                line_text: "needle".into(),
            }],
            done: true,
            truncated: false,
        });
        assert!(s.drain_results());
        assert!(!s.searching);
        // Without this the footer reads "1+ matches" forever.
        assert!(s.async_results.content_done);
    }

    #[test]
    fn emptied_async_query_clears_stale_rows_and_spinner() {
        let mut s = PaletteSession::new_main(vec![]);
        for c in "/a".chars() {
            s.push_char(c);
        }
        s.async_results.content.push(ContentMatch {
            path: "src/a.rs".into(),
            rel_path: "src/a.rs".into(),
            line_no: 1,
            line_text: "a".into(),
        });
        s.backspace();
        assert_eq!(s.mode, PaletteMode::Content);
        assert!(s.async_results.content.is_empty(), "stale content row kept");
        assert_eq!(s.selected_key(), None);
        assert!(!s.searching, "spinner left running with no worker");
        assert!(s.async_results.content_done);

        let mut s = PaletteSession::new_main(vec![]);
        for c in "#a".chars() {
            s.push_char(c);
        }
        s.async_results.symbols.push(SymbolMatch {
            path: "src/a.rs".into(),
            line_no: 1,
            symbol: "a".into(),
            kind: None,
        });
        s.backspace();
        assert!(s.async_results.symbols.is_empty(), "stale symbol row kept");
        assert!(!s.searching);

        let mut s = PaletteSession::new_main(vec![]);
        s.push_char('>');
        assert!(!s.searching);
    }

    #[test]
    fn repeated_prefix_char_query_is_not_rendered_as_placeholder() {
        let mut s = PaletteSession::new_main(vec![]);
        for c in "///".chars() {
            s.push_char(c);
        }
        assert_eq!(s.mode, PaletteMode::Content);
        assert!(!s.query_is_empty());
        let mut surface = Surface::new(90, 20);
        s.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 90,
                rows: 20,
            },
        );
        let text = surface.screen_chars_to_string();
        assert!(text.contains("///"), "query hidden: {text}");
        assert!(
            !text.contains("type to search"),
            "placeholder shown: {text}"
        );

        let mut s = PaletteSession::new_main(vec![]);
        s.push_char('/');
        assert!(s.query_is_empty());
    }

    #[test]
    fn git_refs_are_classified_by_namespace() {
        // A lightweight tag's object type is "commit"; it must still be a tag
        // (selecting a branch runs `git checkout` in the focused pane).
        assert_eq!(
            classify_ref("refs/tags/v1.0"),
            Some((GitRefKind::Tag, "v1.0"))
        );
        // A local branch with a slash is still local.
        assert_eq!(
            classify_ref("refs/heads/feature/x"),
            Some((GitRefKind::Branch, "feature/x"))
        );
        assert_eq!(
            classify_ref("refs/remotes/origin/main"),
            Some((GitRefKind::RemoteBranch, "origin/main"))
        );
        assert_eq!(classify_ref("refs/stash"), None);
        assert_eq!(classify_ref("refs/heads/"), None);
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture creates a temporary git repository"
    )]
    fn git_fixture_command(root: &std::path::Path, args: &[&str]) -> std::process::Output {
        thegn_core::util::git_cmd(root)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("run git fixture command")
    }

    #[test]
    fn git_provider_and_selection_keep_ref_namespace_identity() {
        let dir = tempfile::tempdir().expect("temporary git repository");
        let root = dir.path();
        assert!(git_fixture_command(root, &["init", "-q"]).status.success());
        std::fs::write(root.join("seed"), "seed\n").expect("write seed file");
        assert!(git_fixture_command(root, &["add", "seed"]).status.success());
        assert!(
            git_fixture_command(
                root,
                &[
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.test",
                    "commit",
                    "-qm",
                    "seed",
                ],
            )
            .status
            .success()
        );
        assert!(
            git_fixture_command(root, &["branch", "origin/topic"])
                .status
                .success()
        );
        assert!(
            git_fixture_command(root, &["update-ref", "refs/remotes/origin/topic", "HEAD"],)
                .status
                .success()
        );
        assert!(git_fixture_command(root, &["tag", "v1.0"]).status.success());
        std::fs::write(root.join("seed"), "stashed change\n").expect("modify seed file");
        assert!(
            git_fixture_command(
                root,
                &[
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.test",
                    "stash",
                    "push",
                    "-m",
                    "fixture-stash",
                ],
            )
            .status
            .success()
        );

        let matches = collect_git_matches(root, "");
        assert!(
            matches
                .iter()
                .any(|m| m.kind == GitRefKind::Branch && m.name == "origin/topic")
        );
        assert!(
            matches
                .iter()
                .any(|m| m.kind == GitRefKind::RemoteBranch && m.name == "origin/topic")
        );
        assert!(
            matches
                .iter()
                .any(|m| m.kind == GitRefKind::Tag && m.name == "v1.0")
        );
        assert!(
            matches
                .iter()
                .any(|m| m.kind == GitRefKind::Stash && m.name.contains("fixture-stash"))
        );

        let mut session = PaletteSession::new_main(vec![]);
        session.mode = PaletteMode::Git;
        session.async_results.git = matches;
        let local = session
            .async_results
            .git
            .iter()
            .position(|m| m.kind == GitRefKind::Branch && m.name == "origin/topic")
            .expect("local collision row");
        session.selected = local;
        assert_eq!(
            session.selected_key().as_deref(),
            Some("git-branch:origin/topic")
        );
        let remote = session
            .async_results
            .git
            .iter()
            .position(|m| m.kind == GitRefKind::RemoteBranch && m.name == "origin/topic")
            .expect("remote collision row");
        session.selected = remote;
        assert_eq!(
            session.selected_key().as_deref(),
            Some("git-remote-branch:refs/remotes/origin/topic")
        );
        let mut surface = Surface::new(90, 20);
        session.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 90,
                rows: 20,
            },
        );
        assert!(surface.screen_chars_to_string().contains("(remote)"));
    }

    #[test]
    fn content_footer_marks_capped_count_but_not_complete_count() {
        let content = ContentMatch {
            path: "src/a.rs".into(),
            rel_path: "src/a.rs".into(),
            line_no: 1,
            line_text: "needle".into(),
        };
        for (truncated, expected) in [(false, "1 matches"), (true, "1+ matches")] {
            let mut session = PaletteSession::new_main(vec![]);
            for c in "/needle".chars() {
                session.push_char(c);
            }
            let _ = session.result_tx.send(AsyncSearchResult::ContentMatches {
                sg: session.search_gen,
                matches: vec![content.clone()],
                done: true,
                truncated,
            });
            session.drain_results();
            let mut surface = Surface::new(90, 20);
            session.render(
                &mut surface,
                Rect {
                    x: 0,
                    y: 0,
                    cols: 90,
                    rows: 20,
                },
            );
            assert!(surface.screen_chars_to_string().contains(expected));
        }
    }
}
