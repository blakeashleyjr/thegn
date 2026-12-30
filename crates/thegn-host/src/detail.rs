//! Bar-item detail overlays: the popup/modal a masthead or statusbar item opens
//! when activated (Enter on the focused item, or a click). Mirrors the
//! [`crate::menu::MenuOverlay`] lifecycle — an `Option<DetailOverlay>` slot in
//! the loop, fed `handle_key`, painted last via `render` over the composed
//! frame, dismissed on Esc.
//!
//! Content comes in three shapes: a time-series [`GraphDetail`] (CPU/mem/temp/
//! load/net history, via [`crate::telemetry::TelemetryHistory`] + the braille
//! primitives in [`thegn_core::viz`]), a scrollable [`ListDetail`]
//! (notifications, tests), and a static [`KeyValDetail`] block (disk, battery,
//! swap/gpu/freq/uptime, PR, date/clock). [`open_detail_for`] maps an item id to
//! its content, size, and placement; the data is snapshotted at open time so the
//! overlay owns it (no borrow of the model held across frames).

use std::fmt::Write as _;
use termwiz::input::{KeyCode, Modifiers};
use termwiz::surface::Surface;

use crate::chrome::{BarBadge, BarItemId, FrameModel, S};
use crate::compositor::Rect;
use crate::layer::{self, Anchor, LayerSpec};
use crate::seg::{self, Line, Tok, seg};
use crate::telemetry::TelemetryHistory;
use thegn_core::log_view::{LogLevel, LogLine};
use thegn_core::pipeline_report::display_cell;
use thegn_core::theme::Hue;

/// Everything the daemon/status modal needs beyond the [`FrameModel`]: the
/// rolling resource history, the loop self-profiler, the cached daemon record,
/// the daemon's live session list, the resolved `[daemon]` policy, the screen
/// (popups size themselves against it), and the two clocks (now, for daemon
/// uptime; and this process's uptime).
///
/// Bundled so [`open_detail_for`] takes one extra parameter, not eight — and so
/// [`status_modal::refresh_open`] can rebuild the modal from this alone, with no
/// anchor or screen threaded separately.
pub struct StatusCtx<'a> {
    pub hist: &'a TelemetryHistory,
    pub loop_perf: &'a crate::telemetry::LoopPerfHistory,
    pub daemon: &'a crate::chrome::DaemonStatus,
    /// The daemon's live session list from the shared sessions view topic.
    pub sessions: &'a DaemonSessions,
    /// Seconds since the session list landed (`None` until a probe answers).
    pub sessions_age_secs: Option<u64>,
    /// Resolved `[daemon]` policy, for the modal's lease/idle-exit rows.
    pub daemon_cfg: &'a thegn_core::config::DaemonConfig,
    /// Resolved calendar settings, world clocks, and whatever events have been
    /// fetched — what the date/clock popup snapshots at open time.
    pub cal: &'a crate::calendar_docs::CalendarDocs,
    /// The full screen rect. Popups clamp their own width/height against this
    /// (see [`sections`]) instead of trusting a requested size the layer would
    /// silently shrink.
    pub screen: Rect,
    /// Unix milliseconds now — daemon uptime is `now_ms - daemon.started_at_ms`.
    pub now_ms: i64,
    /// This (compositor) process's uptime in whole seconds.
    pub uptime_secs: u64,
}

impl<'a> StatusCtx<'a> {
    /// Borrow the loop's cached docs into a status context. `uptime_secs` is the
    /// compositor's own uptime (`start.elapsed().as_secs()`).
    pub fn new(
        docs: &'a crate::panel::docs::PanelDocs,
        uptime_secs: u64,
        screen: Rect,
        daemon_cfg: &'a thegn_core::config::DaemonConfig,
    ) -> Self {
        StatusCtx {
            hist: &docs.telemetry,
            loop_perf: &docs.loop_perf,
            daemon: &docs.daemon,
            sessions: &docs.daemon_sessions,
            sessions_age_secs: docs.daemon_sessions_at.map(|t| t.elapsed().as_secs()),
            daemon_cfg,
            cal: &docs.calendar,
            screen,
            // now() is seconds; widen to ms to match `started_at_ms`.
            now_ms: thegn_core::util::now() * 1000,
            uptime_secs,
        }
    }

    /// Test-only context: real history, default (absent) loop-perf + daemon, on
    /// the same 120×40 screen the detail tests' `screen()` helper builds (popups
    /// size themselves against `ctx.screen`, so the two must agree).
    #[cfg(test)]
    pub(crate) fn new_for_test(hist: &'a TelemetryHistory) -> Self {
        Self::new_for_test_on(hist, Rect::full(120, 40))
    }

    /// Test-only context on an explicit screen — for the clamp/scroll cases.
    #[cfg(test)]
    pub(crate) fn new_for_test_on(hist: &'a TelemetryHistory, screen: Rect) -> Self {
        use std::sync::OnceLock;
        static LP: OnceLock<crate::telemetry::LoopPerfHistory> = OnceLock::new();
        static DM: OnceLock<crate::chrome::DaemonStatus> = OnceLock::new();
        static SS: OnceLock<DaemonSessions> = OnceLock::new();
        static DC: OnceLock<thegn_core::config::DaemonConfig> = OnceLock::new();
        static CAL: OnceLock<crate::calendar_docs::CalendarDocs> = OnceLock::new();
        StatusCtx {
            hist,
            loop_perf: LP.get_or_init(Default::default),
            daemon: DM.get_or_init(Default::default),
            sessions: SS.get_or_init(Default::default),
            sessions_age_secs: None,
            daemon_cfg: DC.get_or_init(Default::default),
            cal: CAL.get_or_init(Default::default),
            screen,
            now_ms: 0,
            uptime_secs: 0,
        }
    }
}

/// A time-series graph (one or two normalized 0..=1 series). `series2`, when
/// present, splits the plot area in half (e.g. net rx over tx).
pub struct GraphDetail {
    pub label: String,
    pub cur: String,
    pub footer: String,
    pub series: Vec<f32>,
    pub tone: Tok,
    pub series2: Option<(Vec<f32>, Tok, String)>, // (values, tone, half-label)
}

/// A side effect a detail-overlay row can fire (drilldown / open / mutation).
/// The overlay snapshots its data at open time, so an action carries everything
/// the loop needs to execute it without re-borrowing the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetailAction {
    /// Ask for a key and explain it for the repository shown by the Info popup.
    ExplainConfig { repo: String },
    /// Open a URL in the system browser.
    OpenUrl(String),
    /// Drill a CI run's detail *in place* in the modal. Carries the cached run so
    /// the header (state/conclusion/title/branch/…) paints instantly; the loop
    /// then kicks an off-loop fetch of jobs/steps + failing-log tail and delivers
    /// the fill via [`apply_ci_detail`]. Unlike every other action, this one keeps
    /// the overlay open (see [`DetailAction::keeps_overlay`]). Boxed so a large
    /// `CiRun` doesn't bloat every `DetailAction`/`DetailOutcome`.
    DrillCiRun { run: Box<thegn_core::ci::CiRun> },
    /// Re-run a CI run (all jobs, or `failed` only), off the loop.
    CiRerun { run_id: String, failed: bool },
    /// Trigger the selected run's workflow with its provider defaults, off the loop.
    CiTrigger { workflow: String },
    /// Cancel an in-flight CI run, off the loop.
    CiCancel { run_id: String },
    /// Authorize a guarded CI-failure handoff from cached, redacted evidence.
    /// The action carries the complete candidate identity so the blocking
    /// worker can re-read and revalidate exactly the entry the user saw.
    CiAutofix {
        candidate: thegn_core::ci_log::CiLogCandidate,
    },
    /// Force a CI run-history refetch (bypasses the `[ci] ttl_secs` guard).
    CiRefresh,
    /// Fetch one month's calendar events off-loop, delivered back into the live
    /// popup by [`apply_calendar`]. Like `DrillCiRun` this keeps the overlay
    /// open — the grid is already painted; only the markers and agenda are
    /// waiting on it.
    FetchCalendar {
        year: i32,
        month: u32,
        from: chrono::NaiveDate,
        to: chrono::NaiveDate,
        /// The popup's `r` key: bypass the `[calendar] ttl_secs` freshness
        /// guard so the accounts are really re-fetched, not just re-read.
        force: bool,
    },
    /// Drill the notification overlay into the log viewer *in place*, carrying a
    /// snapshot of the log tail so no model re-borrow / loop round-trip is needed
    /// (handled inside [`DetailOverlay::handle_key`]).
    ShowLog(Vec<LogLine>),
    /// Drill a notification row into its full text *in place* (Enter on the
    /// notifications list), so a long message is never reduced to its truncated
    /// title. `worktree` (may be empty) adds a "jump to worktree" row.
    ShowNotification {
        message: String,
        age: String,
        worktree: String,
    },
    /// Switch to the worktree at this path (a notification's `worktree_path`).
    /// Only reaches an *open* tab; the "Needs you" list uses [`Self::ActivateTarget`]
    /// instead so a dormant-workspace worktree opens rather than erroring.
    FocusWorktree(String),
    /// Activate a resolved sidebar row target (live tab or dormant-workspace
    /// switch) — the "Needs you" Enter action. Intercepted by the loop's Act arm
    /// (it owns the workspace-pool / drawer locals `CiActionCtx` lacks), the same
    /// machinery `Alt a` (jump-attention) uses.
    ActivateTarget(crate::sidebar::RowTarget),
    /// Acknowledge (quiet) one worktree's live "Needs you" signal, carrying the
    /// exact `(reason, since, episode)` showing so the ack only covers that
    /// episode — the `episode` is what identifies a cache-derived signal (a CI
    /// run, a PR head commit), which has no honest `since` of its own.
    /// Fired by `x`; keeps the overlay open (the row is removed in place).
    AckAttention {
        path: String,
        reason: thegn_core::attention::AttentionReason,
        since: Option<i64>,
        episode: thegn_core::attention::Episode,
    },
    /// Acknowledge every current needs-you worktree (the "Needs you" mark-all).
    AckAllAttention,
    /// Mark a single notification read (dismiss from the inbox + badge), off the
    /// loop, then refresh. Keeps the overlay open: the loop removes the row in
    /// place so the dismissal is visible where it was asked for.
    DismissNotification { id: i64 },
    /// Dismiss a whole group (or every stale item): mark each inbox id read,
    /// ack each needs-you target, and drop the leaves keyed `keys` from the
    /// grouped overlay in place. Keeps the overlay open.
    DismissBatch {
        ids: Vec<i64>,
        acks: Vec<notif_tree::AckTarget>,
        keys: Vec<String>,
    },
    /// Open the raw thegn.log in a pager pane (fuller scrollback than the tail).
    OpenLogPager,
    /// Copy a single log line's raw text to the system clipboard.
    CopyLine(String),
    /// Open the right panel to Work ▸ Merge queue (the MQ badge's `m` key —
    /// intercepted by the loop, which owns the panel state).
    OpenMergeQueueSection,
    /// Expand this popup into the full system monitor at `tab`. Fired by `↵`
    /// (or `M`) on a stat popup that has a matching tab. `filter` pre-fills
    /// the Processes filter (a popup row jumping to its processes).
    OpenMonitor {
        tab: crate::monitor::MonitorTab,
        filter: Option<String>,
    },
    /// A merge-queue action fired on a row of the unified surface's Merge-queue
    /// section, keyed by the row's explicit worktree `path` (not the panel
    /// cursor). Intercepted by the loop's Act arm — the fold/drive locals live
    /// there, not in `CiActionCtx` — and dispatched to
    /// `crate::handlers::merge_queue::sidebar_action`.
    MergeQueueAction {
        path: String,
        action: crate::handlers::merge_queue::SidebarMq,
    },
    /// Stop (`stop: true`) or destroy a provider VM bound to `worktree` — the
    /// fleet popup's `s`/`d`. The loop asks for confirmation, then runs
    /// `thegn env down [--stop] <worktree>` in a visible tab (never `--force`).
    /// `label` names the VM in the confirm title.
    FleetDown {
        worktree: String,
        label: String,
        stop: bool,
    },
}

impl DetailAction {
    /// True for actions that mutate the overlay *in place* and must NOT close it
    /// when they fire (the CI in-place drill/trigger, the per-row `x` dismiss/quiet).
    /// Every other action closes the overlay. Read by the loop's Act dispatch.
    pub fn keeps_overlay(&self) -> bool {
        matches!(
            self,
            DetailAction::DrillCiRun { .. }
                | DetailAction::CiTrigger { .. }
                | DetailAction::AckAttention { .. }
                | DetailAction::DismissNotification { .. }
                | DetailAction::DismissBatch { .. }
                | DetailAction::FetchCalendar { .. }
        )
    }
}

/// The CI-badge modal's in-place run drill lives in a child module (it reaches
/// `DetailOverlay`'s private fields); re-exported so callers keep using
/// `crate::detail::{apply_ci_detail, CiDetailPayload}`.
mod ci_drill;
pub(crate) use ci_drill::overlay_for_run;
pub use ci_drill::{CiDetailPayload, apply_ci_detail};
/// The date/clock widgets' month-calendar + world-clock popup. Same
/// child-module arrangement as `ci_drill` — it reaches `DetailOverlay`'s
/// private fields, and lives outside `detail.rs` to keep it under the cap.
pub(crate) mod calendar;
/// The unified notifications overlay's grouping model (fold by kind/source).
pub(crate) mod notif_tree;
pub use calendar::{CalendarPayload, apply_calendar, retick_open};
/// The `cpu`/`mem` popups' workspace → worktree → pane attribution tree.
pub(crate) mod cpu_attrib;
/// The masthead `fleet` widget's provider-VM cost popup.
pub(crate) mod fleet;
pub(crate) mod info;
pub(crate) mod placement;
pub(crate) mod usage_dash;
use ci_drill::{ci_fmt_secs, ci_glyph_marker, ci_state_word};
pub use usage_dash::{TokenRollupView, apply_usage, history_key, usage_loading, usage_overlay};
pub(crate) mod status_modal;
pub use status_modal::DaemonSessions;

/// One scrollable list row: a colored marker glyph, the body text, and an
/// optional dim right-aligned note (relative time, count, …). Rows may carry an
/// `enter` action (fired by Enter/Return) and extra char-keyed `actions`; a list
/// with any actionable row becomes navigable (a selection cursor, not just
/// scroll).
#[derive(Clone)]
pub struct DetailRow {
    pub marker: Tok,
    pub glyph: String,
    pub text: String,
    pub note: Option<String>,
    pub enter: Option<DetailAction>,
    pub actions: Vec<(char, DetailAction)>,
    /// A non-selectable dim group-heading row (used to split one list into
    /// labelled sections). The row cursor skips these; they carry no actions.
    pub header: bool,
}

