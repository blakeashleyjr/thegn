//! Scope-aware fuzzy search over pane history buffers.
//!
//! [`SearchEngine`] drives the neo_frizbee SIMD fuzzy matcher (fff's matcher
//! core) over one or more [`HistoryBuffer`]s, selected by [`SearchScope`]. The
//! engine is pure data — it holds query + ranked matches; the host layer owns
//! the overlay UI and feeds the engine sources on each keystroke.
//!
//! The query/option setters score synchronously. The host also drives the same
//! engine from a worker thread: `queue_*` apply a control change without
//! scanning, [`SearchEngine::recompute_cancellable`] runs the scan with a
//! cancellation poll (so a superseded query stops mid-corpus), and
//! [`SearchEngine::append_async_matches`] / [`SearchEngine::finish_async_results`]
//! install the streamed results.

use neo_frizbee::{Config, Matcher};
use regex::RegexBuilder;
use std::collections::HashMap;
use std::time::SystemTime;

use crate::history::HistoryBuffer;

/// One flattened source line plus the metadata ranking and rows need:
/// `(pane_id, idx, line, label, from_tail, captured_at, command run ID, pane instance)`.
type FlatLine<'a> = (
    u32,
    usize,
    &'a str,
    &'a str,
    usize,
    SystemTime,
    Option<u64>,
    u64,
);

/// Lines between cancellation polls inside a scan. Small enough that a stale
/// search stops within a frame, large enough that the atomic load disappears
/// in the scoring cost.
const CANCEL_STRIDE: usize = 256;

// ── Scope ─────────────────────────────────────────────────────────────────────

/// Which panes contribute to the search.
///
/// The host layer translates each variant into a concrete list of
/// `(pane_id, label, &HistoryBuffer)` sources by walking the session tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchScope {
    /// A single pane's history.
    Pane(u32),
    /// All panes in the active tab.
    Tab,
    /// All tabs in the active worktree.
    Worktree,
    /// All worktrees in the active workspace.
    Workspace,
    /// Retained output from recently closed panes in the active profile.
    Past,
}

impl SearchScope {
    /// Display label shown in the overlay scope pill.
    pub fn label(self) -> &'static str {
        match self {
            SearchScope::Pane(_) => "pane",
            SearchScope::Tab => "tab",
            SearchScope::Worktree => "worktree",
            SearchScope::Workspace => "workspace",
            SearchScope::Past => "past",
        }
    }

    /// Cycle to the next wider scope (wraps from Past → Pane).
    #[must_use]
    pub fn widen(self, pane_id: u32) -> SearchScope {
        match self {
            SearchScope::Pane(_) => SearchScope::Tab,
            SearchScope::Tab => SearchScope::Worktree,
            SearchScope::Worktree => SearchScope::Workspace,
            SearchScope::Workspace => SearchScope::Past,
            SearchScope::Past => SearchScope::Pane(pane_id),
        }
    }

    /// Cycle to the next narrower scope (wraps from Pane → Past).
    #[must_use]
    pub fn narrow(self, pane_id: u32) -> SearchScope {
        match self {
            SearchScope::Pane(_) => SearchScope::Past,
            SearchScope::Tab => SearchScope::Pane(pane_id),
            SearchScope::Worktree => SearchScope::Tab,
            SearchScope::Workspace => SearchScope::Worktree,
            SearchScope::Past => SearchScope::Workspace,
        }
    }
}

// ── Match ─────────────────────────────────────────────────────────────────────

/// A single line that matched the current query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchMatch {
    /// The pane that owns this line.
    pub pane_id: u32,
    /// Process-local pane incarnation; distinguishes a closed pane from its replacement.
    pub pane_instance: u64,
    /// Index within that pane's `HistoryBuffer` (0 = oldest surviving line).
    pub line_idx: usize,
    /// The plain-text line content (already ANSI-stripped by the buffer).
    pub line: String,
    /// Fuzzy match score (higher = better match). `0` when query is empty.
    pub score: u32,
    /// Human-readable pane label (e.g. `"tab 2 · feat/auth"`) for the result row.
    pub pane_label: String,
    /// Byte range of the hit in `line` (Literal); `None` for Fuzzy / empty query.
    pub span: Option<(usize, usize)>,
    /// Lines between this line and its source's newest line (0 = newest).
    pub from_tail: usize,
    /// Wall-clock capture time recorded when this history line was written
    /// (the pane's history ring stamps it per line). The overlay shows it as a
    /// relative age; nothing derives a time from line order.
    pub captured_at: SystemTime,
    /// Number of identical lines grouped into this result (1 = single line).
    pub repeat: u32,
    /// Stable OSC 133 command run ID when this is a captured command result.
    pub command_run: Option<u64>,
}

/// A captured command supplied by the host search source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchCommand {
    /// Pane that owns this run.
    pub pane_id: u32,
    /// Process-local pane incarnation; checked before a confirmed rerun.
    pub pane_instance: u64,
    /// Stable per-pane identity assigned to this captured run.
    pub run_id: u64,
    /// History row at which the run began, when it has entered retained history.
    pub line_idx: Option<usize>,
    /// Distance from the newest retained line when the row anchor is available.
    pub from_tail: Option<usize>,
    /// Captured command text.
    pub command: String,
    /// Display label for the originating pane.
    pub pane_label: String,
    /// Capture time of the history line at the run's start.
    pub captured_at: SystemTime,
}

/// How the query is matched against lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MatchMode {
    /// Smart-case substring match (the default).
    #[default]
    Literal,
    /// Regular-expression search.
    Regex,
    /// Fuzzy subsequence match (neo_frizbee).
    Fuzzy,
}

/// Query toggles. Literal and Regex honour both; Fuzzy ignores them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MatchOptions {
    pub exact_case: bool,
    pub whole_word: bool,
}

/// Smart-case literal search: case-sensitive iff `needle` has an uppercase
/// char, ASCII case-insensitive otherwise. Byte-window scan, no allocation.
/// Returns the byte range of the first hit.
pub fn find_literal_with(line: &str, needle: &str, sensitive: bool) -> Option<(usize, usize)> {
    let (h, n) = (line.as_bytes(), needle.as_bytes());
    if n.is_empty() || n.len() > h.len() {
        return None;
    }
    (0..=h.len() - n.len()).find_map(|i| {
        if !line.is_char_boundary(i) {
            return None;
        }
        let w = &h[i..i + n.len()];
        let hit = if sensitive {
            w == n
        } else {
            w.eq_ignore_ascii_case(n)
        };
        (hit && line.is_char_boundary(i + n.len())).then_some((i, i + n.len()))
    })
}

/// Smart-case literal search: case-sensitive iff `needle` has an uppercase
/// char, ASCII case-insensitive otherwise. Byte-window scan, no allocation.
/// Returns the byte range of the first hit.
pub fn find_literal(line: &str, needle: &str) -> Option<(usize, usize)> {
    find_literal_with(line, needle, needle.chars().any(char::is_uppercase))
}

