//! The right panel: a tabbed accordion sidebar over the focused worktree.
//! Three top-level tabs group the sections by concern:
//! - **Git** — Changes, Commits, Branches, Stash, Files
//! - **Work** — PR, Issues, Jobs, Tests
//! - **System** — Notifications, Logs, Sandbox, Telemetry, Keys
//!
//! Each tab shows its own accordion; `[panel] sections` reorders/hides sections
//! within the full list, and tabs filter that list to their assigned sections.
//!
//! Split into two halves:
//! - [`PanelData`] — the git/GitHub payload, rebuilt by the host's background
//!   model hydration and carried on the `FrameModel`. Cheap to clone, `Send`.
//! - [`PanelUi`] — the interactive state (active tab, open section, panel
//!   width, row cursor, the banked hunk previews). Owned by the event loop so
//!   it survives data refreshes.
//!
//! Rendering lives in `chrome.rs` next to the other `draw_*` surfaces; this
//! module owns the data model + the pure key→intent navigation logic.
//! `budget` owns the pure vertical-allocation math.

pub mod budget;
pub mod confirm;
pub(crate) mod context_hints;
pub mod docs;
pub mod frame;
pub mod gitfull;
pub mod gitui;
pub mod graph;
pub mod hints;
pub(crate) mod layout_hints;
pub(crate) mod lead_bar;
pub(crate) mod media;
pub mod rollback;
pub mod scope;
pub mod section_keys;
pub mod sections;
pub mod skeleton;
pub mod staging;

use termwiz::input::{KeyCode, Modifiers};

/// Freshness of the header's ahead/behind read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpstreamRead {
    #[default]
    Fresh,
    Stale,
    Unavailable,
}

/// Whether this panel's location is a git work tree, outside git, or could not
/// be classified. Read failures after `Repository` remain visible as unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepoPresence {
    #[default]
    Repository,
    NotARepo,
}

/// Zone membership shown in the panel header.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ZoneChip {
    #[default]
    Unzoned,
    Named(String),
    Unknown,
}

/// The four top-level panel tabs that group sections by concern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PanelTab {
    /// Git operations: Changes, Commits, Branches, Stash, Files.
    #[default]
    Git,
    /// Work-item context: PR, Issues, Jobs, Tests.
    Work,
    /// System & monitoring: Notifications, Logs, Sandbox, Telemetry, Keys.
    #[allow(dead_code)]
    System,
    /// Built-in documentation: the Help section (docked twin of the F1 overlay).
    Help,
}

impl PanelTab {
    pub fn label(self) -> &'static str {
        match self {
            PanelTab::Git => "git",
            PanelTab::Work => "work",
            PanelTab::System => "system",
            PanelTab::Help => "help",
        }
    }

    pub fn as_key(self) -> &'static str {
        self.label()
    }

    pub fn from_key(key: &str) -> Option<PanelTab> {
        match key {
            "git" => Some(PanelTab::Git),
            "work" => Some(PanelTab::Work),
            "system" => Some(PanelTab::System),
            "help" => Some(PanelTab::Help),
            _ => None,
        }
    }

    pub fn next(self) -> PanelTab {
        match self {
            PanelTab::Git => PanelTab::Work,
            PanelTab::Work => PanelTab::System,
            PanelTab::System => PanelTab::Help,
            PanelTab::Help => PanelTab::Git,
        }
    }

    pub fn prev(self) -> PanelTab {
        match self {
            PanelTab::Git => PanelTab::Help,
            PanelTab::Work => PanelTab::Git,
            PanelTab::System => PanelTab::Work,
            PanelTab::Help => PanelTab::System,
        }
    }

    /// Next tab when Git is unavailable for the focused context.
    pub fn next_without_git(self) -> PanelTab {
        match self {
            PanelTab::Git | PanelTab::Work => PanelTab::System,
            PanelTab::System => PanelTab::Help,
            PanelTab::Help => PanelTab::Work,
        }
    }

    /// Previous tab when Git is unavailable for the focused context.
    pub fn prev_without_git(self) -> PanelTab {
        match self {
            PanelTab::Git | PanelTab::Work => PanelTab::Help,
            PanelTab::System => PanelTab::Work,
            PanelTab::Help => PanelTab::System,
        }
    }
}

/// A mouse/row target inside the rendered panel. The frame builder attaches
/// these to rows; the loop resolves clicks and row-mode Enter against them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelHit {
    /// A closed (or open) section's one-line row.
    OpenSection(Section),
    /// The "… +N more · e expand" overflow row.
    Expand,
    /// The i-th actionable row of a section's content.
    Row(Section, usize),
    /// A row inside an open git drill's own document/list.
    GitDrill(usize),
    /// A painted media transport control. Unlike a row, this is a direct
    /// operation target and is shared by keyboard and mouse dispatch.
    MediaAction(MediaAction),
    /// A click on the tab bar: resolved by x-position via `panel_tab_hit`.
    #[allow(dead_code)]
    Tab(PanelTab),
    /// The pinned Lead footer: jump to the Lead (`jump-lead`).
    LeadJump,
    /// The footer's approvals chip: open System ▸ Notifications at the pending request.
    LeadApprovals,
}

/// Transport controls painted by the Media section. The panel owns only the
/// intent; `media_ctl` owns the provider dispatch and keeps it off the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaAction {
    PlayPause,
    Next,
    Previous,
    Shuffle,
    Loop,
    VolumeUp,
    VolumeDown,
    SeekForward,
    SeekBack,
    ChapterNext,
    ChapterPrev,
    Fullscreen,
}

/// One of the accordion sections, in built-in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Section {
    #[default]
    Changes,
    Commits,
    Branches,
    Stash,
    /// Unified cross-repo, cross-tool "My Work" feed: assigned issues (all
    /// providers), review-requested / authored PRs, high-priority notifications.
    Mine,
    /// Agent pipeline lanes and their lane-scoped work expansions.
    Pipeline,
    /// Cross-worktree attention stream (multibuffer-style): failing CI (and,
    /// later, dirty files / content matches) across *all* worktrees, grouped by
    /// worktree with per-row source labels. Read-only.
    Across,
    /// Pull-request state, CI checks, review threads. (Renamed from "git".)
    Pr,
    /// CI/CD runs across providers (AV group): run history + per-run state.
    Ci,
    /// Local merge queue (the fold-actor): per-branch land/defer status.
    MergeQueue,
    /// PR queue (team mode): per-pull-request blocker/status on the forge.
    PrQueue,
    Issues,
    Files,
    /// Compiler / linter / test diagnostics.
    Problems,
    /// Configured shell jobs (build, test, run). (Renamed from "tasks".)
    Jobs,
    Tests,
    /// LSP / tree-sitter document-symbol outline for the selected file.
    Symbols,
    Notifications,
    Logs,
    Sandbox,
    /// Configured `[host.*]` machines (hosts-as-resources): per-host state,
    /// inventory, and provision/re-probe/consent/rm-cache actions.
    Hosts,
    /// Configured `[env.<name>]` environments: placement kind, region/size, and
    /// (for provider envs) whether a token resolves. Authored via the palette
    /// "New environment…" wizard / `thegn env create`.
    Environments,
    /// Active ingress shares (`[share]`): the ports this worktree exposes and
    /// their public URLs.
    Share,
    /// Active auto port forwards (`[forward]`): sandbox-internal dev-server ports
    /// forwarded to the host's loopback for browser preview.
    Forward,
    Telemetry,
    /// Now-playing + transport for the optional `[media]` feature. Hidden unless
    /// `[media] enabled`.
    Media,
    /// AI-account rate-limit usage for the optional `[usage]` feature: one block
    /// per tracked account with its windows, plan/org identity, and reset
    /// countdowns. Hidden unless `[usage] enabled`.
    Usage,
    Keys,
    /// Built-in documentation, rendered from the embedded help registry —
    /// the docked twin of the F1 overlay (`o` there opens the page here).
    Help,
}

/// Which side a System-tab section's data lives on ([`Section::system_locality`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Locality {
    /// Fed from the service's topics: correct for a remote TUI.
    Service,
    /// Read from the machine the TUI runs on.
    Seat,
}

/// The accordion's built-in display order — the default when `[panel]
/// sections` is unset. Grouped by tab:
/// - Git (5): Changes, Commits, Branches, Stash, Files
/// - Work (12): Pipeline, Mine, Across, Pr, Ci, MergeQueue, PrQueue, Issues, Problems, Jobs, Tests, Symbols
/// - System (11): Notifications, Logs, Sandbox, Hosts, Environments, Share, Forward, Telemetry, Keys, Media, Usage
/// - Help (1): Help
///
/// The live order (config-reordered, possibly trimmed) rides on
/// [`PanelUi::order`]; numbered jump keys index the ACTIVE TAB's slice.
pub const SECTION_ORDER: [Section; 29] = [
    // Git tab
    Section::Changes,
    Section::Commits,
    Section::Branches,
    Section::Stash,
    Section::Files,
    // Work tab
    Section::Pipeline,
    Section::Mine,
    Section::Across,
    Section::Pr,
    Section::Ci,
    Section::MergeQueue,
    Section::PrQueue,
    Section::Issues,
    Section::Problems,
    Section::Jobs,
    Section::Tests,
    Section::Symbols,
    // System tab
    Section::Notifications,
    Section::Logs,
    Section::Sandbox,
    Section::Hosts,
    Section::Environments,
    Section::Share,
    Section::Forward,
    Section::Telemetry,
    Section::Keys,
    Section::Media,
    Section::Usage,
    // Help tab
    Section::Help,
];

impl Section {
    /// The one-line row label.
    pub fn label(self) -> &'static str {
        match self {
            Section::Changes => "changes",
            Section::Commits => "commits",
            Section::Branches => "branches",
            Section::Stash => "stash",
            Section::Mine => "mine",
            Section::Pipeline => "pipeline",
            Section::Across => "attention",
            Section::Pr => "pr",
            Section::Ci => "ci",
            Section::MergeQueue => "merge",
            Section::PrQueue => "prq",
            Section::Files => "files",
            Section::Problems => "problems",
            Section::Jobs => "jobs",
            Section::Tests => "tests",
            Section::Symbols => "symbols",
            Section::Sandbox => "sandbox",
            Section::Hosts => "hosts",
            Section::Environments => "environments",
            Section::Telemetry => "telemetry",
            Section::Keys => "keys",
            Section::Help => "help",
            Section::Issues => "issues",
            Section::Notifications => "notifications",
            Section::Logs => "logs",
            Section::Media => "media",
            Section::Usage => "usage",
            Section::Share => "share",
            Section::Forward => "forward",
        }
    }

    /// Which top-level tab this section belongs to.
    pub fn tab(self) -> PanelTab {
        match self {
            Section::Changes
            | Section::Commits
            | Section::Branches
            | Section::Stash
            | Section::Files => PanelTab::Git,
            Section::Pipeline
            | Section::Mine
            | Section::Across
            | Section::Pr
            | Section::Ci
            | Section::MergeQueue
            | Section::PrQueue
            | Section::Issues
            | Section::Problems
            | Section::Jobs
            | Section::Tests
            | Section::Symbols => PanelTab::Work,
            Section::Notifications
            | Section::Logs
            | Section::Sandbox
            | Section::Hosts
            | Section::Environments
            | Section::Share
            | Section::Forward
            | Section::Telemetry
            | Section::Media
            | Section::Usage
            | Section::Keys => PanelTab::System,
            Section::Help => PanelTab::Help,
        }
    }

    /// Where a System-tab section's data comes from when the TUI is attached
    /// to a remote service; `None` outside the System tab.
    ///
    /// `Service`: the section is fed from a service topic, so a remote TUI
    /// shows the service host's facts. `Seat`: the section still reads this
    /// machine (its database, logs, config, processes), so a remote TUI shows
    /// the seat's own data and the panel labels it `seat`. Keys and media are
    /// seat facts by nature; the rest move to `Service` as their topics and
    /// verbs land (shares and forwards wait on the service-owned supervisors).
    pub fn system_locality(self) -> Option<Locality> {
        match self {
            Section::Sandbox | Section::Usage => Some(Locality::Service),
            Section::Notifications
            | Section::Logs
            | Section::Hosts
            | Section::Environments
            | Section::Share
            | Section::Forward
            | Section::Telemetry
            | Section::Keys
            | Section::Media => Some(Locality::Seat),
            _ => None,
        }
    }

    /// Whether a remote TUI labels this section `seat` ([`Self::system_locality`]).
    pub fn seat_labelled(self, remote: bool) -> bool {
        remote && self.system_locality() == Some(Locality::Seat)
    }

    /// The sections that share [`gitui::GitUi`] state and the Full-width git frame.
    pub fn is_git_family(self) -> bool {
        matches!(
            self,
            Section::Changes | Section::Commits | Section::Branches | Section::Stash
        )
    }

    /// The git context a git-family section's list maps to.
    pub fn home_view(self) -> Option<gitui::GitView> {
        match self {
            Section::Changes => Some(gitui::GitView::Files),
            Section::Commits => Some(gitui::GitView::Commits),
            Section::Branches => Some(gitui::GitView::Branches),
            Section::Stash => Some(gitui::GitView::Stash),
            _ => None,
        }
    }

    /// Stable id for ui_state persistence, keybinding ids and help contexts
    /// (`panel:<key>`). Differs from the label for `Across`: its label is
    /// "attention", but its id stays "across" so saved state and bindings
    /// keep working.
    pub fn as_key(self) -> &'static str {
        match self {
            Section::Across => "across",
            _ => self.label(),
        }
    }

    pub fn from_key(key: &str) -> Option<Section> {
        // Back-compat aliases for renamed sections (old configs use these keys).
        let key = match key {
            "prs" | "git" => "pr",
            "tasks" => "jobs",
            "attention" => "across",
            k => k,
        };
        SECTION_ORDER.iter().copied().find(|s| s.as_key() == key)
    }
}

/// The Help section's state: the docked page id (empty = `index`) and the
/// registry it renders from.
#[derive(Debug, Clone, Default)]
pub struct HelpPanelState {
    pub page: String,
    pub reg: Option<std::sync::Arc<thegn_core::help::HelpRegistry>>,
    /// Query shown in the docked Help header. `searching` keeps the field
    /// focused while the user types and browses matches.
    pub query: String,
    pub searching: bool,
    pub hits: Vec<thegn_core::help::SearchHit>,
    pub selected: usize,
}