impl DetailRow {
    /// A plain (non-actionable) row.
    pub fn new(marker: Tok, glyph: impl Into<String>, text: impl Into<String>) -> DetailRow {
        DetailRow {
            marker,
            glyph: glyph.into(),
            text: text.into(),
            note: None,
            enter: None,
            actions: Vec::new(),
            header: false,
        }
    }
    /// A dim, non-selectable group heading — a section label inside a list. The
    /// row cursor skips it and it fires no actions.
    pub fn header(label: impl Into<String>) -> DetailRow {
        DetailRow {
            header: true,
            ..DetailRow::new(Tok::Slot(S::Dim), "", label)
        }
    }
    pub fn note(mut self, note: impl Into<String>) -> DetailRow {
        self.note = Some(note.into());
        self
    }
    pub fn on_enter(mut self, action: DetailAction) -> DetailRow {
        self.enter = Some(action);
        self
    }
    pub fn action(mut self, key: char, action: DetailAction) -> DetailRow {
        self.actions.push((key, action));
        self
    }
}

/// A scrollable list (notifications, test failures, …).
pub struct ListDetail {
    pub rows: Vec<DetailRow>,
    pub empty_hint: String,
}

/// A static key/value block (one `key … value` row per pair).
pub struct KeyValDetail {
    pub pairs: Vec<(String, String, Tok)>,
}

/// A tokei-style aligned table: a dim header row, right-aligned numeric body
/// rows (scrollable), and a bold `Total` footer. Column 0 is left-aligned
/// (labels); every other column is right-aligned (counts). Non-actionable —
/// scroll only. Cells are pre-formatted strings; widths are computed by display
/// width at render time.
pub struct TableDetail {
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub total: Vec<String>,
}

/// A scrollable, filterable log viewer (the notification → log drilldown). Holds
/// a snapshot of parsed lines plus live view state (level gate, text filter,
/// tail-follow); the overlay's `sel`/`scroll` cursor indexes the *filtered* view.
pub struct LogDetail {
    pub lines: Vec<LogLine>,
    /// Level gate: `Some(lvl)` shows entries `<= lvl` (Error is most severe);
    /// `None` shows all levels.
    pub level: Option<LogLevel>,
    /// Case-insensitive substring filter over each line's raw text.
    pub filter: String,
    /// True while typing into the filter (keys edit the query, not navigate).
    pub filter_edit: bool,
    /// Keep the cursor pinned to the most-recent matching line on view changes.
    pub tail: bool,
}