/// Smart case for a regex query: whether `pattern` names an uppercase letter
/// outside regex syntax. Escape letters (`\S`, `\W`, `\B`, `\pL`, `\p{Lu}`,
/// `\x{1F}`), capture names (`(?P<Name>…)` / `(?<Name>…)`), and inline flag
/// letters (`(?U)`) are syntax, not text to match, so they do not make the
/// search case-sensitive. An uppercase letter inside a character class is
/// literal text.
fn regex_has_uppercase(pattern: &str) -> bool {
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    let mut class_depth = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' {
            i += 1;
            let Some(&esc) = chars.get(i) else { break };
            i += 1;
            if matches!(esc, 'p' | 'P' | 'x' | 'u' | 'U') {
                if chars.get(i) == Some(&'{') {
                    i += 1;
                    while i < chars.len() && chars[i] != '}' {
                        i += 1;
                    }
                    if i < chars.len() {
                        i += 1;
                    }
                } else if matches!(esc, 'p' | 'P') {
                    i += 1;
                } else {
                    let digits = match esc {
                        'x' => 2,
                        'u' => 4,
                        _ => 8,
                    };
                    for _ in 0..digits {
                        if chars.get(i).is_some_and(|c| c.is_ascii_hexdigit()) {
                            i += 1;
                        } else {
                            break;
                        }
                    }
                }
            }
            continue;
        }
        if class_depth > 0 {
            match ch {
                '[' => class_depth += 1,
                ']' => class_depth -= 1,
                _ => {}
            }
            if ch.is_uppercase() {
                return true;
            }
            i += 1;
            continue;
        }
        if ch == '[' {
            class_depth = 1;
            i += 1;
            continue;
        }
        if ch == '(' && chars.get(i + 1) == Some(&'?') {
            match chars.get(i + 2).copied() {
                Some('P') if chars.get(i + 3) == Some(&'<') => {
                    // Named capture `(?P<Name>...)`: the name is metadata.
                    i += 4;
                    while i < chars.len() && chars[i] != '>' {
                        i += 1;
                    }
                    if i < chars.len() {
                        i += 1;
                    }
                    continue;
                }
                Some('<') => {
                    // Named capture `(?<Name>...)`: the name is metadata.
                    i += 3;
                    while i < chars.len() && chars[i] != '>' {
                        i += 1;
                    }
                    if i < chars.len() {
                        i += 1;
                    }
                    continue;
                }
                Some(':') => {
                    // Non-capturing group `(?:...)`: scan its contents.
                    i += 3;
                    continue;
                }
                Some(_) => {
                    // Inline flags `(?flags)` / `(?flags:...)`: flag letters
                    // are metadata. Skip to the closing `)` or to the `:` that
                    // starts the flagged expression.
                    let mut j = i + 2;
                    while j < chars.len() && chars[j] != ':' && chars[j] != ')' {
                        j += 1;
                    }
                    if j < chars.len() {
                        i = j + 1;
                    } else {
                        i += 2;
                    }
                    continue;
                }
                None => {}
            }
        }
        if ch.is_uppercase() {
            return true;
        }
        i += 1;
    }
    false
}

fn on_word_boundaries(line: &str, (s, e): (usize, usize)) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    !line[..s].chars().next_back().is_some_and(word) && !line[e..].chars().next().is_some_and(word)
}

