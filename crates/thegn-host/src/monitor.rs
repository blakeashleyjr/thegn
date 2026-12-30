//! The tabbed system-monitor modal.
//!
//! Lifecycle mirrors [`crate::pr_view::PrView`]: an `Option<MonitorOverlay>`
//! slot on the loop, fed `handle_key`, painted late over the composed frame,
//! dismissed on `Esc`/`q`. It draws [`crate::sections::Section`] stacks, the
//! same vocabulary the bar-item popups use.
//!
//! # Why this isn't a `DetailOverlay`
//!
//! [`crate::detail::DetailOverlay`] measures its scroll against the whole box,
//! and its key handler already forks every navigation key on whether the
//! content is an actionable list. A tab bar plus a footer means two more
//! reserved rows, and the monitor needs `g`/`s`/`[`/`]`/`Space` to stay global
//! while the Processes tab is simultaneously a sortable list. Threading both
//! through a function six live surfaces share is how the popups' scroll clamp
//! would regress — the failure mode `detail::sections`' doc comment exists to
//! warn about.
//!
//! # Live, but not a wake source
//!
//! [`MonitorOverlay::refresh`] rides the loop's existing stats drain, so an open
//! monitor adds no timer or wake source to the loop. The deep sampler thread
//! exists only while the monitor is open and parks while paused or covered.
//! Pausing freezes the *view* only: masthead history keeps filling underneath,
//! so resuming shows a continuous timeline rather than a gap. After its first
//! visible demand, the sampler parks across dismissal and resumes on reopen.

use std::fmt::Write as _;
use termwiz::input::{KeyCode, Modifiers};
use termwiz::surface::Surface;

use crate::chrome::{FrameModel, S};
use crate::compositor::Rect;
use crate::detail::StatusCtx;
use crate::layer::{self, Anchor, LayerSpec};
use crate::sections::{self, GraphStyle, Section};
use crate::seg::{Line, Seg, Tok, seg};
use crate::telemetry::{ScaleMode, Window};
use thegn_metrics::StatsSnapshot;

mod board;
mod build;
mod footer;
mod graphs;
pub(crate) mod history;
mod invalidation;
mod kit;
mod layout;
mod procs_columns;
pub(crate) mod procs_view;
#[cfg(test)]
mod snapshot;
pub(crate) mod state;
mod tabbar;
mod tabs;

pub(crate) use state::MonitorPrefs;

/// The view toggles the Processes tab's row list depends on. Bundled so the pure
/// [`procs_view::rows_with_invalid`] builder and the overlay share one input shape and cannot
/// disagree about which rows are shown.
#[derive(Debug, Clone)]
pub(crate) struct ProcSnapshotView {
    pub sort: ProcSort,
    pub desc: bool,
    pub filter: String,
    pub tree: bool,
}

/// A destructive action awaiting a `y`/`n` confirmation in the footer. Both
/// rungs name what they will do so a pane-owned build is recognizably thegn's
/// own before anything is signalled.
#[derive(Debug, Clone)]
enum Confirm {
    /// Choose a signal before the usual identity-checked confirmation.
    SignalMenu {
        pid: u32,
        start_time: u64,
        start_ticks: Option<u64>,
        label: String,
        cursor: usize,
    },
    /// Deliver TERM to the sampled process tree after explicit confirmation.
    SignalTree {
        label: String,
        targets: Vec<tabs::procs::FamilyEntry>,
        excluded: usize,
    },
    /// Deliver `stage` to a process.
    Signal {
        pid: u32,
        start_time: u64,
        start_ticks: Option<u64>,
        label: String,
        stage: crate::platform::ProcSignal,
    },
    /// Reclaim a worktree's `target/`.
    Clean {
        path: std::path::PathBuf,
        label: String,
    },
    Renice {
        pid: u32,
        start_time: u64,
        start_ticks: Option<u64>,
        label: String,
        current: i32,
        target: i32,
    },
    Ionice {
        pid: u32,
        start_time: u64,
        start_ticks: Option<u64>,
        label: String,
        current: crate::platform::IoClass,
        target: crate::platform::IoClass,
    },
}

/// An action the loop must perform on the overlay's behalf because it needs
/// resources the overlay doesn't hold (a background thread + the DB, a
/// lifecycle subprocess, or the pane/session tables). The signal action is NOT
/// here — it is a self-contained syscall the overlay makes directly, which is
/// what keeps it TUI-only with no external door.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitorAction {
    /// Reclaim the worktree's `target/` off the event loop, then refresh.
    CleanWorktree(std::path::PathBuf),
    /// A Containers-tab row action (stop/restart/remove/logs/shell). Dispatched
    /// by [`crate::monitor_action::dispatch`], which owns the subprocess and the
    /// pane it may open.
    Container(ContainerRequest),
}

/// Rows the chrome reserves inside the box: the tab bar on top, the key-hint
/// footer on the bottom. Cached into `body_rows` so the scroll clamp and the
/// renderer can never disagree about the viewport.
const CHROME_ROWS: usize = 2;

/// Widest window that still earns the fast (500ms) sampling cadence.
///
/// Past this a plot column already covers several samples, so the extra
/// resolution is invisible while the cost is not. With a configurable ladder
/// this is a *span* threshold rather than a variant check, so a new rung is
/// classified by how wide it is rather than by where it sits in a list.
const LIVE_WINDOW_MAX_SECS: u32 = 600;

/// Which metric family the monitor is showing.
///
/// Declaration order is tab-bar order. [`MonitorTab::visible`] filters families
/// the machine doesn't expose, and the digit keys index the *visible* list — so
/// on a desktop `2` is Memory rather than an empty Power tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MonitorTab {
    #[default]
    Overview,
    Cpu,
    Memory,
    Thermal,
    Network,
    Disk,
    Gpu,
    Power,
    Procs,
    /// thegn's containers across detected backends — stats + lifecycle on the
    /// owned ones. Hidden when no container engine is detected.
    Containers,
    /// Per-sink outbound notification delivery counters. Hidden until a sink
    /// is configured or a worker has reported a counter.
    Notifications,
}

impl MonitorTab {
    pub const ALL: [MonitorTab; 11] = [
        MonitorTab::Overview,
        MonitorTab::Cpu,
        MonitorTab::Memory,
        MonitorTab::Thermal,
        MonitorTab::Network,
        MonitorTab::Disk,
        MonitorTab::Gpu,
        MonitorTab::Power,
        MonitorTab::Procs,
        MonitorTab::Containers,
        MonitorTab::Notifications,
    ];

    pub fn index(self) -> usize {
        self as usize
    }

    pub fn label(self) -> &'static str {
        match self {
            MonitorTab::Overview => "Overview",
            MonitorTab::Cpu => "CPU",
            MonitorTab::Memory => "Memory",
            MonitorTab::Thermal => "Thermal",
            MonitorTab::Network => "Network",
            MonitorTab::Disk => "Disk",
            MonitorTab::Gpu => "GPU",
            MonitorTab::Power => "Power",
            MonitorTab::Procs => "Processes",
            MonitorTab::Containers => "Containers",
            MonitorTab::Notifications => "Notifications",
        }
    }

    /// Stable persistence slug. **Never the display label** — relabelling a tab
    /// must not orphan the preferences saved under it.
    pub fn key(self) -> &'static str {
        match self {
            MonitorTab::Overview => "overview",
            MonitorTab::Cpu => "cpu",
            MonitorTab::Memory => "mem",
            MonitorTab::Thermal => "temp",
            MonitorTab::Network => "net",
            MonitorTab::Disk => "disk",
            MonitorTab::Gpu => "gpu",
            MonitorTab::Power => "power",
            MonitorTab::Procs => "procs",
            MonitorTab::Containers => "containers",
            MonitorTab::Notifications => "notifications",
        }
    }

    pub fn from_key(s: &str) -> Option<MonitorTab> {
        MonitorTab::ALL.into_iter().find(|t| t.key() == s)
    }

    /// The masthead widget id this tab is the expansion of — the same strings
    /// `detail::widget_detail` dispatches on, so `↵` on a stat chip lands here.
    /// `None` for Processes, which has no bar widget.
    ///
    /// The inverse of [`MonitorTab::for_widget`]; a test pins the two together
    /// so the id lists can't drift.
    #[allow(dead_code)] // drift guard, see monitor_tests
    pub fn widget_id(self) -> Option<&'static str> {
        match self {
            MonitorTab::Overview => None,
            MonitorTab::Cpu => Some("cpu"),
            MonitorTab::Memory => Some("mem"),
            MonitorTab::Thermal => Some("temp"),
            MonitorTab::Network => Some("net"),
            MonitorTab::Disk => Some("disk"),
            MonitorTab::Gpu => Some("gpu"),
            MonitorTab::Power => Some("battery"),
            MonitorTab::Procs => None,
            MonitorTab::Containers => None,
            MonitorTab::Notifications => None,
        }
    }

    /// The tab a masthead widget expands into. Several widgets share a tab —
    /// `swap` and `freq` are rows on Memory and CPU rather than tabs of their
    /// own.
    pub fn for_widget(w: &str) -> Option<MonitorTab> {
        match w {
            "cpu" | "load" | "freq" => Some(MonitorTab::Cpu),
            "mem" | "swap" => Some(MonitorTab::Memory),
            "temp" => Some(MonitorTab::Thermal),
            "net" => Some(MonitorTab::Network),
            "disk" => Some(MonitorTab::Disk),
            "gpu" => Some(MonitorTab::Gpu),
            "battery" => Some(MonitorTab::Power),
            // Uptime is a system fact with no tab of its own; CPU is the
            // machine-overview tab, so that is where "tell me more" lands.
            "uptime" => Some(MonitorTab::Cpu),
            _ => None,
        }
    }

    /// Whether the tab draws any graph at all — what the footer gates its
    /// `[ ]` / `g` / `s` hints on.
    ///
    /// Processes and Containers emit only headings and a table (see
    /// `tabs::procs::procs`), so advertising a window, a graph style and a scale
    /// there names four keys with nothing to act on. The three toggles still
    /// *work* on those tabs — they write the same per-tab prefs — but nothing
    /// on screen moves, which is the bug.
    pub fn has_graphs(self) -> bool {
        !matches!(
            self,
            MonitorTab::Procs | MonitorTab::Containers | MonitorTab::Notifications
        )
    }

    pub fn visible(s: &StatsSnapshot, has_containers: bool) -> Vec<MonitorTab> {
        MonitorTab::ALL
            .into_iter()
            .filter(|t| t.present(s, has_containers))
            .collect()
    }

    pub fn visible_for(
        s: &StatsSnapshot,
        has_containers: bool,
        has_notifications: bool,
    ) -> Vec<MonitorTab> {
        let mut tabs = Self::visible(s, has_containers);
        if has_notifications {
            tabs.push(MonitorTab::Notifications);
        }
        tabs
    }
}