impl LogDetail {
    /// Indices into `lines` that pass the level gate + text filter, oldest first.
    fn matches(&self) -> Vec<usize> {
        let needle = self.filter.to_lowercase();
        self.lines
            .iter()
            .enumerate()
            .filter(|(_, l)| {
                self.level.is_none_or(|lvl| l.level <= lvl)
                    && (needle.is_empty() || l.raw.to_lowercase().contains(&needle))
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn match_count(&self) -> usize {
        self.matches().len()
    }
}

/// A stack of heterogeneous blocks (timeline graph + breakdown table/keyval),
/// drawn top → bottom. The richer disk/mem/net/gpu/power popups are built from
/// these so a glance shows both trend and composition. Scrolls (by row) when the
/// stacked height exceeds the box.
pub struct SectionsDetail {
    pub sections: Vec<Section>,
    /// A row cursor over one of the tables, when the popup's rows are
    /// actionable. `None` keeps the popup scroll-only, exactly as before.
    pub cursor: Option<SectionsCursor>,
}

impl SectionsDetail {
    /// A scroll-only stack (no row cursor).
    pub fn plain(sections: Vec<Section>) -> SectionsDetail {
        SectionsDetail {
            sections,
            cursor: None,
        }
    }
}

/// A row cursor over `sections[table]` (a [`Section::Table`]): one
/// [`RowActs`] per body row of that table. The overlay's `sel` is the row
/// index; the table's own [`TableSection::sel`] mirrors it for painting.
pub struct SectionsCursor {
    pub table: usize,
    pub rows: Vec<RowActs>,
}

/// What one cursor row does: `enter` on Enter, each `(char, action)` on that
/// key. `id` is the row's identity (a fleet VM's `provider/id`, a cpu row's
/// path or pid) so a rebuild keeps the cursor on the same row.
pub struct RowActs {
    pub id: String,
    pub enter: Option<DetailAction>,
    pub keys: Vec<(char, DetailAction)>,
}

// The block vocabulary now lives in `crate::sections`, shared with the
// system-monitor modal. Re-exported here so the `detail/` submodules and every
// existing `crate::detail::Section` path keep working unchanged.
pub(crate) use crate::sections::{
    Cell, GraphSection, Section, TableSection, draw_graph_block, panel, spacer,
};

/// What a detail overlay shows.
pub enum DetailContent {
    Graph(GraphDetail),
    List(ListDetail),
    KeyVal(KeyValDetail),
    Table(TableDetail),
    Log(LogDetail),
    Sections(SectionsDetail),
    /// The month calendar + world clocks. Unlike the other variants this holds
    /// live navigation state, so its sections are rebuilt each frame from the
    /// cursor rather than snapshotted once.
    Calendar(Box<calendar::CalendarDetail>),
}

/// Where the box sits relative to the originating bar item.
#[derive(Debug, Clone, Copy)]
enum Placement {
    Center,
    NearBelow(Rect),
    NearAbove(Rect),
}

impl Placement {
    /// Pick a near-the-item placement: drop below an item in the screen's top
    /// half, float above one in the bottom half (so masthead items open
    /// downward, statusbar items upward), each clamped on-screen.
    fn near(anchor: Rect, screen: Rect) -> Placement {
        if anchor.y < screen.y + screen.rows / 2 {
            Placement::NearBelow(anchor)
        } else {
            Placement::NearAbove(anchor)
        }
    }

    /// Resolve to a layer [`Anchor`] for a `spec` on `screen`.
    fn anchor(self, spec: &LayerSpec, screen: Rect) -> Anchor {
        match self {
            Placement::Center => Anchor::Center,
            Placement::NearBelow(r) => {
                let (bw, bh) = layer::box_dims(spec, screen);
                let (x, y) = layer::clamp_origin(r.x, r.y + r.rows, bw, bh, screen);
                Anchor::At { x, y }
            }
            Placement::NearAbove(r) => {
                let (bw, bh) = layer::box_dims(spec, screen);
                let want_y = r.y.saturating_sub(bh);
                let (x, y) = layer::clamp_origin(r.x, want_y, bw, bh, screen);
                Anchor::At { x, y }
            }
        }
    }
}

/// The summoned bar-item detail overlay.
pub struct DetailOverlay {
    title: String,
    pub(crate) content: DetailContent,
    cols: usize,
    rows: usize,
    placement: Placement,
    /// List scroll offset (rows scrolled off the top); ignored by Graph/KeyVal.
    scroll: usize,
    /// Selected row (row-cursor), only meaningful for an actionable list.
    sel: usize,
    /// A dim key-hint footer line for actionable lists (drawn on the last row).
    hint: Option<String>,
    /// While a CI-run drill's async fetch is in flight, the run id and bound
    /// worktree; [`apply_ci_detail`] requires both to match. `None` outside a
    /// CI drill.
    pending_ci: Option<ci_drill::CiPending>,
    /// The monitor tab this popup expands into, when it has one. `↵`/`M` then
    /// hand off to the full modal instead of merely closing.
    monitor_tab: Option<crate::monitor::MonitorTab>,
    /// A drilled run and its worktree that were still in flight at the last
    /// fill — the loop re-polls that origin on the CI tick. `None` outside a CI
    /// drill / once terminal.
    live_ci: Option<ci_drill::LiveCi>,
    /// A human-authorized CI autofix action, populated only after a bounded
    /// redacted log entry has landed in the in-place CI drill.
    ci_autofix: Option<CiAutofixAvailability>,
    /// The grouped/foldable model when this is the unified notifications list.
    notif: Option<notif_tree::NotifTree>,
    /// The Info popup's per-open ticket: a worker's report lands only on the
    /// popup it was spawned for, so a stale report for an earlier open with the
    /// same title cannot replace a fresh one. `None` outside the Info popup.
    info_ticket: Option<u64>,

    /// The `(cols, rows)` content cap for the latest screen size observed by
    /// `fit_to_screen` or key handling, kept so an in-place drill stays within
    /// what the layer will draw. `None` until the overlay has been fitted.
    screen_cap: Option<(usize, usize)>,

    /// The tallest content height the layer can draw on the last screen this
    /// overlay was sized or painted against (`screen.rows - 3`, mirroring
    /// `layer::box_dims`). Popups whose content height changes after open —
    /// the calendar and the CI drill — clamp `rows` to it, so `rows` never
    /// exceeds what is actually drawn. `usize::MAX` until a screen is known.
    max_rows: usize,
    /// Repository identity attached to the project/worktree Info popup.
    info_repo: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CiAutofixAvailability {
    Available(DetailAction),
    Refused(DetailRefusal),
}

/// What a key delivered to the detail overlay meant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetailOutcome {
    Pending,
    Close,
    /// The overlay fired a row action; the loop executes it and closes.
    Act(DetailAction),
    /// An action was refused because the displayed evidence was incomplete.
    Refused(DetailRefusal),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailRefusal {
    IncompleteCiJobList,
}

impl DetailRefusal {
    pub fn notice(self) -> &'static str {
        match self {
            Self::IncompleteCiJobList => {
                "CI autofix refused: the job list is incomplete; refresh the run before authorizing a fix"
            }
        }
    }
}

impl DetailOverlay {
    /// Attach the repository path used by the Info screen's config explanation
    /// shortcut.
    pub(crate) fn with_info_repo(mut self, repo: String) -> Self {
        self.info_repo = Some(repo);
        self
    }
    /// The overlay's title bar text — lets the loop recognise an already-open
    /// surface (e.g. to toggle the unified notifications overlay shut).
    pub fn title(&self) -> &str {
        &self.title
    }

    /// The monitor tab this popup expands into (`↵`/`M`), when it has one — the
    /// loop reads it to offer the same expansion to a second CLICK on the chip
    /// the popup came from.
    pub fn monitor_tab(&self) -> Option<crate::monitor::MonitorTab> {
        self.monitor_tab
    }

    /// Total scrollable rows (list rows, table body rows, or filtered log lines;
    /// 0 otherwise), for scroll clamping.
    fn content_len(&self) -> usize {
        match &self.content {
            DetailContent::List(l) => l.rows.len(),
            DetailContent::Table(t) => t.rows.len(),
            DetailContent::Log(lg) => lg.match_count(),
            _ => 0,
        }
    }

    /// Record the screen this overlay is drawn on, and re-fit any popup whose
    /// box height tracks its content (the calendar) to it.
    ///
    /// The loop calls this every frame before [`DetailOverlay::render`], so a
    /// terminal resize re-clamps the box too.
    pub fn note_screen(&mut self, screen: Rect) {
        let max_rows = screen.rows.saturating_sub(3).max(1);
        if self.max_rows == max_rows {
            return;
        }
        self.max_rows = max_rows;
        self.refit_calendar();
        self.refit_ci_drill();
    }

    /// Re-derive a calendar popup's box height from its current content.
    ///
    /// The calendar's content height moves after open — the agenda grows with
    /// the selected day's events and the grid with the month's week count —
    /// and the calendar never scrolls (every key and wheel notch navigates),
    /// so a height frozen at open clips the weather and clock blocks off the
    /// bottom, or leaves blank rows. No-op for any other content.
    fn refit_calendar(&mut self) {
        if let DetailContent::Calendar(c) = &self.content {
            self.rows = calendar::content_height(&c.st).min(self.max_rows).max(1);
        }
    }

    /// Re-derive a CI drill's box height from its content and the last screen.
    /// CI detail can arrive before the first paint, and its log tail can be
    /// taller than a later resized viewport. Keep the scroll offset within the
    /// rows the layer can actually draw.
    fn refit_ci_drill(&mut self) {
        if !self.title.starts_with("CI ") {
            return;
        }
        // A drill scrolled to its last row stays there when the box changes
        // height; any other offset is only clamped.
        let at_end = self.scroll > 0 && self.scroll >= self.scroll_max();
        self.rows = self.content_rows().clamp(3, 22).min(self.max_rows).max(1);
        self.scroll = if at_end {
            self.scroll_max()
        } else {
            self.scroll.min(self.scroll_max())
        };
    }

    /// Total stacked row height of a Sections popup (0 otherwise).
    fn content_rows(&self) -> usize {
        match &self.content {
            DetailContent::Sections(d) => d.sections.iter().map(Section::height).sum(),
            DetailContent::Calendar(c) => calendar::content_height(&c.st),
            _ => 0,
        }
    }

    /// Largest valid scroll offset: a list/table/log scrolls to its last row; a
    /// Sections popup scrolls until its final row is visible (only when it
    /// overflows the box).
    fn scroll_max(&self) -> usize {
        match &self.content {
            DetailContent::Sections(_) => self.content_rows().saturating_sub(self.rows),
            _ => self.content_len().saturating_sub(1),
        }
    }

    /// A list is actionable (row-cursor, not just scroll) when any row carries an
    /// `enter` or char-keyed action. Non-actionable lists keep pure scroll.
    fn actionable(&self) -> bool {
        match &self.content {
            DetailContent::List(l) => l
                .rows
                .iter()
                .any(|r| r.enter.is_some() || !r.actions.is_empty()),
            DetailContent::Sections(d) => d.cursor.as_ref().is_some_and(|c| !c.rows.is_empty()),
            _ => false,
        }
    }

    /// The Sections cursor, when this is a Sections popup carrying one.
    fn sections_cursor(&self) -> Option<&SectionsCursor> {
        match &self.content {
            DetailContent::Sections(d) => d.cursor.as_ref(),
            _ => None,
        }
    }

    /// Row indices the cursor may land on — every list row except dim group
    /// [`DetailRow::header`]s, or every row of a Sections cursor table. Empty
    /// otherwise.
    fn selectable_indices(&self) -> Vec<usize> {
        match &self.content {
            DetailContent::List(l) => l
                .rows
                .iter()
                .enumerate()
                .filter(|(_, r)| !r.header)
                .map(|(i, _)| i)
                .collect(),
            DetailContent::Sections(d) => d
                .cursor
                .as_ref()
                .map_or_else(Vec::new, |c| (0..c.rows.len()).collect()),
            _ => Vec::new(),
        }
    }

    /// Mirror `sel` into the cursor table's [`TableSection::sel`] (which paints
    /// the cursor row), clamping `sel` to the table first.
    fn sync_sections_sel(&mut self) {
        let DetailContent::Sections(d) = &mut self.content else {
            return;
        };
        let Some(c) = &d.cursor else {
            return;
        };
        self.sel = self.sel.min(c.rows.len().saturating_sub(1));
        let sel = (!c.rows.is_empty()).then_some(self.sel);
        if let Some(Section::Table(t) | Section::FixedTable { table: t, .. }) =
            d.sections.get_mut(c.table)
        {
            t.sel = sel;
        }
    }

    /// The stacked row offset of the Sections cursor row (the heights of every
    /// section above the table, its header row, then `sel`).
    fn sections_sel_offset(&self) -> Option<usize> {
        let DetailContent::Sections(d) = &self.content else {
            return None;
        };
        let c = d.cursor.as_ref()?;
        let above: usize = d.sections.iter().take(c.table).map(Section::height).sum();
        let header = match d.sections.get(c.table) {
            Some(Section::Table(t) | Section::FixedTable { table: t, .. }) => {
                usize::from(!t.header.is_empty())
            }
            _ => 0,
        };
        Some(above + header + self.sel)
    }

    /// Whether the Sections cursor row lies inside the painted window. A wheel
    /// or trailing-section scroll can park the stack past the table; row
    /// actions must not fire on a row nobody can see.
    fn sections_sel_visible(&self) -> bool {
        self.sections_sel_offset()
            .is_none_or(|off| off >= self.scroll && off < self.scroll + self.rows.max(1))
    }

    /// Replace a Sections popup's content, keeping the cursor on the row with
    /// the same [`RowActs::id`] (or clamping it when that row is gone), then
    /// keep the scroll inside range and the cursor row in view. The caller
    /// sets `rows` first.
    pub(crate) fn set_sections(&mut self, detail: SectionsDetail) {
        let old_id = self
            .sections_cursor()
            .and_then(|c| c.rows.get(self.sel))
            .map(|r| r.id.clone());
        if let (Some(id), Some(c)) = (old_id, detail.cursor.as_ref())
            && let Some(i) = c.rows.iter().position(|r| r.id == id)
        {
            self.sel = i;
        }
        if detail.cursor.is_none() {
            self.sel = 0;
        }
        self.content = DetailContent::Sections(detail);
        self.sync_sections_sel();
        self.scroll = self.scroll.min(self.scroll_max());
        self.scroll_to_sel();
    }

    /// Move the row cursor by `delta` *selectable* rows (skipping headers),
    /// clamped to the selectable range, then keep it in the scroll window.
    fn move_sel(&mut self, delta: i32) {
        let idx = self.selectable_indices();
        if idx.is_empty() {
            return;
        }
        let cur = idx.iter().position(|&i| i == self.sel).unwrap_or(0) as i32;
        let next = (cur + delta).clamp(0, idx.len() as i32 - 1) as usize;
        let parked = idx[next] == self.sel;
        self.sel = idx[next];
        self.sync_sections_sel();
        // A Sections cursor already on its last row keeps scrolling the stack
        // down, so sections below the cursor table (fleet totals, key hints)
        // stay reachable. Moving up brings the cursor row back into view.
        if parked && delta > 0 && self.sections_cursor().is_some() {
            self.scroll = (self.scroll + delta.unsigned_abs() as usize).min(self.scroll_max());
            return;
        }
        self.scroll_to_sel();
    }

    /// Visible body rows for a list (one row is reserved for the hint footer
    /// when present; the log viewer always reserves its footer row).
    fn visible_rows(&self) -> usize {
        let reserve = self.hint.is_some() || matches!(self.content, DetailContent::Log(_));
        self.rows.saturating_sub(reserve as usize)
    }

    /// Keep the selected row inside the scroll window.
    fn scroll_to_sel(&mut self) {
        // A Sections cursor scrolls the whole stack: follow the cursor row's
        // stacked offset, never past the overflow.
        if let Some(row) = self.sections_sel_offset() {
            let vis = self.rows.max(1);
            if row < self.scroll {
                self.scroll = row;
            } else if row >= self.scroll + vis {
                self.scroll = row + 1 - vis;
            }
            self.scroll = self.scroll.min(self.scroll_max());
            return;
        }
        if matches!(self.content, DetailContent::Sections(_)) {
            return;
        }
        let vis = self.visible_rows().max(1);
        if self.sel < self.scroll {
            self.scroll = self.sel;
        } else if self.sel >= self.scroll + vis {
            self.scroll = self.sel + 1 - vis;
        }
    }

    /// The action bound to `key` on the selected row (if any).
    fn action_for(&self, key: char) -> Option<DetailAction> {
        if let Some(c) = self.sections_cursor() {
            if !self.sections_sel_visible() {
                return None;
            }
            return c.rows.get(self.sel).and_then(|r| {
                r.keys
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, a)| a.clone())
            });
        }
        let DetailContent::List(l) = &self.content else {
            return None;
        };
        l.rows.get(self.sel).and_then(|r| {
            r.actions
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, a)| a.clone())
        })
    }

    /// Esc / q / Ctrl-C / Ctrl-G close. A non-actionable list scrolls with
    /// j/k/arrows/PageUp/Down and closes on Enter. An actionable list moves a
    /// row cursor with j/k, fires the selected row's `enter` action on Enter,
    /// and its char-keyed actions on the bound key (all as `Act`).
    #[cfg(test)]
    pub fn handle_key(&mut self, key: &KeyCode, mods: Modifiers) -> DetailOutcome {
        self.handle_key_with_viewport(key, mods, None)
    }

    /// Handle a key using the content height the layer actually paints.
    pub(crate) fn handle_key_on_screen(
        &mut self,
        key: &KeyCode,
        mods: Modifiers,
        screen: Rect,
    ) -> DetailOutcome {
        // Refresh the drill cap from the live screen (a resize since the last
        // paint must not keep the old bound), then page by the painted height.
        if self.screen_cap.is_some() {
            self.screen_cap = Some((screen.cols.saturating_sub(6), screen.rows.saturating_sub(3)));
        }
        // An absent layer (screen too small) paints nothing: a calendar then
        // has a zero-row viewport, never an unbounded one.
        let viewport = self.inner_rect(screen).map(|r| r.rows);
        let viewport = if matches!(self.content, DetailContent::Calendar(_)) {
            Some(viewport.unwrap_or(0))
        } else {
            viewport
        };
        self.handle_key_with_viewport(key, mods, viewport)
    }

    fn handle_key_with_viewport(
        &mut self,
        key: &KeyCode,
        mods: Modifiers,
        viewport_rows: Option<usize>,
    ) -> DetailOutcome {
        // The log viewer owns every key (it has a text-filter edit sub-mode where
        // Esc/letters must not close/navigate), so it dispatches before the shared
        // guards below.
        if matches!(self.content, DetailContent::Log(_)) {
            return self.handle_log_key(key, mods);
        }
        // The calendar owns every key too: `h`/`j`/`k`/`l`, `[`/`]`, `g`/`G` and
        // `t` all mean navigation here, and the shared guards below would
        // otherwise read them as scroll or close.
        if let DetailContent::Calendar(c) = &mut self.content {
            let out = calendar::keys::handle_calendar_key_with_viewport(
                &mut c.st,
                key,
                mods,
                viewport_rows,
            );
            self.refit_calendar();
            return out;
        }
        if key == &KeyCode::Char('f')
            && !mods.intersects(Modifiers::CTRL | Modifiers::ALT | Modifiers::SUPER)
        {
            match self.ci_autofix.clone() {
                Some(CiAutofixAvailability::Refused(refusal)) => {
                    return DetailOutcome::Refused(refusal);
                }
                Some(CiAutofixAvailability::Available(action)) => {
                    return DetailOutcome::Act(action);
                }
                None => {}
            }
        }
        if mods.contains(Modifiers::CTRL) {
            return match key {
                KeyCode::Char('c' | 'C' | 'g' | 'G') => DetailOutcome::Close,
                _ => DetailOutcome::Pending,
            };
        }
        if mods.intersects(Modifiers::ALT | Modifiers::SUPER) {
            return DetailOutcome::Pending;
        }
        if let Some(out) = self.notif_key(key) {
            return out;
        }
        if crate::input::is_escape_key(key) {
            return DetailOutcome::Close;
        }
        if key == &KeyCode::Char('c')
            && !mods.intersects(Modifiers::CTRL | Modifiers::ALT | Modifiers::SUPER)
            && let Some(repo) = self.info_repo.clone()
        {
            return DetailOutcome::Act(DetailAction::ExplainConfig { repo });
        }
        let actionable = self.actionable();
        // Row-cursor max for actionable lists; scroll-offset max otherwise
        // (a plain list/table/log clamps to its last row, a Sections popup to
        // its overflow).
        let max = if actionable {
            self.content_len().saturating_sub(1)
        } else {
            self.scroll_max()
        };
        match key {
            KeyCode::Char('q') => DetailOutcome::Close,
            KeyCode::Enter => {
                if actionable {
                    match self.selected_enter() {
                        // ShowLog drills in place: swap this overlay's content for
                        // the log viewer (no loop round-trip), keeping the snapshot.
                        Some(DetailAction::ShowLog(lines)) => {
                            self.enter_log_view(lines);
                            DetailOutcome::Pending
                        }
                        Some(DetailAction::ShowNotification {
                            message,
                            age,
                            worktree,
                        }) => {
                            self.enter_notification_view(&message, &age, &worktree);
                            DetailOutcome::Pending
                        }
                        // DrillCiRun swaps to the run's header in place *and* asks
                        // the loop to kick the off-loop jobs/steps/log fetch. It's
                        // the one action that keeps the overlay open (Act, not
                        // Pending — the loop needs to spawn the fetch).
                        Some(DetailAction::DrillCiRun { run }) => {
                            self.enter_ci_view(&run);
                            DetailOutcome::Act(DetailAction::DrillCiRun { run })
                        }
                        Some(a) => DetailOutcome::Act(a),
                        // The cursor row is scrolled out of view: Enter acts
                        // on nothing rather than closing the popup.
                        None if self.sections_cursor().is_some()
                            && !self.sections_sel_visible() =>
                        {
                            DetailOutcome::Pending
                        }
                        // A Sections cursor row with no Enter action falls
                        // through to the popup's plain Enter (expand into the
                        // monitor, or close).
                        None if self.sections_cursor().is_some() => match self.monitor_tab {
                            Some(tab) => {
                                DetailOutcome::Act(DetailAction::OpenMonitor { tab, filter: None })
                            }
                            None => DetailOutcome::Close,
                        },
                        None => DetailOutcome::Pending,
                    }
                } else if let Some(tab) = self.monitor_tab {
                    DetailOutcome::Act(DetailAction::OpenMonitor { tab, filter: None })
                } else {
                    DetailOutcome::Close
                }
            }
            // `M` expands into the monitor from anywhere, including an
            // actionable list where `↵` already means something.
            KeyCode::Char('M') if self.monitor_tab.is_some() => {
                DetailOutcome::Act(DetailAction::OpenMonitor {
                    tab: self.monitor_tab.expect("guarded above"),
                    filter: None,
                })
            }
            KeyCode::DownArrow | KeyCode::Char('j') => {
                if actionable {
                    self.move_sel(1);
                    DetailOutcome::Pending
                } else {
                    self.scroll = (self.scroll + 1).min(max);
                    DetailOutcome::Pending
                }
            }
            KeyCode::UpArrow | KeyCode::Char('k') => {
                if actionable {
                    self.move_sel(-1);
                    DetailOutcome::Pending
                } else {
                    self.scroll = self.scroll.saturating_sub(1);
                    DetailOutcome::Pending
                }
            }
            KeyCode::PageDown => {
                if actionable {
                    self.move_sel(8);
                    DetailOutcome::Pending
                } else {
                    self.scroll = (self.scroll + 8).min(max);
                    DetailOutcome::Pending
                }
            }
            KeyCode::PageUp => {
                if actionable {
                    self.move_sel(-8);
                    DetailOutcome::Pending
                } else {
                    self.scroll = self.scroll.saturating_sub(8);
                    DetailOutcome::Pending
                }
            }
            KeyCode::Char(c) if actionable => match self.action_for(*c) {
                Some(a) => DetailOutcome::Act(a),
                None => DetailOutcome::Pending,
            },
            _ => DetailOutcome::Pending,
        }
    }

    /// The Enter action for the selected row (if any).
    fn selected_enter(&self) -> Option<DetailAction> {
        if let Some(c) = self.sections_cursor() {
            if !self.sections_sel_visible() {
                return None;
            }
            return c.rows.get(self.sel).and_then(|r| r.enter.clone());
        }
        let DetailContent::List(l) = &self.content else {
            return None;
        };
        l.rows.get(self.sel).and_then(|r| r.enter.clone())
    }

    /// Remove the selected row *in place* — the per-row `x` (dismiss a
    /// notification / quiet a needs-you worktree) must be visible where it was
    /// pressed, not after a close-and-reopen. A group header left with no rows
    /// under it goes too; the cursor lands on the next selectable row (or the
    /// previous one at the end). Navigation never acks: a row only leaves the
    /// list when the user explicitly asks.
    pub fn remove_selected(&mut self) {
        if self.notif_remove_selected() {
            return;
        }
        let DetailContent::List(l) = &mut self.content else {
            return;
        };
        if self.sel >= l.rows.len() || l.rows[self.sel].header {
            return;
        }
        l.rows.remove(self.sel);
        // Orphaned header: the row above is a header and the row now at `sel`
        // is a header (or the end of the list).
        if self.sel > 0
            && l.rows[self.sel - 1].header
            && l.rows.get(self.sel).is_none_or(|r| r.header)
        {
            l.rows.remove(self.sel - 1);
            self.sel -= 1;
        }
        let idx = self.selectable_indices();
        self.sel = idx
            .iter()
            .copied()
            .find(|&i| i >= self.sel)
            .or_else(|| idx.last().copied())
            .unwrap_or(0);
        self.scroll = self.scroll.min(self.scroll_max());
        self.scroll_to_sel();
    }

    /// Key handling for the log viewer (`DetailContent::Log`). `l` cycles the
    /// level gate, `/` toggles a text-filter edit sub-mode, `a` re-pins to the
    /// tail, `y`/Enter copies the selected line, `F` expands into the side Logs
    /// panel; j/k/arrows/PageUp/Down move the cursor. Esc/q/Ctrl-C close.
    fn handle_log_key(&mut self, key: &KeyCode, mods: Modifiers) -> DetailOutcome {
        // Filter-edit sub-mode: keys build the query rather than navigate.
        if matches!(&self.content, DetailContent::Log(l) if l.filter_edit) {
            match key {
                KeyCode::Enter | KeyCode::Escape => {
                    if let DetailContent::Log(l) = &mut self.content {
                        l.filter_edit = false;
                    }
                }
                KeyCode::Backspace => {
                    if let DetailContent::Log(l) = &mut self.content {
                        l.filter.pop();
                    }
                    self.log_reclamp();
                }
                KeyCode::Char(c)
                    if !mods.intersects(Modifiers::CTRL | Modifiers::ALT | Modifiers::SUPER) =>
                {
                    if let DetailContent::Log(l) = &mut self.content {
                        l.filter.push(*c);
                    }
                    self.log_reclamp();
                }
                _ => {}
            }
            return DetailOutcome::Pending;
        }
        if mods.contains(Modifiers::CTRL) {
            return match key {
                KeyCode::Char('c' | 'C' | 'g' | 'G') => DetailOutcome::Close,
                _ => DetailOutcome::Pending,
            };
        }
        if mods.intersects(Modifiers::ALT | Modifiers::SUPER) {
            return DetailOutcome::Pending;
        }
        if crate::input::is_escape_key(key) {
            return DetailOutcome::Close;
        }
        let max = self.content_len().saturating_sub(1);
        match key {
            KeyCode::Char('q') => DetailOutcome::Close,
            KeyCode::Char('l') => {
                self.log_cycle_level();
                DetailOutcome::Pending
            }
            KeyCode::Char('/') => {
                if let DetailContent::Log(l) = &mut self.content {
                    l.filter_edit = true;
                }
                DetailOutcome::Pending
            }
            KeyCode::Char('a') => {
                if let DetailContent::Log(l) = &mut self.content {
                    l.tail = true;
                }
                self.log_reclamp();
                DetailOutcome::Pending
            }
            KeyCode::Char('F') => DetailOutcome::Act(DetailAction::OpenLogPager),
            KeyCode::Char('y' | 'Y') | KeyCode::Enter => match self.log_selected_raw() {
                Some(raw) => DetailOutcome::Act(DetailAction::CopyLine(raw)),
                None => DetailOutcome::Pending,
            },
            KeyCode::DownArrow | KeyCode::Char('j') => {
                self.sel = (self.sel + 1).min(max);
                self.log_untail();
                self.scroll_to_sel();
                DetailOutcome::Pending
            }
            KeyCode::UpArrow | KeyCode::Char('k') => {
                self.sel = self.sel.saturating_sub(1);
                self.log_untail();
                self.scroll_to_sel();
                DetailOutcome::Pending
            }
            KeyCode::PageDown => {
                self.sel = (self.sel + 8).min(max);
                self.log_untail();
                self.scroll_to_sel();
                DetailOutcome::Pending
            }
            KeyCode::PageUp => {
                self.sel = self.sel.saturating_sub(8);
                self.log_untail();
                self.scroll_to_sel();
                DetailOutcome::Pending
            }
            _ => DetailOutcome::Pending,
        }
    }

    /// A manual move breaks tail-follow (the cursor stops sticking to the end).
    fn log_untail(&mut self) {
        if let DetailContent::Log(l) = &mut self.content {
            l.tail = false;
        }
    }

    /// Cycle the level gate (Error→Warn→…→Trace→all→Error), retitle, and reclamp.
    fn log_cycle_level(&mut self) {
        let next = match &self.content {
            DetailContent::Log(l) => match l.level {
                Some(lvl) => lvl.next_cycle(),
                None => Some(LogLevel::Error),
            },
            _ => return,
        };
        if let DetailContent::Log(l) = &mut self.content {
            l.level = next;
        }
        self.title = log_title(next);
        self.log_reclamp();
    }

    /// Keep the cursor valid after the filtered set changes; tail-follow pins it
    /// to the most-recent matching line.
    fn log_reclamp(&mut self) {
        let n = self.content_len();
        if n == 0 {
            self.sel = 0;
            self.scroll = 0;
            return;
        }
        let tail = matches!(&self.content, DetailContent::Log(l) if l.tail);
        self.sel = if tail { n - 1 } else { self.sel.min(n - 1) };
        self.scroll_to_sel();
    }

    /// The raw text of the line at the cursor (over the filtered view).
    fn log_selected_raw(&self) -> Option<String> {
        let DetailContent::Log(l) = &self.content else {
            return None;
        };
        let idx = *l.matches().get(self.sel)?;
        l.lines.get(idx).map(|ln| ln.raw.clone())
    }

    /// Re-clamp `cols`/`rows` to the latest screen cap, so key-driven scroll
    /// state (`scroll_max`/`scroll_to_sel`) reasons about the box actually drawn.
    /// No-op for an overlay never fitted.
    fn apply_screen_cap(&mut self) {
        if let Some((cols, rows)) = self.screen_cap {
            self.cols = self.cols.min(cols).max(1);
            self.rows = self.rows.min(rows).max(1);
        }
    }

    /// Swap this overlay's content in place for the log viewer over `lines`
    /// (the notification → log drilldown). Opens error-gated and pinned to the
    /// most-recent matching line; grows the box to the log size.
    fn enter_log_view(&mut self, lines: Vec<LogLine>) {
        let level = Some(LogLevel::Error);
        self.content = DetailContent::Log(LogDetail {
            lines,
            level,
            filter: String::new(),
            filter_edit: false,
            tail: true,
        });
        self.title = log_title(level);
        self.cols = 72;
        self.rows = 18;
        self.apply_screen_cap();
        self.hint = None;
        self.notif = None;
        self.scroll = 0;
        self.sel = self.content_len().saturating_sub(1);
        self.scroll_to_sel();
    }

    /// Swap this overlay's content in place for the notification's full text,
    /// word-wrapped over as many rows as it needs (scrollable). A worktree adds a
    /// final "jump to worktree" row carrying the old Enter behaviour.
    fn enter_notification_view(&mut self, message: &str, age: &str, worktree: &str) {
        const WIDTH: usize = 64;
        let mut rows: Vec<DetailRow> = wrap_full_text(message, WIDTH)
            .into_iter()
            .map(|line| DetailRow::new(Tok::Slot(S::Text), "", line))
            .collect();
        if rows.is_empty() {
            rows.push(DetailRow::new(Tok::Slot(S::Dim), "", "(empty)"));
        }
        rows.push(DetailRow::new(Tok::Slot(S::Dim), "", format!("{age} ago")));
        if !worktree.is_empty() {
            rows.push(
                DetailRow::new(Tok::Slot(S::Dim), "\u{2192}", "jump to worktree")
                    .on_enter(DetailAction::FocusWorktree(worktree.to_string())),
            );
        }
        let n = rows.len();
        self.content = DetailContent::List(ListDetail {
            rows,
            empty_hint: String::new(),
        });
        self.title = "Notification".into();
        self.cols = 72;
        self.rows = (n + 2).clamp(5, 22);
        self.apply_screen_cap();
        self.hint = None;
        self.notif = None;
        self.scroll = 0;
        self.sel = 0;
    }

    /// The outer box rect this overlay will draw, for outside-click
    /// hit-testing. Mirrors `render`'s spec geometry exactly (title/badge don't
    /// affect layout — only cols/rows/placement do).
    pub fn box_rect(&self, screen: Rect) -> Option<Rect> {
        let mut spec = LayerSpec {
            cols: self.cols,
            rows: self.rows,
            ..LayerSpec::default()
        };
        spec.anchor = self.placement.anchor(&spec, screen);
        layer::box_rect(&spec, screen)
    }

    /// Paint the overlay as a summoned layer over the composed frame.
    pub fn render(&self, surface: &mut Surface, screen: Rect) {
        let mut spec = LayerSpec {
            title: self.title.clone(),
            badge: Some(
                if self.monitor_tab.is_some() {
                    " ↵ more "
                } else {
                    " esc "
                }
                .into(),
            ),
            cols: self.cols,
            rows: self.rows,
            ..LayerSpec::default()
        };
        spec.anchor = self.placement.anchor(&spec, screen);
        let Some(inner) = layer::open_layer(surface, screen, &spec) else {
            return;
        };
        match &self.content {
            DetailContent::Graph(g) => render_graph(surface, inner, g),
            DetailContent::List(l) => {
                let sel = self.actionable().then_some(self.sel);
                render_list(surface, inner, l, self.scroll, sel, self.hint.as_deref());
            }
            DetailContent::KeyVal(kv) => render_keyval(surface, inner, kv),
            DetailContent::Table(t) => render_table(surface, inner, t, self.scroll),
            DetailContent::Log(lg) => render_log(surface, inner, lg, self.scroll, self.sel),
            DetailContent::Sections(d) => {
                crate::sections::render_stack(surface, inner, self.scroll, &d.sections)
            }
            DetailContent::Calendar(c) => {
                calendar::render::render_calendar(surface, inner, self.scroll, c)
            }
        }
    }

    /// The interior content rect this overlay paints into, for hit-testing a
    /// click against what was actually drawn. Recovered the same way `render`
    /// derives it — via `box_rect`, inset by the layer's border.
    pub fn inner_rect(&self, screen: Rect) -> Option<Rect> {
        let b = self.box_rect(screen)?;
        Some(Rect {
            x: b.x + 2,
            y: b.y + 1,
            cols: b.cols.saturating_sub(4),
            rows: b.rows.saturating_sub(2),
        })
    }

    /// Handle a left-press at an absolute screen cell inside this overlay.
    ///
    /// Only the calendar acts on clicks today; every other content shape is
    /// keyboard-driven and treats an inside click as a no-op, exactly as before.
    pub fn handle_click(&mut self, x: usize, y: usize, screen: Rect) -> DetailOutcome {
        let Some(inner) = self.inner_rect(screen) else {
            return DetailOutcome::Pending;
        };
        let scroll = self.scroll;
        let out = match &mut self.content {
            DetailContent::Calendar(c) => match calendar::hit(inner, scroll, &c.st, x, y) {
                Some(h) => calendar::keys::handle_calendar_click(&mut c.st, h),
                None => DetailOutcome::Pending,
            },
            DetailContent::Sections(detail) => {
                let Some(cursor) = detail.cursor.as_ref() else {
                    return DetailOutcome::Pending;
                };
                if x < inner.x
                    || x >= inner.x + inner.cols
                    || y < inner.y
                    || y >= inner.y + inner.rows
                {
                    return DetailOutcome::Pending;
                }
                let table_top = detail
                    .sections
                    .iter()
                    .take(cursor.table)
                    .map(Section::height)
                    .sum::<usize>();
                let has_header = matches!(
                    detail.sections.get(cursor.table),
                    Some(Section::Table(t) | Section::FixedTable { table: t, .. }) if !t.header.is_empty()
                );
                let content_row = y - inner.y + scroll;
                let Some(row) = content_row
                    .checked_sub(table_top + usize::from(has_header))
                    .and_then(|index| cursor.rows.get(index))
                else {
                    return DetailOutcome::Pending;
                };
                match row.enter.as_ref() {
                    Some(action @ DetailAction::FocusWorktree(_)) => {
                        DetailOutcome::Act(action.clone())
                    }
                    _ => DetailOutcome::Pending,
                }
            }
            _ => DetailOutcome::Pending,
        };
        self.note_screen(screen);
        // A click can page the calendar or pick a day with a different agenda,
        // exactly like a key or wheel notch; `note_screen` only refits when the
        // screen height changed, so refit for the new content here too.
        self.refit_calendar();
        out
    }

    /// Handle a wheel notch: the calendar pages months, everything else scrolls.
    pub fn handle_wheel(&mut self, delta: i32, screen: Rect) -> DetailOutcome {
        if let DetailContent::Calendar(c) = &mut self.content {
            let out = calendar::keys::handle_calendar_wheel(&mut c.st, delta);
            self.refit_calendar();
            return out;
        }
        let inner_rows = self.inner_rect(screen).map_or(self.rows, |r| r.rows);
        let visible_rows = match &self.content {
            DetailContent::List(_) => inner_rows.saturating_sub(self.hint.is_some() as usize),
            DetailContent::Log(_) => inner_rows.saturating_sub(1),
            _ => inner_rows,
        };
        let max = if matches!(self.content, DetailContent::List(_) | DetailContent::Log(_)) {
            self.content_len().saturating_sub(visible_rows.max(1))
        } else {
            self.scroll_max()
        };
        self.scroll = if delta < 0 {
            self.scroll.saturating_sub(1)
        } else {
            (self.scroll + 1).min(max)
        };
        // Cursor-follow painting otherwise undoes an explicit wheel scroll.
        // Move the cursor to the first row in the requested window so both the
        // painted offset and its cursor agree, including on a clipped layer.
        if matches!(self.content, DetailContent::Log(_)) {
            self.log_untail();
            self.sel = self.scroll;
        } else if self.actionable() {
            self.wheel_follow_sel();
        }
        DetailOutcome::Pending
    }

    /// Re-point an actionable popup's cursor at the first row of the window a
    /// wheel scroll just moved to.
    ///
    /// A Sections `scroll` is a *stacked* row offset, not a cursor-table row
    /// index, so it is translated through the table's own offset and mirrored
    /// into the painted `TableSection::sel` — otherwise Enter and the row
    /// keys would act on a different row than the one highlighted. A list
    /// cursor never parks on a dim group header.
    fn wheel_follow_sel(&mut self) {
        if let Some(row0) = self.sections_sel_offset().map(|off| off - self.sel) {
            self.sel = self.scroll.saturating_sub(row0);
            self.sync_sections_sel();
            return;
        }
        let idx = self.selectable_indices();
        if let Some(i) = idx
            .iter()
            .copied()
            .find(|&i| i >= self.scroll)
            .or_else(|| idx.last().copied())
        {
            self.sel = i;
        }
    }
}

