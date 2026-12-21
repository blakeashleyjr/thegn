//! Runtime performance self-profiler (`thegn::perf`).
//!
//! Attributes the event loop's wakeups, renders, and per-subsystem CPU so a
//! perf regression is one log line away instead of an afternoon of `/proc`
//! spelunking. The whole thing is gated behind a single process-global atomic
//! ([`enabled`]): when off, every hook collapses to one relaxed load + a
//! predictable branch, so leaving the instrumentation compiled in is free —
//! the same property the tracing subscriber has when `THEGN_LOG` is unset.
//!
//! Three pieces live here:
//!   * [`LoopPerf`] — a loop-owned (single-threaded, lock-free) tally of wakes,
//!     renders, render-skips, per-source drain counts, and a render-latency
//!     histogram. Threaded through `run::event_loop`.
//!   * [`CpuLedger`] / [`measure`] — per-subsystem thread-CPU accounting for the
//!     off-thread producers (hydration, stats, metrics, …), summed across the
//!     `spawn_blocking` pool via atomics.
//!   * [`thread_cpu_ns`] — platform thread-clock wrapper (0 where unsupported).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Master switch. One relaxed load gates every hot-path hook.
static PERF_ON: AtomicBool = AtomicBool::new(false);

/// Set once at startup when the bench-window stop thread should fire (see
/// [`request_stop_after`]); reused by the event loop's existing `shutdown`
/// flag, so nothing here is checked on the hot path.
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

/// True when perf accounting is live. Inlined so the off-case is a single load.
#[inline(always)]
pub fn enabled() -> bool {
    PERF_ON.load(Ordering::Relaxed)
}

/// Flip accounting on/off (startup [`init`], or the live Telemetry overlay).
pub fn set_enabled(on: bool) {
    PERF_ON.store(on, Ordering::Relaxed);
}

/// Enable accounting when `THEGN_PERF=1`/`true` or `THEGN_LOG` selects the
/// `thegn::perf` target. Called from `run::main` right after `log::init` so the
/// state is set before the loop spins up. Cheap and idempotent.
pub fn init() {
    set_enabled(perf_requested());
}

/// Whether the environment requests perf accounting, shared by normal startup
/// and phases recorded before the tracing subscriber is installed.
pub(crate) fn perf_requested() -> bool {
    let perf = std::env::var("THEGN_PERF").ok();
    let log = std::env::var("THEGN_LOG").ok();
    perf_requested_from_values(perf.as_deref(), log.as_deref())
}

fn perf_requested_from_values(perf: Option<&str>, log: Option<&str>) -> bool {
    perf.is_some_and(|value| value.trim() == "1" || value.trim().eq_ignore_ascii_case("true"))
        || log.is_some_and(log_spec_selects_perf)
}

/// True when the effective targeted directives leave any `thegn::perf`
/// target enabled. Repeated selectors replace earlier selectors, and `0` is
/// `tracing`'s numeric spelling of `OFF`.
fn log_spec_selects_perf(spec: &str) -> bool {
    let mut directives: Vec<(String, bool)> = Vec::new();
    for raw in spec.split(',') {
        let directive = raw.trim();
        if directive.is_empty() {
            continue;
        }
        // The last '=' is the target/level separator even when span-field
        // filters contain values such as `[span{field=value}]`.
        let (selector, level) = match directive.rsplit_once('=') {
            Some((selector, level)) => (selector.trim(), Some(level.trim())),
            None => (directive, None),
        };
        let target = selector.split('[').next().unwrap_or(selector).trim();
        if target != "thegn::perf" && !target.starts_with("thegn::perf::") {
            continue;
        }
        let enabled = !level.is_some_and(|level| level.eq_ignore_ascii_case("off") || level == "0");
        if let Some((_, previous)) = directives.iter_mut().find(|(seen, _)| seen == selector) {
            *previous = enabled;
        } else {
            directives.push((selector.to_string(), enabled));
        }
    }
    directives.into_iter().any(|(_, enabled)| enabled)
}

/// The rollup cadence (`THEGN_PERF_INTERVAL_MS`, default 10s). The loop emits
/// a `thegn::perf` summary at most this often, piggy-backing on an existing
/// wake — never its own timer thread (that would add a wake source).
pub fn report_interval() -> Duration {
    let ms = std::env::var("THEGN_PERF_INTERVAL_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&v| v >= 250)
        .unwrap_or(10_000);
    Duration::from_millis(ms)
}

fn db_open_top_sites_text(stats: &thegn_core::db_open_stats::OpenStats) -> String {
    stats.top_sites_text()
}

/// Wakes/sec above which, while the loop is otherwise idle, we shout a wake
/// storm warning (`THEGN_PERF_WAKE_LIMIT`, default 20).
pub fn wake_storm_limit() -> f64 {
    std::env::var("THEGN_PERF_WAKE_LIMIT")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| *v > 0.0)
        .unwrap_or(20.0)
}

/// PTY chunks/sec above which a *foreground* wake storm (a pane flooding the
/// loop with output) is worth a distinct warning. Set high relative to
/// [`wake_storm_limit`] because steady terminal output is normal and expected;
/// only a genuinely runaway pane should trip it (`THEGN_PERF_PTY_LIMIT`,
/// default 50 — chunks are up to 64KB since the reader-buffer bump, so 50/s
/// ≈ 3MB/s of sustained output, the same byte sensitivity the old default
/// had against 8KB chunks).
pub fn pty_storm_limit() -> f64 {
    std::env::var("THEGN_PERF_PTY_LIMIT")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| *v > 0.0)
        .unwrap_or(50.0)
}

/// How a wake storm is attributed, so the rollup can warn accurately instead of
/// blaming whichever *background* source happened to rank highest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeStorm {
    /// Loop is doing real work, or the wake rate is within budget — no warning.
    None,
    /// A background producer keeps pulsing an idle loop (the diff-watcher
    /// `.git/` storm class). Attributed to `hot_source`.
    Background,
    /// Foreground pane output is flooding the loop (a runaway pane), past the
    /// PTY-specific limit. Not the same problem as a background storm.
    Pty,
}

/// Classify the wake-storm condition for the rollup warning. Pure (so it is
/// unit-tested), keyed on the same idle gate as before but PTY-aware:
/// [`LoopPerf::hot_source`] deliberately ignores PTY (it answers "which
/// *background* producer is loudest"), so warning on it alone misattributes
/// pure terminal output to the runner-up. Here we compare the foreground PTY
/// traffic against the top background source and only treat PTY as a storm when
/// it genuinely dominates *and* exceeds the (high) PTY limit.
pub fn classify_wake_storm(
    idle_ratio: f64,
    wakes_per_s: f64,
    pty_chunks_per_s: f64,
    hot_items_per_s: f64,
    wake_limit: f64,
    pty_limit: f64,
) -> WakeStorm {
    if idle_ratio <= 0.95 || wakes_per_s <= wake_limit {
        return WakeStorm::None;
    }
    if pty_chunks_per_s >= hot_items_per_s {
        // PTY is the real driver: steady output is fine, only flag a runaway.
        if pty_chunks_per_s > pty_limit {
            WakeStorm::Pty
        } else {
            WakeStorm::None
        }
    } else {
        WakeStorm::Background
    }
}

/// Per-frame host composition/submission budget in microseconds. A rollup whose median frame
/// exceeds this warns (the slow-frame guard), independent of wake count — the
/// signal the old idle-ratio/wake-count storm warning could never see. Default
/// 16ms (one 60Hz frame); override with `THEGN_FRAME_BUDGET_US`.
pub fn frame_budget_us() -> u64 {
    std::env::var("THEGN_FRAME_BUDGET_US")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(16_000)
}

/// First-host-observation→submission budget in microseconds. This clock does
/// not include terminal-reader delay or establish an application response. A
/// rollup whose median input latency exceeds this warns (the slow-input guard),
/// the signal that interactivity regressed regardless of render/idle proxies.
/// Default 50ms; override with `THEGN_INPUT_BUDGET_US`.
pub fn input_budget_us() -> u64 {
    std::env::var("THEGN_INPUT_BUDGET_US")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(50_000)
}

// ---------------------------------------------------------------------------
// Bench window (THEGN_BENCH_RUN_MS): run the full loop for a fixed window
// then exit, so the idle-CPU harness can measure steady state. Honors the
// no-timeout invariant by reusing the loop's `shutdown` flag — a one-shot
// thread sleeps, sets the flag, and pulses the waker exactly once.
// ---------------------------------------------------------------------------

/// If `THEGN_BENCH_RUN_MS` is set, spawn a one-shot thread that, after the
/// window elapses, sets `shutdown` and pulses `waker` a single time. Returns
/// whether a window was armed (for a startup log line). No-op otherwise.
pub fn request_stop_after(
    shutdown: std::sync::Arc<AtomicBool>,
    waker: termwiz::terminal::TerminalWaker,
) -> Option<u64> {
    let ms = std::env::var("THEGN_BENCH_RUN_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&v| v > 0)?;
    STOP_REQUESTED.store(true, Ordering::Relaxed);
    thegn_core::thread_name::try_spawn_named("thegn-bench-win", move || {
        // Background: bench-only one-shot timer; the idle harness measures against
        // its own sampler clock, so wake lateness only lands in the generous tail.
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        std::thread::sleep(Duration::from_millis(ms));
        shutdown.store(true, Ordering::Relaxed);
        let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        // best-effort: deadline timer: a failed spawn just means no auto-shutdown of the perf run
    })
    .ok();
    Some(ms)
}

/// Calling thread's consumed CPU time, or `0` where the clock is unavailable.
#[inline]
pub fn thread_cpu_ns() -> u64 {
    crate::platform::cpu_clock::thread_cpu_ns()
}

// ---------------------------------------------------------------------------
// Per-subsystem CPU ledger.
// ---------------------------------------------------------------------------

/// Producers whose CPU we attribute — mostly off-thread, plus two on-loop
/// spans (`Switch`, `Drawer`) that time the worktree/tab-switch critical path.
/// Order matches [`CpuLedger`]'s arrays; keep [`Subsys::ALL`] in sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Subsys {
    Hydrate = 0,
    Pr,
    Issues,
    Stats,
    Container,
    Metrics,
    Lsp,
    Sandbox,
    Diff,
    /// On-loop: `refresh_tab_model` on a tab/worktree switch.
    Switch,
    /// On-loop: the whole "active worktree changed" block in the loop (bridge
    /// connect, test-cache sync, cache fill, prefetch fan-out, watcher
    /// retarget) — the switch cost `Switch` alone under-reports.
    SwitchPrep,
    /// On-loop: `reconcile_drawer_runtime` on a tab/worktree switch.
    Drawer,
    /// On-loop: `sidebar::build_rows` inside `SidebarState::rebuild` — the
    /// O(worktrees) sidebar-tree reconstruction (the dominant term of `Switch`
    /// until the pointer-patch fast path bypasses it).
    Rows,
    /// On-loop: the `need_relayout` block (pane geometry + PTY resizes).
    Relayout,
    /// CPU on scoped hydration/panel fan-out threads, separate from the parent.
    HydrateChild,
    /// CPU spent running glyph scan-pool jobs.
    Scan,
}