/// Processes-tab sort column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProcSort {
    #[default]
    Cpu,
    Rss,
    Name,
    Pid,
}

impl ProcSort {
    pub const ALL: [ProcSort; 4] = [ProcSort::Cpu, ProcSort::Rss, ProcSort::Name, ProcSort::Pid];

    pub fn label(self) -> &'static str {
        match self {
            ProcSort::Cpu => "cpu",
            ProcSort::Rss => "mem",
            ProcSort::Name => "name",
            ProcSort::Pid => "pid",
        }
    }

    pub fn key(self) -> &'static str {
        self.label()
    }

    pub fn from_key(s: &str) -> Option<ProcSort> {
        ProcSort::ALL.into_iter().find(|p| p.key() == s)
    }

    pub fn next(self) -> ProcSort {
        let i = ProcSort::ALL.iter().position(|p| *p == self).unwrap_or(0);
        ProcSort::ALL[(i + 1) % ProcSort::ALL.len()]
    }
}

/// The three toggles a single tab remembers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TabPrefs {
    pub style: GraphStyle,
    pub scale: ScaleMode,
    pub window: Window,
}

/// What a key delivered to the monitor meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorOutcome {
    Pending,
    Close,
    /// A persisted toggle changed: the loop saves [`MonitorOverlay::prefs`] and
    /// re-evaluates the sampler cadence (pause and the Processes tab both feed
    /// the ticker's gate atomics).
    PrefsChanged,
    /// A Containers-tab row action was requested. The loop pulls it with
    /// [`MonitorOverlay::take_action`] and dispatches it (lifecycle subprocess,
    /// or a pane for shell-in/logs) — the overlay can't reach the session/panes
    /// itself. Kept a unit variant so [`MonitorOutcome`] stays `Copy`.
    Action,
    /// `?` / `F1`: open the help overlay on the monitor's own page, leaving the
    /// monitor up behind it.
    ///
    /// A dedicated outcome rather than a [`MonitorOutcome::Passthrough`]:
    /// `help::open` resolves the page from the focus zone / open panel section
    /// (`help::context::resolve`), and the monitor is neither — it is a
    /// full-screen modal that owns the keyboard — so handing the key back would
    /// open help for whatever is focused *behind* the modal. The loop opens
    /// `overlay:monitor` explicitly instead.
    Help,
    /// **Not ours** — the loop should let the global keymap have this key
    /// instead of treating it as consumed.
    ///
    /// Every other outcome means "handled"; without this one the modal ate
    /// every chord it did not itself implement, which is why the chord that
    /// OPENS the monitor could never toggle it shut and `Ctrl-g` (key lock)
    /// closed the monitor instead of locking anything.
    Passthrough,
}

/// A lifecycle request raised from a Containers-tab row. Always for an OWNED
/// container — the tab offers actions only on rows where `ContainerInfo.ours`,
/// and the dispatch re-derives the [`OwnedContainer`](thegn_core::sandbox_manage::OwnedContainer)
/// witness (a foreign name yields none, so nothing runs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerRequest {
    pub kind: ContainerReqKind,
    pub name: String,
    /// The `ContainerInfo.backend` label (`"docker"`, `"podman"`,
    /// `"podman-rootful"`).
    pub backend: String,
    /// Whether the container was running or paused when the action was raised
    /// (drives the force-removal warning on the double-confirm).
    pub running: bool,
}

/// The row action kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerReqKind {
    Stop,
    Restart,
    /// Remove; `running` gates a second confirmation in the dispatcher.
    Remove,
    /// Tail logs into a pane.
    Logs,
    /// Shell into the container in a pane.
    Shell,
}

/// One Containers-tab row's identity, cached at rebuild so a key handler (which
/// has no model) can resolve `sel` to a container without re-reading the model.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ContainerRowMeta {
    name: String,
    backend: String,
    ours: bool,
    running: bool,
}

/// The tabbed system-monitor modal.
pub struct MonitorOverlay {
    tab: MonitorTab,
    /// Visible tabs, recomputed on every refresh. Tab-cycling and the digit
    /// keys index **this**, never [`MonitorTab::ALL`].
    tabs: Vec<MonitorTab>,
    prefs: MonitorPrefs,
    /// The active tab's rendered body. Owned — no model borrow is held across
    /// frames, the same contract the detail popups keep.
    body: Vec<Section>,
    /// Per-tab scroll offset, so leaving a tab and returning restores the
    /// reading position.
    scroll: [usize; MonitorTab::ALL.len()],
    /// Row cursor for the list tabs (Processes, Disk and Containers).
    sel: usize,
    /// Stack-relative y of each list row, from the builder — the single source
    /// [`Self::follow_row`] measures against, so the cursor and the scroll
    /// clamp can never disagree about where a row is.
    row_y: Vec<usize>,
    /// Whether the viewport should chase the cursor. Cleared by an explicit
    /// wheel scroll (the user took the viewport by hand), re-armed by any
    /// cursor key.
    follow: bool,
    /// Incremental filter over the Processes list (name/pid/owner). Transient —
    /// deliberately not persisted; a filter is per-session.
    filter: String,
    /// True while `/` filter input is capturing keystrokes.
    filtering: bool,
    /// The Processes rows currently displayed, in view order — the list `sel`
    /// indexes and the signal action reads. Recomputed on rebuild so the key
    /// handler never re-derives ordering out of step with the render.
    proc_rows: Vec<procs_view::ProcRow>,
    proc_invalid_terms: Vec<procs_view::procs_query::InvalidTerm>,
    proc_primed: bool,
    /// Unfiltered sampled process identities used by the TERM tree action.
    proc_family: Vec<tabs::procs::FamilyEntry>,
    lists: invalidation::Lists,
    /// The last body was Processes with these header/display-only inputs.
    process_body: Option<(u64, crate::model_eq::ProcessViewState, bool, bool)>,
    /// The Disk-tab worktree paths currently displayed, in row order — what the
    /// clean action targets. Recomputed on rebuild.
    disk_rows: Vec<build::DiskWtRow>,
    /// A pending y/n confirmation (signal or clean); owns the footer while set.
    confirm: Option<Confirm>,
    /// The pid we last SIGTERM'd, so a second signal on the same process offers
    /// SIGKILL as a distinct escalation.
    last_termed: Option<(u32, u64)>,
    /// A transient footer note (signal outcome, filter echo).
    status: Option<String>,
    /// Owned + foreign container rows behind the Containers tab, cached at
    /// rebuild so a key handler can resolve `sel` without a model borrow.
    container_rows: Vec<ContainerRowMeta>,
    container_inventory: Vec<thegn_core::sandbox::ContainerInfo>,
    container_footprint: Option<thegn_core::sandbox_manage::ContainerFootprint>,
    /// An action for the loop to perform (clean, or a Containers row action);
    /// drained via [`Self::take_action`]. ONE slot for both families — a key
    /// raises at most one action, and the loop drains after every keystroke.
    pending_action: Option<MonitorAction>,
    /// The container row armed for removal (first `x`); a second `x` on the
    /// same row — same name, backend and running state as the prompt showed —
    /// confirms. Any other key disarms it.
    remove_armed: Option<ContainerRowMeta>,
    /// A transient one-keystroke footer notice — the remove confirm prompt, or
    /// an action outcome the loop pushed via [`Self::set_notice`].
    notice: Option<String>,
    /// Frozen view. The recorder keeps running underneath.
    paused: bool,
    /// Frozen "now", so a paused plot doesn't drift rightwards each frame.
    frozen_now_ms: Option<u64>,
    /// The most recent wall clock the body was built against. Pausing pins
    /// `frozen_now_ms` to this, so the key handler needs no clock read.
    last_now_ms: u64,
    /// Wall-clock seconds the active tab's plots actually cover, when that is
    /// less than the requested window. Drives the footer's honest
    /// "1h · 4m of history" note; `None` once history fills the window.
    covered_secs: Option<f32>,
    cols: usize,
    rows: usize,
    screen: Rect,
    /// `rows - CHROME_ROWS`. What [`Self::scroll_max`] measures against.
    body_rows: usize,
    board: board::Board,
    gpu: tabs::gpu::view::GpuModel,
    overview: tabs::overview::OverviewModel,
    cpu: tabs::cpu::view::CpuModel,
    power: tabs::power::view::PowerModel,
    network: tabs::network::view::NetworkModel,
    memory: tabs::memory::view::MemoryModel,
    thermal: tabs::thermal::view::ThermalModel,
    disk: tabs::disk::view::DiskModel,
    containers: tabs::containers::view::ContainersModel,
}