/// The standalone graph popup: fill the whole box (header, plot, footer).
fn render_graph(surface: &mut Surface, inner: Rect, g: &GraphDetail) {
    let sec = GraphSection {
        label: g.label.clone(),
        cur: g.cur.clone(),
        footer: Some(g.footer.clone()),
        series: g.series.clone(),
        tone: g.tone,
        // Plot fills the box between the header (row 0) and footer (last row).
        height: inner.rows.saturating_sub(2),
        series2: g.series2.as_ref().map(|(s, t, _)| (s.clone(), *t)),
        ..Default::default()
    };
    draw_graph_block(surface, inner, inner.x, inner.y as i64, inner.cols, &sec);
}

/// The scroll offset that keeps row `sel` inside a window of `body_rows` rows
/// actually drawn.
///
/// The key handlers scroll against the overlay's requested `rows`, but the
/// layer clamps the box to the screen, so on a short terminal the drawn window
/// can be smaller than the one they assumed. Re-deriving the offset from the
/// rect being painted keeps the cursor row (the log viewer's pinned newest
/// line, an actionable list's `❯`) on screen whatever the requested size.
fn keep_row_visible(scroll: usize, sel: usize, body_rows: usize) -> usize {
    if body_rows == 0 || sel < scroll {
        return scroll.min(sel);
    }
    if sel >= scroll + body_rows {
        sel + 1 - body_rows
    } else {
        scroll
    }
}

fn render_list(
    surface: &mut Surface,
    inner: Rect,
    l: &ListDetail,
    scroll: usize,
    sel: Option<usize>,
    hint: Option<&str>,
) {
    if l.rows.is_empty() {
        seg::draw_line(
            surface,
            inner.x,
            inner.y,
            inner.cols,
            &Line::segs(vec![seg(Tok::Slot(S::Ghost), l.empty_hint.clone())]),
            panel(),
        );
        return;
    }
    // Reserve the last inner row for the key-hint footer, when present.
    let body_rows = inner.rows.saturating_sub(hint.is_some() as usize);
    let scroll = scroll.min(l.rows.len().saturating_sub(1));
    let scroll = sel.map_or(scroll, |sel| keep_row_visible(scroll, sel, body_rows));
    // Actionable lists reserve a leading `❯`/space column for the row cursor;
    // plain lists keep their original layout (no extra indent).
    let cursored = sel.is_some();
    for (row, item) in l.rows.iter().skip(scroll).take(body_rows).enumerate() {
        // A dim group heading: no cursor column, no marker — just the label.
        if item.header {
            seg::draw_line(
                surface,
                inner.x,
                inner.y + row,
                inner.cols,
                &Line::segs(vec![seg(Tok::Slot(S::Dim), item.text.clone())]),
                panel(),
            );
            continue;
        }
        let selected = sel == Some(scroll + row);
        let pad = if selected { Tok::SelAccent } else { panel() };
        let mut left = Vec::new();
        if cursored {
            // A `❯` marks the selected row (the same affordance the menu uses).
            left.push(if selected {
                seg(Tok::Slot(S::Accent), "❯").bold()
            } else {
                seg(item.marker, " ")
            });
        }
        left.push(seg(item.marker, format!("{} ", item.glyph)));
        left.push(seg(Tok::Slot(S::Text), item.text.clone()));
        let line = match &item.note {
            Some(n) => Line::split(left, vec![seg(Tok::Slot(S::Ghost), n.clone())]),
            None => {
                left.push(seg(Tok::Slot(S::Text), String::new()));
                Line::segs(left)
            }
        };
        seg::draw_line(surface, inner.x, inner.y + row, inner.cols, &line, pad);
    }
    if let Some(h) = hint {
        seg::draw_line(
            surface,
            inner.x,
            inner.y + inner.rows - 1,
            inner.cols,
            &Line::segs(vec![seg(Tok::Slot(S::Faint), h.to_string())]),
            panel(),
        );
    }
}