/// Resolve `[panel] sections` into the live accordion order: config keys map
/// to sections (unknown keys ignored, duplicates collapse to their first
/// position); an empty/absent list — or one that names no real section —
/// falls back to the built-in order. Sections left out are hidden.
pub fn resolve_order(cfg: &thegn_core::config::Config) -> Vec<Section> {
    resolve_order_in(cfg, crate::channel_state::current())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectionGate {
    On,
    Off(&'static str),
}

pub fn section_gate(
    section: Section,
    cfg: &thegn_core::config::Config,
    channel: thegn_core::channel::Channel,
) -> SectionGate {
    use thegn_core::channel::Feature;
    match section {
        Section::PrQueue if !cfg.pr_queue.enabled => {
            SectionGate::Off("set [pr_queue] enabled = true")
        }
        // Providers graduated to stable (THE-2633); this arm only fires if the
        // feature is ever demoted again.
        Section::Hosts if !Feature::Providers.allowed_in(channel) => {
            SectionGate::Off("dev-channel only — run with THEGN_CHANNEL=dev")
        }
        Section::Media if !cfg.media.enabled => SectionGate::Off("set [media] enabled = true"),
        Section::Usage if !cfg.usage.enabled => SectionGate::Off("set [usage] enabled = true"),
        _ => SectionGate::On,
    }
}

pub fn resolve_order_in(
    cfg: &thegn_core::config::Config,
    channel: thegn_core::channel::Channel,
) -> Vec<Section> {
    let mut out: Vec<Section> = Vec::new();
    for key in &cfg.panel.sections {
        if let Some(section) = Section::from_key(key)
            && !out.contains(&section)
        {
            out.push(section);
        }
    }
    if out.is_empty() {
        out.extend(SECTION_ORDER);
    }
    out.retain(|section| {
        section_gate(*section, cfg, channel) == SectionGate::On
            || cfg
                .panel
                .sections
                .iter()
                .any(|key| Section::from_key(key) == Some(*section))
    });
    out
}

pub fn off_sections(
    cfg: &thegn_core::config::Config,
    channel: thegn_core::channel::Channel,
) -> Vec<(Section, &'static str)> {
    cfg.panel
        .sections
        .iter()
        .filter_map(|key| {
            let section = Section::from_key(key)?;
            match section_gate(section, cfg, channel) {
                SectionGate::On => None,
                SectionGate::Off(reason) => Some((section, reason)),
            }
        })
        .fold(Vec::new(), |mut found, item| {
            if !found.iter().any(|(section, _)| *section == item.0) {
                found.push(item);
            }
            found
        })
}

pub fn section_digit(index: usize) -> Option<char> {
    match index {
        0..=8 => char::from_u32('1' as u32 + index as u32),
        9 => Some('0'),
        _ => None,
    }
}

/// The Changes section's FILE-row count in its current view: all rows when
/// deep (Half/Full), only the local (non-incoming) rows at the resting width,
/// where a live merge's incoming block is collapsed behind its divider. The
/// cursor space is file rows `0..N`, the semantic footer at `N`, entity rows
/// past it — every consumer (renderer hits, Enter/click dispatch, the stage
/// toggle, the git-key guard) derives its boundaries from THIS count. Locals
/// sort before incoming (`build_change_rows`), so visible file row `i` is
/// always source index `i`. Pinning the footer at `changes.len()` while the
/// incoming rows were skipped left holes in the hit space: the cursor could
/// sit on (and stage) an invisible incoming file.
pub fn visible_change_files(data: &PanelData, deep: bool) -> usize {
    if deep {
        data.changes.len()
    } else {
        data.changes.iter().filter(|c| !c.incoming).count()
    }
}

/// Where a changed file sits in the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Stage {
    Staged,
    #[default]
    Unstaged,
    Conflict,
    Untracked,
}

/// One row of the changes section: porcelain status joined with the
/// diffstat, path split for the dim-dir + bright-name rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeRow {
    /// Display status ("M", "A", "D", "!U", "?").
    pub status: String,
    pub stage: Stage,
    /// True when the index records this path as a new file, even if its
    /// worktree copy has since been modified (porcelain `AM`).
    pub added_in_index: bool,
    /// Directory prefix (possibly shortened), "" for repo-root files.
    pub dir: String,
    /// File name (the bright part).
    pub name: String,
    /// Full repo-relative path (the action target).
    pub path: String,
    pub added: u32,
    pub deleted: u32,
    /// Typed total of the text-line counts for this file. Binary rows and
    /// rows whose combined count exceeds the representable range are distinct.
    pub count: thegn_svc::git::DiffCount,
    /// Typed gitlink data for an atomic submodule pointer. Its presence also
    /// means the ordinary numeric diffstat is unavailable/not applicable.
    pub submodule: Option<SubmoduleChange>,
    /// True when this file was brought in by an in-progress merge/rebase/etc.
    /// (it differs on the incoming side, not a local edit). Drives the
    /// `incoming from <onto>` grouping so the merge dump reads apart from the
    /// user's own changes. Always false outside a merge.
    pub incoming: bool,
}

impl Default for ChangeRow {
    fn default() -> Self {
        Self {
            status: String::new(),
            stage: Stage::default(),
            added_in_index: false,
            dir: String::new(),
            name: String::new(),
            path: String::new(),
            added: 0,
            deleted: 0,
            count: thegn_svc::git::DiffCount::Exact(0),
            submodule: None,
            incoming: false,
        }
    }
}

/// The independently degradable submodule payload attached to a change row.
/// The raw pointer diff identifies a gitlink even when checkout state or its
/// local-object summary could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmoduleChange {
    pub diff: thegn_core::submodule::SubmoduleDiff,
    pub state: Option<thegn_core::submodule::SubmoduleState>,
    pub summary: Option<thegn_core::submodule::SubmoduleSummary>,
}

/// A merge/rebase/cherry-pick in progress, for the header zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeBanner {
    /// Header chip text ("MERGING", "REBASING", "CHERRY-PICK").
    pub label: String,
    /// What is being merged in (best-effort; may be empty).
    pub onto: String,
    /// Files still in conflict.
    pub unresolved: usize,
    /// First-seen unresolved count this merge ("resolved X/Y" bar);
    /// `None` hides the progress bar.
    pub total: Option<usize>,
}

/// Lightweight record of a completed (or running) generic task run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskRunRecord {
    /// Matches `Task::name`.
    pub name: String,
    pub exit_code: i32,
    pub duration_ms: u64,
    /// Unix milliseconds when the run finished (0 when running).
    pub finished_at: i64,
    /// Last few lines of captured stdout+stderr (display only).
    pub output_tail: String,
    /// True while the task process is still running.
    pub running: bool,
    /// How the last run ended, distinguishing timeouts and user stops from exits.
    pub end: crate::task::RunEnd,
}

/// A trimmed test snapshot for the tests section (read from `test_cache`
/// without the full explorer tree).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TestsLite {
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub error: Option<String>,
    /// `(name, location, display)` of failing tests, capped. Keep the optional
    /// typed location separate from message text so Enter never guesses a path
    /// from a failure message.
    pub failures: Vec<(String, Option<TestLocation>, String)>,
    /// Recent runs, newest first.
    pub history: Vec<crate::testkit::model::TestRunRec>,
}

// The Tests model (TestState/TestTask/TestNode/TestPanelState + parsers, tree,
// and locate helpers) lives in `testkit::model` and is re-exported so the panel
// and chrome keep using `crate::panel::TestNode` etc.
pub use crate::testkit::model::*;

/// A pass/fail/pending tri-state mirrored from `github::Bucket` (decoupled so
/// the host doesn't depend on that type in its render path).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum CheckState {
    Pass,
    Fail,
    Pending,
}

/// One changed file in the Diff tab's file list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffFile {
    /// A single-char status glyph: `A` added, `D` deleted, `M` modified.
    pub status: char,
    pub path: String,
    pub added: u32,
    pub deleted: u32,
}

/// One CI check row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckLine {
    pub name: String,
    pub state: CheckState,
    /// Seconds run (completed) or running-for (pending), when known.
    pub duration_secs: Option<i64>,
    pub details_url: Option<String>,
}

/// A compact PR summary for the PR tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrSummary {
    pub number: u64,
    pub title: String,
    pub state: String, // OPEN | CLOSED | MERGED
    pub url: String,
    pub is_draft: bool,
    pub review_decision: Option<String>,
}

/// A branch row's PR badge, joined from the per-repo `pr_branch_cache`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrBadge {
    pub number: u64,
    pub state: String,
    pub is_draft: bool,
    pub url: String,
}

/// One row of the branches section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchRow {
    pub kind: thegn_svc::git::BranchRefKind,
    /// Canonical Git refname; unlike `name`, this is unique across namespaces.
    pub full_ref: String,
    pub name: String,
    pub is_head: bool,
    /// Other Git worktrees currently holding this branch (host paths).
    pub held_by: Vec<String>,
    pub upstream: Option<String>,
    pub ahead: usize,
    pub behind: usize,
    pub upstream_gone: bool,
    pub sha: String,
    pub date: i64,
    pub subject: String,
    pub pr: Option<PrBadge>,
}

/// One row of the commits section (structured, parents included for the
/// graph).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CommitRow {
    pub sha: String,
    pub short: String,
    pub subject: String,
    pub author: String,
    pub date: i64,
    pub refs: String,
    pub parents: Vec<String>,
}

// Blame parsing moved to `thegn_core::blame` so the semantic layer can group
// it by entity under the core coverage gate; re-exported here for the panel.
pub use thegn_core::blame::{BlameRow, parse_blame_porcelain};

/// One row of the stash section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashRow {
    pub index: usize,
    pub sha: String,
    pub date: i64,
    pub message: String,
}