/// Longest filter [`MonitorOverlay::open_filtered`] accepts.
const MAX_OPEN_FILTER_CHARS: usize = 128;

impl MonitorOverlay {
    /// Open at `tab`, sizing against `ctx.screen`.
    pub fn open(
        tab: MonitorTab,
        prefs: MonitorPrefs,
        model: &FrameModel,
        ctx: &StatusCtx,
    ) -> MonitorOverlay {
        Self::open_with_filter(tab, prefs, model, ctx, String::new())
    }

    /// Open at `tab` with the process filter pre-set (a popup row jumping to
    /// its processes). Control characters are dropped and the text is capped at
    /// [`MAX_OPEN_FILTER_CHARS`] before the first body build.
    pub fn open_filtered(
        tab: MonitorTab,
        prefs: MonitorPrefs,
        model: &FrameModel,
        ctx: &StatusCtx,
        filter: String,
    ) -> MonitorOverlay {
        let filter: String = filter
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_OPEN_FILTER_CHARS)
            .collect();
        Self::open_with_filter(tab, prefs, model, ctx, filter)
    }

    fn open_with_filter(
        tab: MonitorTab,
        prefs: MonitorPrefs,
        model: &FrameModel,
        ctx: &StatusCtx,
        filter: String,
    ) -> MonitorOverlay {
        let (cols, rows) = Self::dims(ctx.screen);
        let tabs = MonitorTab::visible_for(
            &model.stats,
            !model.containers.is_empty() || !model.containers_listed,
            model.notification_delivery_configured || model.notification_delivery.visible(),
        );
        // Opening at a tab this machine can't show would present an empty box;
        // fall back to the first real one.
        let tab = if tabs.contains(&tab) {
            tab
        } else {
            tabs.first().copied().unwrap_or(MonitorTab::Cpu)
        };
        let mut ov = MonitorOverlay {
            tab,
            tabs,
            prefs,
            body: Vec::new(),
            scroll: [0; MonitorTab::ALL.len()],
            sel: 0,
            row_y: Vec::new(),
            follow: true,
            filter,
            filtering: false,
            proc_rows: Vec::new(),
            proc_invalid_terms: Vec::new(),
            proc_primed: false,
            proc_family: Vec::new(),
            lists: invalidation::Lists::default(),
            process_body: None,
            disk_rows: Vec::new(),
            container_rows: Vec::new(),
            container_inventory: Vec::new(),
            container_footprint: None,
            confirm: None,
            last_termed: None,
            status: None,
            pending_action: None,
            remove_armed: None,
            notice: None,
            paused: false,
            frozen_now_ms: None,
            last_now_ms: ctx.now_ms.max(0) as u64,
            covered_secs: None,
            cols,
            rows,
            screen: ctx.screen,
            body_rows: rows.saturating_sub(CHROME_ROWS),
            board: board::Board::default(),
            gpu: tabs::gpu::view::GpuModel::default(),
            overview: tabs::overview::OverviewModel::default(),
            cpu: tabs::cpu::view::CpuModel::default(),
            power: tabs::power::view::PowerModel::default(),
            network: tabs::network::view::NetworkModel::default(),
            memory: tabs::memory::view::MemoryModel::default(),
            thermal: tabs::thermal::view::ThermalModel::default(),
            disk: tabs::disk::view::DiskModel::default(),
            containers: tabs::containers::view::ContainersModel::default(),
        };
        ov.rebuild(model, ctx, false);
        ov
    }

    /// Box interior size, clamped exactly the way `layer::box_dims` will clamp
    /// it. The two must agree: `rows` is what the scroll clamp measures content
    /// against, so leaving it at a size the layer then shrinks would strand the
    /// tail of a long tab out of reach.
    fn dims(screen: Rect) -> (usize, usize) {
        let cols = (screen.cols * 4 / 5)
            .max(56)
            .min(screen.cols.saturating_sub(6))
            .max(1);
        let rows = (screen.rows * 4 / 5)
            .max(16)
            .min(screen.rows.saturating_sub(3))
            .max(1);
        (cols, rows)
    }

    /// The active tab, for the loop's sampler gating.
    #[allow(dead_code)] // read by tests and future gating
    pub fn tab(&self) -> MonitorTab {
        self.tab
    }

    #[allow(dead_code)] // read by tests
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// True while the monitor wants live (fast-cadence) sampling: it is open,
    /// unpaused, and showing a window short enough for the extra resolution to
    /// be visible. An hour-wide plot gains nothing from 500ms samples.
    pub fn wants_live(&self) -> bool {
        !self.paused
            && self
                .prefs
                .tab(self.tab)
                .window
                .secs()
                .is_some_and(|s| s <= LIVE_WINDOW_MAX_SECS)
    }

    /// Whether the visible Memory tab consumes the targeted process readings.
    pub fn wants_process_metrics(&self) -> bool {
        !self.paused && self.tab == MonitorTab::Memory
    }

    /// True while the Processes tab is the live view — the gate for the
    /// expensive full process enumeration.
    pub fn wants_procs(&self) -> bool {
        self.tab == MonitorTab::Procs && !self.paused
    }

    /// True while the Containers tab is the live view — the gate for the
    /// expensive per-container `stats --no-stream` sampling (and the aggregate
    /// `df`). Closed monitor ⇒ false ⇒ no stats subprocess (the always-on cost
    /// this change removes).
    pub fn wants_container_stats(&self) -> bool {
        self.tab == MonitorTab::Containers && !self.paused
    }

    /// True while the monitor is showing the per-container rows.
    pub fn shows_containers(&self) -> bool {
        self.tab == MonitorTab::Containers
    }

    pub fn prefs(&self) -> &MonitorPrefs {
        &self.prefs
    }

    /// Sampler work required by the panels placed in the current monitor body.
    pub fn demand(&self, base_ms: u32) -> crate::monitor_sampler::Demand {
        let view = self.view();
        self.board.demand(&view, self.body_rect(), base_ms)
    }

    fn view(&self) -> board::ActiveView<'_> {
        match self.tab {
            MonitorTab::Cpu => {
                board::ActiveView::Cpu(tabs::cpu::view::CpuView::with_cursor(&self.cpu, self.sel))
            }
            MonitorTab::Gpu if !self.gpu.has_engine_devices() => {
                board::ActiveView::SectionStack(board::SectionStackTab)
            }
            MonitorTab::Gpu => board::ActiveView::Gpu(tabs::gpu::view::GpuView(&self.gpu)),
            MonitorTab::Power => {
                board::ActiveView::Power(tabs::power::view::PowerView(&self.power))
            }
            MonitorTab::Network => {
                board::ActiveView::Network(tabs::network::view::NetworkView(&self.network))
            }
            MonitorTab::Memory => {
                board::ActiveView::Memory(tabs::memory::view::MemoryView(&self.memory))
            }
            MonitorTab::Thermal => {
                board::ActiveView::Thermal(tabs::thermal::view::ThermalView(&self.thermal))
            }
            MonitorTab::Disk => board::ActiveView::Disk(tabs::disk::view::DiskView::new(
                &self.disk,
                &self.disk_rows,
                self.sel,
            )),
            MonitorTab::Containers => {
                board::ActiveView::Containers(tabs::containers::view::ContainersView::new(
                    &self.containers,
                    &self.container_inventory,
                    self.container_footprint,
                    self.sel,
                ))
            }
            _ => board::ActiveView::for_tab(self.tab, &self.overview),
        }
    }

    /// Copy the latest pooled frame before the sampler reuses it. Pausing freezes
    /// the active owned board model; only a visible live board needs repaint.
    pub fn ingest_frame(&mut self, frame: &thegn_metrics::collect::frame::MonitorFrame) -> bool {
        if self.paused {
            return false;
        }
        if self.tab == MonitorTab::Cpu {
            self.cpu.absorb_frame(frame);
            return true;
        }
        if self.tab == MonitorTab::Gpu {
            self.gpu.absorb_frame(frame);
            return true;
        }
        if self.tab == MonitorTab::Power {
            self.power.absorb_frame(frame);
            return true;
        }
        if self.tab == MonitorTab::Network {
            self.network.absorb_frame(frame);
            return true;
        }
        if self.tab == MonitorTab::Memory {
            self.memory.absorb_frame(frame);
            return true;
        }
        if self.tab == MonitorTab::Thermal {
            self.thermal.absorb_frame(frame);
            return true;
        }
        if self.tab == MonitorTab::Disk {
            self.disk.absorb_frame(frame);
            return true;
        }
        if self.tab == MonitorTab::Containers {
            self.containers.absorb_frame(frame);
            return true;
        }
        self.overview.absorb_frame(frame);
        self.tab == MonitorTab::Overview
    }

    /// Drain a pending loop-side action (a Disk-tab clean, or a Containers-tab
    /// row action), if any. Called by the loop after every key so the overlay
    /// never touches the DB, spawns a subprocess, or opens a pane itself.
    pub fn take_action(&mut self) -> Option<MonitorAction> {
        self.pending_action.take()
    }

    /// The Processes list's current view toggles, for [`procs_view::rows_with_invalid`].
    fn proc_view(&self) -> ProcSnapshotView {
        ProcSnapshotView {
            sort: self.prefs.proc_sort,
            desc: self.prefs.proc_desc,
            filter: self.filter.clone(),
            tree: self.prefs.proc_tree,
        }
    }

    /// Rebuild the active tab's body from current data.
    fn rebuild(&mut self, model: &FrameModel, ctx: &StatusCtx, preserve_process: bool) {
        #[cfg(test)]
        crate::proc_workload_alloc::body();
        let live_now = ctx.now_ms.max(0) as u64;
        self.last_now_ms = live_now;
        let now = self.frozen_now_ms.unwrap_or(live_now);
        if !self.paused && self.tab == MonitorTab::Memory {
            let prefs = self.prefs.tab(MonitorTab::Memory);
            self.memory
                .absorb_history(ctx.hist, prefs.window, prefs.scale, now);
        }
        if !self.paused && self.tab == MonitorTab::Cpu {
            let prefs = self.prefs.tab(MonitorTab::Cpu);
            self.cpu
                .absorb_history(ctx.hist, prefs.window, prefs.scale, now);
        }
        if !self.paused && self.tab == MonitorTab::Power {
            let prefs = self.prefs.tab(MonitorTab::Power);
            self.power
                .absorb_history(ctx.hist, prefs.window, prefs.scale, now);
        }
        if !self.paused && self.tab == MonitorTab::Network {
            let prefs = self.prefs.tab(MonitorTab::Network);
            self.network
                .absorb_history(ctx.hist, prefs.window, prefs.scale, now);
        }
        if !self.paused && self.tab == MonitorTab::Overview {
            self.overview.absorb_stats(&model.stats);
            self.overview.absorb_container_count(model.containers.len());
            let prefs = self.prefs.tab(MonitorTab::Overview);
            self.overview
                .absorb_history(ctx.hist, prefs.window, prefs.scale, now);
        }
        if !self.paused && self.tab == MonitorTab::Thermal {
            let prefs = self.prefs.tab(MonitorTab::Thermal);
            self.thermal
                .absorb_history(ctx.hist, prefs.window, prefs.scale, now);
        }
        if !self.paused && self.tab == MonitorTab::Disk {
            let prefs = self.prefs.tab(MonitorTab::Disk);
            self.disk
                .absorb_history(ctx.hist, prefs.window, prefs.scale, now);
        }
        // Only the active list is derived, and navigation/geometry changes do
        // not re-sort an unchanged process snapshot. Identity remains sampled.
        self.refresh_active_rows(model, now / 1000, preserve_process);
        self.proc_primed = model.procs.primed;
        // Container row identities for the key handler (the same order the
        // builder renders `model.containers` in), so a key resolves `sel`
        // without a model borrow.
        if self.tab == MonitorTab::Containers {
            self.container_rows = tabs::containers::row_meta(model);
            self.container_inventory.clone_from(&model.containers);
            self.container_footprint = model.container_footprint;
        }
        self.clamp_sel();
        // Bind the build to a local so the immutable borrows of `self.proc_rows`
        // / `self.filter` in the argument end before `self.body` is assigned.
        let b = build::tab(build::TabInput {
            tab: self.tab,
            model,
            hist: ctx.hist,
            prefs: self.prefs.tab(self.tab),
            cols: self.cols,
            now_ms: now,
            sel: self.sel,
            filter: &self.filter,
            filtering: self.filtering,
            tree: self.prefs.proc_tree,
            proc_sort: self.prefs.proc_sort,
            proc_desc: self.prefs.proc_desc,
            proc_rows: &self.proc_rows,
            proc_invalid_terms: &self.proc_invalid_terms,
            proc_primed: model.procs.primed,
            disk_rows: &self.disk_rows,
            disk_eta: ctx.hist.disk_fill_eta(),
        });
        self.body = b.sections;
        self.row_y = b.row_y;
        self.process_body = (self.tab == MonitorTab::Procs).then_some((
            model.process_revision,
            model.process_state,
            model.procs_enabled(),
            self.filtering,
        ));
        self.covered_secs = ctx.hist.coverage_secs(now, self.prefs.tab(self.tab).window);
        self.clamp();
        // After the clamp, so a stack that just shrank is bounded before the
        // cursor pulls the viewport anywhere.
        if self.follow {
            self.follow_row();
        }
    }

    /// Scroll the minimum distance that brings `sel` into the viewport. A no-op
    /// on a tab with no row cursor (`row_y` is empty there).
    ///
    /// This is the safety half of the row cursor: `x` on Processes/Disk acts on
    /// `sel`, so the row it targets must be the row on screen.
    fn follow_row(&mut self) {
        let Some(&y) = self.row_y.get(self.sel) else {
            return;
        };
        // Read both bounds BEFORE the mutable borrow of the scroll slot.
        let (max, rows) = (self.scroll_max(), self.body_rows);
        let s = &mut self.scroll[self.tab.index()];
        if y < *s {
            *s = y;
        } else if rows > 0 && y >= *s + rows {
            *s = y + 1 - rows;
        }
        *s = (*s).min(max);
    }

    /// Keep the row cursor inside the current list tab's rows. The list shrinks
    /// under the user (a process exits, a worktree is cleaned, a container is
    /// removed), and a stranded cursor would act on the wrong row or none.
    fn clamp_sel(&mut self) {
        let len = self.row_len();
        self.sel = self.sel.min(len.saturating_sub(1));
    }

    /// Keep the viewport and row cursor inside the current body. The stack can
    /// shrink under the user (a disk unmounts, a process exits), and stranding
    /// the viewport past the end would look like a frozen modal.
    fn clamp(&mut self) {
        let max = self.scroll_max();
        let s = &mut self.scroll[self.tab.index()];
        *s = (*s).min(max);
    }

    fn scroll_max(&self) -> usize {
        sections::stack_height(&self.body).saturating_sub(self.body_rows)
    }

    fn scroll(&self) -> usize {
        self.scroll[self.tab.index()]
    }

    fn scroll_by(&mut self, delta: isize) {
        let max = self.scroll_max() as isize;
        let s = &mut self.scroll[self.tab.index()];
        *s = (*s as isize + delta).clamp(0, max) as usize;
    }

    /// Wheel scrolling, for the mouse path.
    ///
    /// Takes the viewport out of follow mode: the user moved it by hand, and
    /// yanking it back to the cursor on the next live sample would make the
    /// list unreadable. Any cursor key re-arms following.
    pub fn wheel(&mut self, delta: isize) {
        self.follow = false;
        self.scroll_by(delta);
    }

    /// Rebuild after a key that changed what should be on screen — a tab
    /// switch, a style/scale/window toggle, a re-sort.
    ///
    /// Distinct from [`Self::refresh`] because it must run **even while
    /// paused**: freezing the data must not freeze the navigation. It rebuilds
    /// against the frozen clock, so a paused plot still shows the instant it
    /// was paused at.
    pub fn rebuild_after_key(&mut self, model: &FrameModel, ctx: &StatusCtx) {
        self.resize(ctx.screen);
        self.rebuild(model, ctx, false);
    }

    /// Rebuild in place from fresh data. Returns `true` when it repainted.
    ///
    /// Called from the loop's stats drain — the same drain
    /// `detail::status_modal::refresh_open` already rides — so an open monitor
    /// costs no new wake source. A paused monitor returns immediately and
    /// touches nothing, which is also what keeps a frozen picture from
    /// re-dirtying the frame at the sample rate.
    pub fn refresh(&mut self, model: &FrameModel, ctx: &StatusCtx) -> bool {
        if self.paused {
            return false;
        }
        let geometry_changed = (self.cols, self.rows) != Self::dims(ctx.screen);
        self.resize(ctx.screen);
        let tabs = MonitorTab::visible_for(
            &model.stats,
            !model.containers.is_empty() || !model.containers_listed,
            model.notification_delivery_configured || model.notification_delivery.visible(),
        );
        let tabs_changed = tabs != self.tabs;
        self.tabs = tabs;
        if !self.tabs.contains(&self.tab) {
            self.board = board::Board::default();
            self.tab = self.tabs.first().copied().unwrap_or(MonitorTab::Cpu);
        }
        if self.tab == MonitorTab::Procs
            && !geometry_changed
            && !tabs_changed
            && self.process_rows_current(model)
            && self.process_body
                == Some((
                    model.process_revision,
                    model.process_state,
                    model.procs_enabled(),
                    self.filtering,
                ))
        {
            self.last_now_ms = ctx.now_ms.max(0) as u64;
            let coverage = ctx
                .hist
                .coverage_secs(self.last_now_ms, self.prefs.tab(self.tab).window);
            let note_changed =
                self.coverage_marker(self.covered_secs) != self.coverage_marker(coverage);
            self.covered_secs = coverage;
            // Existing coverage text can advance without rebuilding rows/body.
            return note_changed;
        }
        // Graph tabs retain existing history/time cadence. Their row caches
        // are independent; a cached disk order never freezes displayed ages.
        self.rebuild(model, ctx, self.tab == MonitorTab::Procs);
        true
    }

    /// Reflow owned content on a terminal resize, including while paused.
    /// This event needs no model or clock: newer sampled data remains separate.
    pub fn reflow_geometry(&mut self, screen: Rect) -> bool {
        if (self.cols, self.rows) == Self::dims(screen) {
            return false;
        }
        self.resize(screen);
        if self.tab == MonitorTab::Procs {
            #[cfg(test)]
            crate::proc_workload_alloc::body();
            build::reflow_process_geometry(
                &mut self.body,
                &self.proc_rows,
                self.prefs.proc_tree,
                self.cols,
                self.proc_primed,
            );
        }
        self.clamp();
        if self.follow {
            self.follow_row();
        }
        true
    }

    /// Update cached dimensions; content reflow/rebuild is the caller's job.
    fn resize(&mut self, screen: Rect) {
        self.screen = screen;
        let (cols, rows) = Self::dims(screen);
        if (cols, rows) != (self.cols, self.rows) {
            self.cols = cols;
            self.rows = rows;
            self.body_rows = rows.saturating_sub(CHROME_ROWS);
        }
    }

    fn switch(&mut self, delta: isize) {
        if self.tabs.is_empty() {
            return;
        }
        let n = self.tabs.len() as isize;
        let cur = self.tabs.iter().position(|t| *t == self.tab).unwrap_or(0) as isize;
        let tab = self.tabs[(((cur + delta) % n + n) % n) as usize];
        if tab != self.tab {
            self.board = board::Board::default();
        }
        self.tab = tab;
        self.sel = 0;
        self.follow = true;
        self.remember_tab();
    }

    /// Record the tab the monitor should reopen on.
    ///
    /// `MonitorPrefs::last_tab` is persisted and read back by the loop when it
    /// reopens the overlay, but nothing ever wrote it — so "reopen where you
    /// left off" always reopened on CPU. Called from every path that moves the
    /// tab (the arrows/Tab and the digits).
    fn remember_tab(&mut self) {
        self.prefs.last_tab = self.tab;
    }

    fn body_rect(&self) -> Rect {
        self.body_rect_at(self.screen)
    }

    fn body_rect_at(&self, screen: Rect) -> Rect {
        let Some(outer) = layer::box_rect(&self.spec(), screen) else {
            return Rect::full(0, 0);
        };
        let inner = Rect {
            x: outer.x + 2,
            y: outer.y + 1,
            cols: outer.cols.saturating_sub(4),
            rows: outer.rows.saturating_sub(2),
        };
        Rect {
            x: inner.x,
            y: inner.y + 1,
            cols: inner.cols,
            rows: inner.rows.saturating_sub(CHROME_ROWS),
        }
    }

    fn placed_panels(&self) -> Vec<layout::Placed> {
        self.board.placed(&self.view(), self.body_rect())
    }
}