impl Subsys {
    pub const ALL: [Subsys; 16] = [
        Subsys::Hydrate,
        Subsys::Pr,
        Subsys::Issues,
        Subsys::Stats,
        Subsys::Container,
        Subsys::Metrics,
        Subsys::Lsp,
        Subsys::Sandbox,
        Subsys::Diff,
        Subsys::Switch,
        Subsys::SwitchPrep,
        Subsys::Drawer,
        Subsys::Rows,
        Subsys::Relayout,
        Subsys::HydrateChild,
        Subsys::Scan,
    ];
    pub const N: usize = Self::ALL.len();

    #[allow(dead_code)] // subsystem label, used by the Telemetry overlay's CPU breakdown
    pub fn label(self) -> &'static str {
        match self {
            Subsys::Hydrate => "hydrate",
            Subsys::Pr => "pr",
            Subsys::Issues => "issues",
            Subsys::Stats => "stats",
            Subsys::Container => "container",
            Subsys::Metrics => "metrics",
            Subsys::Lsp => "lsp",
            Subsys::Sandbox => "sandbox",
            Subsys::Diff => "diff",
            Subsys::Switch => "switch",
            Subsys::SwitchPrep => "switch-prep",
            Subsys::Drawer => "drawer",
            Subsys::Rows => "rows",
            Subsys::Relayout => "relayout",
            Subsys::HydrateChild => "hydrate-child",
            Subsys::Scan => "scan",
        }
    }

    /// These spans are nested on the event-loop thread and already counted by
    /// its process/loop CPU totals, so they stay visible but are not summed.
    pub(crate) fn on_loop(self) -> bool {
        matches!(
            self,
            Subsys::Switch | Subsys::SwitchPrep | Subsys::Drawer | Subsys::Rows | Subsys::Relayout
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct CpuAttribution {
    pub(crate) process_ms: f64,
    pub(crate) loop_ms: f64,
    pub(crate) scan_ms: f64,
    pub(crate) children_ms: f64,
    pub(crate) unattributed_ms: f64,
}

pub(crate) fn cpu_attribution(
    process_ns: u64,
    loop_ns: u64,
    children_ns: u64,
    ledger: &[(u64, u64); Subsys::N],
) -> CpuAttribution {
    let off_loop_ns = Subsys::ALL
        .iter()
        .filter(|sub| !sub.on_loop())
        .fold(0u64, |sum, sub| sum.saturating_add(ledger[*sub as usize].0));
    CpuAttribution {
        process_ms: process_ns as f64 / 1.0e6,
        loop_ms: loop_ns as f64 / 1.0e6,
        scan_ms: ledger[Subsys::Scan as usize].0 as f64 / 1.0e6,
        children_ms: children_ns as f64 / 1.0e6,
        unattributed_ms: process_ns
            .saturating_sub(loop_ns)
            .saturating_sub(off_loop_ns) as f64
            / 1.0e6,
    }
}

/// Global accumulator of CPU-ns and invocation counts per [`Subsys`]. Producers
/// run on many threads (the `spawn_blocking` pool), so the counters are atomic
/// and additive; the loop drains them with [`CpuLedger::take`] per rollup.
pub struct CpuLedger {
    ns: [AtomicU64; Subsys::N],
    calls: [AtomicU64; Subsys::N],
}

impl CpuLedger {
    const fn new() -> Self {
        // `AtomicU64::new(0)` isn't `Copy`, so the array can't be built with
        // `[AtomicU64::new(0); N]`; spell out the (small, fixed) list.
        #[allow(clippy::declare_interior_mutable_const)]
        const Z: AtomicU64 = AtomicU64::new(0);
        CpuLedger {
            ns: [Z; Subsys::N],
            calls: [Z; Subsys::N],
        }
    }

    fn add(&self, s: Subsys, ns: u64) {
        let i = s as usize;
        self.ns[i].fetch_add(ns, Ordering::Relaxed);
        self.calls[i].fetch_add(1, Ordering::Relaxed);
    }

    /// Read-and-reset every counter, returning `(cpu_ns, calls)` per subsystem
    /// in [`Subsys::ALL`] order. Called once per rollup interval.
    pub fn take(&self) -> [(u64, u64); Subsys::N] {
        let mut out = [(0u64, 0u64); Subsys::N];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = (
                self.ns[i].swap(0, Ordering::Relaxed),
                self.calls[i].swap(0, Ordering::Relaxed),
            );
        }
        out
    }
}

/// The process-global ledger. Producers `fetch_add` into it via [`measure`].
pub static CPU: CpuLedger = CpuLedger::new();

/// RAII span charging the calling thread's CPU delta to `sub` on drop. Returns
/// `None` when accounting is off, so the call site pays nothing:
/// `let _g = perf::measure(Subsys::Hydrate);`
#[inline]
pub fn measure(sub: Subsys) -> Option<CpuGuard> {
    if enabled() {
        Some(CpuGuard {
            sub,
            t0: thread_cpu_ns(),
        })
    } else {
        None
    }
}

pub struct CpuGuard {
    sub: Subsys,
    t0: u64,
}

impl Drop for CpuGuard {
    fn drop(&mut self) {
        let dt = thread_cpu_ns().saturating_sub(self.t0);
        CPU.add(self.sub, dt);
    }
}

// ---------------------------------------------------------------------------
// Latency histogram.
// ---------------------------------------------------------------------------

/// A tiny power-of-two bucket histogram: `bucket[k]` counts samples in
/// `[2^k, 2^(k+1))` microseconds. O(1) record, no allocation, no sorting —
/// good enough for p50/p99 of render latency. The final bucket starts at
/// 2^31 microseconds; larger samples saturate into it.
#[derive(Clone, Debug)]
pub struct Histo {
    buckets: [u64; Self::N],
    count: u64,
}

impl Histo {
    const N: usize = 32;

    pub fn new() -> Self {
        Histo {
            buckets: [0; Self::N],
            count: 0,
        }
    }

    /// Record a microsecond sample.
    #[inline]
    pub fn record_us(&mut self, us: u64) {
        let k = if us == 0 {
            0
        } else {
            // floor(log2(us)) clamped to the last bucket.
            (63 - us.leading_zeros() as usize).min(Self::N - 1)
        };
        self.buckets[k] += 1;
        self.count += 1;
    }

    #[allow(dead_code)] // histogram helper, used by the Telemetry overlay
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    /// Approximate percentile (0.0..=1.0) in microseconds. Returns the lower
    /// edge of the bucket the rank falls into — coarse but allocation-free.
    pub fn percentile_us(&self, p: f64) -> u64 {
        if self.count == 0 {
            return 0;
        }
        let target = (p.clamp(0.0, 1.0) * self.count as f64).ceil() as u64;
        let mut seen = 0u64;
        for (k, &c) in self.buckets.iter().enumerate() {
            seen += c;
            if seen >= target {
                return if k == 0 { 0 } else { 1u64 << k };
            }
        }
        1u64 << (Self::N - 1)
    }

    pub fn reset(&mut self) {
        self.buckets = [0; Self::N];
        self.count = 0;
    }
}

impl Default for Histo {
    fn default() -> Self {
        Self::new()
    }
}

/// Fewest samples for which a p95 is not simply the window's maximum: the p95
/// rank is ceil(0.95 n), which is below n only from n = 20. Below this a tail
/// percentile describes one or two samples, so surfaces must show the count
/// and mark the window sparse rather than present a tail.
pub(crate) const TAIL_MIN_SAMPLES: u64 = 20;

/// True when the median of `count` samples, `over` of which were strictly above a
/// budget, is itself above that budget. [`Histo::percentile_us`] reports only a
/// bucket's lower edge, so comparing that edge against a budget misses medians up to
/// twice the budget (a 60ms input median reads as 32768us against a 50ms budget). The
/// median rank is `ceil(count / 2)`; it exceeds the budget exactly when fewer than
/// that many samples are within the budget.
pub(crate) fn median_over_budget(count: u64, over: u64) -> bool {
    count > 0 && count.saturating_sub(over) < count.div_ceil(2)
}

// ---------------------------------------------------------------------------
// Wake-source attribution + loop self-profiler.
// ---------------------------------------------------------------------------

/// Every distinct producer that drives the event loop. A wake is attributed by
/// which channel-drain block produced messages, plus input, timer, or otherwise
/// unattributed waker pulses. Several sources may coalesce into one loop turn.
/// Keep [`WakeSource::ALL`] in sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum WakeSource {
    Pty = 0,
    Model,
    Pr,
    Issues,
    Stats,
    Container,
    Metrics,
    Docs,
    Lsp,
    GitOp,
    GitDoc,
    Hunk,
    Prefetch,
    FilePreview,
    Spec,
    Create,
    Watcher,
    Config,
    Refresh,
    Outline,
    Hover,
    Input,
    Fold,
    Other,
    Timer,
    Waker,
}