/// The panel's data payload (git + GitHub), rebuilt on background refresh.
/// TUI projection of one durable watched-review task. Provider identity and the
/// exact anchor are recovered from the complete cached snapshot during
/// hydration; lifecycle/prompt/head facts remain owned by the roster row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewTaskRow {
    pub id: i64,
    pub pr_number: u64,
    pub repository: String,
    pub thread_id: String,
    pub path: String,
    pub line: Option<u64>,
    pub role: String,
    pub status: thegn_core::issue::AgentDispatchStatus,
    pub source_revision: String,
    pub worktree_path: String,
    /// Transient capability refusal from the most recent handle attempt.
    pub hold_detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PendingRead {
    Ids(std::collections::HashSet<i64>),
    Deleted(i64),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PanelData {
    /// Local cwd classification from hydration. Git read errors inside a repo
    /// remain represented by the per-field unavailable flags below.
    pub repo_presence: RepoPresence,
    /// Scope captured for this panel hydration; renderers must not consult a
    /// process-wide active-worktree value while filtering these rows.
    pub(crate) scope: crate::panel::scope::PanelScope,
    pub branch: String,
    pub files: Vec<DiffFile>,
    /// `Some` when a PR exists; `None` otherwise (see `pr_note`).
    pub pr: Option<PrSummary>,
    /// A short human note when there's no PR ("no pull request", "gh not
    /// authenticated", an error). Shown in the git section body.
    pub pr_note: Option<String>,
    pub checks: Vec<CheckLine>,
    /// Recent CI runs (newest first) for the current branch, from `ci_runs_cache`
    /// — feeds the `Ci` section rollup (AV group). Empty when CI is off/undetected.
    pub ci_runs: Vec<thegn_core::ci::CiRun>,
    /// When `ci_runs` was fetched (epoch seconds) — the Ci summary's age stamp,
    /// so cached-but-stale data is visibly stale. `None` when the cache is cold.
    pub ci_fetched_at: Option<i64>,
    /// A short human note when the CI fetch is unhealthy ("CI provider API rate
    /// limited", …); mirrors `pr_note`. `None` while fetches succeed.
    pub ci_note: Option<String>,
    /// Cross-worktree attention stream (the `Across` section): failing CI and
    /// (later) dirty files / content matches from *all* worktrees, grouped by
    /// worktree. Built off-loop during hydration; empty when nothing needs
    /// attention. See [`thegn_core::aggregate`].
    pub across: thegn_core::aggregate::Aggregation,
    /// The local merge queue (the fold-actor), from `merge_queue` — feeds the
    /// `MergeQueue` section + statusbar badge. Empty when the queue is unused.
    pub merge_queue: Vec<thegn_core::db::MergeQueueRow>,
    /// Claim views for listed merge-queue rows (unclaimed rows omitted), read
    /// during hydration.
    pub merge_claims: Vec<thegn_core::store::MergeClaimView>,
    /// Set when a claim read failed, so the panel shows unavailable instead
    /// of showing rows as unclaimed.
    pub merge_claim_error: Option<String>,
    /// `PrQueue` section + statusbar badge. Empty when the queue is unused.
    pub pr_queue: Vec<thegn_core::db::PrQueueRow>,
    /// Per-thread tasks derived only from the explicit rows above.
    pub review_tasks: Vec<ReviewTaskRow>,
    /// Now-playing snapshot for the optional `[media]` feature (`Media` section +
    /// statusbar badge). `None` when media is disabled or no player is loaded.
    pub media: Option<thegn_core::media::MediaState>,
    /// Commits `(ahead, behind)` upstream; `None` without a tracking branch.
    pub ahead_behind: Option<(usize, usize)>,
    /// Whether `ahead_behind` is a live read, last-known, or never readable.
    pub upstream_read: UpstreamRead,
    /// The worktree's zone membership for the header chip.
    pub zone: ZoneChip,
    /// A merge/rebase/cherry-pick in progress (header zone).
    pub merge: Option<MergeBanner>,
    /// The merge/rebase probe failed during this hydration, so `merge` is last-known (or absent)
    /// and must not drive flow sync (THE-375).
    pub merge_unknown: bool,
    /// Porcelain status joined with the diffstat (changes section).
    pub changes: Vec<ChangeRow>,
    /// Git status could not be read during this hydration.
    pub status_unavailable: bool,
    /// Git diff could not be read during this hydration.
    pub diff_unavailable: bool,
    pub stash_count: usize,
    /// Git stash count could not be read during this hydration.
    pub stash_unknown: bool,
    /// Recent `git log --graph` rows (git section LOG block).
    pub log: Vec<thegn_svc::git::LogRow>,
    /// Git log could not be read during this hydration.
    pub log_unavailable: bool,
    /// Incoming paths could not be read during this hydration.
    pub incoming_unavailable: bool,
    /// PR base ref ("main") and head→base diffstat, when a PR exists.
    pub pr_base: String,
    /// PR head commit SHA — the `commit_id` an inline review comment anchors to.
    /// Powers the full-screen PR view (`crate::pr_view`). Empty without a PR.
    pub pr_head_oid: String,
    /// GitHub mergeability ("MERGEABLE" | "CONFLICTING" | "UNKNOWN") + detail
    /// ("CLEAN" | "BLOCKED" | …) for the PR view's Overview tab.
    pub pr_mergeable: String,
    pub pr_merge_state: String,
    /// Complete PR review feedback snapshot, when the cache has a matching
    /// branch/PR/head identity. The compact `threads` field remains the panel
    /// summary projection.
    pub review_snapshot: Option<thegn_core::review::PrReviewSnapshot>,
    pub review_snapshot_status: Option<String>,
    /// Review threads (unresolved first) and open issues, from the PR cache.
    pub threads: Vec<thegn_core::forge::model::ReviewThreadRow>,
    pub issues: Vec<thegn_core::forge::model::IssueRow>,
    /// Trimmed test snapshot (summary + failures + history) from test_cache.
    pub tests: Option<TestsLite>,
    /// Total tracked-file count for the files summary ("214 · 29.5k loc").
    pub file_count: Option<u64>,
    /// State of the tracked-file listing: `Failed` must not look like a small
    /// repository (the renderer shows an unavailable note).
    pub files_load: crate::panel::gitui::DocLoad,
    /// All tracked files from `git ls-files` — populated while Files is open.
    /// The Files section renders this as a collapsible tree with changed-file
    /// highlights drawn from `changes`.
    pub all_files: Vec<String>,
    /// The pre-built display tree for `all_files`, computed OFF-LOOP during
    /// hydration. The renderer and the Files key handlers reuse it instead of
    /// re-sorting the whole `ls-files` output on every frame and keypress
    /// (which visibly stalled the loop on monorepos).
    pub file_tree: Vec<FileEntry>,
    /// Per-directory change totals, computed once alongside `changes` during
    /// hydration so the Files renderer does no dirs-by-changes scans.
    pub dir_changes: std::collections::HashMap<String, DirChange>,
    /// Typed local, remote-tracking, and tag refs (Branches section).
    pub branches: Vec<BranchRow>,
    /// Load state for the demand-fetched ref list.
    pub branches_load: crate::panel::gitui::DocLoad,
    /// Structured recent commits (commits section + graph feed). Loaded from
    /// cache synchronously; refreshed by a background `git log` worker.
    pub commits: Vec<CommitRow>,
    /// True when the commits section is visible but the cache is missing/stale
    /// and a background refresh has been kicked.
    pub commits_loading: bool,
    /// Stash entries (stash section).
    pub stashes: Vec<StashRow>,
    /// Load state for the demand-fetched stash list.
    pub stashes_load: crate::panel::gitui::DocLoad,
    /// Entity-level view of pending changes (semantic git layer, items 311/313/
    /// 317): per-file entity churn + impact. Built off-thread from `git diff
    /// HEAD`; feeds the changes-section impact line and the commit-message
    /// prefill. `None` until first computed / when there are no entity changes.
    pub entities: Option<thegn_core::semantic::EntitySummary>,
    /// Issues from the configured tracker (Linear/GitHub/Jira), loaded from
    /// the `issue_cache` DB table. Empty when no provider is configured.
    pub tracker_issues: Vec<thegn_core::issue::Issue>,
    /// Issue ids (in `"<provider>:<key>"` form) linked to the current worktree.
    pub tracker_links: Vec<String>,
    /// Repo-scoped link identity and creation time, including legacy unscoped
    /// rows. Tuple order is worktree path, issue id, optional exact identity,
    /// and Unix seconds when linked.
    pub tracker_link_metadata: Vec<thegn_core::store::RepoIssueLink>,
    /// Worktree path used to select the current link's metadata in issue detail.
    pub tracker_link_worktree: String,
    /// Accounts whose latest issue refresh stopped early (bounded listing): their rows are the last good ones. Empty when every account's cache is complete.
    pub tracker_partial: Vec<thegn_core::issue::IssueCachePartial>,
    /// Whether any `[issues]` provider is configured for this repo. Distinguishes
    /// "off" (no provider) from "clear" (configured but currently empty).
    pub issues_configured: bool,
    /// Whether the configured tracker cache has loaded, or why it failed.
    pub tracker_load: crate::panel::gitui::DocLoad,
    /// Unified cross-repo "My Work" feed (the `Mine` section), loaded from the
    /// `my_work_cache` DB row. Spans every repo, not just the active worktree.
    pub my_work: Vec<thegn_core::work::WorkRow>,
    /// Aggregator note for the `Mine` section (e.g. "repo scope unavailable —
    /// no `origin` remote"); "" = nothing to surface.
    pub my_work_note: String,
    /// The repo's open PRs (from the repo-keyed `pr_branch_cache`, i.e.
    /// `gh pr list`): the `pr` section's OPEN PRS block and the branch-row
    /// badges both read this.
    pub open_prs: Vec<thegn_core::forge::model::PrHeader>,
    /// When `open_prs` was fetched — stale rows get an age tag so an offline
    /// cache never masquerades as live PR state.
    pub open_prs_fetched_at: Option<i64>,
    /// Neutral unread notification count (Alert + Notice priority; Info excluded).
    /// Drives the dim "N unread" badge.
    pub unread_notifications: usize,
    /// Alert-priority unread count — drives the red ⚑ attention flag.
    pub alert_notifications: usize,
    /// Full notification list: every unread row plus the newest 50 read rows.
    pub notifications: Vec<thegn_core::notification::Notification>,
    /// Failed native inbox account refreshes, shown in the Notifications panel.
    pub inbox_errors: Vec<(String, String)>,
    /// Trusted descriptions of approval-request rows, keyed by source ref —
    /// resolved off-loop with the inbox (`approval_effects::describe_trusted`).
    /// A missing key means the request is unverified and cannot be approved.
    pub approval_descriptions: std::collections::BTreeMap<String, String>,
    /// Approval request refs that remain pending after TTL and live-grant checks.
    pub pending_approval_refs: std::collections::HashSet<String>,
    /// Last committed notification-write epoch observed before inbox hydration.
    pub notifications_epoch: u64,
    /// Loop-owned optimistic changes not yet covered by a hydrated DB snapshot.
    pub(crate) pending_reads: Vec<(u64, PendingRead)>,
    /// Read rows beyond the 50-row inbox read window.
    pub notifications_hidden_read: usize,
    /// Per-kind *effective* priority (`[notifications.priority]` overrides
    /// folded over the built-in defaults), snapshotted with the list so the
    /// render layer groups and counts rows by the same priority the badge
    /// counts use. Empty ⇒ fall back to `default_priority` (headless tests).
    pub notification_priority:
        std::collections::BTreeMap<&'static str, thegn_core::notification::Priority>,
    /// A bounded tail of parsed thegn.log — the last ~400 lines *plus* the most
    /// recent preceding ERROR lines (see `log_view::error_inclusive_tail`), so the
    /// error-gated notification drilldown is never empty. Kept on *every* refresh,
    /// without new blocking I/O.
    pub log_tail: Vec<thegn_core::log_view::LogLine>,
    /// Structured logs for the tg-log feature.
    pub log_lines_structured: Vec<thegn_core::log::parser::ParsedLog>,
    /// Sequence number of the first row in the bounded structured-log ring.
    pub log_first_seq: u64,
    /// Configured + auto-discovered task specs for the Tasks section.
    pub task_specs: Vec<thegn_core::config::Task>,
    /// Last-run record per task name (keyed by `Task::name`).
    pub task_last_runs: std::collections::HashMap<String, TaskRunRecord>,
    /// Compiler/linter/test diagnostics collected from task output (Problems section).
    pub diagnostics: Vec<DiagnosticItem>,
    /// Document-symbol outline for the selected file (Symbols section). The
    /// `file` is the repo-relative path the outline was computed for ("" = none).
    pub symbols_file: String,
    pub symbols: Vec<SymbolRow>,
    /// Message for the last completed references request, including no-LSP.
    pub symbols_note: String,
    /// Ranked, budgeted worktree map shown by Symbols when `map` is selected.
    pub repo_map: Option<std::sync::Arc<thegn_core::repo_map::RepoMap>>,
    pub repo_map_has_indexable_files: bool,
    pub repo_map_worktree: String,
    pub repo_map_budget: usize,
    /// Per-`[host.*]` display snapshots (hosts-as-resources): built off-loop
    /// from the config + DB by hydration, live-merged on the loop from
    /// `HostRuntime` after each drain. Feeds the `Hosts` section, the sidebar
    /// HOSTS block, and the wizard readiness badges. Empty without `[host.*]`.
    pub hosts: Vec<crate::host_ui::HostSnapshot>,
    /// Per-`[env.<name>]` display snapshots for the `Environments` section: built
    /// off-loop from the config by hydration (placement kind, region/size, token
    /// presence). Empty without any `[env.*]`.
    pub environments: Vec<crate::env_ui::EnvSnapshot>,
    /// Why the active worktree's environment selection could not be read
    /// (THE-419): the Environments section marks no env bound and Enter refuses
    /// to rebind. `None` when the read succeeded or no `[env.*]` is configured.
    pub environments_error: Option<String>,
    /// Presence-only toolchain state for the active worktree. Hydrated from
    /// the provider cache; no process probe occurs during rendering.
    pub toolchain: Option<crate::toolchain_ui::ToolchainStatus>,
}

/// Counts unread rows in hand by effective priority.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NotificationCounts {
    pub alert: usize,
    pub notice: usize,
    pub info: usize,
}

impl PanelData {
    /// The effective priority of a notification kind: the hydration-time
    /// snapshot of `[notifications.priority]` when present, else the built-in
    /// default. The one lookup every render-side grouping/count must use, so
    /// the chip, the popup's Alerts group, and the panel inbox agree.
    pub fn priority_of(
        &self,
        kind: thegn_core::notification::NotificationKind,
    ) -> thegn_core::notification::Priority {
        self.notification_priority
            .get(kind.as_str())
            .copied()
            .unwrap_or_else(|| kind.default_priority())
    }

    /// Count unread notifications in hand by their effective priority.
    pub fn notification_counts(&self) -> NotificationCounts {
        let mut counts = NotificationCounts::default();
        for row in self.notifications.iter().filter(|row| !row.read) {
            match self.priority_of(row.kind) {
                thegn_core::notification::Priority::Alert => counts.alert += 1,
                thegn_core::notification::Priority::Notice => counts.notice += 1,
                thegn_core::notification::Priority::Info => counts.info += 1,
            }
        }
        counts
    }

    /// Mark the rows selected by `pick` read *in the model* and recount the
    /// badge totals — the optimistic half of a dismiss/clear. The DB write and
    /// the rehydration it pulses are the durable half, but that round trip
    /// takes seconds on a big worktree, and a chip that stays lit for that
    /// long after `x`/`a` reads as "did nothing". The rehydrate then lands on
    /// the same state.
    pub fn mark_read_where(
        &mut self,
        pick: impl Fn(&thegn_core::notification::Notification) -> bool,
    ) {
        for n in self.notifications.iter_mut() {
            if pick(n) {
                n.read = true;
            }
        }
        self.recount_unread();
    }

    /// Record an optimistic read against the exact ids in hand. Rows created
    /// after the action are deliberately absent from this overlay.
    pub fn mark_read_ids_at(&mut self, epoch: u64, ids: impl IntoIterator<Item = i64>) {
        let ids: std::collections::HashSet<i64> = ids.into_iter().collect();
        self.mark_read_where(|row| ids.contains(&row.id));
        self.pending_reads.push((epoch, PendingRead::Ids(ids)));
    }

    /// Record an optimistic deletion so an older hydration cannot restore it.
    pub fn delete_notification_at(&mut self, epoch: u64, id: i64) {
        self.notifications.retain(|row| row.id != id);
        self.recount_unread();
        self.pending_reads.push((epoch, PendingRead::Deleted(id)));
    }

    /// Overlay writes issued after this hydration captured its committed epoch.
    /// Once the DB snapshot covers an epoch, its optimistic entry can be dropped.
    pub fn reconcile_pending_reads(&mut self, prev: &PanelData) -> bool {
        let mut has_uncovered = false;
        for (epoch, pending) in &prev.pending_reads {
            if *epoch <= self.notifications_epoch {
                continue;
            }
            has_uncovered = true;
            match pending {
                PendingRead::Ids(ids) => {
                    for row in &mut self.notifications {
                        if ids.contains(&row.id) {
                            row.read = true;
                        }
                    }
                }
                PendingRead::Deleted(id) => self.notifications.retain(|row| row.id != *id),
            }
            self.pending_reads.push((*epoch, pending.clone()));
        }
        if !self.pending_reads.is_empty() {
            self.recount_unread();
        }
        has_uncovered
    }

    /// Keep pages accepted by the event loop when a hydration captured the
    /// same checkout before those rows were appended.
    pub(crate) fn reconcile_commit_page(&mut self, prev: &PanelData) -> bool {
        let same_checkout = self.branch == prev.branch
            && self.commits.first().map(|row| &row.sha) == prev.commits.first().map(|row| &row.sha);
        if !same_checkout || prev.commits.len() <= self.commits.len() {
            return false;
        }
        let mut known: std::collections::HashSet<String> =
            self.commits.iter().map(|row| row.sha.clone()).collect();
        self.commits.extend(
            prev.commits
                .iter()
                .filter(|row| known.insert(row.sha.clone()))
                .cloned(),
        );
        true
    }

    /// Carry the fields the event loop owns from the on-screen panel into a
    /// freshly hydrated one. Hydration leaves all of them at their defaults, so
    /// this must run before the two panels are compared.
    ///
    /// Clones rather than moves: `prev` is still the left side of that
    /// comparison, and blanking it would make every hydration look like a
    /// change. The log ring is bounded and the repo map is behind an `Arc`.
    ///
    /// The repo map and the Symbols note belong to one worktree. They carry
    /// only while `worktree`, the active one, is the worktree they were
    /// requested for. An empty `repo_map_worktree` means no map was requested
    /// since the last switch, which itself clears the note.
    pub(crate) fn carry_loop_owned_from(&mut self, prev: &PanelData, worktree: &std::path::Path) {
        self.media = prev.media.clone();
        self.task_last_runs = prev.task_last_runs.clone();
        self.log_lines_structured = prev.log_lines_structured.clone();
        self.log_first_seq = prev.log_first_seq;
        self.diagnostics = prev.diagnostics.clone();
        self.symbols_file = prev.symbols_file.clone();
        self.symbols = prev.symbols.clone();
        if prev.repo_map_worktree.is_empty()
            || std::path::Path::new(&prev.repo_map_worktree) == worktree
        {
            self.symbols_note = prev.symbols_note.clone();
            self.repo_map = prev.repo_map.clone();
            self.repo_map_has_indexable_files = prev.repo_map_has_indexable_files;
            self.repo_map_worktree = prev.repo_map_worktree.clone();
            self.repo_map_budget = prev.repo_map_budget;
        }
    }

    /// Recompute `alert_notifications` / `unread_notifications` from the rows
    /// in hand (the hydration path computes them over the full scoped set
    /// before capping the list; after a clear the two agree).
    fn recount_unread(&mut self) {
        let counts = self.notification_counts();
        self.alert_notifications = counts.alert;
        self.unread_notifications = counts.alert + counts.notice;
    }
}

/// One row of the Symbols outline (or, in references mode, a reference site): a
/// named entity at a 1-based line, with a short kind label and nesting depth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolRow {
    /// Short kind label ("fn", "struct", …; "→" for a reference site).
    pub kind: String,
    pub name: String,
    /// Repo-relative file path (the navigation target).
    pub file: String,
    pub line: u64,
    /// 0-based column of the symbol name (the position used for find-references).
    pub col: u32,
    /// Nesting depth for indentation (top-level = 0).
    pub depth: u16,
}

/// Severity level for a compiler/linter diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Severity {
    #[default]
    Error = 0,
    Warning = 1,
    Info = 2,
    Hint = 3,
}