/// Whether the ticker should sample at its fast half-tick: only while a human
/// is looking at a live metrics surface, including process attribution.
///
/// Pausing the monitor therefore *reduces* the wake rate back to the configured
/// cadence, and closing it drops the fast path entirely — the 0%-idle contract
/// holds by construction rather than by remembering to clear a flag.
pub fn wants_live_stats(
    telemetry_section_open: bool,
    process_attribution_open: bool,
    monitor: Option<&MonitorOverlay>,
    obscured: bool,
) -> bool {
    telemetry_section_open
        || process_attribution_open
        || (!obscured && monitor.is_some_and(|m| m.wants_live()))
}

/// Whether targeted self/daemon/child readings have an active consumer.
pub fn wants_process_metrics(
    status_open: bool,
    attribution_open: bool,
    monitor: Option<&MonitorOverlay>,
    obscured: bool,
) -> bool {
    status_open
        || attribution_open
        || (!obscured && monitor.is_some_and(MonitorOverlay::wants_process_metrics))
}

/// Whether the ticker should run the expensive full process enumeration.
///
/// `cfg_enabled` is `[monitor] processes`, the kill switch for a machine where
/// the sweep is too costly.
pub fn wants_process_scan(monitor: Option<&MonitorOverlay>, cfg_enabled: bool) -> bool {
    cfg_enabled && monitor.is_some_and(|m| m.wants_procs())
}