fn render_keyval(surface: &mut Surface, inner: Rect, kv: &KeyValDetail) {
    for (row, (k, v, tone)) in kv.pairs.iter().take(inner.rows).enumerate() {
        seg::draw_line(
            surface,
            inner.x,
            inner.y + row,
            inner.cols,
            &Line::split(
                vec![seg(Tok::Slot(S::Dim), k.clone())],
                vec![seg(*tone, v.clone())],
            ),
            panel(),
        );
    }
}

/// Per-column max display width over the header, every body row, and the total.
fn table_widths(t: &TableDetail) -> Vec<usize> {
    use unicode_width::UnicodeWidthStr;
    let mut w = vec![0usize; t.headers.len()];
    let all = std::iter::once(&t.headers)
        .chain(t.rows.iter())
        .chain(std::iter::once(&t.total));
    for cells in all {
        for (i, c) in cells.iter().enumerate() {
            if let Some(slot) = w.get_mut(i) {
                *slot = (*slot).max(c.width());
            }
        }
    }
    w
}

/// Join a row's cells into a single line: column 0 left-aligned (labels), the
/// rest right-aligned (counts), a two-space gutter between columns. Padding is
/// display-width aware.
fn table_line(cells: &[String], widths: &[usize]) -> String {
    use unicode_width::UnicodeWidthStr;
    let mut out = String::new();
    for (i, cell) in cells.iter().enumerate() {
        let w = widths.get(i).copied().unwrap_or_else(|| cell.width());
        let pad = w.saturating_sub(cell.width());
        if i > 0 {
            out.push_str("  ");
        }
        if i == 0 {
            out.push_str(cell);
            out.push_str(&" ".repeat(pad));
        } else {
            out.push_str(&" ".repeat(pad));
            out.push_str(cell);
        }
    }
    out
}

/// A tokei-style table: dim header, scrollable body, bold `Total` footer.
fn render_table(surface: &mut Surface, inner: Rect, t: &TableDetail, scroll: usize) {
    let widths = table_widths(t);
    // Header (row 0) and Total footer (last row) are fixed; the body scrolls
    // between them.
    seg::draw_line(
        surface,
        inner.x,
        inner.y,
        inner.cols,
        &Line::segs(vec![seg(
            Tok::Slot(S::Dim),
            table_line(&t.headers, &widths),
        )]),
        panel(),
    );
    let body_rows = inner.rows.saturating_sub(2);
    let scroll = scroll.min(t.rows.len().saturating_sub(1));
    for (row, cells) in t.rows.iter().skip(scroll).take(body_rows).enumerate() {
        seg::draw_line(
            surface,
            inner.x,
            inner.y + 1 + row,
            inner.cols,
            &Line::segs(vec![seg(Tok::Slot(S::Text), table_line(cells, &widths))]),
            panel(),
        );
    }
    if inner.rows >= 2 {
        seg::draw_line(
            surface,
            inner.x,
            inner.y + inner.rows - 1,
            inner.cols,
            &Line::segs(vec![
                seg(Tok::Slot(S::Text), table_line(&t.total, &widths)).bold(),
            ]),
            panel(),
        );
    }
}

/// Color tone for a log level (error red, warn amber, then a text→ghost ramp).
fn level_hue(l: LogLevel) -> Tok {
    match l {
        LogLevel::Error => Tok::Hue(Hue::Red),
        LogLevel::Warn => Tok::Hue(Hue::Amber),
        LogLevel::Info => Tok::Slot(S::Text),
        LogLevel::Debug => Tok::Slot(S::Dim),
        LogLevel::Trace => Tok::Slot(S::Ghost),
    }
}

/// The overlay title for a level gate (`Log · errors`, `Log · warn+`, …).
fn log_title(level: Option<LogLevel>) -> String {
    match level {
        None => "Log · all".into(),
        Some(LogLevel::Error) => "Log · errors".into(),
        Some(LogLevel::Warn) => "Log · warn+".into(),
        Some(LogLevel::Info) => "Log · info+".into(),
        Some(LogLevel::Debug) => "Log · debug+".into(),
        Some(LogLevel::Trace) => "Log · trace".into(),
    }
}

/// Drop the `YYYY-MM-DDT` date prefix so the right-hand note shows just the time.
fn short_time(ts: &str) -> String {
    ts.split_once('T')
        .map(|(_, t)| t.to_string())
        .unwrap_or_else(|| ts.to_string())
}

fn render_log(surface: &mut Surface, inner: Rect, lg: &LogDetail, scroll: usize, sel: usize) {
    // Last inner row is the footer (key hints, or the filter prompt while editing).
    let body_rows = inner.rows.saturating_sub(1);
    let idxs = lg.matches();
    if idxs.is_empty() {
        let empty = if lg.lines.is_empty() {
            "no log data (set THEGN_LOG to enable)"
        } else if lg.filter.is_empty() && lg.level == Some(LogLevel::Error) {
            // Non-empty payload, error-gated, nothing matched: the log has no
            // errors right now (e.g. rotated/truncated since the notification).
            "no errors in current log (rotated?)"
        } else {
            "no matching log lines"
        };
        seg::draw_line(
            surface,
            inner.x,
            inner.y,
            inner.cols,
            &Line::segs(vec![seg(Tok::Slot(S::Ghost), empty.to_string())]),
            panel(),
        );
    } else {
        let scroll = scroll.min(idxs.len().saturating_sub(1));
        let scroll = keep_row_visible(scroll, sel, body_rows);
        for (row, &li) in idxs.iter().skip(scroll).take(body_rows).enumerate() {
            let Some(line) = lg.lines.get(li) else {
                continue;
            };
            let selected = scroll + row == sel;
            // A leading `❯` marks the cursor (like the actionable list) — every
            // tone stays on the panel background it's designed for, so there's no
            // faint-on-accent contrast pitfall.
            let cursor = if selected {
                seg(Tok::Slot(S::Accent), "❯ ").bold()
            } else {
                seg(panel(), "  ")
            };
            let tone = level_hue(line.level);
            let left = vec![
                cursor,
                seg(tone, format!("{} ", line.level.glyph())),
                seg(Tok::Slot(S::Text), display_cell(&line.message)),
            ];
            let l = Line::split(
                left,
                vec![seg(Tok::Slot(S::Dim), short_time(&line.timestamp))],
            );
            seg::draw_line(surface, inner.x, inner.y + row, inner.cols, &l, panel());
        }
    }
    // Footer.
    if inner.rows == 0 {
        return;
    }
    let footer = if lg.filter_edit {
        Line::segs(vec![
            seg(Tok::Slot(S::Accent), "❯ "),
            seg(Tok::Slot(S::Text), lg.filter.clone()),
            crate::seg::caret(),
        ])
    } else {
        let hint = if lg.filter.is_empty() {
            "↵/y copy · l level · / filter · a end · F full log".to_string()
        } else {
            format!("filter: {} · / edit · l level · F full log", lg.filter)
        };
        Line::segs(vec![seg(Tok::Slot(S::Faint), hint)])
    };
    seg::draw_line(
        surface,
        inner.x,
        inner.y + inner.rows - 1,
        inner.cols,
        &footer,
        panel(),
    );
}

// --- content builders -------------------------------------------------------

/// min / avg / max of a 0..=1 series (empty → all zero).
fn stats01(s: &[f32]) -> (f32, f32, f32) {
    if s.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    let min = s.iter().copied().fold(f32::INFINITY, f32::min);
    let max = s.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let avg = s.iter().copied().sum::<f32>() / s.len() as f32;
    (min, avg, max)
}

/// Plot width in cells → series length (two braille dot-columns per cell).
fn plot_cols(cols: usize) -> usize {
    cols.saturating_sub(0) * 2
}

/// A trimmed (no fixed-width padding) bytes/sec string for table cells.
fn rate(bps: u64) -> String {
    thegn_metrics::fmt_rate(bps).trim().to_string()
}

/// Free-space tone: red under 5%, amber under 15%, else normal text.
fn free_tone(pct: u8) -> Tok {
    if pct <= 5 {
        Tok::Hue(Hue::Red)
    } else if pct <= 15 {
        Tok::Hue(Hue::Amber)
    } else {
        Tok::Slot(S::Text)
    }
}

/// Short label for a storage medium.
fn kind_str(kind: thegn_metrics::DiskKind) -> &'static str {
    match kind {
        thegn_metrics::DiskKind::Hdd => "HDD",
        thegn_metrics::DiskKind::Ssd => "SSD",
        thegn_metrics::DiskKind::Unknown => "—",
    }
}

/// Truncate `s` to `max` display cells, ellipsizing when it overflows. Delegates
/// to the shared width-aware clip so wide glyphs are never split across the edge.
fn trunc(s: String, max: usize) -> String {
    crate::seg::clip_end(&s, max)
}

/// Format a duration in seconds as `Nh Mm` (or `Mm` under an hour).
fn fmt_eta(secs: u64) -> String {
    let (h, m) = (secs / 3600, (secs % 3600) / 60);
    if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m")
    }
}

/// Assumed sample cadence (seconds) for the slope-projected battery ETA. The
/// stats ticker defaults to ~2s; this is only used as a fallback when the OS
/// exposes no native time-to-empty/full, so an approximate base is acceptable.
const EST_SAMPLE_SECS: f32 = 2.0;

/// Estimate time-to-empty (discharging) or time-to-full (charging) from the
/// charge series' slope, as an `~Nh Mm` string. Returns `None` when there is too
/// little history, the charge is flat, or the slope contradicts the AC state
/// (so a noisy reading never contradicts the plainly-shown source). Pure and
/// unit-tested; the native `battery_eta_secs` is preferred when present.
fn battery_eta(series: &[f32], on_ac: bool) -> Option<String> {
    // Drop the leading zero padding that a short history front-loads.
    let vals: Vec<f32> = series.iter().copied().skip_while(|v| *v <= 0.0).collect();
    if vals.len() < 3 {
        return None;
    }
    let first = *vals.first()?;
    let last = *vals.last()?;
    let per = (last - first) / (vals.len() - 1) as f32; // charge fraction per sample
    if per.abs() < 1e-4 {
        return None; // flat — no meaningful projection
    }
    let discharging = per < 0.0;
    if discharging == on_ac {
        return None; // slope disagrees with the source; don't guess
    }
    let remaining = if discharging { last } else { 1.0 - last };
    let samples = remaining / per.abs();
    Some(format!("~{}", fmt_eta((samples * EST_SAMPLE_SECS) as u64)))
}

/// Build the detail overlay for a focused bar item, or `None` when the item has
/// no data to show (so Enter is a no-op rather than an empty modal). `anchor` is
/// the item's on-screen rect (for popup placement); everything else — including
/// the screen the popup sizes itself against — rides on `ctx`.
pub fn open_detail_for(
    id: &BarItemId,
    anchor: Rect,
    model: &FrameModel,
    ctx: &StatusCtx,
) -> Option<DetailOverlay> {
    let near = Placement::near(anchor, ctx.screen);
    match id {
        BarItemId::Widget(w) => widget_detail(w, near, model, ctx),
        BarItemId::Badge(b) => badge_detail(*b, near, model, ctx),
        // The `?` chip opens the help overlay, not a bar popup (`has_detail`
        // is false for it, so this arm is unreachable in practice).
        BarItemId::Help => None,
    }
}

fn graph(
    title: &str,
    label: &str,
    cur: String,
    footer: String,
    series: Vec<f32>,
    tone: Tok,
    placement: Placement,
) -> DetailOverlay {
    DetailOverlay {
        title: title.to_string(),
        content: DetailContent::Graph(GraphDetail {
            label: label.to_string(),
            cur,
            footer,
            series,
            tone,
            series2: None,
        }),
        cols: 40,
        rows: 12,
        placement,
        scroll: 0,
        sel: 0,
        hint: None,
        pending_ci: None,
        monitor_tab: None,
        live_ci: None,
        ci_autofix: None,
        notif: None,
        info_ticket: None,

        screen_cap: None,

        max_rows: usize::MAX,
        info_repo: None,
    }
}

fn keyval(
    title: &str,
    pairs: Vec<(String, String, Tok)>,
    cols: usize,
    placement: Placement,
) -> DetailOverlay {
    let rows = pairs.len().max(1);
    DetailOverlay {
        title: title.to_string(),
        content: DetailContent::KeyVal(KeyValDetail { pairs }),
        cols,
        rows,
        placement,
        scroll: 0,
        sel: 0,
        hint: None,
        pending_ci: None,
        monitor_tab: None,
        live_ci: None,
        ci_autofix: None,
        notif: None,
        info_ticket: None,

        screen_cap: None,

        max_rows: usize::MAX,
        info_repo: None,
    }
}

fn table(title: &str, t: TableDetail, cols: usize, height: usize) -> DetailOverlay {
    DetailOverlay {
        title: title.to_string(),
        content: DetailContent::Table(t),
        cols,
        rows: height,
        placement: Placement::Center,
        scroll: 0,
        sel: 0,
        hint: None,
        pending_ci: None,
        monitor_tab: None,
        live_ci: None,
        ci_autofix: None,
        notif: None,
        info_ticket: None,

        screen_cap: None,

        max_rows: usize::MAX,
        info_repo: None,
    }
}

/// A stacked multi-section popup, sized to its content height but **clamped to
/// what the layer will actually draw** on `screen`.
///
/// The clamp mirrors [`layer::box_dims`] exactly. It has to: `rows` is what
/// [`DetailOverlay::scroll_max`] measures the content against, so leaving it at
/// the full content height on a screen too short to show it yields
/// `scroll_max() == 0` — the overflow is silently clipped AND unreachable by
/// `j`/`k`. Every Sections popup used to be short enough that this never bit.
fn sections(
    title: &str,
    cols: usize,
    secs: Vec<Section>,
    placement: Placement,
    screen: Rect,
) -> DetailOverlay {
    sections_detail(title, cols, SectionsDetail::plain(secs), placement, screen)
}