impl WakeSource {
    pub const ALL: [WakeSource; 26] = [
        WakeSource::Pty,
        WakeSource::Model,
        WakeSource::Pr,
        WakeSource::Issues,
        WakeSource::Stats,
        WakeSource::Container,
        WakeSource::Metrics,
        WakeSource::Docs,
        WakeSource::Lsp,
        WakeSource::GitOp,
        WakeSource::GitDoc,
        WakeSource::Hunk,
        WakeSource::Prefetch,
        WakeSource::FilePreview,
        WakeSource::Spec,
        WakeSource::Create,
        WakeSource::Watcher,
        WakeSource::Config,
        WakeSource::Refresh,
        WakeSource::Outline,
        WakeSource::Hover,
        WakeSource::Input,
        WakeSource::Fold,
        WakeSource::Other,
        WakeSource::Timer,
        WakeSource::Waker,
    ];
    pub const N: usize = Self::ALL.len();

    pub fn label(self) -> &'static str {
        match self {
            WakeSource::Pty => "Pty",
            WakeSource::Model => "Model",
            WakeSource::Pr => "Pr",
            WakeSource::Issues => "Issues",
            WakeSource::Stats => "Stats",
            WakeSource::Container => "Container",
            WakeSource::Metrics => "Metrics",
            WakeSource::Docs => "Docs",
            WakeSource::Lsp => "Lsp",
            WakeSource::GitOp => "GitOp",
            WakeSource::GitDoc => "GitDoc",
            WakeSource::Hunk => "Hunk",
            WakeSource::Prefetch => "Prefetch",
            WakeSource::FilePreview => "FilePreview",
            WakeSource::Spec => "Spec",
            WakeSource::Create => "Create",
            WakeSource::Watcher => "Watcher",
            WakeSource::Config => "Config",
            WakeSource::Refresh => "Refresh",
            WakeSource::Outline => "Outline",
            WakeSource::Hover => "Hover",
            WakeSource::Input => "Input",
            WakeSource::Fold => "Fold",
            WakeSource::Other => "Other",
            WakeSource::Timer => "Timer",
            WakeSource::Waker => "Waker",
        }
    }
}

/// Which kind of switch a `switch_at` stamp measures. Worktree/tab switches
/// and workspace switches have very different cost shapes (a workspace switch
/// parks the session and rebuilds the model), so they land in separate
/// histograms — one blended percentile would hide a regression in either.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchKind {
    /// Tab or worktree switch within the current workspace.
    Worktree,
    /// Workspace (repo) switch — the `switch_workspace` path.
    Workspace,
}

/// Loop-owned tally. Single-threaded (lives on the event-loop thread), so plain
/// fields — no atomics, no locks on the hot path. Every mutator short-circuits
/// when accounting is off. Reset each rollup interval by [`LoopPerf::take`].
pub struct LoopPerf {
    drain_items: [u64; WakeSource::N],
    source_wakes: [u64; WakeSource::N],
    source_seen: [bool; WakeSource::N],
    pub wakes: u64,
    pub renders: u64,
    /// Renders served by the cheap pane-only fast path (incremental compose +
    /// bounded diff). A healthy streaming workload is dominated by these.
    pub pane_frames: u64,
    /// Renders that recomposed chrome + all panes (full/chrome path).
    pub full_frames: u64,
    pub render_skips: u64,
    pub render_us: Histo,
    /// `render_us` split by frame kind: the pane-only fast path vs a full
    /// recompose. The blended `render_us` p99 hides a slow Full frame behind
    /// thousands of cheap pane frames.
    pub render_incr_us: Histo,
    pub render_full_us: Histo,
    /// First observed pending input to next submission (coalesced cohort).
    /// Does not establish a causal application response or physical display.
    pub input_us: Histo,
    pub input_events: u64,
    pub input_coalesced_events: u64,
    pub input_no_effect_events: u64,
    pending_input_events: u64,
    pub resync_us: Histo,
    pub(crate) writer: crate::perf_timing::WriterMetrics,
    pub writer_deferred: bool,
    /// Budgets for the slow-frame / slow-input guards, read once at construction.
    frame_budget_us: u64,
    input_budget_us: u64,
    /// Frame and input samples this interval strictly above their budget, so the
    /// guards judge the exact median rather than a histogram bucket edge.
    frames_over_budget: u64,
    inputs_over_budget: u64,
    /// Switch→frame latency samples: from a tab/worktree-switch action to the
    /// first frame that shows the destination — the perceived switch cost.
    pub switch_us: Histo,
    /// Same, for workspace switches (see [`SwitchKind`]).
    pub switch_ws_us: Histo,
    /// Per-iteration PTY drain wall time (receive + emulator feed + routing).
    /// Under a multi-pane flood this is the loop-thread cost that competes
    /// directly with input handling.
    pub drain_us: Histo,
    /// Legacy submission-path timing: wire encoding + writer enqueue normally;
    /// synchronous rendering also includes the sink write. Writer completion
    /// is accounted separately in `writer`.
    pub flush_us: Histo,
    /// PTY output bytes drained this interval (chunk counts hide chunk size).
    pub pty_bytes: u64,
    /// Drains aborted for a mid-drain keystroke (the input-preemption path).
    pub input_preempts: u64,
    /// Pane-only frames deferred by the pacing gate (`loop_policy::frame_gate`).
    pub frames_deferred: u64,
    /// Wall-clock spent inside host composition/submission this interval — the honest
    /// "rendering cost" the idle ratio hides (a frame can be 120ms yet the loop
    /// still reports 85% idle because it blocks between frames).
    pub render_busy: Duration,
    pub pty_chunks: u64,
    pub pty_budget_hits: u64,
    /// `git` spawn count at the START of this interval. Subprocess cost is
    /// invisible to the per-subsystem CPU ledger (which measures in-process
    /// thread time), so the rollup samples the monotonic counter in
    /// `thegn_svc::git` and reports the rate. See `git::git_spawn_count`.
    pub git_spawns_t0: u64,
    proc_cpu_t0: u64,
    child_cpu_t0: u64,
    loop_cpu_t0: u64,
    /// Wall-clock the loop spent awake (not blocked in `poll_input`) this
    /// interval — drives the idle ratio.
    pub busy: Duration,
    report_t0: Instant,
}

impl LoopPerf {
    pub fn new() -> Self {
        LoopPerf {
            drain_items: [0; WakeSource::N],
            source_wakes: [0; WakeSource::N],
            source_seen: [false; WakeSource::N],
            wakes: 0,
            renders: 0,
            pane_frames: 0,
            full_frames: 0,
            render_skips: 0,
            render_us: Histo::new(),
            render_incr_us: Histo::new(),
            render_full_us: Histo::new(),
            input_us: Histo::new(),
            input_events: 0,
            input_coalesced_events: 0,
            input_no_effect_events: 0,
            pending_input_events: 0,
            resync_us: Histo::new(),
            writer: crate::perf_timing::WriterMetrics::default(),
            writer_deferred: false,
            frame_budget_us: frame_budget_us(),
            input_budget_us: input_budget_us(),
            frames_over_budget: 0,
            inputs_over_budget: 0,
            switch_us: Histo::new(),
            switch_ws_us: Histo::new(),
            drain_us: Histo::new(),
            flush_us: Histo::new(),
            pty_bytes: 0,
            input_preempts: 0,
            frames_deferred: 0,
            render_busy: Duration::ZERO,
            pty_chunks: 0,
            pty_budget_hits: 0,
            git_spawns_t0: thegn_svc::git::git_spawn_count()
                .saturating_add(thegn_core::util::core_git_spawn_count()),
            proc_cpu_t0: crate::platform::cpu_clock::process_cpu_ns(),
            child_cpu_t0: crate::platform::cpu_clock::reaped_children_cpu_ns(),
            loop_cpu_t0: thread_cpu_ns(),
            busy: Duration::ZERO,
            report_t0: Instant::now(),
        }
    }

    /// One wakeup observed (loop returned from `poll_input`).
    #[inline]
    pub fn wake(&mut self) {
        self.source_seen = [false; WakeSource::N];
        if enabled() {
            self.wakes += 1;
        }
    }

    /// Attribute one source to this loop turn. Sources are deduplicated per
    /// turn because one wake can coalesce multiple messages from a channel.
    #[inline]
    pub fn wake_source(&mut self, src: WakeSource) {
        if enabled() && !self.source_seen[src as usize] {
            self.source_seen[src as usize] = true;
            self.source_wakes[src as usize] += 1;
        }
    }

    /// One message drained from `src`'s channel. Called per-message at each
    /// drain site (the first statement in the loop body), so attribution needs
    /// just a single inserted line and no trailing bookkeeping.
    #[inline]
    pub fn tick(&mut self, src: WakeSource) {
        if enabled() {
            self.drain_items[src as usize] += 1;
            self.wake_source(src);
        }
    }

    /// Add `n` messages to `src` at once (used by the budgeted PTY drain, which
    /// already counts its own chunks).
    #[inline]
    pub fn tick_n(&mut self, src: WakeSource, n: u64) {
        if n > 0 && enabled() {
            self.drain_items[src as usize] += n;
            self.wake_source(src);
        }
    }

    /// PTY drain stats for the iteration (chunks + bytes consumed, whether the
    /// chunk budget was hit). Also counts as `chunks` `Pty` drains.
    #[inline]
    pub fn pty(&mut self, chunks: u64, bytes: u64, budget_hit: bool) {
        if enabled() {
            self.pty_chunks += chunks;
            self.pty_bytes += bytes;
            if budget_hit {
                self.pty_budget_hits += 1;
            }
            self.tick_n(WakeSource::Pty, chunks);
        }
    }

    /// Count dispatched events, not PTY preemption observations. A latency
    /// sample covers a cohort of one or more events before the next submission.
    pub fn input_event(&mut self) {
        if enabled() {
            self.input_events += 1;
            if self.pending_input_events > 0 {
                self.input_coalesced_events += 1;
            }
            self.pending_input_events += 1;
        }
    }

    pub fn resync(&mut self, dt: Duration) {
        if enabled() {
            self.resync_us.record_us(dt.as_micros() as u64);
        }
    }

    /// One PTY drain pass completed in `dt` (wall time on the loop thread).
    #[inline]
    pub fn drain(&mut self, dt: Duration) {
        if enabled() {
            self.drain_us.record_us(dt.as_micros() as u64);
        }
    }