/// Reclaim a worktree's `target/` off the event loop (the manual sibling of
/// `[disk] auto_clean_on_merge`), drop its now-stale size-cache row, and pulse
/// the waker so the sidebar/monitor repaint. Background QoS — housekeeping, not
/// interactive. A clean that fails *while running* is logged, never a crash.
///
/// Returns `Err` when the worker thread could not even be spawned. The user has
/// already CONFIRMED a destructive action by this point, so "nothing happened"
/// must not read as "it worked": the caller surfaces the failure, and it is
/// logged here beside `clean_target`'s own failures.
pub fn spawn_clean(
    path: std::path::PathBuf,
    waker: termwiz::terminal::TerminalWaker,
) -> std::io::Result<()> {
    let shown = path.display().to_string();
    thegn_core::thread_name::try_spawn_named("thegn-mon-clean", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        // The worktree can move to another host after the row was drawn. Its
        // cached size then describes that host, so neither is touched here.
        match thegn_core::remote::GitLoc::for_worktree_op(&path, "clean target/") {
            Ok(loc) if !loc.is_remote() => {}
            Ok(_) => {
                tracing::warn!(
                    target: "thegn::disk", path = %path.display(),
                    "monitor clean refused: target/ is on another host"
                );
                return;
            }
            Err(e) => {
                tracing::warn!(
                    target: "thegn::disk", path = %path.display(), "monitor clean refused: {e}"
                );
                return;
            }
        }
        match thegn_core::worktree::clean_target(&path) {
            Ok(reclaimed) => {
                // Drop the stale badge immediately; the next disk scan
                // remeasures. best-effort: the DB is a cache.
                if let Ok(db) = thegn_core::db::Db::open() {
                    use thegn_core::store::WorktreeAuxStore;
                    let _ = db.delete_worktree_disk(&path.to_string_lossy()); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                }
                tracing::info!(
                    target: "thegn::disk", path = %path.display(), reclaimed,
                    "monitor cleaned worktree target/"
                );
            }
            Err(e) => tracing::warn!(
                target: "thegn::disk", path = %path.display(), "monitor clean failed: {e}"
            ),
        }
        let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
    })
    .map(|_| ())
    .inspect_err(|e| {
        tracing::warn!(
            target: "thegn::disk", path = %shown,
            "monitor clean thread could not be spawned: {e}"
        );
    })
}