/// [`sections`] for a stack that may carry a row cursor: the cursor starts on
/// the first row, painted, with the scroll following it.
fn sections_detail(
    title: &str,
    cols: usize,
    detail: SectionsDetail,
    placement: Placement,
    screen: Rect,
) -> DetailOverlay {
    let content = detail
        .sections
        .iter()
        .map(Section::height)
        .sum::<usize>()
        .max(1);
    let mut ov = DetailOverlay {
        title: title.to_string(),
        content: DetailContent::Sections(SectionsDetail::plain(Vec::new())),
        cols,
        rows: content,
        placement,
        scroll: 0,
        sel: 0,
        hint: None,
        pending_ci: None,
        monitor_tab: None,
        live_ci: None,
        ci_autofix: None,
        notif: None,
        info_ticket: None,

        screen_cap: None,

        max_rows: usize::MAX,
        info_repo: None,
    };
    fit_to_screen(&mut ov, screen);
    ov.set_sections(detail);
    ov
}

fn list(
    title: &str,
    rows: Vec<DetailRow>,
    empty_hint: &str,
    cols: usize,
    height: usize,
) -> DetailOverlay {
    // Open the cursor on the first selectable row — a grouped list leads with a
    // dim header the cursor must never sit on (plain lists start at 0).
    let sel = rows.iter().position(|r| !r.header).unwrap_or(0);
    DetailOverlay {
        title: title.to_string(),
        content: DetailContent::List(ListDetail {
            rows,
            empty_hint: empty_hint.to_string(),
        }),
        cols,
        rows: height,
        placement: Placement::Center,
        scroll: 0,
        sel,
        hint: None,
        pending_ci: None,
        monitor_tab: None,
        live_ci: None,
        ci_autofix: None,
        notif: None,
        info_ticket: None,

        screen_cap: None,

        max_rows: usize::MAX,
        info_repo: None,
    }
}

fn widget_detail(
    w: &str,
    near: Placement,
    model: &FrameModel,
    ctx: &StatusCtx,
) -> Option<DetailOverlay> {
    // Tag the popup with the monitor tab it expands into (`↵`/`M`). Done once
    // here rather than in each arm, so a new stat widget picks it up for free
    // and the two id lists can't quietly diverge — a test pins that.
    let mut ov = widget_detail_inner(w, near, model, ctx)?;
    ov.monitor_tab = crate::monitor::MonitorTab::for_widget(w);
    Some(ov)
}

fn widget_detail_inner(
    w: &str,
    near: Placement,
    model: &FrameModel,
    ctx: &StatusCtx,
) -> Option<DetailOverlay> {
    let hist = ctx.hist;
    let s = &model.stats;
    let n = plot_cols(40);
    match w {
        "cpu" => {
            let series = hist.cpu_series(n);
            let (mn, av, mx) = stats01(&series);
            let cur = s.cpu_pct.map_or("—".into(), |p| format!("{p}%"));
            let footer = format!(
                "min {:.0}%  avg {:.0}%  max {:.0}%",
                mn * 100.0,
                av * 100.0,
                mx * 100.0
            );
            // The history graph, then who is using it (heaviest CPU first).
            let secs = vec![Section::Graph(GraphSection {
                label: "CPU".into(),
                cur,
                footer: Some(footer),
                series,
                tone: Tok::Hue(Hue::Teal),
                height: 3,
                series2: None,
                ..Default::default()
            })];
            let mut ov = sections(cpu_attrib::TITLE, cpu_attrib::COLS, secs, near, ctx.screen);
            cpu_attrib::install(&mut ov, model, ctx.screen);
            Some(ov)
        }
        "mem" => {
            let series = hist.mem_series(n);
            let (mn, av, mx) = stats01(&series);
            let cur = s
                .mem_gib
                .map_or("—".into(), |(u, t)| format!("{u:.1}/{t:.0}G"));
            let footer = format!(
                "min {:.0}%  avg {:.0}%  max {:.0}%",
                mn * 100.0,
                av * 100.0,
                mx * 100.0
            );
            let mut secs = vec![
                Section::Graph(GraphSection {
                    label: "MEM".into(),
                    cur,
                    footer: Some(footer),
                    series,
                    tone: Tok::Hue(Hue::Purple),
                    height: 3,
                    series2: None,
                    ..Default::default()
                }),
                Section::Heading {
                    label: "Breakdown".into(),
                    note: None,
                },
            ];
            if let Some((u, t)) = s.mem_gib {
                let mut breakdown = vec![
                    (
                        "used".into(),
                        format!("{u:.1}G of {t:.0}G"),
                        Tok::Slot(S::Text),
                    ),
                    (
                        "available".into(),
                        format!("{:.1}G", (t - u).max(0.0)),
                        Tok::Slot(S::Dim),
                    ),
                ];
                if let Some(free) = s.mem_free_gib {
                    breakdown.push(("free".into(), format!("{free:.1}G"), Tok::Slot(S::Dim)));
                }
                secs.push(Section::KeyVal(breakdown));
            }
            if let Some((u, t)) = s.swap_gib {
                secs.push(Section::Sparkrow {
                    label: "swap".into(),
                    spark: hist.swap_series(16),
                    cur: format!("{u:.1}/{t:.0}G"),
                    tone: Tok::Hue(Hue::Blue),
                });
            }
            // Who holds it, heaviest resident set first.
            let mut ov = sections(
                cpu_attrib::MEM_TITLE,
                cpu_attrib::COLS,
                secs,
                near,
                ctx.screen,
            );
            cpu_attrib::install(&mut ov, model, ctx.screen);
            Some(ov)
        }
        "temp" => {
            s.cpu_temp_c?;
            let series = hist.temp_series(n);
            let (mn, av, mx) = stats01(&series);
            let cur = s.cpu_temp_c.map_or("—".into(), |c| format!("{c:.0}°C"));
            let footer = format!(
                "min {:.0}°C  avg {:.0}°C  max {:.0}°C",
                mn * 100.0,
                av * 100.0,
                mx * 100.0
            );
            Some(graph(
                "Temperature history",
                "TEMP",
                cur,
                footer,
                series,
                Tok::Hue(Hue::Amber),
                near,
            ))
        }
        "load" => {
            let (one, five, fifteen) = s.load_avg?;
            let series = hist.load_series(n);
            let cur = format!("{one:.2}");
            let footer = format!("1m {one:.2} · 5m {five:.2} · 15m {fifteen:.2}");
            Some(graph(
                "Load average",
                "LOAD",
                cur,
                footer,
                series,
                Tok::Hue(Hue::Blue),
                near,
            ))
        }
        "net" => {
            let (rx, tx) = hist.last_rates();
            let mut secs = vec![
                Section::Graph(GraphSection {
                    label: "NET".into(),
                    cur: format!("↓{} ↑{}", rate(rx), rate(tx)),
                    footer: Some("↓ rx (top) · ↑ tx (bottom)".into()),
                    series: hist.rx_series(n),
                    tone: Tok::Hue(Hue::Green),
                    height: 6,
                    series2: Some((hist.tx_series(n), Tok::Hue(Hue::Blue))),
                    ..Default::default()
                }),
                Section::Heading {
                    label: "Interfaces".into(),
                    note: None,
                },
            ];
            if s.net_ifaces.is_empty() {
                secs.push(Section::KeyVal(vec![(
                    "interfaces".into(),
                    "idle".into(),
                    Tok::Slot(S::Ghost),
                )]));
            } else {
                let rows: Vec<Vec<Cell>> = s
                    .net_ifaces
                    .iter()
                    .map(|iface| {
                        vec![
                            Cell::Text(trunc(iface.name.clone(), 14), Tok::Slot(S::Text)),
                            Cell::Text(format!("↓{}", rate(iface.rx_bps)), Tok::Hue(Hue::Green)),
                            Cell::Text(format!("↑{}", rate(iface.tx_bps)), Tok::Hue(Hue::Blue)),
                        ]
                    })
                    .collect();
                secs.push(Section::Table(TableSection {
                    header: vec!["iface".into(), "rx".into(), "tx".into()],
                    rows,
                    sel: None,
                }));
            }
            Some(sections("Network", 44, secs, near, ctx.screen))
        }
        "swap" => {
            let (u, t) = s.swap_gib?;
            Some(keyval(
                "Swap",
                vec![
                    ("used".into(), format!("{u:.1}G"), Tok::Slot(S::Text)),
                    ("total".into(), format!("{t:.0}G"), Tok::Slot(S::Dim)),
                ],
                28,
                near,
            ))
        }
        "gpu" => {
            let p = s.gpu_pct?;
            let series = hist.gpu_series(n);
            let (mn, av, mx) = stats01(&series);
            let footer = format!(
                "min {:.0}%  avg {:.0}%  max {:.0}%",
                mn * 100.0,
                av * 100.0,
                mx * 100.0
            );
            let mut kv = vec![("utilization".into(), format!("{p}%"), Tok::Hue(Hue::Teal))];
            if let Some((u, t)) = s.gpu_mem_mib {
                let label = if s.gpu_mem_shared {
                    "gpu mem (shared)"
                } else {
                    "vram"
                };
                kv.push((label.into(), format!("{u}/{t} MiB"), Tok::Slot(S::Text)));
            }
            if let Some(c) = s.gpu_temp_c {
                kv.push(("temp".into(), format!("{c:.0}°C"), Tok::Slot(S::Dim)));
            }
            if let Some(w) = s.gpu_power_w {
                kv.push(("power".into(), format!("{w:.0} W"), Tok::Slot(S::Dim)));
            }
            Some(sections(
                "GPU",
                36,
                vec![
                    Section::Graph(GraphSection {
                        label: "GPU".into(),
                        cur: format!("{p}%"),
                        footer: Some(footer),
                        series,
                        tone: Tok::Hue(Hue::Teal),
                        height: 6,
                        series2: None,
                        ..Default::default()
                    }),
                    Section::KeyVal(kv),
                ],
                near,
                ctx.screen,
            ))
        }
        "freq" => {
            let mhz = s.cpu_freq_mhz?;
            Some(keyval(
                "CPU frequency",
                vec![
                    (
                        "current".into(),
                        format!("{:.2} GHz", mhz as f32 / 1000.0),
                        Tok::Slot(S::Text),
                    ),
                    (
                        "cores".into(),
                        format!("{}", s.cpu_cores.len()),
                        Tok::Slot(S::Dim),
                    ),
                ],
                30,
                near,
            ))
        }
        "uptime" => {
            let secs = s.uptime_secs?;
            let (d, h, m) = (secs / 86_400, (secs % 86_400) / 3600, (secs % 3600) / 60);
            Some(keyval(
                "Uptime",
                vec![("up".into(), format!("{d}d {h}h {m}m"), Tok::Slot(S::Text))],
                30,
                near,
            ))
        }
        "battery" => {
            let (p, on_ac) = s.battery?;
            let series = hist.battery_series(n);
            let tone = if on_ac {
                Tok::Hue(Hue::Green)
            } else if p <= 15 {
                Tok::Hue(Hue::Amber)
            } else {
                Tok::Hue(Hue::Blue)
            };
            let mut kv = vec![
                ("charge".into(), format!("{p}%"), Tok::Slot(S::Text)),
                (
                    "source".into(),
                    if on_ac { "AC".into() } else { "battery".into() },
                    Tok::Slot(S::Dim),
                ),
            ];
            if let Some(w) = s.battery_power_w {
                kv.push(("power".into(), format!("{w:.1} W"), Tok::Slot(S::Dim)));
            }
            // Native OS estimate wins; else project from the charge slope.
            let eta = s
                .battery_eta_secs
                .map(fmt_eta)
                .or_else(|| battery_eta(&series, on_ac));
            if let Some(e) = eta {
                let label = if on_ac { "to full" } else { "to empty" };
                kv.push((label.into(), e, Tok::Slot(S::Dim)));
            }
            Some(sections(
                "Battery",
                34,
                vec![
                    Section::Graph(GraphSection {
                        label: "BATTERY".into(),
                        cur: format!("{p}%"),
                        footer: Some(if on_ac {
                            "on AC".into()
                        } else {
                            "on battery".into()
                        }),
                        series,
                        tone,
                        height: 5,
                        series2: None,
                        ..Default::default()
                    }),
                    Section::KeyVal(kv),
                ],
                near,
                ctx.screen,
            ))
        }
        "disk" => {
            if s.disks.is_empty() {
                return None;
            }
            let series = hist.disk_io_series(n);
            let rows: Vec<Vec<Cell>> = s
                .disks
                .iter()
                .map(|d| {
                    let tone = free_tone(d.free_pct);
                    vec![
                        Cell::Text(trunc(d.mount.clone(), 18), Tok::Slot(S::Text)),
                        Cell::Text(kind_str(d.kind).into(), Tok::Slot(S::Dim)),
                        Cell::Bar(d.free_pct as f32 / 100.0, 8, tone),
                        Cell::Text(format!("{}%", d.free_pct), tone),
                        Cell::Text(format!("↓{}", rate(d.read_bps)), Tok::Slot(S::Dim)),
                        Cell::Text(format!("↑{}", rate(d.write_bps)), Tok::Slot(S::Dim)),
                    ]
                })
                .collect();
            Some(sections(
                "Disks",
                cpu_attrib::COLS,
                vec![
                    Section::Graph(GraphSection {
                        label: "DISK IO".into(),
                        cur: rate(hist.last_disk_io()),
                        footer: Some("read + write, window-scaled".into()),
                        series,
                        tone: Tok::Hue(Hue::Blue),
                        height: 3,
                        series2: None,
                        ..Default::default()
                    }),
                    Section::Heading {
                        label: "Volumes".into(),
                        note: None,
                    },
                    Section::Table(TableSection {
                        header: vec![
                            "mount".into(),
                            "kind".into(),
                            "free".into(),
                            "".into(),
                            "read".into(),
                            "write".into(),
                        ],
                        rows,
                        sel: None,
                    }),
                ],
                near,
                ctx.screen,
            ))
        }
        "loc" => {
            let r = model.loc.as_ref()?;
            let headers = ["Language", "Files", "Lines", "Code", "Comments", "Blanks"]
                .map(String::from)
                .to_vec();
            let rows: Vec<Vec<String>> = r
                .langs
                .iter()
                .map(|l| {
                    vec![
                        l.name.clone(),
                        l.files.to_string(),
                        l.lines.to_string(),
                        l.code.to_string(),
                        l.comments.to_string(),
                        l.blanks.to_string(),
                    ]
                })
                .collect();
            let total = vec![
                "Total".into(),
                r.total_files.to_string(),
                r.total_lines.to_string(),
                r.total_code.to_string(),
                r.total_comments.to_string(),
                r.total_blanks.to_string(),
            ];
            // header + N body rows + total, capped so the box stays on-screen.
            let height = (r.langs.len() + 2).clamp(4, 18);
            Some(table(
                "Lines of code",
                TableDetail {
                    headers,
                    rows,
                    total,
                },
                58,
                height,
            ))
        }
        // All three open the same popup: a month grid, the day's agenda, the
        // weather block and the configured world clocks. `weather` rides the
        // existing path rather than earning a popup of its own — the reading it
        // would show in full is already a block in this one.
        "date" | "clock" | "weather" => calendar::open(ctx, near, model),
        "fleet" => fleet::open(model, ctx, near),
        // The opt-in queue widget is only a door to the existing unified
        // surface; it must not grow a second queue-row implementation here.
        "mq" => unified_detail(model, ctx.screen),
        "pr" => {
            let pr = model.panel.pr.as_ref()?;
            Some(keyval(
                "Pull request",
                vec![
                    (
                        "number".into(),
                        format!("#{}", pr.number),
                        Tok::Slot(S::Text),
                    ),
                    ("state".into(), pr.state.clone(), Tok::Slot(S::Dim)),
                    (
                        "draft".into(),
                        if pr.is_draft {
                            "yes".into()
                        } else {
                            "no".into()
                        },
                        Tok::Slot(S::Dim),
                    ),
                ],
                50,
                Placement::Center,
            ))
        }
        "tests" => {
            let t = model.panel.tests.as_ref()?;
            Some(keyval(
                "Tests",
                vec![
                    (
                        "passed".into(),
                        format!("{}", t.passed),
                        Tok::Hue(Hue::Green),
                    ),
                    ("failed".into(), format!("{}", t.failed), Tok::Hue(Hue::Red)),
                ],
                40,
                Placement::Center,
            ))
        }
        _ => None,
    }
}