/// One structured diagnostic item for the Problems panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticItem {
    /// Repo-relative file path.
    pub file: String,
    pub line: u64,
    pub col: Option<u64>,
    pub severity: Severity,
    pub message: String,
    /// Which task produced this (e.g. "cargo clippy", "pytest").
    pub source: String,
    pub code: Option<String>,
}

/// One row of the Files tab's accordion tree, in display order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// Repo-relative path ("src/run.rs", dirs without trailing slash).
    pub path: String,
    /// Leaf label shown in the row.
    pub name: String,
    /// Nesting depth (top-level entries are 0).
    pub depth: u8,
    pub is_dir: bool,
}

/// Flatten a sorted list of repo-relative FILE paths (à la `git ls-files`)
/// into a display-ordered tree with synthesized directory rows.
pub fn build_file_tree(paths: &[String]) -> Vec<FileEntry> {
    let mut out: Vec<FileEntry> = Vec::new();
    let mut sorted: Vec<&String> = paths.iter().filter(|p| !p.is_empty()).collect();
    // Order directories before their contents and group siblings: comparing
    // component-wise achieves both with plain sort. Compare the split
    // ITERATORS — the old per-comparison `collect::<Vec<_>>()` allocated two
    // vectors per comparison (~millions of transient allocs sorting a
    // monorepo's ls-files, on every rebuild).
    sorted.sort_by(|a, b| a.split('/').cmp(b.split('/')));
    sorted.dedup();
    let mut known_dirs: std::collections::HashSet<String> = std::collections::HashSet::new();
    for path in sorted {
        let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        if parts.is_empty() {
            continue;
        }
        // Synthesize any missing ancestor dir rows.
        for d in 1..parts.len() {
            let dir = parts[..d].join("/");
            if known_dirs.insert(dir.clone()) {
                out.push(FileEntry {
                    name: parts[d - 1].to_string(),
                    path: dir,
                    depth: tree_depth(d - 1),
                    is_dir: true,
                });
            }
        }
        out.push(FileEntry {
            name: parts[parts.len() - 1].to_string(),
            path: path.clone(),
            depth: tree_depth(parts.len() - 1),
            is_dir: false,
        });
    }
    out
}

/// Clamp a nesting level to the tree's `u8` depth. A plain `as u8` wrapped a
/// path nested 256+ levels back to depth 0, drawing it as a top-level row.
fn tree_depth(level: usize) -> u8 {
    u8::try_from(level).unwrap_or(u8::MAX)
}

/// Aggregated changed-file counts and diffstat for a directory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirChange {
    pub files: usize,
    pub added: u32,
    pub deleted: u32,
}

/// Credit each changed file to every directory ancestor in one pass.
pub fn dir_change_counts(changes: &[ChangeRow]) -> std::collections::HashMap<String, DirChange> {
    let mut counts = std::collections::HashMap::new();
    for change in changes {
        let mut path = String::new();
        let mut parts = change.path.split('/').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                break;
            }
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(part);
            let count: &mut DirChange = counts.entry(path.clone()).or_default();
            count.files += 1;
            count.added += change.added;
            count.deleted += change.deleted;
        }
    }
    counts
}

/// Filter a full file tree to only the rows visible given the collapsed set.
/// A row is hidden when any ancestor directory path is in `collapsed`.
/// Returns pairs of `(original_index, entry_ref)` in display order.
pub fn file_tree_visible<'a>(
    tree: &'a [FileEntry],
    collapsed: &std::collections::HashSet<String>,
) -> Vec<(usize, &'a FileEntry)> {
    tree.iter()
        .enumerate()
        .filter(|(_, e)| {
            // An entry is visible iff none of its ancestor dir paths are collapsed.
            let parts: Vec<&str> = e.path.split('/').collect();
            // Check every prefix up to (but not including) the entry itself.
            let ancestor_count = parts.len().saturating_sub(1);
            for d in 1..=ancestor_count {
                if collapsed.contains(&parts[..d].join("/")) {
                    return false;
                }
            }
            true
        })
        .collect()
}

/// Like [`file_tree_visible`] but additionally narrowed by a case-insensitive
/// path filter: a FILE survives when its path contains the query; a DIR
/// survives when any descendant file matches, so the tree shape stays
/// navigable while filtered. Empty/whitespace filter ⇒ identical to
/// [`file_tree_visible`]. Shared by the Files renderer AND `file_entry_at`
/// (the one-list rule): a click/Enter always lands on the row the user sees.
pub fn file_tree_visible_filtered<'a>(
    tree: &'a [FileEntry],
    collapsed: &std::collections::HashSet<String>,
    filter: &str,
) -> Vec<(usize, &'a FileEntry)> {
    let q = filter.trim().to_lowercase();
    if q.is_empty() {
        return file_tree_visible(tree, collapsed);
    }
    file_tree_visible(tree, collapsed)
        .into_iter()
        .filter(|(_, e)| {
            if e.is_dir {
                let prefix = format!("{}/", e.path);
                tree.iter()
                    .any(|o| !o.is_dir && o.path.starts_with(&prefix) && matches_q(&o.path, &q))
            } else {
                matches_q(&e.path, &q)
            }
        })
        .collect()
}

/// Case-insensitive substring match on a repo-relative path.
fn matches_q(path: &str, q_lower: &str) -> bool {
    path.to_lowercase().contains(q_lower)
}

/// An inline file view shown in the Files section (full pane): the contents of
/// a selected file, scrolled with j/k, dismissed with esc. The read happens
/// off-thread; until it lands `loading` is true. The scroll math is pure and
/// unit-tested.
#[derive(Debug, Clone, Default)]
pub struct FilePreview {
    /// Repo-relative path being shown (the header label).
    pub path: String,
    /// File contents, one entry per line (tabs already expanded).
    pub lines: Vec<String>,
    /// True while the background read is still in flight.
    pub loading: bool,
    /// Set when the read failed (binary, too large, unreadable) — shown in
    /// place of content.
    pub error: Option<String>,
    /// Index of the topmost visible content line.
    pub scroll: usize,
}

impl FilePreview {
    /// A freshly-opened preview waiting on its background read.
    pub fn loading(path: impl Into<String>) -> Self {
        FilePreview {
            path: path.into(),
            loading: true,
            ..FilePreview::default()
        }
    }

    /// The largest valid scroll offset for a `viewport`-row content area: the
    /// last line still anchored so at least one row of content shows.
    pub fn max_scroll(&self, viewport: usize) -> usize {
        self.lines.len().saturating_sub(viewport.max(1))
    }

    /// Scroll by `delta` rows (negative = up), clamped to the content bounds.
    pub fn scroll_by(&mut self, delta: isize, viewport: usize) {
        let max = self.max_scroll(viewport) as isize;
        self.scroll = (self.scroll as isize + delta).clamp(0, max) as usize;
    }
}

/// The tracker's full record for the open Issues detail page, fetched off-loop
/// when `↵` opens it (`handlers::tracker::toggle_detail`). `detail` is
/// `Err(message)` when the fetch failed.
#[derive(Debug, Clone)]
pub struct IssueDetailLoad {
    pub id: String,
    pub account: Option<String>,
    pub detail: Result<thegn_core::issue::IssueDetail, String>,
}

/// The panel's interactive state, owned by the event loop.
///
/// Not `Clone`: `docs` carries an hour of telemetry history (~620 KiB), and this
/// lives on the render path. Nothing cloned it.
#[derive(Debug)]
pub struct PanelUi {
    /// The full test-explorer state (detected task, per-test status map,
    /// display tree, cursor/scroll/filter) backing the tests section's runs.
    pub tests: TestPanelState,
    /// The Help section's state: which page is docked, and the registry it
    /// renders from (installed at startup, refreshed on config reload).
    pub help: HelpPanelState,
    /// Interactive state for the docked Media section: source/queue cursors
    /// and identity-checked asynchronous decoration.
    pub(crate) media: media::MediaPanelState,
    /// The live accordion order (config-resolved, possibly trimmed) across ALL
    /// tabs. Sections are filtered to the active tab before display.
    /// The numbered jump keys index the ACTIVE TAB's slice. Never empty.
    pub order: Vec<Section>,
    /// Explicitly listed sections that are present but disabled by config/channel.
    pub off: Vec<(Section, &'static str)>,
    /// The active top-level tab (Git / Work / System).
    pub tab: PanelTab,
    /// Which accordion section is open (exactly one; must belong to `tab`).
    pub open: Section,
    /// The view selector, cycled by `e` (Normal → Half → Full): every section
    /// renders a distinct body per width — compact, deep, and full-screen.
    pub width: crate::layout::PanelWidth,
    /// True while the cursor walks the open section's rows instead of the
    /// section list.
    pub row_mode: bool,
    /// Row cursor within the open section (row-mode).
    pub cursor: usize,
    /// Highlighted change row (inlines its hunk preview), changes section.
    pub chg_sel: Option<usize>,
    /// True while the changes section's semantic-impact footer is expanded into
    /// its per-file / per-entity breakdown. Kept separate from `chg_sel` so that
    /// stays a pure, always-in-range change index.
    pub impact_open: bool,
    /// Inline hunk previews by path, filled by the background hunk fetch.
    pub hunks: std::collections::HashMap<String, Vec<thegn_svc::git::Hunk>>,
    /// Acceptance cutoff for arriving hunk fetches: results tagged with an
    /// older generation (pre-worktree-switch strays) are dropped.
    pub hunks_gen: u64,
    /// Paths whose hunk fetch failed; banked like `hunks` to prevent a
    /// per-frame refetch storm while the selection stays on the path.
    pub hunks_unavailable: std::collections::HashSet<String>,
    /// Scroll offset for the tall full-view bodies (sbs diff, git log, the
    /// cheatsheet). Reset on section open and width cycle.
    pub scroll: usize,
    /// Loop-fetched documents the section bodies render from.
    pub docs: docs::PanelDocs,
    /// The git-family interaction state (lazygit contexts, marks, flows).
    pub git: gitui::GitUi,
    /// Repo-relative dir paths that are collapsed in the Files accordion tree.
    /// Persisted to the DB (`ui_state` table, prefix `panel.files.col/`) so the
    /// tree survives restarts.
    pub files_collapsed: std::collections::HashSet<String>,
    /// Per-section width memory: each section reopens at the width it was last
    /// used at (persisted under ui_state scope `panel.width`). Widening the
    /// notifications inbox to read a message no longer leaves the CHANGES
    /// section at Full when you hop back.
    pub section_widths: std::collections::HashMap<Section, crate::layout::PanelWidth>,
    /// When set, the Files section shows this file's contents inline (full
    /// pane) instead of the tree — `enter` on a file opens it, `esc` closes it.
    /// Populated off-thread by the file-read worker.
    pub file_preview: Option<FilePreview>,
    /// Row cursor within the Problems section's list.
    pub problems_cursor: usize,
    /// Row cursor within the Symbols outline list.
    pub symbols_cursor: usize,
    /// When true, the Symbols section shows find-references results for the last
    /// selected symbol instead of the file outline (`r` toggles on, `o`/esc off).
    pub symbols_show_refs: bool,
    /// Symbols is showing the worktree map rather than a per-file outline.
    pub symbols_show_map: bool,
    /// Optional repo-relative file filter for the map view.
    pub symbols_map_file: Option<String>,
    /// The Symbols body is listing changed files for an explicit pick.
    pub symbols_picker: bool,
    /// Explicit file chosen with `f`; takes precedence over the focused editor.
    pub symbols_pick: Option<String>,
    /// Row cursor within the Tasks section's list.
    pub tasks_cursor: usize,
    /// Active free-text filter query for the Issues section (`/` mode).
    pub issues_filter: String,
    /// Optional account/project board filter for the Issues section (`p` cycles).
    /// Account is part of the identity because separate Kaneo instances may
    /// reuse project IDs.
    pub issues_project_filter: Option<(String, String)>,
    /// Team-key scope for the Issues section (`T` key cycles). `None` = the
    /// default scope (the active worktree's team, else the commonest team);
    /// `Some("")` = every team; `Some(key)` = that team only.
    pub issues_team: Option<String>,
    /// Id of the issue whose detail page is open in the Issues section (`↵`
    /// toggles). `None` = the list.
    pub issues_detail: Option<String>,
    /// Account paired with `issues_detail`; IDs can collide across accounts.
    pub issues_detail_account: Option<String>,
    /// The API fetch for `issues_detail` (description + comments). `None`
    /// while it is in flight; a load for another id is ignored.
    pub issues_detail_loaded: Option<IssueDetailLoad>,
    /// One-shot: the next [`Self::enter`] keeps row mode on. Set by an action
    /// that moves focus to a specific panel row from another zone.
    pub keep_rows_on_enter: bool,
    /// Row cursor within the Notifications section's list.
    pub notifications_cursor: usize,
    /// Expanded notification id in the compact inbox views.
    pub notifications_expanded: Option<i64>,
    /// When true, the Notifications section shows already-read items too (`A` toggle).
    pub notifications_show_read: bool,
    /// Active free-text filter query for the Notifications section (`/` mode).
    pub notifications_filter: String,
    /// True while the Notifications section's filter field is being edited.
    pub notifications_filter_editing: bool,
    /// Row cursor within the Logs section's list.
    pub logs_cursor: usize,
    /// Active free-text filter query for the Logs section (`/` mode).
    pub logs_filter: String,
    /// True while the Logs section's filter field is being edited.
    pub logs_filter_editing: bool,
    /// Active free-text filter query for the Keys section (`/` mode).
    pub keys_filter: String,
    /// True while the Keys section's filter field is being edited.
    pub keys_filter_editing: bool,
    /// Level gate: `None` = all levels; `Some(L)` shows lines at L and above.
    pub logs_level: Option<thegn_core::log_view::LogLevel>,
    /// When true, the cursor auto-jumps to the newest line on each arrival.
    pub logs_tail: bool,
    /// Active free-text filter query for the Files section's tree (`/` mode).
    pub files_filter: String,
    /// True while the Files section's filter field is being edited.
    pub files_filter_editing: bool,
}

impl Default for PanelUi {
    fn default() -> Self {
        PanelUi {
            tests: TestPanelState::default(),
            help: HelpPanelState::default(),
            media: media::MediaPanelState::default(),
            order: SECTION_ORDER.to_vec(),
            off: Vec::new(),
            tab: PanelTab::default(),
            open: Section::default(),
            width: crate::layout::PanelWidth::default(),
            row_mode: false,
            cursor: 0,
            chg_sel: None,
            impact_open: false,
            hunks: std::collections::HashMap::new(),
            hunks_gen: 0,
            hunks_unavailable: std::collections::HashSet::new(),
            scroll: 0,
            docs: docs::PanelDocs::default(),
            git: gitui::GitUi::default(),
            files_collapsed: std::collections::HashSet::new(),
            section_widths: std::collections::HashMap::new(),
            file_preview: None,
            problems_cursor: 0,
            symbols_cursor: 0,
            symbols_show_refs: false,
            symbols_show_map: false,
            symbols_map_file: None,
            symbols_picker: false,
            symbols_pick: None,
            tasks_cursor: 0,
            issues_filter: String::new(),
            issues_project_filter: None,
            issues_team: None,
            issues_detail: None,
            issues_detail_account: None,
            issues_detail_loaded: None,
            keep_rows_on_enter: false,
            notifications_cursor: 0,
            notifications_expanded: None,
            notifications_show_read: false,
            notifications_filter: String::new(),
            notifications_filter_editing: false,
            logs_cursor: 0,
            logs_filter: String::new(),
            logs_filter_editing: false,
            keys_filter: String::new(),
            keys_filter_editing: false,
            logs_level: None,
            logs_tail: true,
            files_filter: String::new(),
            files_filter_editing: false,
        }
    }
}

impl PanelUi {
    /// Bank a hunk fetch outcome, replacing any prior success or failure.
    pub fn bank_hunks(&mut self, path: String, result: Result<Vec<thegn_svc::git::Hunk>, ()>) {
        match result {
            Ok(hunks) => {
                self.hunks.insert(path.clone(), hunks);
                self.hunks_unavailable.remove(&path);
            }
            Err(()) => {
                self.hunks.remove(&path);
                self.hunks_unavailable.insert(path);
            }
        }
    }