/// Whether a per-container-stats surface is visible, so the ambient container
/// tick should enrich its `ps` with `stats`/`df`. True while the monitor's
/// Containers tab is live, OR the Sandbox panel section is open (its expanded
/// stats show per-container numbers too). Closed ⇒ the tick keeps only the
/// cheap listing — the visibility gate that removes the standing `stats` cost.
pub fn wants_container_stats(monitor: Option<&MonitorOverlay>, sandbox_section_open: bool) -> bool {
    sandbox_section_open || monitor.is_some_and(|m| m.wants_container_stats())
}

// --- Key handling --------------------------------------------------------

impl MonitorOverlay {
    /// Dispatch one key.
    ///
    /// Order is modifiers → close → tab switch → global toggles → navigation →
    /// per-tab. The per-tab arm runs **last** on purpose: a future row action
    /// can then never shadow a global key, and the Processes tab's sort letters
    /// cannot swallow `g`/`s`/`q`.
    pub fn handle_key(&mut self, key: &KeyCode, mods: Modifiers) -> MonitorOutcome {
        // ORDER (deliberate, three steps):
        //
        // (a) The one-keystroke footer notice clears FIRST. Any key dismisses
        //     it, in every mode — a notice is pure display, so clearing it can
        //     never change what the key then means.
        // (b) A pending remove arm is consumed before the two sub-modes see
        //     input, so every event except a plain Containers-tab x ends it.
        // (c) The two sub-modes own every unmodified key while active, so a `/`
        //     filter or a y/n confirmation is never half-swallowed by global
        //     handlers. Modifier chords are resolved first, below.
        self.notice = None;
        // Only an unmodified x on the Containers tab can complete a pending
        // remove confirmation. Consume the arm for every other event, including
        // modified x keys and keys handled by a filter/confirmation sub-mode.
        if self.tab != MonitorTab::Containers
            || mods != Modifiers::NONE
            || !matches!(key, KeyCode::Char('x'))
        {
            self.remove_armed = None;
        }
        // Alt/Super chords belong to the compositor, not to us — and that means
        // HANDING THEM BACK, not swallowing them. Checked before CTRL so a
        // `Ctrl Alt …` chord (the monitor's own open chord among them) passes
        // too, which is what lets the opening chord toggle the modal shut.
        //
        // Both modifier arms run BEFORE the sub-modes: those match bare
        // characters without looking at modifiers, so a chord reaching them
        // was read as its letter. `Ctrl-C` in the signal menu sent SIGCONT
        // (`c`) instead of getting the user out, `Ctrl-Y` confirmed a pending
        // KILL, and a filter swallowed `Ctrl-W` as a typed `w`.
        if mods.intersects(Modifiers::ALT | Modifiers::SUPER) {
            return MonitorOutcome::Passthrough;
        }
        if mods.contains(Modifiers::CTRL) {
            return match key {
                // Ctrl-C is the universal "get me out of here".
                KeyCode::Char('c' | 'C') => MonitorOutcome::Close,
                // Ctrl-G is the global key-lock toggle; closing the monitor was
                // never what it meant. Hand it back.
                KeyCode::Char('g' | 'G') => MonitorOutcome::Passthrough,
                _ => MonitorOutcome::Pending,
            };
        }
        if self.filtering {
            return self.filter_key(key);
        }
        if self.confirm.is_some() {
            return self.confirm_key(key);
        }
        if crate::input::is_escape_key(key) {
            // An applied filter is the most local active state: Esc clears it
            // before it unzooms or closes (openspec "Escape unwinds monitor
            // state"). Closing would discard it with the overlay anyway. Only
            // on Processes, where the filter is visible: elsewhere it is not
            // the state in front of the user.
            if self.tab == MonitorTab::Procs && !self.filter.trim().is_empty() {
                self.filter.clear();
                self.sel = 0;
                self.follow = true;
                return MonitorOutcome::Pending;
            }
            return match self.board.esc() {
                board::EscOutcome::Unzoomed => MonitorOutcome::Pending,
                board::EscOutcome::Close => MonitorOutcome::Close,
            };
        }
        let shift = mods.contains(Modifiers::SHIFT);
        let page = self.body_rows.saturating_sub(1).max(1) as isize;

        match key {
            KeyCode::Char('q') => MonitorOutcome::Close,

            // --- Help ---
            // Up here with the other global keys, so the Processes tab's sort
            // letters (the per-tab arm, last) cannot shadow it — and below the
            // filter/confirm early-returns above, so a `?` typed into a filter
            // query still lands in the query.
            KeyCode::Char('?') | KeyCode::Function(1) => MonitorOutcome::Help,

            // --- Tabs ---
            // `PrefsChanged`, not `Pending`: the tab IS a persisted preference
            // (`MonitorPrefs::last_tab`, what the next open lands on), and that
            // outcome is the loop's only door to saving prefs — the same one the
            // window/style/scale toggles use.
            KeyCode::Tab if shift => {
                self.switch(-1);
                MonitorOutcome::PrefsChanged
            }
            KeyCode::Tab | KeyCode::Char('\t') => {
                self.switch(1);
                MonitorOutcome::PrefsChanged
            }
            KeyCode::RightArrow | KeyCode::Char('l') => {
                self.switch(1);
                MonitorOutcome::PrefsChanged
            }
            KeyCode::LeftArrow | KeyCode::Char('h') => {
                self.switch(-1);
                MonitorOutcome::PrefsChanged
            }
            // Digits index the VISIBLE tabs, so `2` means the same thing on a
            // laptop and a GPU-less server, and `0` reaches the tenth — the
            // last tab is no longer unreachable on a machine that shows every
            // family. Out of range is a no-op. ONE arm: the char→index mapping
            // is `tabbar::index_of`, the inverse of the digit the bar draws, so
            // the key and the label can never disagree.
            KeyCode::Char(c @ '0'..='9') => {
                if let Some(t) = tabbar::index_of(*c).and_then(|i| self.tabs.get(i).copied()) {
                    if t != self.tab {
                        self.board = board::Board::default();
                    }
                    self.tab = t;
                    self.sel = 0;
                    self.follow = true;
                    self.remember_tab();
                    return MonitorOutcome::PrefsChanged;
                }
                MonitorOutcome::Pending
            }

            // --- Global toggles ---
            // `Space` is pause, NOT page-down (PgDn pages). A monitor you can't
            // freeze is one you can't read a spike off.
            KeyCode::Char(' ') => {
                self.paused = !self.paused;
                if self.paused {
                    // Pin "now" so the frozen plot doesn't creep rightwards.
                    self.frozen_now_ms = Some(self.last_now_ms);
                } else {
                    self.frozen_now_ms = None;
                }
                MonitorOutcome::PrefsChanged
            }
            // `g` is graph style, so go-to-top is Home/`G` only.
            KeyCode::Char('g') => {
                let p = self.prefs.tab_mut(self.tab);
                p.style = p.style.next();
                MonitorOutcome::PrefsChanged
            }
            // `s` is scale — global across every tab, which is why the
            // Processes sort keys are c/m/n/r and never `s`.
            KeyCode::Char('s') => {
                let p = self.prefs.tab_mut(self.tab);
                p.scale = p.scale.next();
                MonitorOutcome::PrefsChanged
            }
            KeyCode::Char('[') => {
                self.prefs.narrow(self.tab);
                MonitorOutcome::PrefsChanged
            }
            KeyCode::Char(']') => {
                self.prefs.widen(self.tab);
                MonitorOutcome::PrefsChanged
            }
            // --- Navigation ---
            KeyCode::DownArrow | KeyCode::Char('j') => {
                self.nav(1);
                MonitorOutcome::Pending
            }
            KeyCode::UpArrow | KeyCode::Char('k') => {
                self.nav(-1);
                MonitorOutcome::Pending
            }
            KeyCode::PageDown => {
                self.nav(page);
                MonitorOutcome::Pending
            }
            KeyCode::PageUp => {
                self.nav(-page);
                MonitorOutcome::Pending
            }
            // Home/End move the CURSOR on a list tab and let `follow_row` place
            // the viewport; on a graph tab there is no cursor, so they move the
            // viewport directly. `End` used to move the viewport and leave `sel`
            // behind, which is how the two drifted apart.
            // An empty list has no cursor either, so it scrolls like a graph
            // tab — the same split `nav` makes for the other movement keys.
            KeyCode::Home => {
                self.sel = 0;
                self.follow = true;
                if !self.has_row_cursor() {
                    self.scroll[self.tab.index()] = 0;
                }
                MonitorOutcome::Pending
            }
            KeyCode::End | KeyCode::Char('G') => {
                if self.has_row_cursor() {
                    self.sel = self.row_len().saturating_sub(1);
                    self.follow = true;
                } else {
                    self.scroll[self.tab.index()] = self.scroll_max();
                }
                MonitorOutcome::Pending
            }

            KeyCode::Char('f') => {
                let placed = self.placed_panels();
                self.board.focus_next(&placed);
                MonitorOutcome::Pending
            }
            KeyCode::Char('F') => {
                let placed = self.placed_panels();
                self.board.focus_prev(&placed);
                MonitorOutcome::Pending
            }
            KeyCode::Char('z') => {
                let placed = self.placed_panels();
                self.board.toggle_zoom(&placed);
                MonitorOutcome::Pending
            }

            // Tab-specific keys run last so they cannot shadow global keys.
            _ => self.tab_key(key),
        }
    }