fn badge_detail(
    b: BarBadge,
    near: Placement,
    model: &FrameModel,
    ctx: &StatusCtx,
) -> Option<DetailOverlay> {
    match b {
        // The inbox chip (⚑ / N unread), the needs-you chip (✋), and the
        // merge-queue indicator all open the single unified surface: Needs you ·
        // Alerts · Merge queue · Notifications · Logs.
        BarBadge::Notifications
        | BarBadge::Attention
        | BarBadge::MergeQueue
        | BarBadge::PrQueue => unified_detail(model, ctx.screen),
        BarBadge::Ci => {
            if model.panel.ci_runs.is_empty() {
                return None;
            }
            use thegn_core::ci::CiState;
            let now = thegn_core::util::now();
            let rows: Vec<DetailRow> = model
                .panel
                .ci_runs
                .iter()
                .map(|r| {
                    let (glyph, marker) = ci_glyph_marker(r.state);
                    // Text: "<name> · <outcome>" plus the commit/PR title when it
                    // adds something the name doesn't. Note: "#run · event · branch
                    // · dur" — the context that used to be hidden behind the glyph.
                    let mut text = format!("{} \u{00b7} {}", r.name, ci_state_word(r.state));
                    if !r.title.is_empty() && r.title != r.name {
                        write!(text, " \u{2014} {}", r.title)
                            .expect("writing to String cannot fail");
                    }
                    let mut note_parts: Vec<String> = Vec::new();
                    if let Some(n) = r.run_number {
                        note_parts.push(format!("#{n}"));
                    }
                    if !r.event.is_empty() {
                        note_parts.push(r.event.clone());
                    }
                    if !r.branch.is_empty() {
                        note_parts.push(r.branch.clone());
                    }
                    if let Some(secs) = r.duration_secs(now) {
                        note_parts.push(ci_fmt_secs(secs));
                    }
                    // Enter drills into the run's jobs/steps *in the modal*; `o`
                    // opens the run page; `t` triggers this workflow; `r`/`R` re-run; `c` cancels an in-flight
                    // run. Mutations the provider can't perform are declined off-loop.
                    let mut row = DetailRow::new(marker, glyph, text)
                        .on_enter(DetailAction::DrillCiRun {
                            run: Box::new(r.clone()),
                        })
                        .action(
                            't',
                            DetailAction::CiTrigger {
                                workflow: r.name.clone(),
                            },
                        )
                        .action(
                            'r',
                            DetailAction::CiRerun {
                                run_id: r.id.clone(),
                                failed: true,
                            },
                        )
                        .action(
                            'R',
                            DetailAction::CiRerun {
                                run_id: r.id.clone(),
                                failed: false,
                            },
                        )
                        .action('g', DetailAction::CiRefresh);
                    if !r.url.is_empty() {
                        row = row.action('o', DetailAction::OpenUrl(r.url.clone()));
                    }
                    if r.state == CiState::Running {
                        row = row.action(
                            'c',
                            DetailAction::CiCancel {
                                run_id: r.id.clone(),
                            },
                        );
                    }
                    if !note_parts.is_empty() {
                        row = row.note(note_parts.join(" \u{00b7} "));
                    }
                    row
                })
                .collect();
            let mut ov = list("CI runs", rows, "no CI runs", 60, 14);
            ov.hint = Some(
                "↵ view · o open · t trigger · r/R rerun failed/all · c cancel · g refresh".into(),
            );
            Some(ov)
        }
        BarBadge::Ingress => {
            if model.shares.is_empty() {
                return None;
            }
            let rows: Vec<DetailRow> = model
                .shares
                .iter()
                .map(|s| {
                    let marker = if s.failed {
                        Tok::Hue(Hue::Red)
                    } else if s.public {
                        Tok::Hue(Hue::Amber)
                    } else {
                        Tok::Hue(Hue::Teal)
                    };
                    let mut row = DetailRow::new(marker, "⇅", format!("port {}", s.port));
                    if let Some(u) = s.url.clone() {
                        row = row.note(u);
                    }
                    row
                })
                .collect();
            Some(list("Ingress shares", rows, "no shares", 60, 12))
        }
        BarBadge::Media => {
            let m = model.panel.media.as_ref()?;
            let text = m.badge()?;
            let mut rows = vec![("track".into(), text, Tok::Hue(Hue::Green))];
            if model.media_stale {
                rows.push((
                    "state".into(),
                    "stale (provider not answering)".into(),
                    Tok::Hue(Hue::Amber),
                ));
            }
            Some(keyval("Now playing", rows, 50, near))
        }
        // The usage chip drills into the same per-account overlay `open-usage`
        // opens — one view, reached two ways, rather than a second summary that
        // could drift from it. Anchored near the chip instead of centered, since
        // the user pointed at it.
        BarBadge::Usage => {
            if model.usage.is_empty() {
                return None;
            }
            let mut ov = usage_dash::usage_overlay(
                &model.usage,
                &model.usage_history,
                model.usage_tokens.as_ref(),
                model.model_proxy_spend.as_ref(),
                &model.usage_cfg,
                false,
                ctx.screen.cols,
                ctx.screen.rows,
            );
            ov.placement = near;
            Some(ov)
        }
        BarBadge::DiskWarn => {
            use thegn_core::disk::human;
            let ic = &model.stats_icons;
            // Free-% → tone, matching the badge (red ≤ critical, amber ≤ warn).
            let free_tone = |pct: u8| {
                if pct <= ic.disk_free_critical {
                    Tok::Hue(Hue::Red)
                } else if pct <= ic.disk_free_warn {
                    Tok::Hue(Hue::Amber)
                } else {
                    Tok::Slot(S::Text)
                }
            };
            // Worktree usage on this fs + the regenerable `target/` share.
            // `grand_total` sums the cache's net-of-known-children totals and
            // each registered worktree's own target share. Under
            // `worktree_mode = "in_repo"`, the root's worktrees sit at
            // `<root>/.worktrees/<slug>` and otherwise disappear from the
            // aggregate when their parent row is present. Rows on another
            // machine are left out: free/used/total describe this filesystem.
            let owned: Vec<(std::path::PathBuf, u64, u64)> = model
                .sidebar_status
                .disk_sizes
                .iter()
                .filter(|(p, _)| !model.sidebar_status.disk_remote.contains(*p))
                .map(|(p, &(total, target))| {
                    (
                        std::path::PathBuf::from(p),
                        total.max(0) as u64,
                        target.max(0) as u64,
                    )
                })
                .collect();
            let entries: Vec<(&std::path::Path, u64, u64)> = owned
                .iter()
                .map(|(p, t, g)| (p.as_path(), *t, *g))
                .collect();
            let (wt_total, wt_target) = thegn_core::disk::grand_total(&entries);
            let mut pairs: Vec<(String, String, Tok)> = Vec::new();
            match (model.stats.disk_bytes, model.stats.disk_free_pct) {
                (Some((total, avail)), pct_opt) => {
                    let pct = pct_opt.unwrap_or(0);
                    pairs.push((
                        "free".into(),
                        format!("{} ({pct}%)", human(avail)),
                        free_tone(pct),
                    ));
                    pairs.push((
                        "used".into(),
                        human(total.saturating_sub(avail)),
                        Tok::Slot(S::Dim),
                    ));
                    pairs.push(("total".into(), human(total), Tok::Slot(S::Dim)));
                }
                (None, Some(pct)) => {
                    pairs.push(("free".into(), format!("{pct}%"), free_tone(pct)));
                }
                (None, None) => {}
            }
            pairs.push(("worktrees".into(), human(wt_total), Tok::Slot(S::Dim)));
            if wt_target > 0 {
                pairs.push(("reclaimable".into(), human(wt_target), Tok::Slot(S::Dim)));
            }
            Some(keyval("Disk space", pairs, 44, near))
        }
        BarBadge::Zoom => Some(keyval(
            "Zoom",
            vec![(
                "state".into(),
                "pane zoomed fullscreen".into(),
                Tok::Hue(Hue::Purple),
            )],
            40,
            near,
        )),
        BarBadge::Maximized => Some(keyval(
            "Maximize",
            vec![(
                "state".into(),
                "pane maximized within the chrome".into(),
                Tok::Hue(Hue::Teal),
            )],
            44,
            near,
        )),
        BarBadge::Lock => Some(keyval(
            "Keybind lock",
            vec![(
                "state".into(),
                "input locked (Ctrl+g toggles)".into(),
                Tok::Hue(Hue::Amber),
            )],
            44,
            near,
        )),
        BarBadge::Network => Some(keyval(
            "Offline",
            vec![(
                "state".into(),
                "network unreachable — remote refreshes paused; MCPs may still need network; caches served stale"
                    .into(),
                Tok::Hue(Hue::Amber),
            )],
            60,
            near,
        )),
        BarBadge::Sync => Some(keyval(
            "Sync panes",
            vec![(
                "state".into(),
                "broadcasting input to all panes".into(),
                Tok::Hue(Hue::Red),
            )],
            44,
            near,
        )),
        BarBadge::Persist => Some(status_modal::status_detail(model, ctx, near)),
    }
}

/// The one unified notification surface, opened by the inbox `⚑`/unread chip,
/// the needs-you `✋` chip, and the merge-queue indicator. It folds what used to be
/// three separate popups plus a logs section into a single grouped list:
///
/// - **Needs you** — the live, per-worktree attention rollup (what needs a
///   decision now).
/// - **Alerts** — unread failure-priority notifications *not* already covered by
///   a Needs-you row (host-global / orphan alerts only — no double-show).
/// - **Merge queue** — the active queue, dedup'd against Needs-you worktrees;
///   per-row `l`/`r`/`x` run the same fold/drive path as the panel section.
/// - **Notifications** — the rest of the inbox (Notice/Info history).
/// - **Logs** — one quiet entry point into thegn.log (never a red alert;
///   self-diagnostics are gated off by default, see `surface_self_log_errors`).
fn unified_detail(model: &FrameModel, screen: Rect) -> Option<DetailOverlay> {
    use notif_tree::Leaf;
    use thegn_core::notification::Priority;
    let now = thegn_core::util::now();

    // 1. Needs you — the actionable per-worktree rollup. Its paths drive the
    //    de-dup: a worktree failure surfaced here is suppressed in Alerts + MQ.
    let (mut leaves, needs_paths) = needs_you_leaves(model, now);

    // The inbox, newest-first, UNREAD only: this surface is what still needs
    // you, not history (read rows live in the panel's System ▸ Notifications
    // section behind its show-read toggle). Listing read rows here — dimmed —
    // is what made `x`/`a` look inert: nothing ever left the list. `log:thegn`
    // rows are pulled into the Logs entry; everything else becomes a leaf of
    // the grouped list, classified by kind (and *effective* priority, config
    // overrides included — the same priority the chip counts by).
    let mut notes: Vec<_> = model
        .panel
        .notifications
        .iter()
        .filter(|n| !n.read)
        .cloned()
        .collect();
    notes.sort_by_key(|n| std::cmp::Reverse(n.created_at_ms));
    for (i, n) in notes.iter().enumerate() {
        if n.source_ref == "log:thegn" {
            continue;
        }
        let prio = model.panel.priority_of(n.kind);
        // An alert for a worktree already listed under Needs you is the same
        // item seen from the other side: show it once.
        if prio == Priority::Alert
            && !n.worktree_path.is_empty()
            && needs_paths.contains(&n.worktree_path)
        {
            continue;
        }
        let row = notification_row(n);
        let source = notif_tree::source_key(&n.worktree_path);
        let key = if n.id != 0 {
            format!("n:{}", n.id)
        } else {
            format!("n0:{i}")
        };
        leaves.push(Leaf {
            search: format!("{} {source}", row.text).to_lowercase(),
            key,
            kind: notif_kind(n.kind, prio),
            source,
            ts: Some(n.created_at_ms),
            stale: n.is_stale(now, prio),
            row,
            id: (n.id != 0).then_some(n.id),
            ack: None,
        });
    }

    // Fixed rows after the grouped list.
    let mut tail: Vec<DetailRow> = Vec::new();
    // Merge queue — the active queue entries, dedup'd against Needs-you
    // worktrees (a queued branch already surfaced there is not repeated).
    let gl = crate::caps::active_glyphs();
    let mq: Vec<DetailRow> = model
        .panel
        .merge_queue
        .iter()
        .filter(|r| r.worktree.is_empty() || !needs_paths.contains(&r.worktree))
        .map(|r| mq_row(r, gl))
        .collect();
    if !mq.is_empty() {
        tail.push(DetailRow::header("Merge queue"));
        tail.extend(mq);
    }
    // Other repos — needs-you worktrees the active-repo scope held back. Kept
    // below the local groups (it is context, not this repo's alarm) but still
    // actionable: Enter switches workspace, `x` quiets that episode.
    let others = other_repo_rows(model);
    if !others.is_empty() {
        tail.push(DetailRow::header(format!("Other repos ({})", others.len())));
        tail.extend(others);
    }
    // Logs — always one dim entry point into thegn.log.
    tail.push(DetailRow::header("Logs"));
    tail.push(logs_row(model, &notes));

    let mut ov = DetailOverlay::notif_overlay("Notifications", leaves, tail, UNIFIED_MIN_COLS, 1);
    // Sized to the terminal, not a fixed 62×18: wide enough for the longest
    // row (messages were being truncated into a box a quarter of the screen),
    // tall enough to show everything it can — scrolling only once the content
    // outgrows what `layer::box_dims` will actually draw.
    let (widest, count) = match &ov.content {
        DetailContent::List(l) => (
            l.rows.iter().map(row_width).max().unwrap_or(0),
            l.rows.len(),
        ),
        _ => (0, 0),
    };
    // Up to ¾ of the screen, but never below the floor (a narrow terminal
    // keeps the 62-col box; `fit_to_screen` still bounds it to what draws).
    let cap = (screen.cols.saturating_mul(3) / 4).max(UNIFIED_MIN_COLS);
    ov.cols = widest.max(UNIFIED_MIN_COLS).min(cap);
    ov.rows = (count + 1).max(UNIFIED_MIN_ROWS); // +1 hint footer
    fit_to_screen(&mut ov, screen);
    // The tree was laid out in a 1-row box; re-anchor the window now that the
    // real height is known.
    ov.scroll = 0;
    ov.scroll_to_sel();
    Some(ov)
}