    /// Legacy encoding/submission timing; sink I/O is included only in sync mode.
    #[inline]
    pub fn flush(&mut self, dt: Duration) {
        if enabled() {
            self.flush_us.record_us(dt.as_micros() as u64);
        }
    }

    /// A drain pass aborted early because input arrived mid-drain.
    #[inline]
    pub fn input_preempt(&mut self) {
        if enabled() {
            self.input_preempts += 1;
        }
    }

    /// The pacing gate deferred a pane-only frame to the trailing flush.
    #[inline]
    pub fn frame_deferred(&mut self) {
        if enabled() {
            self.frames_deferred += 1;
        }
    }

    /// Host frame work through submission took `dt`. `pane_only` identifies
    /// incremental composition, even if a periodic resync re-emitted the full
    /// surface. `input_since` is the earliest host observation in the pending
    /// cohort, taken once on submission. No causal response/display guarantee
    /// is implied. The classified close determines whether it enters latency
    /// accounting or the no-effect counter. Clearing it also releases the
    /// input-priority PTY budget.
    /// Switch stamps likewise measure action→next submission, split by kind.
    /// Both cleared even when accounting is off.
    #[inline]
    pub fn render(
        &mut self,
        dt: Duration,
        pane_only: bool,
        input_since: &mut Option<Instant>,
        input_close: crate::perf_timing::InputClose,
        switch_since: &mut Option<(Instant, SwitchKind)>,
    ) {
        *input_since = None;
        self.pending_input_events = 0;
        let switch = switch_since.take();
        if enabled() {
            self.renders += 1;
            let us = dt.as_micros() as u64;
            if pane_only {
                self.pane_frames += 1;
                self.render_incr_us.record_us(us);
            } else {
                self.full_frames += 1;
                self.render_full_us.record_us(us);
            }
            self.render_us.record_us(us);
            if us > self.frame_budget_us {
                self.frames_over_budget += 1;
            }
            self.render_busy += dt;
            match input_close {
                crate::perf_timing::InputClose::None => {}
                crate::perf_timing::InputClose::Latency(t) => {
                    let input_us = t.elapsed().as_micros() as u64;
                    self.input_us.record_us(input_us);
                    if input_us > self.input_budget_us {
                        self.inputs_over_budget += 1;
                    }
                }
                crate::perf_timing::InputClose::NoEffect => {
                    self.input_no_effect_events += 1;
                }
            }
            if let Some((t, kind)) = switch {
                match kind {
                    SwitchKind::Worktree => {
                        self.switch_us.record_us(t.elapsed().as_micros() as u64)
                    }
                    SwitchKind::Workspace => {
                        self.switch_ws_us.record_us(t.elapsed().as_micros() as u64)
                    }
                }
            }
        }
    }

    /// Woke but nothing was dirty — a wasted wakeup.
    #[inline]
    pub fn render_skip(&mut self) {
        if enabled() {
            self.render_skips += 1;
        }
    }

    /// Add `dt` to the busy-time accumulator (time awake handling a wake).
    #[inline]
    pub fn add_busy(&mut self, dt: Duration) {
        if enabled() {
            self.busy += dt;
        }
    }

    /// Has the rollup interval elapsed? (Cheap; the loop checks this on wake.)
    pub fn due(&self, interval: Duration) -> bool {
        self.report_t0.elapsed() >= interval
    }

    /// The slow-frame guard: the exact median frame this interval is over budget.
    pub(crate) fn frames_over_budget(&self) -> bool {
        median_over_budget(self.render_us.count(), self.frames_over_budget)
    }

    /// The slow-input guard: the exact median input latency is over budget.
    pub(crate) fn input_over_budget(&self) -> bool {
        median_over_budget(self.input_us.count(), self.inputs_over_budget)
    }

    /// The dominant non-Pty wake source this interval (by message count), for
    /// the rollup headline and the wake-storm warning.
    pub fn hot_source(&self) -> WakeSource {
        let mut best = WakeSource::Other;
        let mut best_n = 0u64;
        for &s in &WakeSource::ALL {
            // PTY output is foreground/user-driven; the headline is about which
            // *background* producer dominates (and might be storming).
            if s == WakeSource::Pty {
                continue;
            }
            let n = self.drain_items[s as usize];
            if n > best_n {
                best_n = n;
                best = s;
            }
        }
        best
    }

    /// Message count for one source this interval.
    pub fn items(&self, src: WakeSource) -> u64 {
        self.drain_items[src as usize]
    }

    /// Loop turns in which `src` produced work or woke the loop.
    pub fn source_wakes(&self, src: WakeSource) -> u64 {
        self.source_wakes[src as usize]
    }

    /// Reset all counters and restart the interval clock.
    pub fn take(&mut self) {
        self.drain_items = [0; WakeSource::N];
        self.source_wakes = [0; WakeSource::N];
        self.source_seen = [false; WakeSource::N];
        self.wakes = 0;
        self.renders = 0;
        self.pane_frames = 0;
        self.full_frames = 0;
        self.render_skips = 0;
        self.render_us.reset();
        self.render_incr_us.reset();
        self.render_full_us.reset();
        self.input_us.reset();
        self.input_events = 0;
        self.input_coalesced_events = 0;
        self.input_no_effect_events = 0;
        self.resync_us.reset();
        self.writer = crate::perf_timing::WriterMetrics::default();
        self.writer_deferred = false;
        self.frames_over_budget = 0;
        self.inputs_over_budget = 0;
        self.switch_us.reset();
        self.switch_ws_us.reset();
        self.drain_us.reset();
        self.flush_us.reset();
        self.pty_bytes = 0;
        self.input_preempts = 0;
        self.frames_deferred = 0;
        self.render_busy = Duration::ZERO;
        self.pty_chunks = 0;
        self.pty_budget_hits = 0;
        self.git_spawns_t0 = thegn_svc::git::git_spawn_count()
            .saturating_add(thegn_core::util::core_git_spawn_count());
        self.proc_cpu_t0 = crate::platform::cpu_clock::process_cpu_ns();
        self.child_cpu_t0 = crate::platform::cpu_clock::reaped_children_cpu_ns();
        self.loop_cpu_t0 = thread_cpu_ns();
        self.busy = Duration::ZERO;
        self.report_t0 = Instant::now();
    }
}

impl Default for LoopPerf {
    fn default() -> Self {
        Self::new()
    }
}

/// A periodic snapshot of loop + subsystem perf, produced by [`LoopPerf::rollup`]
/// and consumed by the live Telemetry overlay. All rates are per-second.
#[derive(Clone, Debug, Default)]
pub struct PerfSnapshot {
    pub interval_seconds: f64,
    pub frame_samples: u64,
    pub input_samples: u64,
    pub input_events: u64,
    pub input_coalesced_events: u64,
    pub input_no_effect_events: u64,
    pub resync_samples: u64,
    pub resync_p99_us: u64,
    pub writer_frames: u64,
    pub writer_failed_frames: u64,
    pub writer_deferred_rollups: u64,
    pub writer_input_samples: u64,
    pub writer_queue_p99_us: u64,
    pub writer_write_p99_us: u64,
    pub writer_completion_p99_us: u64,
    /// Bucket lower edge; read with `writer_frames`.
    pub writer_completion_p95_us: u64,
    pub writer_input_p99_us: u64,
    /// Bucket lower edge; read with `writer_input_samples`.
    pub writer_input_p95_us: u64,
    pub hydrate_calls: u64,
    pub hydrate_child_calls: u64,
    pub wakes_per_s: f64,
    pub renders_per_s: f64,
    pub pane_frames_per_s: f64,
    pub full_frames_per_s: f64,
    pub render_skips_per_s: f64,
    pub render_p50_us: u64,
    pub render_p99_us: u64,
    /// Bucket lower edge; read with `frame_samples`.
    pub render_p95_us: u64,
    /// Full-recompose frame cost percentiles (0 when no full frame rendered).
    /// The blended `render_p*` averages these into the cheap pane frames.
    pub render_full_p50_us: u64,
    pub render_full_p99_us: u64,
    /// Pane-only fast-path frame cost percentiles.
    pub render_incr_p50_us: u64,
    pub render_incr_p99_us: u64,
    /// Legacy first-observation→submission percentiles; consult input_samples
    /// to distinguish no observations from the zero-microsecond bucket.
    pub input_p50_us: u64,
    pub input_p99_us: u64,
    /// Bucket lower edge; read with `input_samples`.
    pub input_p95_us: u64,
    /// Switch→first-frame latency percentiles (0 when no switch happened).
    /// Tab/worktree switches only; workspace switches are `switch_ws_*`.
    pub switch_samples: u64,
    pub switch_p50_us: u64,
    /// Bucket lower edge; read with `switch_samples`.
    pub switch_p95_us: u64,
    pub switch_p99_us: u64,
    /// Workspace-switch→first-frame latency percentiles.
    pub switch_ws_p50_us: u64,
    pub switch_ws_p99_us: u64,
    /// PTY drain wall-time percentiles per loop iteration.
    pub drain_p50_us: u64,
    pub drain_p99_us: u64,
    /// Legacy wire-encoding/submission percentiles (includes write in sync mode).
    pub flush_p50_us: u64,
    pub flush_p99_us: u64,
    pub pty_bytes_per_s: f64,
    pub idle_ratio: f64,
    /// Fraction of wall-clock spent in host frame work through submission. Unlike
    /// `idle_ratio`, this exposes a slow-render cost even when the loop blocks
    /// most of the time between frames.
    pub render_busy_ratio: f64,
    /// The exact median frame exceeded `THEGN_FRAME_BUDGET_US` (the slow-frame
    /// guard); `render_p50_us` is a bucket lower edge and can read under budget.
    pub render_p50_over_budget: bool,
    pub hot_source: &'static str,
    pub hot_items_per_s: f64,
    pub pty_chunks_per_s: f64,
    /// Pending log records in the bounded ingress at this rollup.
    pub log_pending: usize,
    /// Cumulative records dropped by log ingress overload.
    pub log_dropped_total: u64,
    /// Age of the oldest pending log record in milliseconds (zero when empty).
    pub log_oldest_ms: u64,
    /// Per-subsystem CPU ms this interval, in [`Subsys::ALL`] order.
    #[allow(dead_code)] // surfaced by the Telemetry overlay's per-subsystem breakdown
    pub cpu_ms: [f64; Subsys::N],
    pub cpu_process_ms: f64,
    pub cpu_loop_ms: f64,
    pub cpu_scan_ms: f64,
    /// Reaped children only; CPU appears when a child is reaped, not while it runs.
    pub cpu_children_reaped_ms: f64,
    /// Process CPU not attributed to the loop thread or measured off-loop spans.
    pub cpu_unattributed_ms: f64,
    /// Cumulative allocator trim and arena-cap observability since process start.
    pub malloc: crate::mem::AllocStats,
}