    /// On a list tab the cursor IS the navigation: move `sel` and let
    /// [`Self::follow_row`] place the viewport on the rebuild. On a graph tab
    /// (or an empty list) there is no cursor, so the keys scroll directly.
    ///
    /// The two used to happen together — `sel` moved AND the viewport scrolled
    /// by the same delta — but they clamp against different bounds (`row_len`
    /// vs `stack_height - body_rows`) and the list tables sit below graphs and
    /// grids, so they drifted out of phase immediately. That is a **safety**
    /// bug, not a cosmetic one: `x` on Processes signals `proc_rows[sel]` and
    /// `x` on Disk cleans `disk_rows[sel]`, so an independently-scrolling
    /// viewport retargets a destructive key while the user is looking somewhere
    /// else. Moving only the cursor makes "what `x` acts on" and "what is on
    /// screen" the same row by construction.
    fn nav(&mut self, delta: isize) {
        // Clamp at BOTH ends against the list's own row count — a cursor past
        // the last row would act on nothing, or on a row that scrolled away.
        if self.has_row_cursor() {
            let max = self.row_len().saturating_sub(1) as isize;
            self.sel = (self.sel as isize + delta).clamp(0, max) as usize;
            self.follow = true;
            return;
        }
        self.scroll_by(delta);
    }

    /// Whether the movement keys drive a row cursor rather than the viewport:
    /// a list tab that currently has at least one row.
    fn has_row_cursor(&self) -> bool {
        self.is_list_tab() && self.row_len() > 0
    }

    /// Filter-input sub-mode: edit `self.filter`, or leave it. Every key is
    /// consumed here so a typed `q`/`g`/`s` lands in the query, not the global
    /// handlers.
    fn filter_key(&mut self, key: &KeyCode) -> MonitorOutcome {
        if crate::input::is_escape_key(key) {
            // Esc cancels the filter (and clears it), rather than closing the
            // monitor — you back out of the filter first.
            self.filtering = false;
            self.filter.clear();
            self.sel = 0;
            return MonitorOutcome::Pending;
        }
        match key {
            KeyCode::Enter | KeyCode::Char('\r' | '\n') => {
                // Accept: keep the filter applied, leave input mode.
                self.filtering = false;
            }
            KeyCode::Backspace => {
                self.filter.pop();
                self.sel = 0;
            }
            KeyCode::Char(c) if !c.is_control() => {
                self.filter.push(*c);
                self.sel = 0;
            }
            _ => {}
        }
        MonitorOutcome::Pending
    }

    /// Confirmation sub-mode: `y` performs, `n`/Esc cancels, anything else
    /// leaves the prompt standing.
    fn confirm_key(&mut self, key: &KeyCode) -> MonitorOutcome {
        if matches!(self.confirm.as_ref(), Some(Confirm::SignalMenu { .. })) {
            let picked = if let Some(Confirm::SignalMenu { cursor, .. }) = self.confirm.as_mut() {
                match key {
                    KeyCode::UpArrow => {
                        *cursor = cursor.saturating_sub(1);
                        None
                    }
                    KeyCode::DownArrow => {
                        *cursor = cursor
                            .saturating_add(1)
                            .min(tabs::procs::menu_len().saturating_sub(1));
                        None
                    }
                    KeyCode::Enter | KeyCode::Char('\r' | '\n') => tabs::procs::menu_pick(*cursor),
                    KeyCode::Char(c) => tabs::procs::menu_pick_key(*c),
                    _ => None,
                }
            } else {
                None
            };
            if let Some(pick) = picked
                && let Some(Confirm::SignalMenu {
                    pid,
                    start_time,
                    start_ticks,
                    label,
                    ..
                }) = self.confirm.take()
            {
                match pick {
                    tabs::procs::MenuPick::Signal(stage) if stage.needs_confirm() => {
                        self.confirm = Some(Confirm::Signal {
                            pid,
                            start_time,
                            start_ticks,
                            label,
                            stage,
                        });
                    }
                    tabs::procs::MenuPick::Signal(stage) => {
                        if self
                            .proc_rows
                            .iter()
                            .any(|row| (row.pid, row.start_time) == (pid, start_time))
                        {
                            self.perform_signal(
                                pid,
                                crate::platform::ProcStart {
                                    secs: start_time,
                                    ticks: start_ticks,
                                },
                                &label,
                                stage,
                            );
                        } else {
                            self.status = Some(format!(
                                "{label}: process changed or left the sampled list; select it again"
                            ));
                        }
                    }
                    tabs::procs::MenuPick::TermTree => {
                        let mut targets = Vec::with_capacity(256);
                        match tabs::procs::term_tree_targets(
                            &self.proc_family,
                            (pid, start_time),
                            std::process::id(),
                            crate::platform::parent_pid(),
                            &mut targets,
                        ) {
                            tabs::procs::TreePlan::MissingRoot => {
                                self.status = Some(format!(
                                    "{label}: process changed or left the sampled list; select it again"
                                ));
                            }
                            tabs::procs::TreePlan::ContainsThegn => {
                                self.status =
                                    Some(format!("{label}: {}", tabs::procs::THEGN_REFUSAL));
                            }
                            tabs::procs::TreePlan::Ready {
                                truncated,
                                excluded,
                            } => {
                                debug_assert_eq!(truncated, excluded > 0);
                                self.confirm = Some(Confirm::SignalTree {
                                    label,
                                    targets,
                                    excluded,
                                });
                            }
                        }
                    }
                }
            } else if crate::input::is_escape_key(key) || matches!(key, KeyCode::Char('n' | 'N')) {
                self.confirm = None;
                self.status = Some("cancelled".into());
            }
            return MonitorOutcome::Pending;
        }
        if matches!(key, KeyCode::Char('y' | 'Y')) {
            match self.confirm.take() {
                Some(Confirm::Signal {
                    pid,
                    start_time,
                    start_ticks,
                    label,
                    stage,
                }) => {
                    // A refresh may reorder or replace a PID while the prompt is
                    // open. A vanished sampled identity needs a new confirmation.
                    if self
                        .proc_rows
                        .iter()
                        .any(|r| (r.pid, r.start_time) == (pid, start_time))
                    {
                        self.perform_signal(
                            pid,
                            crate::platform::ProcStart {
                                secs: start_time,
                                ticks: start_ticks,
                            },
                            &label,
                            stage,
                        );
                    } else {
                        self.status = Some(format!(
                            "{label}: process changed or left the sampled list; select it again"
                        ));
                    }
                }
                Some(Confirm::SignalTree {
                    label,
                    targets,
                    excluded,
                }) => {
                    let total = targets.len();
                    let mut sent = 0;
                    let mut vanished = 0;
                    let mut refused = 0;
                    let mut first_error = None;
                    for target in &targets {
                        if !self.proc_family.iter().any(|entry| {
                            (entry.pid, entry.start.secs) == (target.pid, target.start.secs)
                        }) {
                            vanished += 1;
                            continue;
                        }
                        match tabs::procs::deliver_signal(
                            target.pid,
                            target.start,
                            crate::platform::ProcSignal::Terminate,
                        ) {
                            Ok(()) => sent += 1,
                            Err(crate::platform::SignalError::Changed) => vanished += 1,
                            Err(crate::platform::SignalError::Failed(error)) => {
                                refused += 1;
                                if first_error.is_none() {
                                    first_error = Some(error);
                                }
                            }
                        }
                    }
                    let mut status = format!(
                        "sent SIGTERM to {sent} of {total} processes in the tree of {label}"
                    );
                    if vanished > 0 {
                        write!(status, " ({vanished} vanished")
                            .expect("writing to String cannot fail");
                        if refused > 0 {
                            write!(
                                status,
                                ", {refused} refused: {}",
                                first_error.as_deref().unwrap_or("unknown error")
                            )
                            .expect("writing to String cannot fail");
                        }
                        status.push(')');
                    } else if refused > 0 {
                        write!(
                            status,
                            " ({refused} refused: {})",
                            first_error.as_deref().unwrap_or("unknown error")
                        )
                        .expect("writing to String cannot fail");
                    }
                    if excluded > 0 {
                        if vanished > 0 || refused > 0 {
                            status.truncate(status.len() - 1);
                            status.push_str(", first 256 only)");
                        } else {
                            status.push_str(" (first 256 only)");
                        }
                    }
                    self.status = Some(status);
                }
                // The menu returns before this branch, so this arm is unreachable.
                Some(menu @ Confirm::SignalMenu { .. }) => self.confirm = Some(menu),
                Some(Confirm::Clean { path, label }) => {
                    self.pending_action = Some(MonitorAction::CleanWorktree(path));
                    self.status = Some(format!("cleaning {label}…"));
                }
                Some(Confirm::Renice {
                    pid,
                    start_time,
                    start_ticks,
                    label,
                    current,
                    target,
                }) => {
                    self.apply_renice(pid, start_time, start_ticks, &label, current, target);
                }
                Some(Confirm::Ionice {
                    pid,
                    start_time,
                    start_ticks,
                    label,
                    target,
                    ..
                }) => {
                    self.apply_ionice(pid, start_time, start_ticks, &label, target);
                }
                None => {}
            }
            return MonitorOutcome::Pending;
        }
        if let Some(confirm) = self.confirm.as_mut() {
            match (confirm, key) {
                (Confirm::Renice { target, .. }, KeyCode::Char('+')) => {
                    *target = (*target + 1).clamp(-20, 19);
                    return MonitorOutcome::Pending;
                }
                (Confirm::Renice { target, .. }, KeyCode::Char('-')) => {
                    *target = (*target - 1).clamp(-20, 19);
                    return MonitorOutcome::Pending;
                }
                (Confirm::Ionice { target, .. }, KeyCode::Char('+')) => {
                    *target = tabs::procs::next_ioprio(*target, true);
                    return MonitorOutcome::Pending;
                }
                (Confirm::Ionice { target, .. }, KeyCode::Char('-')) => {
                    *target = tabs::procs::next_ioprio(*target, false);
                    return MonitorOutcome::Pending;
                }
                _ => {}
            }
        }
        if crate::input::is_escape_key(key) || matches!(key, KeyCode::Char('n' | 'N')) {
            self.confirm = None;
            self.status = Some("cancelled".into());
        }
        MonitorOutcome::Pending
    }