/// First occurrence of `needle` that sits on word boundaries.
fn find_literal_word(line: &str, needle: &str, sensitive: bool) -> Option<(usize, usize)> {
    let mut from = 0;
    while from < line.len() {
        let (s, e) = find_literal_with(&line[from..], needle, sensitive)?;
        let span = (from + s, from + e);
        if on_word_boundaries(line, span) {
            return Some(span);
        }
        from = span.0 + line[span.0..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

// ── Engine ────────────────────────────────────────────────────────────────────

/// A source the engine searches: `(pane_id, label, history_buffer)`.
/// The label is whatever the host wants to display (tab name, worktree path, …).
pub type SearchSource<'a> = (u32, &'a str, &'a HistoryBuffer);

type RankedSearchHit = (usize, u32, Option<(usize, usize)>);
type GroupedSearchHit = (usize, u32, Option<(usize, usize)>, u32);

struct RefineCache {
    fingerprint: Vec<(u32, u64, usize)>,
    query: String,
    hits: Vec<usize>,
}

/// Fuzzy search engine over one or more pane histories.
///
/// Call [`SearchEngine::set_query`] (or the incremental `push_char`/`backspace`)
/// after collecting sources; the engine re-scores synchronously. For the default
/// `max_results = 1000`, scoring a single pane's history takes ~1–3 ms on modern
/// hardware (nucleo is SIMD-accelerated).
pub struct SearchEngine {
    query: String,
    pub scope: SearchScope,
    matches: Vec<SearchMatch>,
    selected: usize,
    max_results: usize,
    mode: MatchMode,
    options: MatchOptions,
    filter: SearchFilter,
    agent_panes: Vec<u32>,
    commands: Vec<SearchCommand>,
    total: usize,
    error: Option<String>,
    refine: Option<RefineCache>,
    #[cfg(test)]
    scanned: usize,
    /// History lines walked while flattening sources in the last scan.
    #[cfg(test)]
    flattened: usize,
    /// Fuzzy matchers compiled in the last scan.
    #[cfg(test)]
    matchers_built: usize,
}

/// Category selected in the history search overlay. Command filtering requires
/// OSC 133 prompt marks and is therefore represented by the UI as unavailable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SearchFilter {
    /// Search every retained history line.
    #[default]
    All,
    /// Search lines identified by common error text or agent error signatures.
    Errors,
    /// Search only panes listed in the agent pane set.
    Agents,
    /// Search one captured command per OSC 133 command run.
    Commands,
}

impl SearchFilter {
    fn allows(self, pane_id: u32, line: &str, agent_panes: &[u32]) -> bool {
        match self {
            Self::All => true,
            Self::Agents => agent_panes.contains(&pane_id),
            Self::Errors => is_error_line(line),
            Self::Commands => false,
        }
    }
}

fn is_error_line(line: &str) -> bool {
    static SIGNATURES: std::sync::LazyLock<crate::agent_error::AgentErrorSignatures> =
        std::sync::LazyLock::new(crate::agent_error::AgentErrorSignatures::defaults);
    let lower = line.to_ascii_lowercase();
    ["error:", "error[", "failed", "failure", "fatal:", "panic:"]
        .iter()
        .any(|pattern| lower.contains(pattern))
        || crate::agent_error::classify_error_line(line, &SIGNATURES).is_some()
}

impl SearchEngine {
    pub fn new(scope: SearchScope, max_results: usize) -> Self {
        SearchEngine {
            query: String::new(),
            scope,
            matches: Vec::new(),
            selected: 0,
            max_results: max_results.max(1),
            mode: MatchMode::default(),
            options: MatchOptions::default(),
            filter: SearchFilter::All,
            agent_panes: Vec::new(),
            commands: Vec::new(),
            total: 0,
            error: None,
            refine: None,
            #[cfg(test)]
            scanned: 0,
            #[cfg(test)]
            flattened: 0,
            #[cfg(test)]
            matchers_built: 0,
        }
    }

    pub fn mode(&self) -> MatchMode {
        self.mode
    }

    pub fn options(&self) -> MatchOptions {
        self.options
    }

    /// Current category filter.
    pub fn filter(&self) -> SearchFilter {
        self.filter
    }

    /// Pane ids currently included by the agent category filter.
    pub fn agent_panes(&self) -> &[u32] {
        &self.agent_panes
    }

    /// Change the category and synchronously rescore the current sources.
    pub fn set_filter(
        &mut self,
        filter: SearchFilter,
        agent_panes: &[u32],
        sources: &[SearchSource<'_>],
    ) {
        self.filter = filter;
        self.agent_panes.clear();
        self.agent_panes.extend_from_slice(agent_panes);
        self.refine = None;
        self.selected = 0;
        self.recompute(sources, &|| false);
    }

    /// Change the category without scoring; a worker can scan the next request.
    pub fn queue_filter(&mut self, filter: SearchFilter, agent_panes: &[u32]) {
        self.filter = filter;
        self.agent_panes.clear();
        self.agent_panes.extend_from_slice(agent_panes);
        self.refine = None;
        self.selected = 0;
        self.matches.clear();
        self.total = 0;
        self.error = None;
    }

    /// Replace captured command runs and synchronously rescore.
    pub fn set_commands(&mut self, commands: &[SearchCommand], sources: &[SearchSource<'_>]) {
        if self.commands.as_slice() == commands {
            return;
        }
        self.commands.clear();
        self.commands.extend_from_slice(commands);
        self.refine = None;
        self.selected = 0;
        self.recompute(sources, &|| false);
    }

    /// Replace captured command runs without scoring; a worker scans next.
    pub fn queue_commands(&mut self, commands: &[SearchCommand]) {
        if self.commands.as_slice() == commands {
            return;
        }
        self.commands.clear();
        self.commands.extend_from_slice(commands);
        self.refine = None;
        self.selected = 0;
        self.matches.clear();
        self.total = 0;
        self.error = None;
    }

    /// Switch match mode; re-scores against `sources`.
    pub fn set_mode(&mut self, m: MatchMode, sources: &[SearchSource<'_>]) {
        self.mode = m;
        self.refine = None;
        self.selected = 0;
        self.recompute(sources, &|| false);
    }

    /// Change query options; re-scores against `sources`.
    pub fn set_options(&mut self, o: MatchOptions, sources: &[SearchSource<'_>]) {
        self.options = o;
        self.refine = None;
        self.selected = 0;
        self.recompute(sources, &|| false);
    }

    /// Change the result cap without scoring. Used by a worker that keeps one
    /// engine across jobs, so the cap must be re-applied before each scan.
    pub fn queue_max_results(&mut self, max_results: usize) {
        self.max_results = max_results.max(1);
        self.selected = 0;
    }

    /// Adopt a query without scoring it. The caller runs the scan elsewhere
    /// (see [`SearchEngine::recompute_cancellable`]) and feeds the results back
    /// through [`SearchEngine::append_async_matches`].
    pub fn queue_query(&mut self, q: &str) {
        self.query = q.to_string();
        self.selected = 0;
        self.matches.clear();
        self.total = 0;
        self.error = None;
    }

    /// Adopt a match mode without scoring it.
    pub fn queue_mode(&mut self, mode: MatchMode) {
        self.mode = mode;
        self.refine = None;
        self.selected = 0;
        self.matches.clear();
        self.total = 0;
        self.error = None;
    }

    /// Adopt query options without scoring them.
    pub fn queue_options(&mut self, options: MatchOptions) {
        self.options = options;
        self.refine = None;
        self.selected = 0;
        self.matches.clear();
        self.total = 0;
        self.error = None;
    }

    /// Adopt a scope without scoring against it.
    pub fn queue_scope(&mut self, scope: SearchScope) {
        self.scope = scope;
        self.refine = None;
        self.selected = 0;
        self.matches.clear();
        self.total = 0;
        self.error = None;
    }

    /// Install a streamed batch of already-ranked matches.
    pub fn append_async_matches(&mut self, matches: Vec<SearchMatch>) {
        self.matches.extend(matches);
        if self.selected >= self.matches.len() {
            self.selected = self.matches.len().saturating_sub(1);
        }
    }

    /// Install the final totals for a streamed search and clear the spinner.
    pub fn finish_async_results(&mut self, total: usize, error: Option<String>) {
        self.total = total;
        self.error = error;
    }

    /// Score the current query, mode and options against `sources` on the
    /// caller's thread. The fallback when no worker is available.
    pub fn rescore(&mut self, sources: &[SearchSource<'_>]) {
        self.recompute(sources, &|| false);
    }

    /// Score the current query/mode/options against `sources`, polling
    /// `cancelled` every `CANCEL_STRIDE` lines.
    ///
    /// Returns `false` when `cancelled` fired mid-scan; the result list is then
    /// incomplete and the caller must discard it. The literal refine cache is
    /// kept across calls, so a growing query over an unchanged corpus re-filters
    /// the previous hits instead of rescanning every line.
    #[must_use]
    pub fn recompute_cancellable(
        &mut self,
        sources: &[SearchSource<'_>],
        cancelled: &dyn Fn() -> bool,
    ) -> bool {
        self.recompute(sources, cancelled)
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn scope(&self) -> SearchScope {
        self.scope
    }

    pub fn matches(&self) -> &[SearchMatch] {
        &self.matches
    }

    pub fn total(&self) -> usize {
        self.total
    }

    pub fn truncated(&self) -> bool {
        self.total > self.matches.len()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn selected_idx(&self) -> usize {
        self.selected
    }

    pub fn selected(&self) -> Option<&SearchMatch> {
        self.matches.get(self.selected)
    }

    pub fn move_up(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    pub fn move_down(&mut self) {
        if !self.matches.is_empty() {
            self.selected = (self.selected + 1).min(self.matches.len() - 1);
        }
    }

    /// Replace the query and re-score. `sources` must reflect the current `scope`.
    pub fn set_query(&mut self, q: &str, sources: &[SearchSource<'_>]) {
        self.query = q.to_string();
        self.selected = 0;
        self.recompute(sources, &|| false);
    }

    /// Append one character and re-score incrementally.
    pub fn push_char(&mut self, c: char, sources: &[SearchSource<'_>]) {
        self.query.push(c);
        self.selected = 0;
        self.recompute(sources, &|| false);
    }

    /// Delete the last character and re-score.
    pub fn backspace(&mut self, sources: &[SearchSource<'_>]) {
        self.query.pop();
        self.selected = 0;
        self.recompute(sources, &|| false);
    }

    /// Change scope without changing the query; re-score against new sources.
    pub fn set_scope(&mut self, scope: SearchScope, sources: &[SearchSource<'_>]) {
        self.scope = scope;
        self.refine = None;
        self.selected = 0;
        self.recompute(sources, &|| false);
    }

    /// Fill `matches`/`total` from `sources`. Returns `false` when `cancelled`
    /// fired mid-scan (the caller discards the partial result).
    fn recompute(&mut self, sources: &[SearchSource<'_>], cancelled: &dyn Fn() -> bool) -> bool {
        self.matches.clear();
        self.total = 0;
        self.error = None;
        #[cfg(test)]
        {
            self.scanned = 0;
            self.flattened = 0;
            self.matchers_built = 0;
        }
        let trimmed = self.query.trim().to_string();
        let empty = trimmed.is_empty();
        let mode = self.mode;
        let options = self.options;

        let fingerprint: Vec<(u32, u64, usize)> = sources
            .iter()
            .map(|&(id, _, buf)| (id, buf.total_pushed(), buf.len()))
            .collect();

        // Flatten every source line, keeping back-references. The command
        // category searches captured runs only, so it never walks history.
        let filter = self.filter;
        let agent_panes = &self.agent_panes;
        let flat: Vec<FlatLine<'_>> = if filter == SearchFilter::Commands {
            self.commands
                .iter()
                .map(|command| {
                    (
                        command.pane_id,
                        command.line_idx.unwrap_or(0),
                        command.command.as_str(),
                        command.pane_label.as_str(),
                        command.from_tail.unwrap_or(0),
                        command.captured_at,
                        Some(command.run_id),
                        command.pane_instance,
                    )
                })
                .collect()
        } else {
            #[cfg(test)]
            {
                self.flattened = sources.iter().map(|&(_, _, buf)| buf.len()).sum();
            }
            sources
                .iter()
                .flat_map(|&(pane_id, label, buf)| {
                    let n = buf.len();
                    buf.iter().enumerate().filter_map(move |(idx, line)| {
                        if !filter.allows(pane_id, line, agent_panes) {
                            return None;
                        }
                        // `line_times` is kept parallel to `lines`, so the stamp is
                        // there for every index this iterator yields; falling back
                        // to `now` rather than skipping keeps a real line from
                        // vanishing out of the results.
                        let captured_at = buf.captured_at(idx).unwrap_or_else(SystemTime::now);
                        Some((pane_id, idx, line, label, n - 1 - idx, captured_at, None, 0))
                    })
                })
                .collect()
        };

        let mk = |f: &FlatLine<'_>, score: u32, span, repeat| SearchMatch {
            pane_id: f.0,
            pane_instance: f.7,
            line_idx: f.1,
            line: f.2.to_string(),
            score,
            pane_label: f.3.to_string(),
            span,
            from_tail: f.4,
            captured_at: f.5,
            repeat,
            command_run: f.6,
        };

        let mut hits: Vec<RankedSearchHit> = Vec::new();
        if empty {
            self.refine = None;
            for (i, _) in flat.iter().enumerate() {
                if i % CANCEL_STRIDE == 0 && cancelled() {
                    return false;
                }
                hits.push((i, 0, None));
            }
        } else {
            match mode {
                MatchMode::Literal => {
                    let refine_hits = self.refine.as_ref().and_then(|cache| {
                        (cache.fingerprint == fingerprint
                            && !options.whole_word
                            && !cache.query.is_empty()
                            && trimmed.contains(cache.query.as_str()))
                        .then(|| cache.hits.clone())
                    });
                    match refine_hits {
                        Some(indices) => {
                            for (n, i) in indices.into_iter().enumerate() {
                                if n % CANCEL_STRIDE == 0 && cancelled() {
                                    return false;
                                }
                                if let Some(f) = flat.get(i) {
                                    #[cfg(test)]
                                    {
                                        self.scanned += 1;
                                    }
                                    let sensitive = options.exact_case
                                        || trimmed.chars().any(char::is_uppercase);
                                    let found = if options.whole_word {
                                        find_literal_word(f.2, &trimmed, sensitive)
                                    } else {
                                        find_literal_with(f.2, &trimmed, sensitive)
                                    };
                                    if let Some(span) = found {
                                        hits.push((
                                            i,
                                            if on_word_boundaries(f.2, span) { 2 } else { 1 },
                                            Some(span),
                                        ));
                                    }
                                }
                            }
                        }
                        None => {
                            for (i, f) in flat.iter().enumerate() {
                                if i % CANCEL_STRIDE == 0 && cancelled() {
                                    return false;
                                }
                                #[cfg(test)]
                                {
                                    self.scanned += 1;
                                }
                                let sensitive =
                                    options.exact_case || trimmed.chars().any(char::is_uppercase);
                                let found = if options.whole_word {
                                    find_literal_word(f.2, &trimmed, sensitive)
                                } else {
                                    find_literal_with(f.2, &trimmed, sensitive)
                                };
                                if let Some(span) = found {
                                    hits.push((
                                        i,
                                        if on_word_boundaries(f.2, span) { 2 } else { 1 },
                                        Some(span),
                                    ));
                                }
                            }
                        }
                    }
                    self.refine = Some(RefineCache {
                        fingerprint,
                        query: trimmed.clone(),
                        hits: hits.iter().map(|&(i, _, _)| i).collect(),
                    });
                }
                MatchMode::Regex => {
                    self.refine = None;
                    let pattern = if options.whole_word {
                        format!(r"\b(?:{trimmed})\b")
                    } else {
                        trimmed.clone()
                    };
                    let regex = match RegexBuilder::new(&pattern)
                        .case_insensitive(!options.exact_case && !regex_has_uppercase(&trimmed))
                        .size_limit(1 << 20)
                        .dfa_size_limit(1 << 20)
                        .build()
                    {
                        Ok(regex) => regex,
                        Err(error) => {
                            self.error = Some(
                                error
                                    .to_string()
                                    .lines()
                                    .map(str::trim)
                                    .rfind(|line| !line.is_empty())
                                    .map(|line| line.strip_prefix("error: ").unwrap_or(line))
                                    .map_or_else(String::new, |line| {
                                        line.chars().take(120).collect()
                                    }),
                            );
                            return true;
                        }
                    };
                    for (i, f) in flat.iter().enumerate() {
                        if i % CANCEL_STRIDE == 0 && cancelled() {
                            return false;
                        }
                        #[cfg(test)]
                        {
                            self.scanned += 1;
                        }
                        if let Some(found) = regex.find(f.2) {
                            let span = (found.start(), found.end());
                            hits.push((
                                i,
                                if on_word_boundaries(f.2, span) { 2 } else { 1 },
                                Some(span),
                            ));
                        }
                    }
                }
                MatchMode::Fuzzy => {
                    self.refine = None;
                    #[cfg(test)]
                    {
                        self.scanned = flat.len();
                    }
                    // Score in cancellation-sized chunks so a superseded query
                    // stops mid-corpus instead of after every line. The matcher
                    // holds no per-call state, so one compiled pattern and one
                    // haystack buffer serve every chunk.
                    let mut matcher = Matcher::new(trimmed.as_str(), &Config::default());
                    #[cfg(test)]
                    {
                        self.matchers_built += 1;
                    }
                    let mut hay: Vec<&str> = Vec::with_capacity(CANCEL_STRIDE);
                    for (chunk, lines) in flat.chunks(CANCEL_STRIDE).enumerate() {
                        if cancelled() {
                            return false;
                        }
                        hay.clear();
                        hay.extend(lines.iter().map(|f| f.2));
                        let base = chunk * CANCEL_STRIDE;
                        for m in matcher.match_list(&hay) {
                            hits.push((base + m.index as usize, m.score as u32, None));
                        }
                    }
                }
            }
        }
        let mut groups: HashMap<(u32, &str, Option<u64>), usize> =
            HashMap::with_capacity(hits.len());
        let mut grouped: Vec<GroupedSearchHit> = Vec::with_capacity(hits.len());
        for (i, score, span) in hits {
            let key = (flat[i].0, flat[i].2, flat[i].6);
            if let Some(&group_idx) = groups.get(&key) {
                grouped[group_idx].3 += 1;
                if flat[i].4 < flat[grouped[group_idx].0].4 {
                    grouped[group_idx].0 = i;
                    grouped[group_idx].1 = score;
                    grouped[group_idx].2 = span;
                }
            } else {
                groups.insert(key, grouped.len());
                grouped.push((i, score, span, 1));
            }
        }
        let mut cmp = |a: &GroupedSearchHit, b: &GroupedSearchHit| {
            b.1.cmp(&a.1)
                .then(flat[a.0].4.cmp(&flat[b.0].4))
                .then(a.0.cmp(&b.0))
        };
        self.total = grouped.len();
        if grouped.len() > self.max_results {
            grouped.select_nth_unstable_by(self.max_results - 1, &mut cmp);
            grouped.truncate(self.max_results);
        }
        grouped.sort_by(cmp);
        self.matches = grouped
            .into_iter()
            .map(|(i, score, span, repeat)| mk(&flat[i], score, span, repeat))
            .collect();
        true
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::HistoryBuffer;

    fn buf_from(lines: &[&str]) -> HistoryBuffer {
        let mut b = HistoryBuffer::new(10_000);
        for &l in lines {
            b.push_line(l.to_string());
        }
        b
    }

    fn engine(scope: SearchScope) -> SearchEngine {
        SearchEngine::new(scope, 1_000)
    }

    #[test]
    fn category_filters_restrict_error_lines_and_agent_panes() {
        let shell = buf_from(&[
            "cargo test",
            "test output",
            "error[E0308]: mismatched types",
        ]);
        let agent = buf_from(&["assistant working", "FAILED: request timed out"]);
        let sources = [(1, "shell", &shell), (2, "agent", &agent)];

        let mut search = engine(SearchScope::Worktree);
        search.set_filter(SearchFilter::Errors, &[], &sources);
        assert_eq!(
            search
                .matches()
                .iter()
                .map(|m| m.line.as_str())
                .collect::<Vec<_>>(),
            [
                "error[E0308]: mismatched types",
                "FAILED: request timed out"
            ]
        );

        search.set_filter(SearchFilter::Agents, &[2], &sources);
        assert_eq!(
            search
                .matches()
                .iter()
                .map(|m| m.line.as_str())
                .collect::<Vec<_>>(),
            // Newest line first within a pane.
            ["FAILED: request timed out", "assistant working"]
        );
        assert!(search.matches().iter().all(|m| m.pane_id == 2));
    }

    #[test]
    fn command_filter_returns_one_identity_per_captured_run() {
        let history = buf_from(&[
            "cargo test",
            "test output mentions cargo test",
            "cargo test",
        ]);
        let sources = [(7, "shell", &history)];
        let commands = [
            SearchCommand {
                pane_id: 7,
                pane_instance: 1,
                run_id: 1,
                line_idx: Some(0),
                from_tail: Some(2),
                command: "cargo test".into(),
                pane_label: "worktree · tab · shell".into(),
                captured_at: std::time::UNIX_EPOCH,
            },
            SearchCommand {
                pane_id: 7,
                pane_instance: 1,
                run_id: 3,
                line_idx: Some(0),
                from_tail: Some(2),
                command: "cargo test".into(),
                pane_label: "worktree · tab · shell".into(),
                captured_at: std::time::UNIX_EPOCH,
            },
        ];

        let mut search = engine(SearchScope::Pane(7));
        search.queue_commands(&commands);
        search.set_filter(SearchFilter::Commands, &[], &sources);
        search.set_query("cargo test", &sources);

        assert_eq!(search.matches().len(), 2);
        assert!(search.matches().iter().all(|hit| hit.repeat == 1));
        assert!(search.matches().iter().all(|hit| hit.line == "cargo test"));
        assert!(search.matches().iter().all(|hit| hit.pane_id == 7));
        let run_ids: std::collections::HashSet<_> =
            search.matches().iter().map(|hit| hit.command_run).collect();
        assert_eq!(run_ids, [Some(1), Some(3)].into_iter().collect());
    }

    fn reference_matches(
        query: &str,
        mode: MatchMode,
        max_results: usize,
        sources: &[SearchSource<'_>],
    ) -> Vec<SearchMatch> {
        let trimmed = query.trim().to_string();
        let empty = trimmed.is_empty();
        let flat: Vec<FlatLine<'_>> = sources
            .iter()
            .flat_map(|&(pane_id, label, buf)| {
                let n = buf.len();
                buf.iter().enumerate().map(move |(idx, line)| {
                    let captured_at = buf.captured_at(idx).unwrap_or_else(SystemTime::now);
                    (pane_id, idx, line, label, n - 1 - idx, captured_at, None, 0)
                })
            })
            .collect();
        let mk = |f: &FlatLine<'_>, score: u32, span, repeat| SearchMatch {
            pane_id: f.0,
            pane_instance: f.7,
            line_idx: f.1,
            line: f.2.to_string(),
            score,
            pane_label: f.3.to_string(),
            span,
            from_tail: f.4,
            captured_at: f.5,
            repeat,
            command_run: f.6,
        };

        let mut hits: Vec<RankedSearchHit> = Vec::new();
        if empty {
            hits.extend(flat.iter().enumerate().map(|(i, _)| (i, 0, None)));
        } else {
            match mode {
                MatchMode::Literal => {
                    for (i, f) in flat.iter().enumerate() {
                        if let Some(span) = find_literal(f.2, &trimmed) {
                            hits.push((
                                i,
                                if on_word_boundaries(f.2, span) { 2 } else { 1 },
                                Some(span),
                            ));
                        }
                    }
                }
                MatchMode::Regex => {
                    unreachable!("reference matcher is only used for literal/fuzzy")
                }
                MatchMode::Fuzzy => {
                    let hay: Vec<&str> = flat.iter().map(|f| f.2).collect();
                    let mut matcher = Matcher::new(trimmed.as_str(), &Config::default());
                    for m in matcher.match_list(&hay) {
                        hits.push((m.index as usize, m.score as u32, None));
                    }
                }
            }
        }
        hits.sort_by(|a, b| b.1.cmp(&a.1).then(flat[a.0].4.cmp(&flat[b.0].4)));
        let mut groups: HashMap<(u32, &str), usize> = HashMap::with_capacity(hits.len());
        let mut grouped: Vec<GroupedSearchHit> = Vec::with_capacity(hits.len());
        for (i, score, span) in hits {
            let key = (flat[i].0, flat[i].2);
            if let Some(&group_idx) = groups.get(&key) {
                grouped[group_idx].3 += 1;
                if flat[i].4 < flat[grouped[group_idx].0].4 {
                    grouped[group_idx].0 = i;
                    grouped[group_idx].1 = score;
                    grouped[group_idx].2 = span;
                }
            } else {
                groups.insert(key, grouped.len());
                grouped.push((i, score, span, 1));
            }
        }
        grouped.sort_by(|a, b| b.1.cmp(&a.1).then(flat[a.0].4.cmp(&flat[b.0].4)));
        grouped.truncate(max_results.max(1));
        grouped
            .into_iter()
            .map(|(i, score, span, repeat)| mk(&flat[i], score, span, repeat))
            .collect()
    }

    // ── scope cycling ─────────────────────────────────────────────────────────

    #[test]
    fn scope_widen_cycles_forward() {
        let id = 1;
        assert_eq!(SearchScope::Pane(id).widen(id), SearchScope::Tab);
        assert_eq!(SearchScope::Tab.widen(id), SearchScope::Worktree);
        assert_eq!(SearchScope::Worktree.widen(id), SearchScope::Workspace);
        assert_eq!(SearchScope::Workspace.widen(id), SearchScope::Past);
        assert_eq!(SearchScope::Past.widen(id), SearchScope::Pane(id));
    }

    #[test]
    fn scope_narrow_cycles_backward() {
        let id = 1;
        assert_eq!(SearchScope::Tab.narrow(id), SearchScope::Pane(id));
        assert_eq!(SearchScope::Worktree.narrow(id), SearchScope::Tab);
        assert_eq!(SearchScope::Workspace.narrow(id), SearchScope::Worktree);
        assert_eq!(SearchScope::Past.narrow(id), SearchScope::Workspace);
        assert_eq!(SearchScope::Pane(id).narrow(id), SearchScope::Past);
    }

    #[test]
    fn scopes_have_the_user_facing_labels() {
        for (scope, label) in [
            (SearchScope::Pane(0), "pane"),
            (SearchScope::Tab, "tab"),
            (SearchScope::Worktree, "worktree"),
            (SearchScope::Workspace, "workspace"),
            (SearchScope::Past, "past"),
        ] {
            assert_eq!(scope.label(), label);
        }
    }

    // ── empty query ───────────────────────────────────────────────────────────

    #[test]
    fn empty_query_returns_recent_lines_newest_first() {
        let buf = buf_from(&["oldest", "middle", "newest"]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "pane", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("", &sources);
        let lines: Vec<_> = eng.matches().iter().map(|m| m.line.as_str()).collect();
        assert_eq!(lines, ["newest", "middle", "oldest"]);
    }

    #[test]
    fn empty_query_with_whitespace_treated_as_empty() {
        let buf = buf_from(&["a", "b"]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "pane", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("   ", &sources);
        // Whitespace-only → treated as empty → recent lines.
        assert_eq!(eng.matches().len(), 2);
        assert_eq!(eng.matches()[0].score, 0);
    }

    #[test]
    fn identical_lines_from_one_pane_group_with_a_count() {
        let buf = buf_from(&["same", "other", "same"]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "pane", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("same", &sources);
        assert_eq!(eng.matches().len(), 1);
        assert_eq!(eng.matches()[0].repeat, 2);
    }

    #[test]
    fn identical_lines_from_two_panes_do_not_group() {
        let a = buf_from(&["same"]);
        let b = buf_from(&["same"]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "a", &a), (2, "b", &b)];
        let mut eng = engine(SearchScope::Worktree);
        eng.set_query("same", &sources);
        assert_eq!(eng.matches().len(), 2);
        assert!(eng.matches().iter().all(|m| m.repeat == 1));
    }

    #[test]
    fn group_keeps_the_newest_occurrence() {
        let buf = buf_from(&["same", "other", "same"]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "pane", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("same", &sources);
        assert_eq!(eng.matches()[0].line_idx, 2);
        assert_eq!(eng.matches()[0].from_tail, 0);
    }

    #[test]
    fn matches_carry_the_capture_time_of_their_history_line() {
        use std::time::Duration;

        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut buf = HistoryBuffer::new(100);
        buf.push_line_at("older needle", base);
        buf.push_line_at("newer needle", base + Duration::from_secs(7));
        let sources: Vec<SearchSource<'_>> = vec![(1, "pane", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("needle", &sources);

        let mut stamps: Vec<_> = eng
            .matches()
            .iter()
            .map(|m| (m.line_idx, m.captured_at))
            .collect();
        stamps.sort_by_key(|&(idx, _)| idx);
        assert_eq!(stamps, [(0, base), (1, base + Duration::from_secs(7))]);
    }

    #[test]
    fn empty_query_groups_spinner_repeats() {
        let buf = buf_from(&["⠋", "⠙", "⠋", "⠋"]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "pane", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("", &sources);
        let spinner = eng.matches().iter().find(|m| m.line == "⠋").unwrap();
        assert_eq!(spinner.repeat, 3);
        assert_eq!(spinner.from_tail, 0);
    }

    // ── fuzzy matching ────────────────────────────────────────────────────────

    #[test]
    fn fuzzy_query_scores_and_ranks_matches() {
        let buf = buf_from(&["cargo build --release", "cargo test", "not a match"]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "pane", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("cargo", &sources);
        let lines: Vec<_> = eng.matches().iter().map(|m| m.line.as_str()).collect();
        // Both cargo lines should match; "not a match" should not.
        assert!(lines.iter().all(|l| l.contains("cargo")));
        assert!(!lines.contains(&"not a match"));
    }

    #[test]
    fn case_insensitive_match() {
        let buf = buf_from(&["Error: file not found", "warning: unused variable"]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "pane", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("error", &sources);
        assert_eq!(eng.matches().len(), 1);
        assert!(eng.matches()[0].line.contains("Error"));
    }

    #[test]
    fn no_query_match_returns_empty_results_for_fuzzy() {
        let buf = buf_from(&["hello world"]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "pane", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("zzzzz_no_match", &sources);
        assert!(eng.matches().is_empty());
    }

    // ── multi-pane ────────────────────────────────────────────────────────────

    #[test]
    fn multi_pane_results_include_pane_label() {
        let buf_a = buf_from(&["build success"]);
        let buf_b = buf_from(&["build failed"]);
        let sources: Vec<SearchSource<'_>> =
            vec![(1, "tab 1 · main", &buf_a), (2, "tab 2 · feat", &buf_b)];
        let mut eng = engine(SearchScope::Worktree);
        eng.set_query("build", &sources);
        assert_eq!(eng.matches().len(), 2);
        let labels: Vec<_> = eng
            .matches()
            .iter()
            .map(|m| m.pane_label.as_str())
            .collect();
        assert!(labels.contains(&"tab 1 · main"));
        assert!(labels.contains(&"tab 2 · feat"));
    }

    #[test]
    fn results_capped_at_max_results() {
        let lines: Vec<String> = (0..200).map(|i| format!("match line {i}")).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let buf = buf_from(&refs);
        let sources: Vec<SearchSource<'_>> = vec![(1, "pane", &buf)];
        let mut eng = SearchEngine::new(SearchScope::Pane(1), 50);
        eng.set_query("match", &sources);
        assert_eq!(eng.matches().len(), 50);
    }

    #[test]
    fn max_results_one_never_panics() {
        let buf = buf_from(&["a", "b", "c"]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "pane", &buf)];
        let mut eng = SearchEngine::new(SearchScope::Pane(1), 1);
        eng.set_query("a", &sources);
        assert!(eng.matches().len() <= 1);
    }

    #[test]
    fn scope_pane_filters_to_single_pane_via_sources() {
        // The host provides only the relevant pane's buffer for Pane scope.
        let buf_a = buf_from(&["only from pane a"]);
        let sources: Vec<SearchSource<'_>> = vec![(7, "pane a", &buf_a)];
        let mut eng = engine(SearchScope::Pane(7));
        eng.set_query("pane", &sources);
        assert!(eng.matches().iter().all(|m| m.pane_id == 7));
    }

    // ── navigation ────────────────────────────────────────────────────────────

    #[test]
    fn move_up_down_clamps() {
        let buf = buf_from(&["a", "b", "c"]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "pane", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("", &sources);
        assert_eq!(eng.selected_idx(), 0);
        eng.move_up(); // clamp at 0
        assert_eq!(eng.selected_idx(), 0);
        eng.move_down();
        assert_eq!(eng.selected_idx(), 1);
        eng.move_down();
        assert_eq!(eng.selected_idx(), 2);
        eng.move_down(); // clamp at len-1
        assert_eq!(eng.selected_idx(), 2);
    }

    #[test]
    fn move_down_on_empty_results_does_not_panic() {
        let buf = buf_from(&[]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "pane", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("anything", &sources);
        eng.move_down(); // no panic
        assert_eq!(eng.selected_idx(), 0);
    }

    #[test]
    fn push_char_and_backspace_are_incremental() {
        let buf = buf_from(&["cargo build", "cargo test", "ninja"]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "pane", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.push_char('c', &sources);
        eng.push_char('a', &sources);
        eng.push_char('r', &sources);
        assert_eq!(eng.query(), "car");
        assert!(
            eng.matches()
                .iter()
                .all(|m| m.line.to_lowercase().contains('c'))
        );
        eng.backspace(&sources);
        assert_eq!(eng.query(), "ca");
    }

    // ── set_scope ─────────────────────────────────────────────────────────────

    #[test]
    fn set_scope_recomputes_against_new_sources() {
        let buf_a = buf_from(&["pane a output"]);
        let buf_b = buf_from(&["pane b output"]);
        let sources_a: Vec<SearchSource<'_>> = vec![(1, "a", &buf_a)];
        let sources_b: Vec<SearchSource<'_>> = vec![(2, "b", &buf_b)];

        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("pane", &sources_a);
        assert_eq!(eng.matches().len(), 1);
        assert_eq!(eng.matches()[0].pane_id, 1);

        eng.set_scope(SearchScope::Tab, &sources_b);
        assert_eq!(eng.matches().len(), 1);
        assert_eq!(eng.matches()[0].pane_id, 2);
    }

    // ── empty buffer ──────────────────────────────────────────────────────────

    #[test]
    fn empty_history_returns_zero_results_without_panic() {
        let buf = HistoryBuffer::new(1_000);
        let sources: Vec<SearchSource<'_>> = vec![(1, "empty pane", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("anything", &sources);
        assert!(eng.matches().is_empty());
        assert!(eng.selected().is_none());
    }

    // ── literal / ranking ─────────────────────────────────────────────────────

    fn lines_of(eng: &SearchEngine) -> Vec<&str> {
        eng.matches().iter().map(|m| m.line.as_str()).collect()
    }

    #[test]
    fn literal_word_boundary_beats_embedded_hit() {
        let buf = buf_from(&["b158_docs_then_gate.sh", "ssh host"]);
        let srcs: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("ssh", &srcs);
        assert_eq!(lines_of(&eng), ["ssh host"]);
        assert_eq!(eng.matches()[0].span, Some((0, 3)));
        assert_eq!(eng.matches()[0].score, 2);
    }

    #[test]
    fn literal_smart_case() {
        let buf = buf_from(&["ssh host", "SSH host"]);
        let srcs: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("SSH", &srcs);
        assert_eq!(lines_of(&eng), ["SSH host"]);
        eng.set_query("ssh", &srcs);
        assert_eq!(eng.matches().len(), 2);
    }

    #[test]
    fn regex_mode_matches_alternation() {
        let buf = buf_from(&["error: failed", "warning", "err:"]);
        let srcs: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_mode(MatchMode::Regex, &srcs);
        eng.set_query(r"err(or)?:", &srcs);
        assert_eq!(lines_of(&eng), ["err:", "error: failed"]);
        assert_eq!(eng.matches()[0].span, Some((0, 4)));
    }

    #[test]
    fn regex_smart_case_ignores_escape_letters() {
        let buf = buf_from(&["Error: disk full", "ERROR 42"]);
        let srcs: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_mode(MatchMode::Regex, &srcs);
        // `\S`, `\W`, `\pL` and `(?P<…>)` are syntax: the query stays
        // case-insensitive and finds both spellings.
        for query in [r"error\S*", r"error\W", r"\pLrror", r"(?P<word>error)"] {
            eng.set_query(query, &srcs);
            assert_eq!(eng.matches().len(), 2, "{query}");
        }
        // A real uppercase letter still makes the regex case-sensitive.
        eng.set_query(r"Error\S*", &srcs);
        assert_eq!(lines_of(&eng), ["Error: disk full"]);
        assert!(regex_has_uppercase(r"\x{1F}A"));
        assert!(!regex_has_uppercase(r"\x1F\u00E9\p{Lu}"));
    }

    #[test]
    fn regex_smart_case_treats_class_uppercase_as_literal_text() {
        let buf = buf_from(&["Perror", "perror"]);
        let srcs: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_mode(MatchMode::Regex, &srcs);
        // The `P` is inside a character class, not `(?P<name>` metadata.
        eng.set_query(r"[(?P<]error", &srcs);
        assert_eq!(lines_of(&eng), ["Perror"]);
    }

    #[test]
    fn regex_smart_case_ignores_capture_names_and_flags() {
        let buf = buf_from(&["Error: disk full", "ERROR 42"]);
        let srcs: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_mode(MatchMode::Regex, &srcs);
        // Capture names and inline flag letters are metadata, not matched text,
        // so these lowercase patterns stay case-insensitive.
        for query in [r"(?P<Word>error)", r"(?<Word>error)", r"(?U)error"] {
            eng.set_query(query, &srcs);
            assert_eq!(eng.matches().len(), 2, "{query}");
        }
    }

    #[test]
    fn whole_word_rejects_login_for_log() {
        let buf = buf_from(&["login", "log file"]);
        let srcs: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("log", &srcs);
        eng.set_options(
            MatchOptions {
                whole_word: true,
                ..MatchOptions::default()
            },
            &srcs,
        );
        assert_eq!(lines_of(&eng), ["log file"]);
    }

    #[test]
    fn whole_word_extension_finds_the_longer_word() {
        let buf = buf_from(&["login"]);
        let srcs: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_options(
            MatchOptions {
                whole_word: true,
                ..MatchOptions::default()
            },
            &srcs,
        );
        eng.set_query("log", &srcs);
        eng.push_char('i', &srcs);
        eng.push_char('n', &srcs);
        assert_eq!(lines_of(&eng), ["login"]);
    }

    #[test]
    fn whole_word_finds_a_later_occurrence() {
        let buf = buf_from(&["catalog cat"]);
        let srcs: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_options(
            MatchOptions {
                whole_word: true,
                ..MatchOptions::default()
            },
            &srcs,
        );
        eng.set_query("cat", &srcs);
        assert_eq!(eng.matches().len(), 1);
        assert_eq!(eng.matches()[0].span, Some((8, 11)));
    }

    #[test]
    fn whole_word_respects_unicode_boundaries() {
        let buf = buf_from(&["café"]);
        let srcs: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_options(
            MatchOptions {
                whole_word: true,
                ..MatchOptions::default()
            },
            &srcs,
        );
        eng.set_query("caf", &srcs);
        assert!(eng.matches().is_empty());
    }

    #[test]
    fn exact_case_refuses_other_case() {
        let buf = buf_from(&["Error", "error"]);
        let srcs: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("error", &srcs);
        eng.set_options(
            MatchOptions {
                exact_case: true,
                ..MatchOptions::default()
            },
            &srcs,
        );
        assert_eq!(lines_of(&eng), ["error"]);
    }

    #[test]
    fn invalid_regex_sets_error_and_empty() {
        let buf = buf_from(&["error"]);
        let srcs: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_mode(MatchMode::Regex, &srcs);
        eng.set_query("[", &srcs);
        assert!(eng.matches().is_empty());
        assert!(eng.error().is_some());
        assert!(eng.error().unwrap().contains("unclosed"));
    }

    #[test]
    fn total_counts_beyond_the_cap() {
        let buf = buf_from(&["hit 1", "hit 2", "hit 3", "hit 4", "hit 5"]);
        let srcs: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = SearchEngine::new(SearchScope::Pane(1), 2);
        eng.set_query("hit", &srcs);
        assert_eq!(eng.matches().len(), 2);
        assert_eq!(eng.total(), 5);
        assert!(eng.truncated());
    }

    #[test]
    fn fuzzy_ignores_options() {
        let buf = buf_from(&["CARGO build"]);
        let srcs: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_mode(MatchMode::Fuzzy, &srcs);
        eng.set_options(
            MatchOptions {
                exact_case: true,
                whole_word: true,
            },
            &srcs,
        );
        eng.set_query("cargo", &srcs);
        assert_eq!(eng.matches().len(), 1);
    }

    #[test]
    fn equal_scores_newer_first() {
        let buf = buf_from(&["ssh one", "ssh two"]);
        let srcs: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("ssh", &srcs);
        assert_eq!(lines_of(&eng), ["ssh two", "ssh one"]);
        assert_eq!(eng.matches()[0].from_tail, 0);
    }

    #[test]
    fn fuzzy_mode_restores_subsequence_hits() {
        let buf = buf_from(&["cargo build"]);
        let srcs: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("cgbld", &srcs);
        assert!(eng.matches().is_empty());
        eng.set_mode(MatchMode::Fuzzy, &srcs);
        assert_eq!(eng.mode(), MatchMode::Fuzzy);
        assert_eq!(eng.matches().len(), 1);
        assert_eq!(eng.matches()[0].span, None);
    }

    #[test]
    fn empty_query_merges_sources_by_from_tail() {
        let a = buf_from(&["a0", "a1", "a2"]);
        let b = buf_from(&["b0"]);
        let srcs: Vec<SearchSource<'_>> = vec![(1, "a", &a), (2, "b", &b)];
        let mut eng = engine(SearchScope::Worktree);
        eng.set_query("", &srcs);
        assert_eq!(lines_of(&eng), ["a2", "b0", "a1", "a0"]);
    }

    #[test]
    fn scope_cycle_wraps_without_a_profile_scope() {
        let mut s = SearchScope::Pane(1);
        for _ in 0..4 {
            s = s.widen(1);
        }
        assert_eq!(s, SearchScope::Past);
        let mut s = SearchScope::Pane(1);
        for _ in 0..4 {
            s = s.narrow(1);
        }
        assert_eq!(s, SearchScope::Tab);
    }

    #[test]
    fn ten_thousand_lines_complete() {
        let owned: Vec<String> = (0..10_000).map(|i| format!("line {i} ssh host")).collect();
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        let buf = buf_from(&refs);
        let srcs: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("ssh", &srcs);
        assert_eq!(eng.matches().len(), 1_000);
    }

    #[test]
    fn grouped_output_matches_reference() {
        let words = [
            "ssh host",
            "SSH host",
            "shell prompt",
            "push changes",
            "status clean",
            "other output",
        ];
        let queries = ["s", "sh", "ssh", "sh", "s", ""];
        let mut state = 0xB171_5EED_u64;

        for case in 0..200 {
            let pane_count = 1 + (next_random(&mut state) % 4) as usize;
            let mut buffers = Vec::with_capacity(pane_count);
            for _ in 0..pane_count {
                let mut buf = HistoryBuffer::new(32);
                let line_count = 1 + (next_random(&mut state) % 12) as usize;
                for _ in 0..line_count {
                    let word = words[next_random(&mut state) as usize % words.len()];
                    let suffix = next_random(&mut state) % 3;
                    buf.push_line(if suffix == 0 {
                        word.to_string()
                    } else {
                        format!("{word} {suffix}")
                    });
                }
                buffers.push(buf);
            }
            let labels: Vec<String> = (0..pane_count).map(|i| format!("pane {i}")).collect();
            let sources: Vec<SearchSource<'_>> = buffers
                .iter()
                .zip(labels.iter())
                .enumerate()
                .map(|(i, (buf, label))| (i as u32, label.as_str(), buf))
                .collect();

            for mode in [MatchMode::Literal, MatchMode::Fuzzy] {
                let mut eng = SearchEngine::new(SearchScope::Workspace, 1_000);
                eng.set_mode(mode, &sources);
                for query in queries {
                    eng.set_query(query, &sources);
                    let expected = reference_matches(query, mode, 1_000, &sources);
                    assert_eq!(
                        eng.matches(),
                        expected.as_slice(),
                        "case {case}, mode {mode:?}, query {query:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn growing_literal_query_scans_only_previous_hits() {
        let buf = buf_from(&["s", "ss", "ssh", "other"]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("s", &sources);
        let previous_hits = eng.matches().len();
        eng.push_char('s', &sources);
        assert!(eng.scanned <= previous_hits);
    }

    #[test]
    fn new_lines_invalidate_refine() {
        let mut buf = buf_from(&["silo", "other"]);
        let mut eng = engine(SearchScope::Pane(1));
        {
            let sources: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
            eng.set_query("s", &sources);
        }
        buf.push_line("ss".to_string());
        let sources: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        eng.push_char('s', &sources);
        assert_eq!(eng.scanned, buf.len());
        assert!(eng.matches().iter().any(|m| m.line == "ss"));
    }

    #[test]
    fn fuzzy_never_uses_refine() {
        let buf = buf_from(&["shell", "ssh", "other"]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_mode(MatchMode::Fuzzy, &sources);
        eng.set_query("s", &sources);
        eng.push_char('s', &sources);
        assert_eq!(eng.scanned, buf.len());
        assert!(eng.refine.is_none());
    }

    #[test]
    fn max_results_cut_keeps_order() {
        let buf = buf_from(&["ssh oldest", "ssh middle", "ssh newest", "ssh latest"]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = SearchEngine::new(SearchScope::Pane(1), 2);
        eng.set_query("ssh", &sources);
        assert_eq!(lines_of(&eng), ["ssh latest", "ssh newest"]);
    }

    #[test]
    fn queueing_state_scores_nothing() {
        let buf = buf_from(&["ssh one", "ssh two"]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.set_query("ssh", &sources);
        assert_eq!(eng.total(), 2);
        let scored = eng.scanned;
        eng.queue_query("other");
        assert_eq!(eng.query(), "other");
        assert!(eng.matches().is_empty());
        assert_eq!(eng.total(), 0);
        assert_eq!(eng.selected_idx(), 0);
        assert_eq!(eng.scanned, scored, "queueing a query scores nothing");
    }

    #[test]
    fn streamed_matches_install_in_rank_order() {
        let buf = buf_from(&["ssh one", "ssh two", "other"]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut sync = engine(SearchScope::Pane(1));
        sync.set_query("ssh", &sources);

        let mut streamed = engine(SearchScope::Pane(1));
        streamed.queue_query("ssh");
        for batch in sync.matches().chunks(1) {
            streamed.append_async_matches(batch.to_vec());
        }
        streamed.finish_async_results(sync.total(), None);

        assert_eq!(streamed.matches(), sync.matches());
        assert_eq!(streamed.total(), sync.total());
        assert!(!streamed.truncated());
        assert_eq!(streamed.selected_idx(), 0);
    }

    #[test]
    fn completed_cancellable_scan_matches_the_synchronous_engine() {
        let buf = buf_from(&["ssh host", "push changes", "status clean", "other"]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut sync = engine(SearchScope::Pane(1));
        sync.set_query("sh", &sources);

        let mut async_eng = engine(SearchScope::Pane(1));
        async_eng.queue_query("sh");
        assert!(async_eng.recompute_cancellable(&sources, &|| false));

        assert_eq!(async_eng.matches(), sync.matches());
        assert_eq!(async_eng.total(), sync.total());
        assert_eq!(async_eng.error(), sync.error());
    }

    #[test]
    fn a_cancelled_scan_reports_incomplete_and_scores_nothing() {
        let owned: Vec<String> = (0..2_000).map(|i| format!("line {i} ssh")).collect();
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        let buf = buf_from(&refs);
        let sources: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.queue_query("ssh");
        assert!(!eng.recompute_cancellable(&sources, &|| true));
        assert!(eng.matches().is_empty());
    }

    #[test]
    fn cancellation_is_polled_every_stride_not_every_line() {
        let owned: Vec<String> = (0..1_000).map(|i| format!("line {i} ssh")).collect();
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        let buf = buf_from(&refs);
        let sources: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let polls = std::cell::Cell::new(0_usize);
        let mut eng = engine(SearchScope::Pane(1));
        eng.queue_query("ssh");
        assert!(eng.recompute_cancellable(&sources, &|| {
            polls.set(polls.get() + 1);
            false
        }));
        // 1_000 lines / 256 ≈ 4 polls, not 1_000.
        assert_eq!(polls.get(), 4, "one poll per 256 lines, not per line");
    }

    #[test]
    fn fuzzy_scan_honours_cancellation() {
        let buf = buf_from(&["shell prompt", "ssh host", "other"]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.queue_mode(MatchMode::Fuzzy);
        eng.queue_query("shp");
        assert!(!eng.recompute_cancellable(&sources, &|| true));
        assert!(eng.matches().is_empty());
    }

    #[test]
    fn queued_growing_query_reuses_the_refine_cache() {
        let buf = buf_from(&["s", "ss", "ssh", "other"]);
        let sources: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = engine(SearchScope::Pane(1));
        eng.queue_max_results(1_000);
        eng.queue_scope(SearchScope::Pane(1));
        eng.queue_mode(MatchMode::Literal);
        eng.queue_options(MatchOptions::default());
        eng.queue_query("s");
        assert!(eng.recompute_cancellable(&sources, &|| false));
        assert_eq!(eng.scanned, buf.len());
        assert_eq!(eng.total(), 3);

        eng.queue_query("ss");
        assert!(eng.recompute_cancellable(&sources, &|| false));
        assert_eq!(eng.scanned, 3, "only the previous hits are re-filtered");
        assert_eq!(eng.total(), 2);
    }

    #[test]
    fn fuzzy_scan_compiles_the_query_once_across_chunks() {
        let lines: Vec<String> = (0..1_000).map(|i| format!("shell line {i}")).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let buf = buf_from(&refs);
        let sources: Vec<SearchSource<'_>> = vec![(1, "p", &buf)];
        let mut eng = SearchEngine::new(SearchScope::Pane(1), 2_000);
        eng.set_mode(MatchMode::Fuzzy, &sources);
        eng.set_query("shl", &sources);
        // 1_000 lines span four cancellation chunks; one matcher serves them all.
        assert_eq!(eng.matchers_built, 1, "one compiled pattern per scan");
        assert_eq!(
            eng.matches(),
            reference_matches("shl", MatchMode::Fuzzy, 2_000, &sources).as_slice(),
            "chunked scoring keeps whole-corpus indices and scores"
        );
    }

    #[test]
    fn command_filter_never_walks_history_lines() {
        let lines: Vec<String> = (0..500).map(|i| format!("output {i}")).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let buf = buf_from(&refs);
        let sources: Vec<SearchSource<'_>> = vec![(7, "shell", &buf)];
        let commands = [SearchCommand {
            pane_id: 7,
            pane_instance: 1,
            run_id: 1,
            line_idx: Some(0),
            from_tail: Some(499),
            command: "cargo test".into(),
            pane_label: "shell".into(),
            captured_at: std::time::UNIX_EPOCH,
        }];
        let mut eng = engine(SearchScope::Pane(7));
        eng.set_query("cargo", &sources);
        assert_eq!(eng.flattened, buf.len(), "other categories walk history");

        eng.queue_commands(&commands);
        eng.set_filter(SearchFilter::Commands, &[], &sources);
        assert_eq!(eng.flattened, 0, "commands search captured runs only");
        assert_eq!(lines_of(&eng), ["cargo test"]);
        eng.push_char(' ', &sources);
        assert_eq!(eng.flattened, 0);
        assert_eq!(eng.total(), 1);
    }

    fn next_random(state: &mut u64) -> u32 {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (*state >> 32) as u32
    }
}