/// Which grouped-list kind an inbox row belongs to.
fn notif_kind(
    kind: thegn_core::notification::NotificationKind,
    prio: thegn_core::notification::Priority,
) -> notif_tree::NKind {
    use notif_tree::NKind;
    use thegn_core::notification::NotificationKind as K;
    match kind {
        K::AgentAttention | K::QueueNeedsHuman => NKind::NeedsInput,
        K::AgentDone | K::QueueLanded | K::QueueReady | K::ProcessExited => NKind::Finished,
        _ if prio == thegn_core::notification::Priority::Alert => NKind::Failed,
        _ => NKind::Info,
    }
}

/// Floor for the unified surface's box; it grows from here with its content
/// and the screen.
const UNIFIED_MIN_COLS: usize = 62;
const UNIFIED_MIN_ROWS: usize = 8;

/// Display width a list row wants: marker glyph + gap + text (+ gap + note).
fn row_width(r: &DetailRow) -> usize {
    use unicode_width::UnicodeWidthStr;
    let mut w = r.glyph.width() + 1 + r.text.width();
    if let Some(n) = &r.note {
        w += 2 + n.width();
    }
    w
}

/// Clamp an overlay's requested content size to what the layer will draw on
/// `screen` (mirrors [`layer::box_dims`]), so `rows` — which `scroll_max`
/// measures the content against — never exceeds the visible window.
fn fit_to_screen(ov: &mut DetailOverlay, screen: Rect) {
    ov.screen_cap = Some((screen.cols.saturating_sub(6), screen.rows.saturating_sub(3)));
    ov.apply_screen_cap();
    ov.max_rows = screen.rows.saturating_sub(3).max(1);
}

/// One Merge-queue row for the unified surface. Marker glyph + hue come from the
/// single core vocabulary ([`thegn_core::attention::MqStatus::glyph`]); per-row
/// actions are keyed by the row's explicit worktree path (not the list cursor)
/// so they run the exact fold/drive path the panel section uses. `m` still jumps
/// to the full accordion section.
fn mq_row(r: &thegn_core::db::MergeQueueRow, gl: &thegn_core::termcaps::GlyphSet) -> DetailRow {
    use crate::handlers::merge_queue::SidebarMq;
    use thegn_core::attention::MqStatus;
    let status = MqStatus::parse(&r.status);
    let (glyph, hue) = status
        .as_ref()
        .map(|s| s.glyph(gl))
        .unwrap_or((gl.dot_hollow, Hue::Blue));
    // Blocked rows show their reason; the rest show the status word.
    let note = match status {
        Some(MqStatus::AgentBlocked) => Some(
            r.error_detail
                .as_deref()
                .and_then(thegn_core::merge_identity_drift::hold_headline)
                .map(|headline| crate::merge_sweep::safe_display(&headline))
                .unwrap_or_else(|| {
                    format!(
                        "environment/policy blocked — {}",
                        r.error_detail
                            .as_deref()
                            .unwrap_or("agent isolation floor not met")
                    )
                }),
        ),
        Some(s) if s.is_held() => r
            .error_detail
            .as_deref()
            .or(r.conflict_paths.as_deref())
            .map(|p| p.replace('\n', ", ")),
        Some(s) => Some(s.as_str().to_string()),
        None => Some(format!(
            "unrecognised queue status '{}'",
            crate::merge_sweep::safe_display(&r.status)
        )),
    };
    let path = r.worktree.clone();
    let mut row = DetailRow::new(Tok::Hue(hue), glyph, r.branch.clone())
        .on_enter(DetailAction::FocusWorktree(path.clone()))
        .action('m', DetailAction::OpenMergeQueueSection);
    // Verb keys mirror the panel section, gated on the row's status.
    match status {
        Some(MqStatus::Ready) => {
            row = row.action(
                'l',
                DetailAction::MergeQueueAction {
                    path: path.clone(),
                    action: SidebarMq::Land,
                },
            );
        }
        Some(s) if s.is_held() => {
            row = row.action(
                'r',
                DetailAction::MergeQueueAction {
                    path: path.clone(),
                    action: SidebarMq::Retry,
                },
            );
        }
        _ => {}
    }
    row = row
        .action(
            'x',
            DetailAction::MergeQueueAction {
                path,
                action: SidebarMq::Remove,
            },
        )
        // `a` clears all from every row of the unified surface.
        .action('a', DetailAction::AckAllAttention);
    if let Some(n) = note {
        row = row.note(n);
    }
    row
}

/// One "Needs you" row for a scored worktree. Shared by the in-scope group and
/// the "Other repos" rollup so the two can never render or act differently.
fn attention_row(
    model: &FrameModel,
    path: &str,
    score: thegn_core::attention::AttentionScore,
) -> DetailRow {
    use thegn_core::attention::AttentionTier;
    let g = crate::caps::active_glyphs();
    // Branch label from the tree when the row exists; else the path's
    // basename (registered-but-unlisted edge).
    let label = model
        .sidebar_rows
        .iter()
        .find(|r| r.worktree_path.as_deref() == Some(path))
        .map(|r| r.label.clone())
        .unwrap_or_else(|| {
            std::path::Path::new(path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string())
        });
    let (glyph, marker) = match score.tier {
        AttentionTier::Blocked => (g.attention, Tok::Hue(Hue::Red)),
        AttentionTier::Failure => (g.cross, Tok::Hue(Hue::Red)),
        _ => (g.dot_filled, Tok::Hue(Hue::Amber)),
    };
    let text = format!("{label} \u{2014} {}", score.reason.label());
    // Enter resolves the sidebar row's target (live tab OR a
    // dormant-workspace switch) so activation never dead-ends on
    // "isn't open"; only the no-row edge falls back to the open-tab-only
    // `FocusWorktree`. Same machinery as `Alt a`.
    let enter = model
        .sidebar_rows
        .iter()
        .find(|r| {
            r.kind.is_worktree()
                && r.worktree_path.as_deref() == Some(path)
                && r.tab_target.is_some()
        })
        .and_then(|r| r.tab_target.clone())
        .map(DetailAction::ActivateTarget)
        .unwrap_or_else(|| DetailAction::FocusWorktree(path.to_string()));
    let mut row = DetailRow::new(marker, glyph, text)
        .on_enter(enter)
        // `x` quiets this episode explicitly; a/R quiet them all.
        // No quiet-on-highlight: navigating the list must never
        // silently ack an item the user only meant to inspect.
        .action(
            'x',
            DetailAction::AckAttention {
                path: path.to_string(),
                reason: score.reason,
                since: score.since,
                episode: score.episode,
            },
        )
        .action('a', DetailAction::AckAllAttention)
        .action('R', DetailAction::AckAllAttention);
    if let Some(at) = score.since {
        row = row.note(format!("{} ago", thegn_core::util::age(at)));
    }
    row
}

/// The in-scope needs-you worktrees as grouped-list leaves, plus the set of
/// worktree paths they cover — the caller uses the set to suppress duplicate
/// Alert rows. Blocked → needs input, failing → failed, anything else finished.
fn needs_you_leaves(
    model: &FrameModel,
    now: i64,
) -> (Vec<notif_tree::Leaf>, std::collections::HashSet<String>) {
    use crate::sidebar::ActivityState;
    use notif_tree::{AckTarget, Leaf, NKind};
    use thegn_core::attention::{AttentionReason, AttentionScore, AttentionTier};
    let mut paths = std::collections::HashSet::new();
    let mut scored = crate::handlers::attention::needs_user_ordered(model);
    for row in &model.sidebar_rows {
        let Some(path) = row.worktree_path.as_deref() else {
            continue;
        };
        if !row.kind.is_worktree() || scored.iter().any(|(known, _)| known == path) {
            continue;
        }
        let (tier, reason) = match row.activity {
            ActivityState::Active => (AttentionTier::Working, AttentionReason::AgentWorking),
            ActivityState::Loading => (AttentionTier::Working, AttentionReason::Building),
            ActivityState::Failed => (AttentionTier::Failure, AttentionReason::AgentFailed),
            _ => continue,
        };
        if model
            .sidebar_status
            .attention
            .get(path)
            .is_some_and(|score| score.needs_user() || score.tier == AttentionTier::Failure)
        {
            continue;
        }
        scored.push((
            path.to_string(),
            AttentionScore {
                tier,
                reason,
                ..AttentionScore::default()
            },
        ));
    }
    let leaves = scored
        .into_iter()
        .map(|(path, score)| {
            paths.insert(path.clone());
            let row = attention_row(model, &path, score);
            let source = notif_tree::source_key(&path);
            Leaf {
                search: format!("{} {source}", row.text).to_lowercase(),
                key: format!("a:{path}"),
                kind: match score.tier {
                    AttentionTier::Blocked => NKind::NeedsInput,
                    AttentionTier::Failure => NKind::Failed,
                    _ => NKind::Finished,
                },
                source,
                ts: score.since,
                stale: notif_tree::is_stale(score.since, now),
                row,
                id: None,
                ack: Some(AckTarget {
                    path,
                    reason: score.reason,
                    since: score.since,
                    episode: score.episode,
                }),
            }
        })
        .collect();
    (leaves, paths)
}

/// The needs-you rows for worktrees in *other* repos — what the default scope
/// held back. Rendered as its own group so scoping stays honest: another repo's
/// failure is still one keystroke away, it just doesn't nag from here. Empty
/// when the "all" toggle is on (everything is then in scope).
fn other_repo_rows(model: &FrameModel) -> Vec<DetailRow> {
    crate::handlers::attention::needs_user_out_of_scope(model)
        .into_iter()
        .map(|(path, score)| attention_row(model, &path, score))
        .collect()
}

/// Greedy word wrap of a whole message to `width` columns, honouring its own
/// newlines, sanitising control characters and hard-breaking over-long words so
/// no text is ever dropped.
pub(crate) fn wrap_full_text(text: &str, width: usize) -> Vec<String> {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    let width = width.max(8);
    let mut out = Vec::new();
    for raw in display_cell_keep_newlines(text).lines() {
        let mut cur = String::new();
        for word in raw.split_whitespace() {
            let mut word = word.to_string();
            while UnicodeWidthStr::width(word.as_str()) > width {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                let mut head = String::new();
                let mut used = 0;
                let mut rest = word.chars();
                let mut tail = String::new();
                for c in rest.by_ref() {
                    let w = UnicodeWidthChar::width(c).unwrap_or(0);
                    if used + w > width {
                        tail.push(c);
                        break;
                    }
                    used += w;
                    head.push(c);
                }
                tail.extend(rest);
                out.push(head);
                word = tail;
            }
            let need =
                UnicodeWidthStr::width(cur.as_str()) + 1 + UnicodeWidthStr::width(word.as_str());
            if !cur.is_empty() && need > width {
                out.push(std::mem::take(&mut cur));
            }
            if !cur.is_empty() {
                cur.push(' ');
            }
            cur.push_str(&word);
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    out
}

/// [`display_cell`] that keeps `\n` so a multi-line message stays multi-line.
fn display_cell_keep_newlines(text: &str) -> String {
    text.split('\n')
        .map(display_cell)
        .collect::<Vec<_>>()
        .join("\n")
}

/// One inbox row for the Alerts / Notifications groups (log rows are handled by
/// [`logs_row`]). Enter jumps to the worktree; `x` dismisses (the row leaves
/// the list in place); `a` clears all. Navigating never marks anything read.
fn notification_row(n: &thegn_core::notification::Notification) -> DetailRow {
    let (glyph, marker) = notif_glyph(n.kind);
    let marker = if n.read { Tok::Slot(S::Ghost) } else { marker };
    // `created_at_ms` is epoch *seconds* (legacy misnomer), so `util::age` —
    // not a millisecond clock — gives the real age.
    let mut row = DetailRow::new(marker, glyph, display_cell(&n.message))
        .note(format!("{} ago", thegn_core::util::age(n.created_at_ms)));
    // Enter opens the full text (the row itself is truncated); the detail view
    // carries the jump-to-worktree row.
    row = row.on_enter(DetailAction::ShowNotification {
        message: n.message.clone(),
        age: thegn_core::util::age(n.created_at_ms),
        worktree: n.worktree_path.clone(),
    });
    if n.id != 0 {
        row = row.action('x', DetailAction::DismissNotification { id: n.id });
    }
    // Suggest-mode CI notifications carry the complete candidate identity in
    // their opaque source reference.  Evidence-ready rows expose the same
    // human-authorized action as the CI drill; all other notifications remain
    // generic and cannot accidentally dispatch a handoff.
    if let Some(candidate) = crate::ci_refresh::ci_autofix::fix_action_candidate(n) {
        row = row.action('f', DetailAction::CiAutofix { candidate });
    }
    // One clear/dismiss convention across every surface: `x` dismisses this row,
    // `a` clears all — and "all" is the same total clear (notifications read
    // AND live needs-you acked) from every row, or the ✋ chip relit on the next
    // hydration when `a` happened to land on a notification row.
    row.action('a', DetailAction::AckAllAttention)
}

/// The single dim Logs entry point. In dev mode (`surface_self_log_errors`) a
/// `log:thegn` notification exists and labels the row ("N errors in
/// thegn.log"); by default there is none, so it reads "open thegn.log". Always
/// dim — self-diagnostics are never a red user alert — and only ever one row
/// (the newest), so a flapping log can't stack duplicates.
fn logs_row(model: &FrameModel, notes: &[thegn_core::notification::Notification]) -> DetailRow {
    let log = notes.iter().find(|n| n.source_ref == "log:thegn");
    let text = log
        .map(|n| display_cell(&n.message))
        .unwrap_or_else(|| "open thegn.log".into());
    let mut row = DetailRow::new(Tok::Slot(S::Dim), "\u{2261}", text)
        .on_enter(DetailAction::ShowLog(model.panel.log_tail.clone()))
        .action('o', DetailAction::OpenLogPager)
        .action('a', DetailAction::AckAllAttention);
    if let Some(n) = log {
        row = row.note(format!("{} ago", thegn_core::util::age(n.created_at_ms)));
        if n.id != 0 {
            row = row.action('x', DetailAction::DismissNotification { id: n.id });
        }
    }
    row
}

/// The notification marker glyph + color — a thin caps-aware adapter over the
/// single core vocabulary ([`thegn_core::notification::NotificationKind::hued_glyph`]) so the overlay and
/// the panel inbox section can never diverge.
fn notif_glyph(kind: thegn_core::notification::NotificationKind) -> (&'static str, Tok) {
    let (glyph, hue) = kind.hued_glyph(crate::caps::active_glyphs());
    (glyph, Tok::Hue(hue))
}

#[cfg(test)]
#[path = "detail_tests.rs"]
mod tests;