    /// The loop pushes an action outcome (or immediate confirmation) here; it
    /// shows in the footer until the next keystroke.
    pub fn set_notice(&mut self, notice: String) {
        self.notice = Some(notice);
    }
}

#[cfg(test)]
#[path = "monitor_tests.rs"]
mod tests;

// --- Rendering -----------------------------------------------------------

impl MonitorOverlay {
    fn spec(&self) -> LayerSpec {
        LayerSpec {
            title: "system monitor".into(),
            badge: Some(" esc ".into()),
            cols: self.cols,
            rows: self.rows,
            anchor: Anchor::Center,
            dim: true,
            shadow: true,
            bg: Tok::Slot(S::Panel),
            border: Tok::Slot(S::Faint),
        }
    }

    /// The outer box, for mouse hit-testing. Shares `spec` with `render`, so
    /// the click target can never drift from what was drawn.
    pub fn box_rect(&self, screen: Rect) -> Option<Rect> {
        layer::box_rect(&self.spec(), screen)
    }

    pub fn render(&self, surface: &mut Surface, screen: Rect) {
        let Some(inner) = layer::open_layer(surface, screen, &self.spec()) else {
            return;
        };
        // Row 0: tabs. Last row: hints. Everything between: the scrolled stack.
        crate::seg::draw_line(
            surface,
            inner.x,
            inner.y,
            inner.cols,
            &self.tab_bar(),
            sections::panel(),
        );
        let body = self.body_rect_at(screen);
        let view = self.view();
        self.board
            .paint(&view, surface, body, self.scroll(), &self.body);
        crate::seg::draw_line(
            surface,
            inner.x,
            inner.y + inner.rows.saturating_sub(1),
            inner.cols,
            &self.footer(),
            sections::panel(),
        );
    }

    /// `1 CPU  2 Memory  3 Network …` with the active tab accented, plus a
    /// right-aligned pause marker / coverage note.
    ///
    /// Each label carries the digit that jumps to it. The digits index the
    /// VISIBLE tabs, so the mapping is machine-dependent and cannot be
    /// memorised from the help page — printing it beside the label is the only
    /// place it can honestly be said. A tab past the tenth gets no digit
    /// because no key reaches it; the bar omits the prefix rather than lying.
    ///
    /// The bar also windows itself rather than letting `draw_line` truncate it:
    /// `Line::Split` cuts the LEFT run, and on an 80-column terminal that cut
    /// used to land on the last two tabs — including the one the user was on.
    fn tab_bar(&self) -> Line {
        let mut right = if self.paused {
            vec![seg(Tok::Slot(S::Accent), "⏸ paused")]
        } else {
            vec![seg(Tok::Slot(S::Ghost), self.coverage_note())]
        };
        if let Some(hidden) =
            board::hidden_label(self.board.hidden_count(&self.view(), self.body_rect()))
        {
            right.push(seg(Tok::Slot(S::Ghost), format!(" · {hidden}")));
        }
        // Exactly what `draw_line`'s `Line::Split` arm leaves the left run: the
        // right cluster's width, plus the one-cell gap it reserves before it.
        let right_w = crate::seg::seg_width(&right);
        let avail = self.cols.saturating_sub(right_w + usize::from(right_w > 0));

        // Build each tab's segs first and measure THOSE, so the widths the
        // window is computed from are the widths that get drawn.
        let per_tab: Vec<Vec<Seg>> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let mut v = Vec::new();
                if i > 0 {
                    v.push(seg(Tok::Slot(S::Ghost), "  "));
                }
                if let Some(d) = tabbar::digit(i) {
                    v.push(seg(Tok::Slot(S::Ghost), format!("{d} ")));
                }
                v.push(if *t == self.tab {
                    seg(Tok::Slot(S::Accent), t.label()).bold()
                } else {
                    seg(Tok::Slot(S::Dim), t.label())
                });
                v
            })
            .collect();
        let widths: Vec<usize> = per_tab.iter().map(|v| crate::seg::seg_width(v)).collect();
        let active = self.tabs.iter().position(|t| *t == self.tab).unwrap_or(0);

        let open = crate::caps::glyph(thegn_core::termcaps::Glyph::QuoteOpen);
        let close = crate::caps::glyph(thegn_core::termcaps::Glyph::QuoteClose);
        // Which side ends up clipped isn't known until `window` has run, so
        // reserve BOTH markers whenever the bar cannot fit whole. Over-reserving
        // by a cell is invisible; under-reserving would let the marker be the
        // thing that pushes the active tab off the end.
        let reserve = if widths.iter().sum::<usize>() > avail {
            crate::seg::cells(open) + crate::seg::cells(close)
        } else {
            0
        };
        let win = tabbar::window(&widths, active, avail.saturating_sub(reserve));

        let mut left: Vec<Seg> = Vec::new();
        if win.clipped_left {
            left.push(seg(Tok::Slot(S::Ghost), open));
        }
        for v in per_tab.into_iter().take(win.end).skip(win.start) {
            left.extend(v);
        }
        if win.clipped_right {
            left.push(seg(Tok::Slot(S::Ghost), close));
        }
        Line::split(left, right)
    }

    /// `2m` — or `1h · 4m of history` when the ring holds less than the window
    /// asks for, so a wide window never implies data it doesn't have.
    fn coverage_marker(&self, covered: Option<f32>) -> Option<(u64, &'static str)> {
        match (self.prefs.tab(self.tab).window.secs(), covered) {
            (Some(want), Some(have)) if have + 5.0 < want as f32 => Some(span_units(have)),
            _ => None,
        }
    }
    fn coverage_note(&self) -> String {
        let want = self.prefs.tab(self.tab).window;
        match self.coverage_marker(self.covered_secs) {
            Some((value, unit)) => format!("{} · {value}{unit} of history", want.label()),
            None => want.label(),
        }
    }

    /// The key-hint footer — or, when one is active, a confirmation prompt, the
    /// filter input, or a transient status note. Built in [`footer`], which
    /// takes an explicit input struct rather than `&self` so the hint set is
    /// testable without an overlay.
    fn footer(&self) -> Line {
        let placed = self.placed_panels();
        footer::line(footer::FooterInput {
            tab: self.tab,
            prefs: &self.prefs,
            confirm: self.confirm.as_ref(),
            filtering: self.filtering,
            filter: &self.filter,
            notice: self.notice.as_deref(),
            status: self.status.as_deref(),
            paused: self.paused,
            container_ours: self.container_rows.get(self.sel).is_some_and(|r| r.ours),
            disk_rows: if self.worktrees_placed_in(&placed) {
                self.disk_rows.len()
            } else {
                0
            },
            board_panels: placed.len(),
            board_zoomed: self.board.is_zoomed(),
        })
    }
}

fn span_units(s: f32) -> (u64, &'static str) {
    let s = s.max(0.0) as u64;
    if s < 60 {
        (s, "s")
    } else if s < 3600 {
        (s / 60, "m")
    } else {
        (s / 3600, "h")
    }
}