impl LoopPerf {
    /// Compute rates, emit the `thegn::perf` tracing rollup (+ a wake-storm
    /// warning if idle but pulsing), drain the CPU ledger, reset, and return a
    /// snapshot for the live overlay. Called by the loop when [`due`](Self::due)
    /// — never on its own timer (that would add a wake source).
    pub fn rollup(
        &mut self,
        boundary: Instant,
        log_pending: usize,
        log_dropped_total: u64,
        log_oldest_ms: u64,
    ) -> PerfSnapshot {
        let secs = boundary
            .saturating_duration_since(self.report_t0)
            .as_secs_f64()
            .max(1e-9);
        let cpu = CPU.take();
        let cpu_totals = cpu_attribution(
            crate::platform::cpu_clock::process_cpu_ns().saturating_sub(self.proc_cpu_t0),
            thread_cpu_ns().saturating_sub(self.loop_cpu_t0),
            crate::platform::cpu_clock::reaped_children_cpu_ns().saturating_sub(self.child_cpu_t0),
            &cpu,
        );
        let mut cpu_ms = [0.0f64; Subsys::N];
        for i in 0..Subsys::N {
            cpu_ms[i] = cpu[i].0 as f64 / 1.0e6;
        }
        let hot = self.hot_source();
        let hot_items = self.items(hot);
        let busy_ratio = (self.busy.as_secs_f64() / secs).clamp(0.0, 1.0);
        let snap = PerfSnapshot {
            interval_seconds: secs,
            frame_samples: self.render_us.count(),
            input_samples: self.input_us.count(),
            input_events: self.input_events,
            input_coalesced_events: self.input_coalesced_events,
            input_no_effect_events: self.input_no_effect_events,
            resync_samples: self.resync_us.count(),
            resync_p99_us: self.resync_us.percentile_us(0.99),
            writer_frames: self.writer.completion_us.count(),
            writer_failed_frames: self.writer.failed_frames,
            writer_deferred_rollups: self.writer.deferred_rollups,
            writer_input_samples: self.writer.input_completion_us.count(),
            writer_queue_p99_us: self.writer.queue_us.percentile_us(0.99),
            writer_write_p99_us: self.writer.write_us.percentile_us(0.99),
            writer_completion_p99_us: self.writer.completion_us.percentile_us(0.99),
            writer_completion_p95_us: self.writer.completion_us.percentile_us(0.95),
            writer_input_p99_us: self.writer.input_completion_us.percentile_us(0.99),
            writer_input_p95_us: self.writer.input_completion_us.percentile_us(0.95),
            hydrate_calls: cpu[Subsys::Hydrate as usize].1,
            hydrate_child_calls: cpu[Subsys::HydrateChild as usize].1,
            wakes_per_s: self.wakes as f64 / secs,
            renders_per_s: self.renders as f64 / secs,
            pane_frames_per_s: self.pane_frames as f64 / secs,
            full_frames_per_s: self.full_frames as f64 / secs,
            render_skips_per_s: self.render_skips as f64 / secs,
            render_p50_us: self.render_us.percentile_us(0.50),
            render_p99_us: self.render_us.percentile_us(0.99),
            render_p95_us: self.render_us.percentile_us(0.95),
            render_full_p50_us: self.render_full_us.percentile_us(0.50),
            render_full_p99_us: self.render_full_us.percentile_us(0.99),
            render_incr_p50_us: self.render_incr_us.percentile_us(0.50),
            render_incr_p99_us: self.render_incr_us.percentile_us(0.99),
            input_p50_us: self.input_us.percentile_us(0.50),
            input_p99_us: self.input_us.percentile_us(0.99),
            input_p95_us: self.input_us.percentile_us(0.95),
            switch_samples: self.switch_us.count(),
            switch_p50_us: self.switch_us.percentile_us(0.50),
            switch_p95_us: self.switch_us.percentile_us(0.95),
            switch_p99_us: self.switch_us.percentile_us(0.99),
            switch_ws_p50_us: self.switch_ws_us.percentile_us(0.50),
            switch_ws_p99_us: self.switch_ws_us.percentile_us(0.99),
            drain_p50_us: self.drain_us.percentile_us(0.50),
            drain_p99_us: self.drain_us.percentile_us(0.99),
            flush_p50_us: self.flush_us.percentile_us(0.50),
            flush_p99_us: self.flush_us.percentile_us(0.99),
            pty_bytes_per_s: self.pty_bytes as f64 / secs,
            idle_ratio: 1.0 - busy_ratio,
            render_busy_ratio: (self.render_busy.as_secs_f64() / secs).clamp(0.0, 1.0),
            render_p50_over_budget: self.frames_over_budget(),
            hot_source: hot.label(),
            hot_items_per_s: hot_items as f64 / secs,
            pty_chunks_per_s: self.pty_chunks as f64 / secs,
            log_pending,
            log_dropped_total,
            log_oldest_ms,
            cpu_ms,
            cpu_process_ms: cpu_totals.process_ms,
            cpu_loop_ms: cpu_totals.loop_ms,
            cpu_scan_ms: cpu_totals.scan_ms,
            cpu_children_reaped_ms: cpu_totals.children_ms,
            cpu_unattributed_ms: cpu_totals.unattributed_ms,
            malloc: crate::mem::alloc_stats(),
        };

        // Cumulative since process start, not per-interval: the worst open is a
        // high-water mark, and resetting it every rollup would discard the one
        // observation the counter exists to catch.
        let db_open = thegn_core::db_open_stats::snapshot();

        tracing::info!(
            target: "thegn::perf",
            metric_version = 2,
            interval_seconds = snap.interval_seconds,
            log_pending = snap.log_pending,
            log_dropped_total = snap.log_dropped_total,
            log_oldest_ms = snap.log_oldest_ms,
            frame_samples = snap.frame_samples,
            input_samples = snap.input_samples,
            input_events = snap.input_events,
            input_coalesced_events = snap.input_coalesced_events,
            input_no_effect_events = snap.input_no_effect_events,
            resync_samples = snap.resync_samples,
            resync_p99_us = snap.resync_p99_us,
            writer_metrics_deferred = self.writer_deferred,
            writer_frames = snap.writer_frames,
            writer_failed_frames = snap.writer_failed_frames,
            writer_deferred_rollups = snap.writer_deferred_rollups,
            writer_input_samples = snap.writer_input_samples,
            writer_queue_p99_us = snap.writer_queue_p99_us,
            writer_write_p99_us = snap.writer_write_p99_us,
            writer_completion_p99_us = snap.writer_completion_p99_us,
            writer_completion_p95_us = snap.writer_completion_p95_us,
            writer_input_p99_us = snap.writer_input_p99_us,
            writer_input_p95_us = snap.writer_input_p95_us,
            hydrate_calls = snap.hydrate_calls,
            hydrate_child_calls = snap.hydrate_child_calls,
            cpu_hydrate_child_ms = cpu_ms[Subsys::HydrateChild as usize],
            cpu_process_ms = snap.cpu_process_ms,
            cpu_loop_ms = snap.cpu_loop_ms,
            cpu_scan_ms = snap.cpu_scan_ms,
            cpu_children_reaped_ms = snap.cpu_children_reaped_ms,
            cpu_unattributed_ms = snap.cpu_unattributed_ms,
            wakes_per_s = snap.wakes_per_s,
            renders_per_s = snap.renders_per_s,
            pane_frames_per_s = snap.pane_frames_per_s,
            full_frames_per_s = snap.full_frames_per_s,
            render_skips_per_s = snap.render_skips_per_s,
            render_p50_us = snap.render_p50_us,
            render_p99_us = snap.render_p99_us,
            render_p95_us = snap.render_p95_us,
            // Loop-thread `Db::open` (THE-179). `max` is the number to read:
            // SQLite's busy_timeout here is 5s, so one contended open on the
            // loop is a five-second freeze that a mean would hide entirely.
            db_open_loop_calls = db_open.calls,
            db_open_loop_mean_us = db_open.mean_us(),
            db_open_loop_max_us = db_open.max_us,
            db_open_loop_top_sites = %db_open_top_sites_text(&db_open),
            render_full_p50_us = snap.render_full_p50_us,
            render_full_p99_us = snap.render_full_p99_us,
            render_incr_p50_us = snap.render_incr_p50_us,
            render_incr_p99_us = snap.render_incr_p99_us,
            input_p50_us = snap.input_p50_us,
            input_p99_us = snap.input_p99_us,
            input_p95_us = snap.input_p95_us,
            switch_samples = snap.switch_samples,
            switch_p50_us = snap.switch_p50_us,
            switch_p95_us = snap.switch_p95_us,
            switch_p99_us = snap.switch_p99_us,
            switch_ws_p50_us = snap.switch_ws_p50_us,
            switch_ws_p99_us = snap.switch_ws_p99_us,
            drain_p50_us = snap.drain_p50_us,
            drain_p99_us = snap.drain_p99_us,
            flush_p50_us = snap.flush_p50_us,
            flush_p99_us = snap.flush_p99_us,
            idle_ratio = snap.idle_ratio,
            render_busy_ratio = snap.render_busy_ratio,
            hot_source = snap.hot_source,
            hot_items_per_s = snap.hot_items_per_s,
            pty_chunks_per_s = snap.pty_chunks_per_s,
            pty_bytes_per_s = snap.pty_bytes_per_s,
            pty_budget_hits = self.pty_budget_hits,
            input_preempts = self.input_preempts,
            frames_deferred = self.frames_deferred,
            cpu_hydrate_ms = cpu_ms[Subsys::Hydrate as usize],
            cpu_stats_ms = cpu_ms[Subsys::Stats as usize],
            cpu_pr_ms = cpu_ms[Subsys::Pr as usize],
            cpu_metrics_ms = cpu_ms[Subsys::Metrics as usize],
            cpu_diff_ms = cpu_ms[Subsys::Diff as usize],
            git_spawns_per_s = thegn_svc::git::git_spawn_count()
                .saturating_add(thegn_core::util::core_git_spawn_count())
                .saturating_sub(self.git_spawns_t0) as f64
                / secs,
            git_spawn_top = thegn_core::git_spawn_stats::top_text(
                &thegn_core::git_spawn_stats::take_window(),
                3
            ),
            // Allocator counters are cumulative since process start, like db_open.
            malloc_arena_max = snap.malloc.arena_cap.max,
            malloc_arena_cap_applied = snap.malloc.arena_cap.applied,
            malloc_trims_idle = snap.malloc.trims_idle,
            malloc_trims_scan = snap.malloc.trims_scan,
            malloc_scan_drains = snap.malloc.scan_drains,
            malloc_trims_released = snap.malloc.trims_released,
            malloc_trim_bytes = snap.malloc.trim_bytes,
            malloc_trim_total_us = snap.malloc.trim_total_us,
            malloc_trim_max_us = snap.malloc.trim_max_us,
            "perf rollup"
        );

        // Background admission (sched.rs): cumulative since process start, like db_open.
        let sched = crate::sched::admission_snapshot();
        tracing::info!(
            target: "thegn::perf",
            sched_admitted = sched.admitted,
            sched_refused = sched.refused,
            sched_unavailable = sched.unavailable,
            sched_started = sched.started,
            sched_finished = sched.finished,
            sched_in_flight = sched.in_flight(),
            sched_queued = sched.queued(),
            sched_wait_samples = sched.wait_samples,
            sched_wait_mean_us = sched.wait_mean_us(),
            sched_wait_max_us = sched.wait_us_max,
            sched_service_samples = sched.service_samples,
            sched_service_mean_us = sched.service_mean_us(),
            sched_service_max_us = sched.service_us_max,
            "sched admission"
        );

        // Per-source breakdown at debug level (mirrors the startup/frame tiers).
        for &s in &WakeSource::ALL {
            let n = self.items(s);
            let wakes = self.source_wakes(s);
            if n > 0 || wakes > 0 {
                tracing::debug!(
                    target: "thegn::perf",
                    source = s.label(),
                    wakeups_per_s = wakes as f64 / secs,
                    items_per_s = n as f64 / secs,
                    "perf source"
                );
            }
        }

        // Wake storm: loop is essentially idle (doing no real work) yet the
        // waker keeps pulsing. Attribute it honestly — a background producer
        // (the diff-watcher `.git/` storm class) versus a pane flooding the loop
        // with output — instead of always blaming the top background source.
        // `pty_chunks_per_s` is included in both lines so the picture is never
        // ambiguous. WARN shows at the default level.
        match classify_wake_storm(
            snap.idle_ratio,
            snap.wakes_per_s,
            snap.pty_chunks_per_s,
            snap.hot_items_per_s,
            wake_storm_limit(),
            pty_storm_limit(),
        ) {
            WakeStorm::Background => tracing::warn!(
                target: "thegn::perf",
                wakes_per_s = snap.wakes_per_s,
                pty_chunks_per_s = snap.pty_chunks_per_s,
                hot_source = snap.hot_source,
                hot_items_per_s = snap.hot_items_per_s,
                "wake storm while idle: {} dominating",
                snap.hot_source
            ),
            WakeStorm::Pty => tracing::warn!(
                target: "thegn::perf",
                wakes_per_s = snap.wakes_per_s,
                pty_chunks_per_s = snap.pty_chunks_per_s,
                "wake storm: pane output flooding the loop"
            ),
            WakeStorm::None => {}
        }

        // Slow-frame guard: the median frame blew the host submission-path budget. Keys
        // on cost-per-frame, NOT wake count or idle ratio — the condition the
        // storm warning above is structurally blind to (a 120ms frame fired a
        // few times a second still reads as "85% idle, 3 wakes/s"). This is the
        // is a budget observation; it does not diagnose a recomposition cause.
        if snap.render_p50_over_budget {
            tracing::warn!(
                target: "thegn::perf",
                render_p50_lower_bound_us = snap.render_p50_us,
                render_p99_us = snap.render_p99_us,
                render_busy_ratio = snap.render_busy_ratio,
                full_frames_per_s = snap.full_frames_per_s,
                budget_us = self.frame_budget_us,
                render_p50_over_budget = true,
                "slow frames: exact submission-path p50 exceeds budget"
            );
        }

        // Slow-input guard: the median keypress/click took longer than the input
        // budget to reach the screen — the direct "the UI feels laggy" signal,
        // which the render/idle/wake proxies structurally miss (a switch can stall
        // input for 500ms on background work while frames stay cheap and the loop
        // reads as mostly idle). Gated on having observed input this interval.
        if self.input_over_budget() {
            tracing::warn!(
                target: "thegn::perf",
                input_p50_lower_bound_us = snap.input_p50_us,
                input_p99_us = snap.input_p99_us,
                budget_us = self.input_budget_us,
                input_p50_over_budget = true,
                "slow input: exact observation-to-submission p50 exceeds budget"
            );
        }

        crate::perf_rt::report(snap.interval_seconds);
        crate::revtunnel::report_rejection_counts(snap.interval_seconds);
        self.take();
        // Rollup/logging/publication work belongs to the NEXT interval, whose
        // active clock uses this exact same boundary. Do not discard its cost.
        self.report_t0 = boundary;
        snap
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The master switch is process-global; serialize the two tests that flip it
    // so cargo's parallel test threads don't clobber each other's state.
    static TEST_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    // Fixed limits matching the production defaults so the cases read clearly.
    const WAKE: f64 = 20.0;
    const PTY: f64 = 200.0;

    #[test]
    fn thegn_log_enables_perf_only_for_a_live_perf_directive() {
        assert!(log_spec_selects_perf("info,thegn::perf=info"));
        assert!(log_spec_selects_perf("thegn::perf"));
        assert!(log_spec_selects_perf("warn, thegn::perf::rt = debug"));
        assert!(!log_spec_selects_perf("info,thegn::perf=off"));
        assert!(!log_spec_selects_perf("info,thegn::perf=0"));
        assert!(!log_spec_selects_perf("thegn::perf=info,thegn::perf=off"));
        assert!(!log_spec_selects_perf("thegn::perf[span{field=value}]=off"));
        assert!(log_spec_selects_perf(
            "thegn::perf[span{field=one}]=off,thegn::perf[span{field=two}]=info"
        ));
        assert!(log_spec_selects_perf(
            "thegn::perf=off,thegn::perf::rt=info"
        ));
        assert!(!log_spec_selects_perf("info,thegn::perf=OFF"));
        assert!(!log_spec_selects_perf("info"));
        assert!(!log_spec_selects_perf("thegn::perfetto=info"));
        assert!(!log_spec_selects_perf(""));
        assert!(perf_requested_from_values(
            None,
            Some("info,thegn::perf=info")
        ));
        assert!(!perf_requested_from_values(
            None,
            Some("info,thegn::perf=off")
        ));
        assert!(perf_requested_from_values(
            Some("true"),
            Some("thegn::perf=off")
        ));
    }

    #[test]
    fn db_open_top_sites_text_returns_an_owned_string() {
        let rendered: String =
            db_open_top_sites_text(&thegn_core::db_open_stats::OpenStats::default());
        assert!(rendered.is_empty());
    }

    #[test]
    fn busy_loop_never_storms() {
        // High wakes but the loop is actually working (low idle_ratio) ⇒ no warn.
        assert_eq!(
            classify_wake_storm(0.50, 80.0, 80.0, 1.0, WAKE, PTY),
            WakeStorm::None
        );
    }

    #[test]
    fn pty_driven_idle_wakes_are_not_a_background_storm() {
        // The real-world false positive: ~76 wakes/s, idle, but PTY output is the
        // driver (pty_chunks ≈ wakes) and the top background source is tiny. This
        // must NOT warn as "Refresh/Model dominating", and ~76/s is below the
        // (high) PTY runaway limit, so it must not warn at all.
        assert_eq!(
            classify_wake_storm(0.97, 76.0, 76.0, 1.2, WAKE, PTY),
            WakeStorm::None
        );
    }

    #[test]
    fn runaway_pane_trips_the_pty_storm() {
        // A pane truly flooding the loop (past the PTY limit) is still surfaced,
        // but labeled as PTY — not blamed on a background source.
        assert_eq!(
            classify_wake_storm(0.97, 350.0, 350.0, 2.0, WAKE, PTY),
            WakeStorm::Pty
        );
    }

    #[test]
    fn genuine_background_storm_still_warns_with_correct_source() {
        // The diff-watcher `.git/` storm: background source dominates, PTY quiet.
        assert_eq!(
            classify_wake_storm(0.99, 60.0, 0.5, 55.0, WAKE, PTY),
            WakeStorm::Background
        );
    }

    #[test]
    fn wake_rate_within_budget_never_storms() {
        assert_eq!(
            classify_wake_storm(0.99, 10.0, 0.0, 9.0, WAKE, PTY),
            WakeStorm::None
        );
    }

    #[test]
    fn histo_percentiles_are_monotonic_and_bounded() {
        let mut h = Histo::new();
        assert!(h.is_empty());
        // 900 samples clustered around ~1ms (512us bucket: floor(log2(1000))=9).
        for _ in 0..900 {
            h.record_us(1000);
        }
        // 100 slow outliers near ~16ms (8192us bucket: floor(log2(16000))=13).
        for _ in 0..100 {
            h.record_us(16_000);
        }
        assert!(!h.is_empty());
        let p50 = h.percentile_us(0.5);
        let p99 = h.percentile_us(0.99);
        assert!(p50 <= p99, "p50 {p50} should be <= p99 {p99}");
        // p50 lands in the fast bucket; p99 (rank 990 > 900 fast) reaches the outliers.
        assert_eq!(p50, 512);
        assert!(p99 >= 8192, "p99 {p99} should reflect the 16ms outliers");
    }

    #[test]
    fn histo_p95_lands_in_the_tail_bucket() {
        // Positive control: the existing bucket histogram already computes this correctly.
        let mut h = Histo::new();
        for _ in 0..900 {
            h.record_us(1_000);
        }
        for _ in 0..100 {
            h.record_us(16_000);
        }
        assert_eq!(h.percentile_us(0.95), 8192);

        let mut fast = Histo::new();
        for _ in 0..1_000 {
            fast.record_us(1_000);
        }
        assert_eq!(fast.percentile_us(0.95), 512);
    }

    #[test]
    fn tail_min_samples_is_the_smallest_count_whose_p95_is_not_the_maximum() {
        for n in 1..TAIL_MIN_SAMPLES {
            assert_eq!((0.95 * n as f64).ceil() as u64, n);
        }
        let n = TAIL_MIN_SAMPLES;
        assert!(((0.95 * n as f64).ceil() as u64) < n);
    }

    #[test]
    fn histo_handles_zero_and_reset() {
        let mut h = Histo::new();
        h.record_us(0);
        assert_eq!(h.percentile_us(0.5), 0);
        h.reset();
        assert!(h.is_empty());
        assert_eq!(h.percentile_us(0.99), 0);
    }

    #[test]
    fn cpu_ledger_add_take_resets() {
        let ledger = CpuLedger::new();
        ledger.add(Subsys::Hydrate, 100);
        ledger.add(Subsys::Hydrate, 50);
        ledger.add(Subsys::Stats, 7);
        let first = ledger.take();
        assert_eq!(first[Subsys::Hydrate as usize], (150, 2));
        assert_eq!(first[Subsys::Stats as usize], (7, 1));
        assert_eq!(first[Subsys::Pr as usize], (0, 0));
        // take() resets, so a second read is all zeros.
        let second = ledger.take();
        assert_eq!(second[Subsys::Hydrate as usize], (0, 0));
    }

    #[test]
    fn cpu_attribution_subtracts_loop_and_off_loop_ledger_only() {
        let mut ledger = [(0, 0); Subsys::N];
        ledger[Subsys::Hydrate as usize].0 = 20_000_000;
        ledger[Subsys::HydrateChild as usize].0 = 5_000_000;
        ledger[Subsys::Scan as usize].0 = 30_000_000;
        ledger[Subsys::Switch as usize].0 = 4_000_000;
        ledger[Subsys::SwitchPrep as usize].0 = 6_000_000;
        let result = cpu_attribution(100_000_000, 10_000_000, 7_000_000, &ledger);
        assert_eq!(result.process_ms, 100.0);
        assert_eq!(result.loop_ms, 10.0);
        assert_eq!(result.scan_ms, 30.0);
        assert_eq!(result.children_ms, 7.0);
        assert_eq!(result.unattributed_ms, 35.0);
    }

    #[test]
    fn cpu_attribution_saturates_when_ledger_exceeds_process() {
        let mut ledger = [(0, 0); Subsys::N];
        ledger[Subsys::Hydrate as usize].0 = 80;
        ledger[Subsys::Scan as usize].0 = 40;
        let result = cpu_attribution(100, 10, 0, &ledger);
        assert_eq!(result.unattributed_ms, 0.0);
    }

    #[test]
    fn on_loop_classification_is_pinned() {
        let on_loop: Vec<_> = Subsys::ALL
            .iter()
            .copied()
            .filter(|sub| sub.on_loop())
            .collect();
        assert_eq!(
            on_loop,
            [
                Subsys::Switch,
                Subsys::SwitchPrep,
                Subsys::Drawer,
                Subsys::Rows,
                Subsys::Relayout,
            ]
        );
        assert!(!Subsys::Scan.on_loop());
        assert_eq!(Subsys::Scan.label(), "scan");
        assert_eq!(Subsys::ALL[Subsys::N - 1], Subsys::Scan);
    }

    #[test]
    fn zero_bucket_still_reports_its_sample_count() {
        let mut histogram = Histo::new();
        assert_eq!(histogram.count(), 0);
        histogram.record_us(1);
        assert_eq!(histogram.percentile_us(0.99), 0);
        assert_eq!(histogram.count(), 1);
    }

    #[test]
    fn median_over_budget_uses_the_median_rank() {
        assert!(!median_over_budget(0, 0));
        assert!(median_over_budget(1, 1));
        assert!(!median_over_budget(1, 0));
        assert!(
            !median_over_budget(2, 1),
            "p50 rank 1 of 2 is the in-budget sample"
        );
        assert!(median_over_budget(2, 2));
        assert!(median_over_budget(3, 2));
        assert!(!median_over_budget(3, 1));
    }

    #[test]
    fn slow_guards_judge_the_exact_median_not_the_bucket_lower_edge() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        set_enabled(true);
        let mut lp = LoopPerf::new();
        lp.frame_budget_us = 20_000;
        lp.input_budget_us = 50_000;
        lp.render(
            Duration::from_millis(30),
            false,
            &mut None,
            crate::perf_timing::InputClose::None,
            &mut None,
        );
        // Inject a deterministic observed latency: the exact sample is over
        // budget while its histogram lower edge remains below the threshold.
        lp.input_us.record_us(60_000);
        lp.inputs_over_budget = 1;
        // The reported percentiles are bucket lower edges that read UNDER budget,
        // which is why the guards must not compare them against the budget.
        assert_eq!(lp.render_us.percentile_us(0.5), 16_384);
        assert_eq!(lp.input_us.percentile_us(0.5), 32_768);
        assert!(lp.frames_over_budget(), "30ms median frame vs 20ms budget");
        assert!(lp.input_over_budget(), "60ms median input vs 50ms budget");
        let snap = lp.rollup(Instant::now(), 0, 0, 0);
        assert!(snap.render_p50_over_budget);
        assert!(!lp.frames_over_budget(), "the rollup resets the interval");

        lp.render(
            Duration::from_millis(10),
            false,
            &mut None,
            crate::perf_timing::InputClose::None,
            &mut None,
        );
        assert!(!lp.frames_over_budget());
        set_enabled(false);
    }