    /// Whether this path has a completed hunk fetch, successful or failed.
    pub fn hunks_banked(&self, path: &str) -> bool {
        self.hunks.contains_key(path) || self.hunks_unavailable.contains(path)
    }

    /// Clear successful and failed hunk outcomes together.
    pub fn clear_hunks(&mut self) {
        self.hunks.clear();
        self.hunks_unavailable.clear();
    }

    /// Focus entered the panel: start in section mode, unless the action that
    /// moved focus here targets a row (`keep_rows_on_enter`).
    pub fn enter(&mut self) {
        self.row_mode = std::mem::take(&mut self.keep_rows_on_enter);
    }

    /// Reset when focus leaves the panel: drop back to section mode and
    /// dismiss the change preview. The open section, width, and row cursor
    /// are intentionally kept so returning lands where you left off.
    pub fn reset_on_leave(&mut self) {
        self.row_mode = false;
        self.keep_rows_on_enter = false;
        self.chg_sel = None;
        self.impact_open = false;
        if let Some(filter) = self.git.filter.as_mut() {
            filter.editing = false;
        }
    }

    /// Adopt a config-resolved order; the open section snaps to the first
    /// section in the current tab when the config hid it.
    pub fn set_order(&mut self, order: Vec<Section>) {
        debug_assert!(!order.is_empty());
        self.order = order;
        self.ensure_open_valid();
        self.recall_width();
    }

    pub fn apply_config(&mut self, cfg: &thegn_core::config::Config) {
        self.off = off_sections(cfg, crate::channel_state::current());
        self.set_order(resolve_order(cfg));
    }

    pub fn off_reason(&self, section: Section) -> Option<&'static str> {
        self.off
            .iter()
            .find(|(candidate, _)| *candidate == section)
            .map(|(_, reason)| *reason)
    }

    /// Switch to a different top-level tab; snaps `open` to the first section
    /// of that tab that appears in the live order.
    pub fn switch_tab(&mut self, tab: PanelTab) {
        self.tab = tab;
        self.row_mode = false;
        self.cursor = 0;
        self.scroll = 0;
        self.ensure_open_valid();
        self.recall_width();
    }

    /// Keep a remembered Git tab usable when the active context has no repo.
    pub fn fallback_from_git(&mut self, git_available: bool) {
        if !git_available && self.tab == PanelTab::Git {
            self.switch_tab(PanelTab::Work);
        }
    }

    /// Record the current width as the open section's preference (called on
    /// every width change so the memory tracks what the user last chose).
    pub fn remember_width(&mut self) {
        self.section_widths.insert(self.open, self.width);
    }

    /// Snap to the open section's remembered width (no-op for a section never
    /// widened — it keeps whatever width is live, matching the old behavior
    /// for fresh sections).
    pub fn recall_width(&mut self) {
        if let Some(w) = self.section_widths.get(&self.open) {
            self.width = *w;
        }
    }

    /// Open a section, keeping the visible tab in step with it. Row navigation
    /// flows across the *whole* section order, so a Down at the bottom of a
    /// tab's last section lands on the next tab's first section — without this
    /// the tab strip and accordion (both keyed off `self.tab`) would keep
    /// rendering the old tab, and `ensure_open_valid` would later snap `open`
    /// back. The invariant is `self.tab == self.open.tab()`.
    pub fn open_section(&mut self, s: Section) {
        self.open = s;
        self.tab = s.tab();
        // A hotkey (open-ci, open-shares, …) can request a section the user
        // hid via `[panel] sections`. Opening it anyway left the panel with
        // NOTHING rendered and dead j/k (the frame only renders sections in
        // the live order) — snap to the tab's first visible section instead.
        self.ensure_open_valid();
        self.recall_width();
    }

    /// Ensure `open` is a section that belongs to the current tab and exists
    /// in the live order. If not, snap to the first valid section.
    fn ensure_open_valid(&mut self) {
        if self.open.tab() == self.tab && self.order.contains(&self.open) {
            return;
        }
        // Try to find a section for the current tab.
        if let Some(&s) = self.order.iter().find(|s| s.tab() == self.tab) {
            self.open = s;
        } else if let Some(&s) = self.order.first() {
            self.open = s;
        }
    }

    /// Sections in the live order that belong to the active tab.
    pub fn tab_sections(&self) -> Vec<Section> {
        self.order
            .iter()
            .copied()
            .filter(|s| s.tab() == self.tab)
            .collect()
    }

    /// Count of sections in the active tab (used for budget math).
    pub fn visible_section_count(&self) -> usize {
        self.order.iter().filter(|s| s.tab() == self.tab).count()
    }

    /// The position of the open section within the active tab's slice (0 when stale).
    fn open_index(&self) -> usize {
        self.tab_sections()
            .iter()
            .position(|s| *s == self.open)
            .unwrap_or(0)
    }

    /// The section after the open one, wrapping within the active tab.
    pub fn next_section(&self) -> Section {
        let secs = self.tab_sections();
        if secs.is_empty() {
            return self.open;
        }
        secs[(self.open_index() + 1) % secs.len()]
    }

    /// The section before the open one, wrapping within the active tab.
    pub fn prev_section(&self) -> Section {
        let secs = self.tab_sections();
        if secs.is_empty() {
            return self.open;
        }
        secs[(self.open_index() + secs.len() - 1) % secs.len()]
    }
}

/// Apply the panel's Tab / Shift+Tab keyboard path. Returns true when the key
/// was consumed, so the event loop can persist and redraw the changed panel.
pub(crate) fn handle_tab_key(
    ui: &mut PanelUi,
    key: &KeyCode,
    mods: Modifiers,
    repo: RepoPresence,
) -> bool {
    let tab = if *key == KeyCode::Tab && mods.is_empty() {
        if repo == RepoPresence::NotARepo {
            ui.tab.next_without_git()
        } else {
            ui.tab.next()
        }
    } else if *key == KeyCode::Tab && mods == Modifiers::SHIFT {
        if repo == RepoPresence::NotARepo {
            ui.tab.prev_without_git()
        } else {
            ui.tab.prev()
        }
    } else {
        return false;
    };
    ui.switch_tab(tab);
    true
}

/// Join porcelain status with the diffstat into display-ordered change rows:
/// staged → unstaged → conflicts → untracked, path-ordered within a group.
pub fn build_change_rows(
    status: &[thegn_svc::git::FileStatus],
    diff: &[thegn_svc::git::DiffEntry],
    incoming: &std::collections::HashSet<String>,
) -> Vec<ChangeRow> {
    let counts: std::collections::HashMap<&str, (u32, u32, thegn_svc::git::DiffCount)> = diff
        .iter()
        .map(|d| {
            let count = if d.binary {
                thegn_svc::git::DiffCount::Binary
            } else if let Some(total) = d.added.checked_add(d.deleted) {
                thegn_svc::git::DiffCount::Exact(total)
            } else {
                thegn_svc::git::DiffCount::Capped
            };
            (d.path.as_str(), (d.added, d.deleted, count))
        })
        .collect();
    let mut rows: Vec<ChangeRow> = status
        .iter()
        .map(|f| {
            let stage = if thegn_svc::git::is_conflict(f) {
                Stage::Conflict
            } else if f.staged == '?' || f.unstaged == '?' {
                Stage::Untracked
            } else if f.staged != ' ' && f.unstaged == ' ' {
                Stage::Staged
            } else {
                Stage::Unstaged
            };
            let status_str = match stage {
                Stage::Conflict => "!U".to_string(),
                Stage::Untracked => "?".to_string(),
                Stage::Staged => f.staged.to_string(),
                Stage::Unstaged => (if f.unstaged != ' ' {
                    f.unstaged
                } else {
                    f.staged
                })
                .to_string(),
            };
            let (dir, name) = match f.path.rsplit_once('/') {
                Some((d, n)) => (format!("{d}/"), n.to_string()),
                None => (String::new(), f.path.clone()),
            };
            let (added, deleted, count) = counts.get(f.path.as_str()).copied().unwrap_or((
                0,
                0,
                thegn_svc::git::DiffCount::Exact(0),
            ));
            ChangeRow {
                status: status_str,
                stage,
                added_in_index: f.staged == 'A',
                dir,
                name,
                incoming: incoming.contains(&f.path),
                path: f.path.clone(),
                added,
                deleted,
                count,
                submodule: None,
            }
        })
        .collect();
    let group = |s: Stage| match s {
        Stage::Staged => 0u8,
        Stage::Unstaged => 1,
        Stage::Conflict => 2,
        Stage::Untracked => 3,
    };
    // Local edits first, then the merge's incoming files, so the user's own
    // changes never get lost inside a large "merging main" dump.
    rows.sort_by(|a, b| {
        a.incoming
            .cmp(&b.incoming)
            .then(group(a.stage).cmp(&group(b.stage)))
            .then(a.path.cmp(&b.path))
    });
    rows
}

/// Join independently-read gitlink diffs and checkout states onto hydrated
/// change rows. A missing read (`None`) retains last-known data; a successful
/// read (`Some`) is authoritative. Summary data survives only while the old
/// and new pointer IDs are unchanged.
pub fn merge_submodule_rows(
    rows: &mut [ChangeRow],
    diffs: Option<&[thegn_core::submodule::SubmoduleDiff]>,
    states: Option<&[thegn_core::submodule::SubmoduleState]>,
) {
    let state_by_path: Option<
        std::collections::HashMap<&str, &thegn_core::submodule::SubmoduleState>,
    > = states.map(|states| states.iter().map(|s| (s.path.as_str(), s)).collect());
    if let Some(diffs) = diffs {
        let by_path: std::collections::HashMap<&str, &thegn_core::submodule::SubmoduleDiff> =
            diffs.iter().map(|d| (d.path.as_str(), d)).collect();
        for row in rows.iter_mut() {
            let diff = by_path
                .get(row.path.as_str())
                .map(|diff| (*diff).clone())
                .or_else(|| {
                    state_by_path
                        .as_ref()?
                        .get(row.path.as_str())
                        .map(|state| diff_from_state(state))
                });
            let Some(diff) = diff else {
                row.submodule = None;
                continue;
            };
            let old = row.submodule.take();
            let same_pointer = old.as_ref().is_some_and(|s| s.diff == diff);
            let summary = if same_pointer {
                old.as_ref().and_then(|s| s.summary.clone())
            } else {
                None
            };
            row.submodule = Some(SubmoduleChange {
                diff,
                state: old.as_ref().and_then(|s| s.state.clone()),
                summary,
            });
        }
    }
    if let Some(by_path) = state_by_path {
        for row in rows.iter_mut() {
            if row.submodule.is_none()
                && let Some(state) = by_path.get(row.path.as_str())
            {
                row.submodule = Some(SubmoduleChange {
                    diff: diff_from_state(state),
                    state: None,
                    summary: None,
                });
            }
            if let Some(submodule) = row.submodule.as_mut() {
                submodule.state = by_path.get(row.path.as_str()).map(|state| (*state).clone());
            }
        }
    }
}

fn diff_from_state(
    state: &thegn_core::submodule::SubmoduleState,
) -> thegn_core::submodule::SubmoduleDiff {
    thegn_core::submodule::SubmoduleDiff {
        path: state.path.clone(),
        old_sha: state.recorded_sha.clone(),
        new_sha: if state.checked_out_sha.is_empty() {
            state.recorded_sha.clone()
        } else {
            state.checked_out_sha.clone()
        },
        kind: thegn_core::submodule::SubmoduleDiffKind::Changed,
    }
}

/// Trim a full test cache into the section snapshot: summary numbers, the
/// failing tests (name + file:line), and the run history.
pub fn tests_lite(cache: &crate::testkit::model::TestCache) -> TestsLite {
    let failures = crate::testkit::model::failing_tests(cache.nodes.iter())
        .map(|n| {
            let display = n
                .location
                .as_ref()
                .map(|l| format!("{}:{}", l.path, l.line))
                .or_else(|| {
                    n.message
                        .as_ref()
                        .map(|m| m.lines().next().unwrap_or("").to_string())
                })
                .unwrap_or_default();
            (n.label.clone(), n.location.clone(), display)
        })
        .collect();
    TestsLite {
        passed: cache.summary.passed,
        failed: cache.summary.failed,
        skipped: cache.summary.skipped,
        error: cache.summary.error.clone(),
        failures,
        history: cache.history.clone(),
    }
}

/// A decoded accordion intent. `None` falls through to the loop's
/// per-section action keys, then the global keymap (e.g. Esc in section mode
/// leaves the panel zone).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelMsg {
    /// Open a section (mouse click / jump key).
    Open(Section),
    /// Shift+Down/j (Shift+Up/k): hop to the next/previous section.
    NextSection,
    PrevSection,
    /// Esc: dismiss an expanded change preview, else leave the panel zone.
    LeaveRows,
    /// Down/j (Up/k): step the cursor through the open section's items.
    CursorDown,
    CursorUp,
    /// Enter on a row (changes: toggle the hunk preview; pr: jump to a
    /// thread; files: open/fold; tests: open the failing test).
    Select,
    /// `e`: cycle the view width (Normal → Half → Full).
    ToggleExpand,
    /// `E`: the reverse width cycle (Full → Half → Normal). Unavailable in
    /// the Commits row-mode, where the git table claims `E` for edit-rebase.
    ShrinkExpand,
    /// Space in the changes section: stage/unstage the selected file.
    StageToggle,
    /// `[`/`]` or Alt+1/2/3: switch the active top-level tab.
    #[allow(dead_code)]
    SwitchTab(PanelTab),
}