    #[test]
    fn rollup_emits_both_slow_warnings_only_when_exact_medians_exceed_budget() {
        use std::io::{self, Write};
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct Capture(Arc<Mutex<Vec<u8>>>);

        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
            type Writer = Self;

            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        set_enabled(true);
        let collect_warnings = |mut lp: LoopPerf| {
            let output = Capture(Arc::new(Mutex::new(Vec::new())));
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .without_time()
                .with_ansi(false)
                .with_writer(output.clone())
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                let _ = lp.rollup(Instant::now(), 0, 0, 0);
            });
            String::from_utf8(output.0.lock().unwrap().clone()).unwrap()
        };

        let mut over = LoopPerf::new();
        over.frame_budget_us = 20_000;
        over.input_budget_us = 50_000;
        over.render(
            Duration::from_micros(30_000),
            false,
            &mut None,
            crate::perf_timing::InputClose::None,
            &mut None,
        );
        over.input_us.record_us(60_000);
        over.inputs_over_budget = 1;
        let warnings = collect_warnings(over);
        assert!(warnings.contains("slow frames"), "warnings: {warnings}");
        assert!(warnings.contains("slow input"), "warnings: {warnings}");
        assert!(
            warnings.contains("render_p50_lower_bound_us=16384"),
            "{warnings}"
        );
        assert!(warnings.contains("budget_us=20000"), "{warnings}");
        assert!(
            warnings.contains("input_p50_lower_bound_us=32768"),
            "{warnings}"
        );
        assert!(warnings.contains("budget_us=50000"), "{warnings}");
        assert!(
            warnings.contains("render_p50_over_budget=true"),
            "{warnings}"
        );
        assert!(
            warnings.contains("input_p50_over_budget=true"),
            "{warnings}"
        );

        let mut in_budget = LoopPerf::new();
        in_budget.frame_budget_us = 20_000;
        in_budget.input_budget_us = 50_000;
        in_budget.render(
            Duration::from_millis(10),
            false,
            &mut None,
            crate::perf_timing::InputClose::None,
            &mut None,
        );
        in_budget.input_us.record_us(40_000);
        let warnings = collect_warnings(in_budget);
        assert!(!warnings.contains("slow frames"), "warnings: {warnings}");
        assert!(!warnings.contains("slow input"), "warnings: {warnings}");
        set_enabled(false);
    }

    #[test]
    fn rollup_counts_cohorts_and_uses_the_supplied_reset_boundary() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        set_enabled(true);
        let mut lp = LoopPerf::new();
        let start = lp.report_t0;
        lp.input_event();
        lp.input_event();
        lp.render(
            Duration::from_millis(1),
            true,
            &mut Some(start),
            crate::perf_timing::InputClose::Latency(start),
            &mut None,
        );
        lp.resync(Duration::from_micros(200));
        lp.add_busy(Duration::from_millis(3));
        let boundary = start + Duration::from_millis(10);
        let snapshot = lp.rollup(boundary, 7, 13, 42);
        assert_eq!(snapshot.frame_samples, 1);
        assert_eq!(snapshot.input_samples, 1);
        assert_eq!(snapshot.input_events, 2);
        assert_eq!(snapshot.input_coalesced_events, 1);
        assert_eq!(snapshot.resync_samples, 1);
        assert_eq!(snapshot.interval_seconds, 0.01);
        assert_eq!(snapshot.log_pending, 7);
        assert_eq!(snapshot.log_dropped_total, 13);
        assert_eq!(snapshot.log_oldest_ms, 42);
        assert!((snapshot.idle_ratio - 0.7).abs() < 1e-9);
        assert_eq!(lp.report_t0, boundary);
        assert_eq!(lp.input_events, 0);
        // Publication/dispatch after the boundary belongs to the new interval.
        lp.add_busy(Duration::from_millis(4));
        let next = lp.rollup(boundary + Duration::from_millis(10), 0, 0, 0);
        assert!((next.idle_ratio - 0.6).abs() < 1e-9);
        assert_eq!(next.input_samples, 0);
        set_enabled(false);
    }

    #[test]
    fn loop_perf_noop_when_disabled() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        set_enabled(false);
        let mut lp = LoopPerf::new();
        lp.wake();
        lp.tick(WakeSource::Model);
        lp.render(
            Duration::from_micros(900),
            false,
            &mut None,
            crate::perf_timing::InputClose::None,
            &mut None,
        );
        // Stamps are consumed even while accounting is off (they also gate the
        // input-priority PTY budget, which must not stick).
        let mut input = Some(Instant::now());
        let t = input.expect("input stamp was set");
        let mut switch = Some((Instant::now(), SwitchKind::Worktree));
        lp.render(
            Duration::from_micros(900),
            false,
            &mut input,
            crate::perf_timing::InputClose::Latency(t),
            &mut switch,
        );
        assert!(input.is_none());
        assert!(switch.is_none());
        assert_eq!(lp.wakes, 0);
        assert_eq!(lp.renders, 0);
        assert_eq!(lp.items(WakeSource::Model), 0);
    }

    #[test]
    fn loop_perf_counts_when_enabled() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        set_enabled(true);
        let mut lp = LoopPerf::new();
        lp.wake();
        lp.wake();
        lp.tick(WakeSource::Model);
        lp.tick(WakeSource::Model);
        lp.tick(WakeSource::Model);
        lp.tick(WakeSource::Model);
        lp.tick(WakeSource::Model);
        lp.tick(WakeSource::Stats);
        lp.pty(10, 80 * 1024, true);
        lp.drain(Duration::from_micros(300));
        lp.flush(Duration::from_micros(120));
        let t = Instant::now();
        let mut input = Some(t);
        lp.render(
            Duration::from_micros(900),
            true,
            &mut input,
            crate::perf_timing::InputClose::Latency(t),
            &mut Some((Instant::now(), SwitchKind::Worktree)),
        );
        lp.render_skip();
        assert_eq!(lp.wakes, 2);
        assert_eq!(lp.renders, 1);
        assert_eq!(lp.pane_frames, 1);
        assert_eq!(lp.full_frames, 0);
        assert_eq!(lp.render_skips, 1);
        assert_eq!(lp.pty_chunks, 10);
        assert_eq!(lp.pty_bytes, 80 * 1024);
        assert_eq!(lp.pty_budget_hits, 1);
        assert_eq!(lp.items(WakeSource::Model), 5);
        assert_eq!(lp.source_wakes(WakeSource::Model), 1);
        assert_eq!(lp.hot_source(), WakeSource::Model);
        assert_eq!(lp.items(WakeSource::Pty), 10);
        // The render carried input + switch stamps, so both latency samples landed.
        assert!(!lp.input_us.is_empty());
        assert!(!lp.switch_us.is_empty());
        // A pane-only frame lands in the incremental histogram, not the full one.
        assert!(!lp.render_incr_us.is_empty());
        assert!(lp.render_full_us.is_empty());
        // Worktree switch: the workspace histogram stays empty.
        assert!(lp.switch_ws_us.is_empty());
        assert!(!lp.drain_us.is_empty());
        assert!(!lp.flush_us.is_empty());
        set_enabled(false);
    }

    #[test]
    fn idle_perf_interval_has_no_wakes_after_startup_baseline() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        set_enabled(true);
        let mut lp = LoopPerf::new();

        // Model the startup turn, then a producer-free parked interval. The
        // idle poll policy must remain blocking and add no source wake.
        assert_eq!(
            crate::idle_poll::poll_timeout(None, false, false, false),
            None
        );
        lp.wake();
        assert_eq!(
            lp.wakes, 1,
            "one startup loop turn is the documented baseline"
        );
        for source in WakeSource::ALL {
            assert_eq!(lp.source_wakes(source), 0, "unexpected {source:?} wake");
        }
        lp.take();
        assert_eq!(lp.wakes, 0, "parked idle interval must add no wakeups");
        for source in WakeSource::ALL {
            assert_eq!(lp.source_wakes(source), 0, "unexpected {source:?} wake");
        }
        set_enabled(false);
    }

    #[test]
    fn source_wakeups_are_deduplicated_per_loop_turn() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        set_enabled(true);
        let mut lp = LoopPerf::new();
        lp.wake();
        lp.tick(WakeSource::Model);
        lp.tick(WakeSource::Model);
        lp.wake_source(WakeSource::Timer);
        lp.wake_source(WakeSource::Timer);
        assert_eq!(lp.source_wakes(WakeSource::Model), 1);
        assert_eq!(lp.items(WakeSource::Model), 2);
        assert_eq!(lp.source_wakes(WakeSource::Timer), 1);
        set_enabled(false);
    }

    #[test]
    fn no_effect_input_is_counted_and_rolls_up_without_latency_sample() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        set_enabled(true);
        let mut lp = LoopPerf::new();
        let t = Instant::now();
        let mut input = Some(t);
        lp.render(
            Duration::from_micros(900),
            false,
            &mut input,
            crate::perf_timing::InputClose::NoEffect,
            &mut None,
        );

        assert!(lp.input_us.is_empty());
        assert_eq!(lp.input_no_effect_events, 1);
        assert!(input.is_none(), "render consumes the pending stamp");

        let boundary = t + Duration::from_millis(10);
        let snapshot = lp.rollup(boundary, 0, 0, 0);
        assert_eq!(snapshot.input_samples, 0);
        assert_eq!(snapshot.input_no_effect_events, 1);
        let next = lp.rollup(boundary + Duration::from_millis(10), 0, 0, 0);
        assert_eq!(next.input_no_effect_events, 0);
        set_enabled(false);
    }

    #[test]
    fn workspace_switch_records_into_its_own_histogram() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        set_enabled(true);
        let mut lp = LoopPerf::new();
        let mut switch = Some((Instant::now(), SwitchKind::Workspace));
        lp.render(
            Duration::from_micros(500),
            false,
            &mut None,
            crate::perf_timing::InputClose::None,
            &mut switch,
        );
        assert!(switch.is_none(), "stamp is taken by the first frame");
        assert!(!lp.switch_ws_us.is_empty());
        assert!(lp.switch_us.is_empty());
        // A full frame lands in the full histogram, not the incremental one.
        assert!(!lp.render_full_us.is_empty());
        assert!(lp.render_incr_us.is_empty());
        set_enabled(false);
    }

    #[test]
    fn switch_stamp_records_only_on_the_first_post_switch_frame() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        set_enabled(true);
        let mut lp = LoopPerf::new();
        let mut switch = Some((Instant::now(), SwitchKind::Worktree));
        lp.render(
            Duration::from_micros(500),
            false,
            &mut None,
            crate::perf_timing::InputClose::None,
            &mut switch,
        );
        assert!(switch.is_none(), "stamp is taken by the first frame");
        assert!(!lp.switch_us.is_empty());
        // A second frame without a fresh stamp records no new switch sample.
        let one = lp.switch_us.percentile_us(1.0);
        lp.render(
            Duration::from_micros(500),
            false,
            &mut None,
            crate::perf_timing::InputClose::None,
            &mut switch,
        );
        assert_eq!(lp.switch_us.percentile_us(1.0), one);
        assert_eq!(lp.renders, 2);
        let expected_p95 = lp.switch_us.percentile_us(0.95);
        let snapshot = lp.rollup(Instant::now(), 0, 0, 0);
        assert_eq!(snapshot.switch_samples, 1);
        assert_eq!(snapshot.switch_p95_us, expected_p95);
        set_enabled(false);
    }

    #[test]
    fn thread_cpu_ns_is_monotonic() {
        // Burns a little CPU; the clock must not go backwards. On platforms
        // without the clock this is 0 == 0 and still passes.
        let a = thread_cpu_ns();
        let mut acc = 0u64;
        for i in 0..200_000u64 {
            acc = acc.wrapping_add(i);
        }
        let b = thread_cpu_ns();
        std::hint::black_box(acc);
        assert!(b >= a);
    }

    #[test]
    fn rollup_carries_allocator_stats() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let _env = crate::testenv::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::mem::record_test_idle_trim();
        let mut lp = LoopPerf::new();
        let snap = lp.rollup(Instant::now(), 0, 0, 0);
        assert!(snap.malloc.trims_idle >= 1);
        let current = crate::mem::alloc_stats();
        assert_eq!(snap.malloc.trims_idle, current.trims_idle);
        assert_eq!(snap.malloc.arena_cap, current.arena_cap);
    }

    #[test]
    fn rollup_reports_p95_beside_p99_with_sample_counts() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let _env = crate::testenv::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut lp = LoopPerf::new();
        for _ in 0..19 {
            lp.render_us.record_us(1_000);
            lp.input_us.record_us(1_000);
            lp.writer.completion_us.record_us(1_000);
            lp.writer.input_completion_us.record_us(1_000);
        }
        lp.render_us.record_us(16_000);
        lp.input_us.record_us(16_000);
        lp.writer.completion_us.record_us(16_000);
        lp.writer.input_completion_us.record_us(16_000);

        let snap = lp.rollup(Instant::now(), 0, 0, 0);
        assert_eq!(snap.frame_samples, 20);
        assert_eq!(snap.render_p95_us, 512);
        assert_eq!(snap.render_p99_us, 8192);
        assert_eq!(snap.input_samples, 20);
        assert_eq!(snap.input_p95_us, 512);
        assert_eq!(snap.input_p99_us, 8192);
        assert_eq!(snap.writer_frames, 20);
        assert_eq!(snap.writer_completion_p95_us, 512);
        assert_eq!(snap.writer_completion_p99_us, 8192);
        assert_eq!(snap.writer_input_samples, 20);
        assert_eq!(snap.writer_input_p95_us, 512);
        assert_eq!(snap.writer_input_p99_us, 8192);
    }
}