/// Map a raw key (plus modifiers) to an accordion intent. Pure; per-section
/// *action* keys (run tests, merge PR, …) are resolved by the event loop on
/// top of this.
///
/// Navigation is single-layered. Plain Down/j (Up/k) walk the panel as one
/// flat list: step through the open section's items, then flow into the
/// adjacent accordion (every accordion is visited — one with no items is just
/// passed through). Shift+Down/j (Shift+Up/k) skip straight to the next/
/// previous accordion header. Enter activates the highlighted row; Esc leaves.
///
/// `Alt+1/2/3` switch the active tab directly (Git/Work/System). These are
/// intercepted by the event loop before reaching this function (the loop
/// handles them with panel priority so they shadow the global pin-summon
/// shortcuts). Within a tab, `1..=N` jump to that tab's N-th section.
impl PanelUi {
    /// Mirror the accordion cursor into the per-section cursors that dispatch
    /// reads: the git view cursor (`git.cur`) plus the notifications / logs /
    /// jobs / symbols / problems / issues / tests cursors. EVERY write to
    /// `self.cursor` must be followed by this call; otherwise a moved
    /// highlight leaves the action keys pointing at a different row than the
    /// one on screen (the audit's "clicked file 7, staged file 0 / deleted the
    /// wrong branch" class). Centralised so a new cursor-write site can't
    /// forget a mirror.
    pub fn sync_section_cursors(&mut self) {
        if let Some(v) = self.open.home_view() {
            self.git.cur.set(v, self.cursor);
        }
        match self.open {
            Section::Notifications => self.notifications_cursor = self.cursor,
            Section::Logs => self.logs_cursor = self.cursor,
            Section::Jobs => self.tasks_cursor = self.cursor,
            Section::Symbols => self.symbols_cursor = self.cursor,
            Section::Problems => self.problems_cursor = self.cursor,
            Section::Tests => {
                if self.width == crate::layout::PanelWidth::Full {
                    self.tests.cursor = self.cursor;
                } else {
                    self.tests.select_failure(self.cursor);
                }
            }
            _ => {}
        }
    }
}

pub fn accordion_key(key: &KeyCode, mods: Modifiers, ui: &PanelUi) -> Option<PanelMsg> {
    let shift = mods.contains(Modifiers::SHIFT);
    let alt = mods.contains(Modifiers::ALT);

    // Always-available jumps (the view cycle, numbered section jumps) read
    // the same wherever the panel is. Digits index the ACTIVE TAB's sections.
    match key {
        KeyCode::Char('e') => return Some(PanelMsg::ToggleExpand),
        // Reverse cycle — reaches Normal from Half without a trip through
        // Full. (Commits row-mode never sees this: its git table claims `E`
        // first for edit-rebase.)
        KeyCode::Char('E') => return Some(PanelMsg::ShrinkExpand),
        KeyCode::Char(c) if !alt => {
            let index = match c {
                '1'..='9' => Some((*c as usize) - ('1' as usize)),
                '0' => Some(9),
                _ => None,
            };
            if let Some(section) = index.and_then(|i| ui.tab_sections().get(i).copied()) {
                return Some(PanelMsg::Open(section));
            }
        }
        _ => {}
    }
    match key {
        // Shift always hops between section headers regardless of row position.
        KeyCode::DownArrow | KeyCode::Char('j' | 'J') if shift => Some(PanelMsg::NextSection),
        KeyCode::UpArrow | KeyCode::Char('k' | 'K') if shift => Some(PanelMsg::PrevSection),
        // j/k/arrows always navigate items within the open section first.
        // At the boundary (top or bottom of the list) they flow into the
        // adjacent section — the event loop handles boundary detection.
        KeyCode::DownArrow | KeyCode::Char('j') => Some(PanelMsg::CursorDown),
        KeyCode::UpArrow | KeyCode::Char('k') => Some(PanelMsg::CursorUp),
        // Enter activates the highlighted row.
        KeyCode::Enter => Some(PanelMsg::Select),
        // Esc peels back one level: expanded change preview → leave panel zone.
        KeyCode::Escape => Some(PanelMsg::LeaveRows),
        KeyCode::Char(' ') if ui.open == Section::Changes => Some(PanelMsg::StageToggle),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_system_section_is_served_remotely_or_labelled_seat() {
        for section in SECTION_ORDER {
            let locality = section.system_locality();
            assert_eq!(
                locality.is_some(),
                section.tab() == PanelTab::System,
                "{section:?}: System sections, and only they, declare a locality"
            );
            // A local TUI never labels anything.
            assert!(!section.seat_labelled(false), "{section:?}");
            assert_eq!(
                section.seat_labelled(true),
                locality == Some(Locality::Seat),
                "{section:?}"
            );
        }
        // Fed from service topics (`containers`, `usage`).
        assert!(!Section::Sandbox.seat_labelled(true));
        assert!(!Section::Usage.seat_labelled(true));
        // Shares and forwards still read this machine's supervisors.
        assert!(Section::Share.seat_labelled(true));
        assert!(Section::Forward.seat_labelled(true));
    }

    #[test]
    fn hydration_keeps_short_page_appended_after_its_snapshot() {
        let row = |sha: &str| CommitRow {
            sha: sha.into(),
            ..Default::default()
        };
        let mut hydrated = PanelData {
            branch: "main".into(),
            commits: vec![row("tip"), row("middle")],
            ..Default::default()
        };
        let accepted = PanelData {
            branch: "main".into(),
            commits: vec![row("tip"), row("middle"), row("older")],
            ..Default::default()
        };

        assert!(hydrated.reconcile_commit_page(&accepted));
        assert_eq!(
            hydrated
                .commits
                .iter()
                .map(|row| row.sha.as_str())
                .collect::<Vec<_>>(),
            ["tip", "middle", "older"]
        );
    }

    #[test]
    fn section_order_jump_and_cycle() {
        assert_eq!(SECTION_ORDER.len(), 29);
        // Default tab = Git; Changes is in Git tab.
        let ui = PanelUi::default(); // open = Changes, tab = Git
        assert_eq!(ui.next_section(), Section::Commits); // next in Git tab
        assert_eq!(ui.prev_section(), Section::Files); // wraps within Git tab
        // Files is last in Git tab; next wraps to Changes.
        let files = PanelUi {
            open: Section::Files,
            ..Default::default()
        };
        assert_eq!(files.next_section(), Section::Changes); // wraps within Git tab
        for s in SECTION_ORDER {
            assert_eq!(Section::from_key(s.as_key()), Some(s));
            assert!(!s.label().is_empty());
        }
        // Back-compat aliases still resolve.
        assert_eq!(Section::from_key("prs"), Some(Section::Pr));
        assert_eq!(Section::from_key("git"), Some(Section::Pr));
        assert_eq!(Section::from_key("tasks"), Some(Section::Jobs));
        // The Across section is labelled "attention"; its old "across" key
        // still resolves, and so does the new name.
        assert_eq!(Section::Across.label(), "attention");
        assert_eq!(Section::Across.as_key(), "across");
        assert_eq!(Section::from_key("attention"), Some(Section::Across));
        assert_eq!(Section::from_key("across"), Some(Section::Across));
        assert_eq!(Section::from_key("nope"), None);
    }

    #[test]
    fn panel_tab_switch_updates_render_state() {
        let mut ui = PanelUi::default();
        let model = crate::chrome::FrameModel::default();
        assert!(handle_tab_key(
            &mut ui,
            &KeyCode::Tab,
            Modifiers::NONE,
            RepoPresence::Repository,
        ));
        assert_eq!(ui.tab, PanelTab::Work);
        assert_eq!(
            ui.open.tab(),
            ui.tab,
            "the rendered section follows the tab"
        );
        let work_frame = frame::build_panel(&model, &ui, 80, 24, true);
        assert!(work_frame.tab_spans.iter().any(|(_, tab)| *tab == ui.tab));
        assert!(
            work_frame
                .rows
                .iter()
                .any(|row| row.hit == Some(PanelHit::OpenSection(ui.open)))
        );

        assert!(handle_tab_key(
            &mut ui,
            &KeyCode::Tab,
            Modifiers::SHIFT,
            RepoPresence::Repository,
        ));
        assert_eq!(ui.tab, PanelTab::Git);
        assert_eq!(ui.open.tab(), ui.tab);
        let git_frame = frame::build_panel(&model, &ui, 80, 24, true);
        assert!(git_frame.tab_spans.iter().any(|(_, tab)| *tab == ui.tab));
        assert!(
            git_frame
                .rows
                .iter()
                .any(|row| row.hit == Some(PanelHit::OpenSection(ui.open)))
        );
    }

    #[test]
    fn default_change_row_count_is_exact_zero() {
        assert_eq!(
            ChangeRow::default().count,
            thegn_svc::git::DiffCount::Exact(0)
        );
    }

    #[test]
    fn width_memory_recalls_per_section_and_cycles_back() {
        use crate::layout::PanelWidth;
        let mut ui = PanelUi {
            open: Section::Logs,
            width: PanelWidth::Full,
            ..Default::default()
        };
        ui.remember_width();
        ui.open = Section::Ci;
        ui.width = PanelWidth::Normal;
        ui.remember_width();
        ui.open = Section::Pipeline;
        ui.width = PanelWidth::Half;
        ui.remember_width();
        // Hopping back to a remembered section restores ITS width.
        ui.open = Section::Logs;
        ui.recall_width();
        assert_eq!(ui.width, PanelWidth::Full);
        ui.open = Section::Ci;
        ui.recall_width();
        assert_eq!(ui.width, PanelWidth::Normal);
        ui.open = Section::Pipeline;
        ui.width = PanelWidth::Normal;
        ui.recall_width();
        assert_eq!(ui.width, PanelWidth::Half);
        // A section with no memory keeps the current width (Half, just
        // recalled for Pipeline).
        ui.open = Section::Jobs;
        ui.recall_width();
        assert_eq!(ui.width, PanelWidth::Half);
        // E (shrink) walks the cycle backwards; e forwards — round trip.
        assert_eq!(PanelWidth::Full.cycle_back(), PanelWidth::Half);
        assert_eq!(PanelWidth::Half.cycle_back(), PanelWidth::Normal);
        assert_eq!(PanelWidth::Normal.cycle_back(), PanelWidth::Full);
        for w in [PanelWidth::Normal, PanelWidth::Half, PanelWidth::Full] {
            assert_eq!(w.cycle().cycle_back(), w);
        }
    }

    #[test]
    fn resolve_order_reorders_hides_and_survives_junk() {
        let mut cfg = thegn_core::config::Config::default();
        // The gated default omits disabled PrQueue, while Usage and Media are
        // enabled in the default config and remain in the built-in order.
        let expected: Vec<_> = SECTION_ORDER
            .iter()
            .copied()
            .filter(|section| *section != Section::PrQueue)
            .collect();
        assert_eq!(
            resolve_order_in(&cfg, thegn_core::channel::Channel::Dev),
            expected
        );
        cfg.usage.enabled = false;
        assert!(
            !resolve_order_in(&cfg, thegn_core::channel::Channel::Dev).contains(&Section::Usage)
        );
        cfg.usage.enabled = true;
        // A custom list reorders; omitted sections are hidden; unknown keys
        // and duplicates are ignored. Old "prs" alias still resolves.
        cfg.panel.sections = vec!["prs".into(), "nope".into(), "changes".into(), "prs".into()];
        assert_eq!(resolve_order(&cfg), vec![Section::Pr, Section::Changes]);
        // New key "pr" also works.
        cfg.panel.sections = vec!["pr".into(), "changes".into()];
        assert_eq!(resolve_order(&cfg), vec![Section::Pr, Section::Changes]);
        // All-junk lists fall back to the built-in order (never empty).
        cfg.panel.sections = vec!["bogus".into()];
        assert_eq!(
            resolve_order_in(&cfg, thegn_core::channel::Channel::Dev),
            expected
        );
    }

    #[test]
    fn set_order_snaps_a_hidden_open_section_to_first_visible() {
        // Tests is a Work-tab section; default tab is Git.
        // set_order with only Pr+Changes → open snaps to Pr (first Work section).
        let mut ui = PanelUi {
            tab: PanelTab::Work,
            open: Section::Tests,
            ..Default::default()
        };
        ui.set_order(vec![Section::Pr, Section::Changes]);
        // Tests is not in order → snaps to Pr (first Work section visible).
        assert_eq!(ui.open, Section::Pr);
        // Cycling walks only the Work tab's sections (only Pr here).
        assert_eq!(ui.next_section(), Section::Pr); // wraps to itself
        assert_eq!(ui.prev_section(), Section::Pr);
        // A still-visible open section is kept.
        ui.open = Section::Pr;
        ui.set_order(vec![Section::Pr, Section::Changes]);
        assert_eq!(ui.open, Section::Pr);
    }

    #[test]
    fn open_section_syncs_the_tab_across_boundaries() {
        // Row navigation flows across the whole order, so opening a section can
        // land in another tab. The tab must follow, or the strip + accordion
        // (both keyed off `tab`) keep rendering the old tab and
        // `ensure_open_valid` snaps `open` back.
        let mut ui = PanelUi::default();
        assert_eq!(ui.tab, PanelTab::Git); // default lands on Git

        ui.open_section(Section::Pr); // Work-tab section
        assert_eq!(ui.open, Section::Pr);
        assert_eq!(ui.tab, PanelTab::Work);

        ui.open_section(Section::Logs); // System-tab section
        assert_eq!(ui.tab, PanelTab::System);

        ui.open_section(Section::Changes); // back into Git
        assert_eq!(ui.tab, PanelTab::Git);

        ui.open_section(Section::Pipeline);
        assert_eq!(ui.tab, PanelTab::Work);
        assert_eq!(ui.open, Section::Pipeline);

        // Invariant: tab always matches the open section's tab.
        assert_eq!(ui.tab, ui.open.tab());
    }

    fn fstat(staged: char, unstaged: char, path: &str) -> thegn_svc::git::FileStatus {
        thegn_svc::git::FileStatus {
            path: path.into(),
            staged,
            unstaged,
        }
    }

    #[test]
    fn change_rows_group_and_join_diffstat() {
        let status = vec![
            fstat('?', '?', "notes/scratch.md"),
            fstat('U', 'U', "web/wp-config.php"),
            fstat(' ', 'M', "host/src/panel.rs"),
            fstat('M', ' ', "host/src/tabs.rs"),
            fstat('A', ' ', "core/src/sandbox.rs"),
            fstat('M', 'M', "Cargo.toml"),
        ];
        let diff = vec![
            thegn_svc::git::DiffEntry {
                path: "host/src/tabs.rs".into(),
                added: 84,
                deleted: 21,
                binary: false,
            },
            thegn_svc::git::DiffEntry {
                path: "Cargo.toml".into(),
                added: 3,
                deleted: 1,
                binary: false,
            },
        ];
        let rows = build_change_rows(&status, &diff, &std::collections::HashSet::new());
        let order: Vec<(&str, Stage)> = rows.iter().map(|r| (r.path.as_str(), r.stage)).collect();
        assert_eq!(
            order,
            vec![
                ("core/src/sandbox.rs", Stage::Staged),
                ("host/src/tabs.rs", Stage::Staged),
                ("Cargo.toml", Stage::Unstaged), // MM = partially staged
                ("host/src/panel.rs", Stage::Unstaged),
                ("web/wp-config.php", Stage::Conflict),
                ("notes/scratch.md", Stage::Untracked),
            ]
        );
        let tabs = rows.iter().find(|r| r.name == "tabs.rs").unwrap();
        assert_eq!((tabs.added, tabs.deleted), (84, 21));
        assert_eq!(tabs.dir, "host/src/");
        assert_eq!(tabs.status, "M");
        let conflict = rows.iter().find(|r| r.stage == Stage::Conflict).unwrap();
        assert_eq!(conflict.status, "!U");
        let untracked = rows.iter().find(|r| r.stage == Stage::Untracked).unwrap();
        assert_eq!(untracked.status, "?");
        assert_eq!((untracked.added, untracked.deleted), (0, 0));
        // Root files carry no dir prefix.
        let root = rows.iter().find(|r| r.name == "Cargo.toml").unwrap();
        assert_eq!(root.dir, "");
        assert!(build_change_rows(&[], &[], &std::collections::HashSet::new()).is_empty());
    }

    #[test]
    fn rollback_marks_am_staged_new_file_as_delete_without_changing_glyph() {
        let rows = build_change_rows(
            &[fstat('A', 'M', "fresh.rs")],
            &[],
            &std::collections::HashSet::new(),
        );
        assert_eq!(
            rows[0].status, "M",
            "the Changes display glyph stays projected"
        );

        let modal =
            rollback::RollbackModal::from_changes(&rows, std::path::PathBuf::from("/worktree"));
        assert!(modal.rows[0].deletes);
        assert!(!modal.rows[0].untracked);
        assert_eq!(modal.deletes_in_selection(), 1);
        assert_eq!(modal.badge(), " 1 selected · 1 delete ");
    }

    #[test]
    fn change_rows_preserve_index_addition_for_added_then_modified_files() {
        let rows = build_change_rows(
            &[fstat('A', 'M', "new.rs")],
            &[],
            &std::collections::HashSet::new(),
        );

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].stage, Stage::Unstaged);
        assert_eq!(rows[0].status, "M");
        assert!(rows[0].added_in_index);
    }

    #[test]
    fn binary_change_rows_keep_typed_binary_count() {
        let status = [fstat('M', ' ', "assets/logo.png")];
        let diff = [thegn_svc::git::DiffEntry {
            path: "assets/logo.png".into(),
            added: 0,
            deleted: 0,
            binary: true,
        }];
        let rows = build_change_rows(&status, &diff, &std::collections::HashSet::new());
        assert_eq!(rows[0].name, "logo.png");
        assert_eq!(rows[0].count, thegn_svc::git::DiffCount::Binary);
    }

    #[test]
    fn change_row_count_caps_when_added_and_deleted_overflow() {
        let status = [fstat('M', ' ', "src/large.rs")];
        let diff = [thegn_svc::git::DiffEntry {
            path: "src/large.rs".into(),
            added: u32::MAX,
            deleted: 1,
            binary: false,
        }];

        let rows = build_change_rows(&status, &diff, &std::collections::HashSet::new());

        assert_eq!(rows[0].count, thegn_svc::git::DiffCount::Capped);
    }

    #[test]
    fn change_rows_tag_and_order_incoming_after_local() {
        let status = vec![
            fstat('M', ' ', "host/src/local_edit.rs"),
            fstat('M', ' ', "core/src/from_main.rs"),
        ];
        let incoming: std::collections::HashSet<String> =
            ["core/src/from_main.rs".to_string()].into_iter().collect();
        let rows = build_change_rows(&status, &[], &incoming);
        let order: Vec<(&str, bool)> = rows.iter().map(|r| (r.path.as_str(), r.incoming)).collect();
        // Local edits sort ahead of the incoming (merge-brought) file.
        assert_eq!(
            order,
            vec![
                ("host/src/local_edit.rs", false),
                ("core/src/from_main.rs", true),
            ]
        );
    }

    #[test]
    fn change_rows_join_atomic_submodule_add_move_delete_and_state() {
        use thegn_core::submodule::{
            SubmoduleDiff, SubmoduleDiffKind, SubmodulePointer, SubmoduleState,
        };
        let status = vec![
            fstat('A', ' ', "vendor/added"),
            fstat(' ', 'M', "vendor/moved"),
            fstat('D', ' ', "vendor/deleted"),
        ];
        let sha = |ch: char| std::iter::repeat_n(ch, 40).collect::<String>();
        let diffs = vec![
            SubmoduleDiff {
                path: "vendor/added".into(),
                old_sha: sha('0'),
                new_sha: sha('a'),
                kind: SubmoduleDiffKind::Added,
            },
            SubmoduleDiff {
                path: "vendor/moved".into(),
                old_sha: sha('b'),
                new_sha: sha('c'),
                kind: SubmoduleDiffKind::Changed,
            },
            SubmoduleDiff {
                path: "vendor/deleted".into(),
                old_sha: sha('d'),
                new_sha: sha('0'),
                kind: SubmoduleDiffKind::Deleted,
            },
        ];
        let states = vec![SubmoduleState {
            path: "vendor/moved".into(),
            recorded_sha: sha('b'),
            checked_out_sha: sha('c'),
            initialized: true,
            dirty: true,
            untracked: false,
            pointer: SubmodulePointer::Moved,
        }];
        let mut rows = build_change_rows(&status, &[], &Default::default());
        merge_submodule_rows(&mut rows, Some(&diffs), Some(&states));

        for (path, kind) in [
            ("vendor/added", SubmoduleDiffKind::Added),
            ("vendor/moved", SubmoduleDiffKind::Changed),
            ("vendor/deleted", SubmoduleDiffKind::Deleted),
        ] {
            let row = rows.iter().find(|row| row.path == path).unwrap();
            assert_eq!(row.submodule.as_ref().unwrap().diff.kind, kind);
            assert_eq!((row.added, row.deleted), (0, 0));
        }
        assert!(
            rows.iter()
                .find(|row| row.path == "vendor/moved")
                .unwrap()
                .submodule
                .as_ref()
                .unwrap()
                .state
                .as_ref()
                .unwrap()
                .dirty
        );

        let state_only = SubmoduleState {
            path: "vendor/dirty".into(),
            recorded_sha: sha('e'),
            checked_out_sha: sha('e'),
            initialized: true,
            dirty: true,
            untracked: true,
            pointer: SubmodulePointer::Clean,
        };
        let mut state_only_rows =
            build_change_rows(&[fstat(' ', 'M', "vendor/dirty")], &[], &Default::default());
        merge_submodule_rows(&mut state_only_rows, None, Some(&[state_only]));
        let submodule = state_only_rows[0].submodule.as_ref().unwrap();
        assert_eq!(submodule.diff.old_sha, submodule.diff.new_sha);
        assert!(submodule.state.as_ref().unwrap().untracked);
    }

    #[test]
    fn tests_lite_trims_failures_and_keeps_history() {
        use crate::testkit::model::*;
        let node = |id: &str, state: TestState, loc: Option<(&str, usize)>| TestNode {
            id: id.into(),
            label: id.into(),
            depth: 0,
            kind: TestNodeKind::Test,
            state,
            location: loc.map(|(p, l)| TestLocation {
                path: p.into(),
                line: l,
                column: None,
            }),
            message: Some("expected EPERM, got Ok(())".into()),
            placeholder: false,
        };
        let cache = TestCache {
            nodes: vec![
                node("a::ok", TestState::Pass, None),
                node("b::fails", TestState::Fail, Some(("tabs.rs", 412))),
                node("c::fails_no_loc", TestState::Fail, None),
            ],
            summary: TestSummary {
                passed: 124,
                failed: 2,
                skipped: 4,
                ..Default::default()
            },
            history: vec![TestRunRec {
                at: 1,
                passed: 124,
                failed: 2,
                skipped: 4,
                duration_ms: 11_300,
                branch: "main".into(),
            }],
            ..Default::default()
        };
        let lite = tests_lite(&cache);
        assert_eq!((lite.passed, lite.failed, lite.skipped), (124, 2, 4));
        assert_eq!(lite.failures.len(), 2);
        assert_eq!(
            lite.failures[0],
            (
                "b::fails".into(),
                Some(TestLocation {
                    path: "tabs.rs".into(),
                    line: 412,
                    column: None,
                }),
                "tabs.rs:412".into(),
            )
        );
        // No location falls back to the first message line.
        assert_eq!(lite.failures[1].1, None);
        assert_eq!(lite.failures[1].2, "expected EPERM, got Ok(())");
        assert_eq!(lite.history.len(), 1);
    }

    #[test]
    fn compact_test_editor_target_uses_only_typed_locations() {
        use crate::testkit::model::{TestCache, TestLocation, TestNode, TestNodeKind, TestState};

        let node = |id: &str, location, message: &str| TestNode {
            id: id.into(),
            label: id.into(),
            depth: 0,
            kind: TestNodeKind::Test,
            state: TestState::Fail,
            location,
            message: Some(message.into()),
            placeholder: false,
        };
        let cache = TestCache {
            nodes: vec![
                node("without-location", None, "expected:3"),
                node(
                    "trailing-space-path",
                    Some(TestLocation {
                        path: "path with trailing space ".into(),
                        line: 9,
                        column: None,
                    }),
                    "failure",
                ),
            ],
            ..Default::default()
        };
        let tests = tests_lite(&cache);

        assert_eq!(crate::panel_util::compact_test_target(&tests, 0), None);
        assert_eq!(
            crate::panel_util::compact_test_target(&tests, 1),
            Some(("path with trailing space ".to_string(), 9))
        );
    }

    #[test]
    fn tests_cursor_sync_tracks_visible_tree_and_compact_failure_ordinals() {
        use crate::testkit::model::*;

        let node = |id: &str, state: TestState| TestNode {
            id: id.into(),
            label: id.into(),
            depth: 0,
            kind: TestNodeKind::Test,
            state,
            location: Some(TestLocation {
                path: format!("{id}.rs"),
                line: 7,
                column: None,
            }),
            message: None,
            placeholder: false,
        };
        let mut ui = PanelUi {
            open: Section::Tests,
            width: crate::layout::PanelWidth::Half,
            cursor: 1,
            ..Default::default()
        };
        ui.tests.merge_results(&[
            node("a-first-failure", TestState::Fail),
            node("b-second-failure", TestState::Fail),
            node("c-pass", TestState::Pass),
        ]);
        ui.sync_section_cursors();
        let compact = tests_lite(&ui.tests.to_cache());
        assert_eq!(
            ui.tests.selected_node().map(|n| n.label.as_str()),
            Some(compact.failures[1].0.as_str())
        );

        ui.width = crate::layout::PanelWidth::Full;
        ui.cursor = 3;
        ui.sync_section_cursors();
        let visible = ui.tests.visible_indices();
        assert_eq!(
            ui.tests.selected_node().map(|node| node.id.as_str()),
            Some(ui.tests.nodes[visible[3]].id.as_str())
        );
        assert_eq!(
            ui.tests
                .selected_node()
                .and_then(|node| node.location.as_ref())
                .map(|location| location.path.as_str()),
            Some("b-second-failure.rs")
        );

        ui.tests.filter = "second".into();
        ui.cursor = 0;
        ui.sync_section_cursors();
        let model = crate::chrome::FrameModel {
            panel: PanelData::default(),
            ..Default::default()
        };
        let ctx = sections::SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 100,
            rows: 40,
        };
        let rows = sections::content(Section::Tests, &ctx);
        let hits: Vec<_> = rows.iter().filter_map(|row| row.hit).collect();
        let visible_count = ui.tests.visible_indices().len();
        assert_eq!(
            hits,
            (0..visible_count)
                .map(|i| PanelHit::Row(Section::Tests, i))
                .collect::<Vec<_>>()
        );
        let selected: Vec<_> = rows
            .iter()
            .filter(|row| row.bg == Some(crate::seg::Tok::SelAccent))
            .collect();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].hit, Some(PanelHit::Row(Section::Tests, 0)));
    }

    #[test]
    fn accordion_keys_unified_navigation() {
        let ui = PanelUi::default(); // open = Changes, tab = Git, row_mode = false
        let none = Modifiers::NONE;
        let shift = Modifiers::SHIFT;
        let alt = Modifiers::ALT;
        // j/k always navigate items (CursorDown/CursorUp); the event loop
        // handles boundary flow into adjacent sections. row_mode no longer
        // gates cursor navigation — the item-first model is always active.
        assert_eq!(
            accordion_key(&KeyCode::Char('j'), none, &ui),
            Some(PanelMsg::CursorDown)
        );
        assert_eq!(
            accordion_key(&KeyCode::DownArrow, none, &ui),
            Some(PanelMsg::CursorDown)
        );
        assert_eq!(
            accordion_key(&KeyCode::UpArrow, none, &ui),
            Some(PanelMsg::CursorUp)
        );
        // row_mode=true still works (no regression): same CursorDown/Up.
        let row_ui = PanelUi {
            row_mode: true,
            ..Default::default()
        };
        assert_eq!(
            accordion_key(&KeyCode::Char('j'), none, &row_ui),
            Some(PanelMsg::CursorDown)
        );
        assert_eq!(
            accordion_key(&KeyCode::DownArrow, none, &row_ui),
            Some(PanelMsg::CursorDown)
        );
        assert_eq!(
            accordion_key(&KeyCode::UpArrow, none, &row_ui),
            Some(PanelMsg::CursorUp)
        );
        // Shift always hops between sections regardless of row_mode.
        assert_eq!(
            accordion_key(&KeyCode::DownArrow, shift, &ui),
            Some(PanelMsg::NextSection)
        );
        assert_eq!(
            accordion_key(&KeyCode::Char('J'), shift, &ui),
            Some(PanelMsg::NextSection)
        );
        assert_eq!(
            accordion_key(&KeyCode::Char('K'), shift, &ui),
            Some(PanelMsg::PrevSection)
        );
        // Enter activates the highlighted row; Esc leaves.
        assert_eq!(
            accordion_key(&KeyCode::Enter, none, &ui),
            Some(PanelMsg::Select)
        );
        assert_eq!(
            accordion_key(&KeyCode::Escape, none, &ui),
            Some(PanelMsg::LeaveRows)
        );
        // Digits jump within the ACTIVE TAB's sections (Git tab: Changes, Commits,
        // Branches, Stash, Files — indices 1..=5).
        assert_eq!(
            accordion_key(&KeyCode::Char('1'), none, &ui),
            Some(PanelMsg::Open(Section::Changes))
        );
        assert_eq!(
            accordion_key(&KeyCode::Char('3'), none, &ui),
            Some(PanelMsg::Open(Section::Branches))
        );
        assert_eq!(
            accordion_key(&KeyCode::Char('5'), none, &ui),
            Some(PanelMsg::Open(Section::Files))
        );
        // A digit past the tab's section count is not an accordion intent.
        assert_eq!(accordion_key(&KeyCode::Char('6'), none, &ui), None);
        // In Work tab, digits index Work sections (Pipeline, Mine, Across, Pr, Ci,
        // MergeQueue, Issues, Problems, Jobs, Tests, Symbols).
        let work_ui = PanelUi {
            tab: PanelTab::Work,
            open: Section::Pr,
            ..Default::default()
        };
        assert_eq!(
            accordion_key(&KeyCode::Char('1'), none, &work_ui),
            Some(PanelMsg::Open(Section::Pipeline))
        );
        assert_eq!(
            accordion_key(&KeyCode::Char('2'), none, &work_ui),
            Some(PanelMsg::Open(Section::Mine))
        );
        assert_eq!(
            accordion_key(&KeyCode::Char('3'), none, &work_ui),
            Some(PanelMsg::Open(Section::Across))
        );
        // Work order: Pipeline, Mine, Across, Pr, Ci, MergeQueue, …
        assert_eq!(
            accordion_key(&KeyCode::Char('4'), none, &work_ui),
            Some(PanelMsg::Open(Section::Pr))
        );
        assert_eq!(
            accordion_key(&KeyCode::Char('5'), none, &work_ui),
            Some(PanelMsg::Open(Section::Ci))
        );
        assert_eq!(
            accordion_key(&KeyCode::Char('6'), none, &work_ui),
            Some(PanelMsg::Open(Section::MergeQueue))
        );
        // A custom order filters to the tab's sections.
        let trimmed = PanelUi {
            order: vec![Section::Changes, Section::Pr],
            ..Default::default() // tab = Git
        };
        // Git tab has only Changes (Pr is Work tab).
        assert_eq!(
            accordion_key(&KeyCode::Char('1'), none, &trimmed),
            Some(PanelMsg::Open(Section::Changes))
        );
        assert_eq!(accordion_key(&KeyCode::Char('2'), none, &trimmed), None);
        assert_eq!(
            accordion_key(&KeyCode::Char('e'), none, &ui),
            Some(PanelMsg::ToggleExpand)
        );
        // Alt+1/2/3 tab switching is handled by the event loop before
        // accordion_key (they shadow global pin-summon; see run.rs).
        // accordion_key itself does NOT produce SwitchTab for these chords.
        assert_eq!(accordion_key(&KeyCode::Char('1'), alt, &ui), None);
        assert_eq!(accordion_key(&KeyCode::Char('2'), alt, &ui), None);
        assert_eq!(accordion_key(&KeyCode::Char('3'), alt, &ui), None);
        // [ / ] are no longer tab-switching keys; they fall through to
        // per-section handlers (hunk navigation in Changes full view, etc.).
        assert_eq!(accordion_key(&KeyCode::Char('['), none, &ui), None);
        assert_eq!(accordion_key(&KeyCode::Char(']'), none, &ui), None);
        // The retired overlay keys fall through (forwarded to panes).
        assert_eq!(accordion_key(&KeyCode::Char('t'), none, &ui), None);
        assert_eq!(accordion_key(&KeyCode::Char('?'), none, &ui), None);
        // Space stages only in the changes section.
        assert_eq!(
            accordion_key(&KeyCode::Char(' '), none, &ui),
            Some(PanelMsg::StageToggle)
        );
        let pr = PanelUi {
            tab: PanelTab::Work,
            open: Section::Pr,
            ..Default::default()
        };
        assert_eq!(accordion_key(&KeyCode::Char(' '), none, &pr), None);
    }

    #[test]
    fn file_tree_synthesizes_dirs_in_display_order() {
        let paths = vec![
            "src/main.rs".to_string(),
            "README.md".to_string(),
            "src/cmd/pr.rs".to_string(),
            "src/cmd/diff.rs".to_string(),
        ];
        let tree = build_file_tree(&paths);
        let rows: Vec<(String, u8, bool)> = tree
            .iter()
            .map(|e| (e.path.clone(), e.depth, e.is_dir))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("README.md".into(), 0, false),
                ("src".into(), 0, true),
                ("src/cmd".into(), 1, true),
                ("src/cmd/diff.rs".into(), 2, false),
                ("src/cmd/pr.rs".into(), 2, false),
                ("src/main.rs".into(), 1, false),
            ]
        );
    }

    #[test]
    fn file_tree_depth_saturates_instead_of_wrapping() {
        // 300 components: the leaf sits at level 299, which `as u8` wrapped
        // to 43 (and the 257th dir to 0, rendering as top-level).
        let path = vec!["d"; 299].join("/") + "/leaf.rs";
        let tree = build_file_tree(&[path]);
        let leaf = tree.last().unwrap();
        assert!(!leaf.is_dir);
        assert_eq!(leaf.depth, u8::MAX);
        assert!(
            tree.windows(2).all(|w| w[1].depth >= w[0].depth),
            "depth never wraps back toward 0"
        );
    }

    #[test]
    fn file_tree_filter_keeps_dirs_with_matching_descendants() {
        let paths = vec![
            "src/main.rs".to_string(),
            "README.md".to_string(),
            "src/cmd/pr.rs".to_string(),
            "src/cmd/diff.rs".to_string(),
        ];
        let tree = build_file_tree(&paths);
        let none = std::collections::HashSet::new();

        // Empty filter ⇒ identical to the unfiltered list.
        assert_eq!(
            file_tree_visible_filtered(&tree, &none, "  ").len(),
            file_tree_visible(&tree, &none).len()
        );
        // "pr" matches src/cmd/pr.rs — its ancestor dirs survive, the
        // non-matching files and README don't.
        let vis = file_tree_visible_filtered(&tree, &none, "pr");
        let got: Vec<&str> = vis.iter().map(|(_, e)| e.path.as_str()).collect();
        assert_eq!(got, vec!["src", "src/cmd", "src/cmd/pr.rs"]);
        // Case-insensitive; matches anywhere in the path.
        let vis = file_tree_visible_filtered(&tree, &none, "ReadMe");
        assert_eq!(vis.len(), 1);
        assert_eq!(vis[0].1.path, "README.md");
        // A collapsed ancestor still hides its subtree under a filter.
        let mut collapsed = std::collections::HashSet::new();
        collapsed.insert("src".to_string());
        let vis = file_tree_visible_filtered(&tree, &collapsed, "pr");
        let got: Vec<&str> = vis.iter().map(|(_, e)| e.path.as_str()).collect();
        assert_eq!(got, vec!["src"]);
        // No match at all ⇒ empty (the renderer shows its empty-state row).
        assert!(file_tree_visible_filtered(&tree, &none, "zzz").is_empty());
    }

    #[test]
    fn file_tree_visible_respects_collapsed_dirs() {
        let paths = vec![
            "src/main.rs".to_string(),
            "README.md".to_string(),
            "src/cmd/pr.rs".to_string(),
            "src/cmd/diff.rs".to_string(),
        ];
        let tree = build_file_tree(&paths);

        // No collapsed dirs: all 6 rows visible.
        let collapsed = std::collections::HashSet::new();
        let vis = file_tree_visible(&tree, &collapsed);
        assert_eq!(vis.len(), 6);

        // Collapse "src": only README.md and "src" row visible (3 hidden).
        let mut collapsed = std::collections::HashSet::new();
        collapsed.insert("src".to_string());
        let vis = file_tree_visible(&tree, &collapsed);
        assert_eq!(vis.len(), 2);
        assert_eq!(vis[0].1.path, "README.md");
        assert_eq!(vis[1].1.path, "src");

        // Collapse only "src/cmd": src + src/main.rs + README.md visible (3),
        // src/cmd is visible but its children are not.
        let mut collapsed = std::collections::HashSet::new();
        collapsed.insert("src/cmd".to_string());
        let vis = file_tree_visible(&tree, &collapsed);
        assert_eq!(vis.len(), 4); // README.md, src, src/cmd, src/main.rs
        let paths_vis: Vec<&str> = vis.iter().map(|(_, e)| e.path.as_str()).collect();
        assert!(paths_vis.contains(&"src/cmd"));
        assert!(!paths_vis.contains(&"src/cmd/pr.rs"));
        assert!(!paths_vis.contains(&"src/cmd/diff.rs"));
    }

    #[test]
    fn reset_on_leave_clears_drill_state_but_keeps_cursors() {
        let mut ui = PanelUi {
            tab: PanelTab::Work,
            open: Section::Pr,
            width: crate::layout::PanelWidth::Half,
            row_mode: true,
            cursor: 3,
            chg_sel: Some(1),
            git: gitui::GitUi {
                filter: Some(gitui::ListFilter {
                    view: gitui::GitView::Files,
                    query: "kept query".into(),
                    editing: true,
                    map: Vec::new(),
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        ui.reset_on_leave();
        // Back to section mode with the change preview dismissed…
        assert!(!ui.row_mode);
        assert_eq!(ui.chg_sel, None);
        // …while the open section, width, and row cursor survive so
        // returning lands where the user left off.
        assert_eq!(ui.open, Section::Pr);
        assert_eq!(ui.width, crate::layout::PanelWidth::Half);
        assert_eq!(ui.cursor, 3);
        let filter = ui.git.filter.as_ref().unwrap();
        assert!(!filter.editing);
        assert_eq!(filter.query, "kept query");
    }

    #[test]
    fn file_preview_scroll_clamps_to_content_bounds() {
        let mut fp = FilePreview {
            path: "src/main.rs".into(),
            lines: (0..100).map(|i| format!("line {i}")).collect(),
            ..FilePreview::default()
        };
        // viewport of 20 rows over 100 lines: last valid top is 80.
        assert_eq!(fp.max_scroll(20), 80);
        fp.scroll_by(1000, 20);
        assert_eq!(fp.scroll, 80, "cannot scroll past the end");
        fp.scroll_by(-1000, 20);
        assert_eq!(fp.scroll, 0, "cannot scroll above the top");
        fp.scroll_by(25, 20);
        assert_eq!(fp.scroll, 25);
    }

    #[test]
    fn file_preview_shorter_than_viewport_never_scrolls() {
        let mut fp = FilePreview {
            lines: vec!["a".into(), "b".into()],
            ..FilePreview::default()
        };
        assert_eq!(fp.max_scroll(40), 0);
        // Any scroll attempt is pinned to the top when content fits.
        fp.scroll_by(5, 40);
        assert_eq!(fp.scroll, 0);
    }

    #[test]
    fn file_preview_loading_constructor_sets_flag_and_path() {
        let fp = FilePreview::loading("README.md");
        assert!(fp.loading);
        assert_eq!(fp.path, "README.md");
        assert!(fp.lines.is_empty());
        assert!(fp.error.is_none());
    }
    #[test]
    fn prq_hidden_when_disabled_unless_listed() {
        use thegn_core::channel::Channel;
        let mut cfg = thegn_core::config::Config::default();
        let order = resolve_order_in(&cfg, Channel::Dev);
        assert!(!order.contains(&Section::PrQueue));
        cfg.panel.sections = vec!["prq".into(), "mine".into()];
        assert_eq!(
            resolve_order_in(&cfg, Channel::Dev),
            vec![Section::PrQueue, Section::Mine]
        );
        assert_eq!(
            off_sections(&cfg, Channel::Dev),
            vec![(Section::PrQueue, "set [pr_queue] enabled = true")]
        );
    }

    #[test]
    fn hosts_and_environments_shown_on_stable() {
        use thegn_core::channel::Channel;
        let cfg = thegn_core::config::Config::default();
        let stable = resolve_order_in(&cfg, Channel::Stable);
        // Remote offload is stable (THE-2633), so Hosts and Environments are too.
        assert!(stable.contains(&Section::Hosts));
        assert!(stable.contains(&Section::Environments));
        let dev = resolve_order_in(&cfg, Channel::Dev);
        assert!(dev.contains(&Section::Hosts));
        assert!(dev.contains(&Section::Environments));
    }

    #[test]
    fn no_printed_number_exceeds_ten() {
        use thegn_core::channel::Channel;
        let cfg = thegn_core::config::Config {
            pr_queue: thegn_core::config::PrQueueConfig {
                enabled: true,
                ..Default::default()
            },
            usage: thegn_core::config::UsageConfig {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let order = resolve_order_in(&cfg, Channel::Dev);
        for tab in [
            PanelTab::Git,
            PanelTab::Work,
            PanelTab::System,
            PanelTab::Help,
        ] {
            let sections: Vec<_> = order
                .iter()
                .copied()
                .filter(|section| section.tab() == tab)
                .collect();
            let ui = PanelUi {
                tab,
                order: order.clone(),
                ..Default::default()
            };
            for (index, section) in sections.iter().enumerate() {
                if let Some(digit) = section_digit(index) {
                    assert_eq!(
                        accordion_key(&KeyCode::Char(digit), Modifiers::NONE, &ui),
                        Some(PanelMsg::Open(*section))
                    );
                }
            }
        }
        let defaults = resolve_order_in(&thegn_core::config::Config::default(), Channel::Dev);
        for tab in [
            PanelTab::Git,
            PanelTab::Work,
            PanelTab::System,
            PanelTab::Help,
        ] {
            let sections: Vec<_> = defaults
                .iter()
                .filter(|section| section.tab() == tab)
                .collect();
            assert!(
                sections
                    .iter()
                    .enumerate()
                    .all(|(index, _)| index < 10 || section_digit(index).is_none())
            );
        }
        assert_eq!(section_digit(9), Some('0'));
        assert_eq!(section_digit(10), None);
    }

    #[test]
    fn keys_is_numbered_with_media_and_usage_on() {
        let cfg = thegn_core::config::Config {
            media: thegn_core::config::MediaConfig {
                enabled: true,
                ..Default::default()
            },
            pr_queue: thegn_core::config::PrQueueConfig {
                enabled: true,
                ..Default::default()
            },
            usage: thegn_core::config::UsageConfig {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let system: Vec<_> = resolve_order_in(&cfg, thegn_core::channel::Channel::Dev)
            .into_iter()
            .filter(|section| section.tab() == PanelTab::System)
            .collect();
        assert!(
            system
                .iter()
                .position(|section| *section == Section::Keys)
                .unwrap()
                < 10
        );
        assert_eq!(system.get(10), Some(&Section::Usage));
    }

    #[test]
    fn dir_change_counts_credit_every_ancestor() {
        let changes = vec![
            ChangeRow {
                path: "a/b/c.rs".into(),
                added: 2,
                deleted: 1,
                ..Default::default()
            },
            ChangeRow {
                path: "a/d.rs".into(),
                added: 1,
                deleted: 0,
                ..Default::default()
            },
            ChangeRow {
                // A path whose name merely starts with "ab" is not under "a" or "ab".
                path: "abc/outside.rs".into(),
                added: 9,
                deleted: 9,
                ..Default::default()
            },
        ];
        let counts = dir_change_counts(&changes);
        assert_eq!(
            counts.get("a"),
            Some(&DirChange {
                files: 2,
                added: 3,
                deleted: 1
            })
        );
        assert_eq!(
            counts.get("a/b"),
            Some(&DirChange {
                files: 1,
                added: 2,
                deleted: 1
            })
        );
        assert!(!counts.contains_key("ab"));
    }
}
