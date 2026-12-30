//! The budgeted PTY drain — receive, stash, and parse pane output on the event
//! loop under the pure `crate::loop_policy` byte/deadline budget. Extracted
//! from the ratchet-pinned `run.rs` (the old inline drain was a chunk-count
//! loop: up to 64 × 8KB of unbounded vt100 parsing per iteration, with input
//! discovered mid-drain waiting out the entire backlog).
//!
//! Shape per iteration:
//! 1. **Receive** (no parsing): `try_recv` every queued `PaneEvent` into the
//!    `PtyBacklog` stash, stopping at `crate::loop_policy::BACKLOG_HIGH_WATER` so
//!    the bounded channel fills and reader threads block — end-to-end
//!    backpressure to the child, exactly what a plain terminal does to
//!    `cat bigfile`. Bytes are NEVER dropped: a dropped chunk can split an
//!    escape sequence (corrupting emulator state) and silently lose
//!    scrollback; backpressure is the correct throttle.
//! 2. **Exits**: exit notifications persist beside the backlog; a pane's
//!    stashed output parses before its Exit is honored, so final output lands
//!    in scrollback before the pane leaves the table.
//! 3. **Parse**: round-robin across ordinary and pending-exit panes,
//!    coalescing each
//!    pane's queued chunks into one buffer per `crate::loop_policy::pane_slice` —
//!    one emulator feed + one query scan + one OSC pass per merged buffer
//!    instead of per 8KB chunk. Slices are capped (`loop_policy::MAX_SLICE`)
//!    so the deadline check between them has real granularity; splitting a
//!    chunk at the cap is safe because the emulator parses incrementally
//!    (the boundary is no different from the PTY read's own chunking).
//! 4. **Input preemption**: between pane slices a zero-timeout `poll_input`
//!    checks for user input; a Key/Mouse/Paste stamps `input_at`, queues the
//!    event, and aborts the drain — worst-case added input latency is one
//!    pane slice of parsing, not the whole backlog.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use termwiz::terminal::Terminal;
use termwiz::terminal::buffered::BufferedTerminal;
use thegn_core::store::NotificationStore;
use tokio::sync::mpsc as tokio_mpsc;

use crate::chrome::FrameModel;
use crate::compositor::Rect;
use crate::pane::PaneEvent;
use crate::pane_recovery::SessionReach;
use crate::panes::Panes;
use crate::pins::pin_cwd;
use crate::run::{
    DrawerRuntime, SidebarState, active_cwd, persist_pin_state, prospective_corner_rect,
    update_crash_count,
};

fn pin_respawn_failure_status(name: &str, error: &anyhow::Error) -> String {
    format!(
        "Pin '{name}' failed to respawn: {}",
        crate::panes::spawn_failure_line(error)
    )
}

/// Respawn a pin after `on_exit` selected `Respawn`. Shared by strip and
/// corner exit handling so both paths retain and safely report the spawn cause.
fn respawn_pin_after_exit(
    pin: &thegn_core::config::Pin,
    panes: &mut Panes,
    supervisor: &mut crate::pins::PinSupervisor,
    active_dir: Option<std::path::PathBuf>,
    rect: Rect,
    status: &mut String,
) -> Option<u32> {
    let argv = crate::pins::PinSupervisor::argv(pin);
    let env: Vec<(String, String)> = crate::pins::PinSupervisor::spawn_env(pin)
        .into_iter()
        .collect();
    let cwd = pin_cwd(pin, active_dir);
    match panes.spawn_argv_env_local(&argv, Some(&cwd), &env, rect) {
        Ok(fresh) => {
            supervisor.reattach(&pin.name, fresh);
            Some(fresh)
        }
        Err(error) => {
            let line = crate::panes::spawn_failure_line(&error);
            tracing::warn!(pin = %pin.name, error = %line, "pin respawn failed");
            *status = pin_respawn_failure_status(&pin.name, &error);
            None
        }
    }
}

/// A pane that exits within this of being spawned is a "fast crash" —
/// bwrap/sandbox failures write their error to the PTY before dying, so
/// output-based detection would mis-classify them as normal exits.
pub(crate) const CRASH_THRESHOLD: Duration = Duration::from_secs(2);

/// Status line while a pane's saved session cannot be reached.
const SESSION_UNREACHABLE: &str = "Saved session unreachable; reconnecting…";

/// A fast pane failure whose provider-health report is already running off-loop.
/// The stable leaf id fences the report to that respawn.
#[derive(Debug)]
pub(crate) struct PendingConnectFailure {
    pub leaf_id: u32,
    pub worktree: String,
    pub report_done: std::sync::mpsc::Receiver<std::thread::ThreadId>,
}

/// On a fast failed exit of an ssh-reached provider's pane (`machine0`/`fly`/vps),
/// mark that provider unhealthy in the connect-health registry so the respawn
/// materialize worker's `env_halt_reason` raises the failover-off "cannot
/// connect to the remote" halt. This opens the DB and must run off the event
/// loop; local/host panes and WSS-native providers remain no-ops.
#[cfg(test)]
fn report_pane_connect_failure(cfg: &thegn_core::config::Config, wt: &str, force_host: bool) {
    report_pane_connect_failure_at(cfg, wt, force_host, Instant::now());
}

fn report_pane_connect_failure_at(
    cfg: &thegn_core::config::Config,
    wt: &str,
    force_host: bool,
    reported_at: Instant,
) {
    use std::path::{Path, PathBuf};
    use thegn_core::store::WorkspaceStore;
    if wt.is_empty() || force_host {
        return;
    }
    // One DB handle for every read (each `Db::open` re-runs pragmas). This runs
    // in a blocking worker as soon as the exit is observed.
    let db = thegn_core::db::Db::open().ok(); // best-effort: cache: the git fallback resolves the repo root; the health mark is lost to the DB only
    let loc = thegn_core::remote::GitLoc::from_db(
        wt,
        db.as_ref()
            .and_then(|d| d.location_for(wt).ok().flatten())
            .as_deref(),
    );
    let repo_root: PathBuf = db
        .as_ref()
        .and_then(|db| db.repo_root_for(wt).ok().flatten())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| thegn_core::repo::main_worktree(Path::new(wt)))
        .unwrap_or_else(|| PathBuf::from(wt));
    let read = match db.as_ref() {
        Some(db) => db.effective_env_checked(wt, &repo_root.to_string_lossy()),
        None => Err(anyhow::anyhow!("the state database could not be opened")),
    };
    let Some(selected) = connect_failure_selection(wt, read) else {
        return;
    };
    let env = cfg.resolve_env(
        &repo_root,
        &loc,
        Path::new(wt),
        &thegn_core::sandbox_pin::EnvSelection {
            name: selected.clone(),
            profile: None,
        },
    );
    if env.placement.is_local() {
        return;
    }
    let Some(provider) = cfg.env.get(&env.name).map(|e| e.provider.provider.trim()) else {
        return;
    };
    if thegn_core::config::ssh_reached_provider_kind(provider) {
        tracing::warn!(
            target: "thegn::sandbox", %provider, worktree = %wt,
            "remote pane connect failure; marking provider unhealthy"
        );
        crate::agent::native_exec_report_at(provider, false, reported_at);
    }
}

/// Start provider resolution as soon as the fast exit is observed. The
/// matching materialize worker waits on the returned receiver before checking
/// whether the provider failure requires a halt.
pub(crate) fn schedule_pane_connect_failure(
    cfg: thegn_core::config::Config,
    wt: String,
    force_host: bool,
    reported_at: Instant,
) -> std::sync::mpsc::Receiver<std::thread::ThreadId> {
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    tokio::task::spawn_blocking(move || {
        report_pane_connect_failure_at(&cfg, &wt, force_host, reported_at);
        if done_tx.send(std::thread::current().id()).is_err() {
            tracing::trace!(target: "thegn::sandbox", worktree = %wt, "pane failure handoff was dropped");
        }
    });
    done_rx
}

/// The env selection a pane connect-failure health mark acts on. `None` when it
/// cannot be read: marking the DEFAULT env's provider unhealthy would halt
/// every other worktree on it, so the mark is skipped (a later bring-up
/// failure is still caught by `prepare_sandbox_env` / the native relay).
fn connect_failure_selection(
    wt: &str,
    read: anyhow::Result<Option<String>>,
) -> Option<Option<String>> {
    match read {
        Ok(selected) => Some(selected),
        Err(error) => {
            tracing::warn!(
                target: "thegn::sandbox", worktree = %wt, error = %format!("{error:#}"),
                "pane connect-failure health mark skipped: the environment selection could not be read"
            );
            None
        }
    }
}

fn queue_fast_connect_failure(
    pending: &mut HashMap<u32, PendingConnectFailure>,
    leaf_id: u32,
    worktree: &str,
    report_done: std::sync::mpsc::Receiver<std::thread::ThreadId>,
) {
    if !worktree.is_empty() {
        pending.insert(
            leaf_id,
            PendingConnectFailure {
                leaf_id,
                worktree: worktree.to_owned(),
                report_done,
            },
        );
    }
}

/// Raw, unparsed PTY chunks awaiting their parse slice, per pane, FIFO within
/// a pane (cross-pane order is unspecified — same as the shared channel
/// today). Loop-persistent: leftovers carry to the next iteration.
#[derive(Default)]
pub(crate) struct PtyBacklog {
    per_pane: HashMap<u32, VecDeque<(u64, Vec<u8>)>>,
    generations: HashMap<u32, u64>,
    /// Exit notifications persist until the pane's queued tail is parsed.
    pending_exits: HashMap<u32, Option<i32>>,
    clipboard_ready: VecDeque<u32>,
    /// Round-robin cursor order over panes with backlog.
    /// The same queue carries ordinary output and pending exits. An exit with
    /// no output is queued here when it arrives, so it cannot bypass the byte
    /// budget or starve ordinary panes.
    rr: VecDeque<u32>,
    /// Total stashed bytes (the high-water gauge).
    total: usize,
}

impl PtyBacklog {
    /// Release queued output and exit barriers for panes retired by a
    /// lifecycle action before their reader event reached the loop.
    fn retain_live(&mut self, live: &HashSet<u32>) {
        let retired: Vec<u32> = self
            .per_pane
            .keys()
            .chain(self.pending_exits.keys())
            .copied()
            .filter(|id| !live.contains(id))
            .collect();
        for id in retired {
            self.retire(id);
        }
        self.generations.retain(|id, _| live.contains(id));
        self.clipboard_ready.retain(|id| live.contains(id));
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.total == 0 && self.pending_exits.is_empty()
    }

    pub(crate) fn push(&mut self, id: u32, chunk: Vec<u8>) {
        self.total += chunk.len();
        let q = self.per_pane.entry(id).or_default();
        if q.is_empty() && !self.rr.contains(&id) {
            self.rr.push_back(id);
        }
        q.push_back((*self.generations.get(&id).unwrap_or(&0), chunk));
    }

    /// Coalesce this pane's queued chunks into one buffer of at most `max`
    /// bytes, splitting the final chunk at the cap when needed (the remainder
    /// goes back to the queue front). Splitting is safe: the emulator is an
    /// incremental parser, so an arbitrary byte boundary here is semantically
    /// identical to the arbitrary chunking the PTY read already imposes — and
    /// it's what gives the drain deadline its granularity (an unsplittable
    /// 64KB chunk would pin one slice at ~16ms of feed).
    fn take_tagged_slice_into(&mut self, id: u32, max: usize, out: &mut Vec<u8>) -> u64 {
        out.clear();
        let Some(q) = self.per_pane.get_mut(&id) else {
            return 0;
        };
        let generation = q.front().map(|(generation, _)| *generation).unwrap_or(0);
        let max = max.max(1);
        // Keep a sole chunk as the slice storage, even when `out` retained
        // capacity from an earlier coalesced slice. Only multi-chunk slices
        // need the reusable coalescing buffer.
        let coalescing = q.front().is_some_and(|(_, chunk)| chunk.len() < max)
            && q.get(1).is_some_and(|(next, _)| *next == generation);
        while out.len() < max {
            if q.front().is_some_and(|(next, _)| *next != generation) {
                break;
            }
            let Some((_, mut chunk)) = q.pop_front() else {
                break;
            };
            let room = max - out.len();
            if chunk.len() > room {
                let rest = chunk.split_off(room);
                q.push_front((generation, rest));
            }
            self.total -= chunk.len();
            if !coalescing {
                *out = chunk;
                break;
            } else {
                out.extend_from_slice(&chunk);
            }
        }
        if q.is_empty() {
            self.per_pane.remove(&id);
        }
        generation
    }

    #[cfg(test)]
    fn take_tagged_slice(&mut self, id: u32, max: usize) -> (u64, Vec<u8>) {
        let mut out = Vec::new();
        let generation = self.take_tagged_slice_into(id, max, &mut out);
        (generation, out)
    }

    #[cfg(test)]
    fn take_slice(&mut self, id: u32, max: usize) -> Vec<u8> {
        self.take_tagged_slice(id, max).1
    }

    fn barrier(&mut self, id: u32) {
        let generation = self.generations.entry(id).or_default();
        *generation = generation
            .checked_add(1)
            .expect("pane generation exhausted");
        self.clipboard_ready.retain(|&p| p != id);
    }

    fn pending_exit(&mut self, id: u32, code: Option<i32>) {
        if self.pending_exits.contains_key(&id) {
            return;
        }
        self.pending_exits.insert(id, code);
        if !self.rr.contains(&id) {
            self.rr.push_back(id);
        }
    }

    /// Admit an exit only while its pane is live, or while an earlier exit is
    /// still draining. Once retirement removes both states, a late duplicate
    /// cannot re-enter the lifecycle without a lifetime tombstone set.
    pub(crate) fn queue_exit_if_live(&mut self, id: u32, code: Option<i32>, pane_live: bool) {
        if pane_live || self.pending_exits.contains_key(&id) {
            self.pending_exit(id, code);
        }
    }

    fn take_exit(&mut self, id: u32) -> Option<Option<i32>> {
        self.pending_exits.remove(&id)
    }

    fn retire(&mut self, id: u32) {
        if let Some(q) = self.per_pane.remove(&id) {
            self.total -= q.iter().map(|(_, bytes)| bytes.len()).sum::<usize>();
        }
        self.rr.retain(|&queued| queued != id);
        self.take_exit(id);
        self.generations.remove(&id);
        self.clipboard_ready.retain(|&queued| queued != id);
    }

    fn clipboard_pending(&mut self, id: u32) {
        if !self.clipboard_ready.contains(&id) {
            self.clipboard_ready.push_back(id);
        }
    }

    /// `None` retires stale/nonpending entries without consuming admission
    /// budget; `Some(true)` retains a refused set, `Some(false)` accepted it.
    /// Return true only when unvisited work follows successful admissions (sync
    /// mode has no writer-pop wake). Full queues provide their own capacity wake.
    fn retry_clipboards(
        &mut self,
        budget: usize,
        mut retry: impl FnMut(u32) -> Option<bool>,
    ) -> bool {
        let mut unvisited = self.clipboard_ready.len();
        let mut attempts = 0;
        let mut admitted = false;
        while unvisited > 0 && attempts < budget {
            unvisited -= 1;
            let Some(id) = self.clipboard_ready.pop_front() else {
                break;
            };
            if let Some(pending) = retry(id) {
                attempts += 1;
                if pending {
                    self.clipboard_ready.push_back(id);
                } else {
                    admitted = true;
                }
            }
        }
        unvisited > 0 && admitted
    }

    /// Everything stashed for `id` (the pre-Exit flush). Removes the pane.
    #[cfg(test)]
    fn drain_pane(&mut self, id: u32) -> Vec<u8> {
        let Some(q) = self.per_pane.remove(&id) else {
            return Vec::new();
        };
        self.rr.retain(|&p| p != id);
        let mut out = Vec::new();
        for (_, chunk) in q {
            self.total -= chunk.len();
            out.extend_from_slice(&chunk);
        }
        out
    }

    /// The next pane in round-robin order that still has backlog; rotates so
    /// a flooding pane yields to its siblings between slices.
    fn next_pane(&mut self) -> Option<u32> {
        while let Some(id) = self.rr.pop_front() {
            if self.per_pane.get(&id).is_some_and(|q| !q.is_empty())
                || self.pending_exits.contains_key(&id)
            {
                self.rr.push_back(id);
                return Some(id);
            }
        }
        None
    }

    fn panes_with_backlog(&self) -> usize {
        self.per_pane.len()
    }

    fn has_work(&self) -> bool {
        !self.is_empty()
    }
}

/// What one drain pass did — feeds the perf counters and the loop's
/// re-wake/return decisions.
#[derive(Default)]
pub(crate) struct DrainSummary {
    pub chunks: u64,
    pub bytes: u64,
    /// Backlog remains (budget/deadline hit or preempted): the loop arms the
    /// short poll timeout to continue promptly.
    pub budget_exhausted: bool,
    /// The PTY channel closed — the loop tears down.
    pub disconnected: bool,
    /// Input was discovered mid-drain and the drain aborted for it.
    pub preempted: bool,
    /// Panes whose child exited this pass (the onboarding wizard watches for
    /// its spawned `gh auth login` / agent-setup tab closing).
    pub exited: Vec<u32>,
    /// An active tab's pane died (its sole pane, or a split pane lost to an OOM
    /// kill, dropped transport, or unreachable session) and its dead leaf was left in the tree
    /// for the off-thread materialize pipeline. The loop's lazy-materialize
    /// block runs BEFORE the drain each turn, so the caller pulses the waker
    /// on this to kick the respawn on the next (immediate) turn instead of
    /// waiting for an incidental wake. Set only in that branch — never for
    /// pins/drawer/corner/terminal exits, non-sole removals, background tabs,
    /// or the keeps-crashing give-up.
    pub left_for_materialize: bool,
}

/// Everything the moved Output/Exit handlers touch, borrowed from the loop.
pub(crate) struct DrainCtx<'a> {
    pub session: &'a mut crate::session::Session,
    pub workspace_pool: &'a mut crate::workspace_pool::WorkspacePool,
    pub panes: &'a mut Panes,
    pub model: &'a mut FrameModel,
    pub sb: &'a mut SidebarState,
    pub focus: &'a mut crate::focus::FocusState,
    pub keymap_config: &'a thegn_core::config::Config,
    pub current_config: &'a thegn_core::config::Config,
    pub chrome_center: Rect,
    pub cols: usize,
    pub rows: usize,
    /// Visible pane ids (active tab's center + the corner overlay): only their
    /// output dirties the frame; everything else parses without a repaint.
    pub visible: &'a HashSet<u32>,
    pub dirty_panes: &'a mut HashSet<u32>,
    pub dirty: &'a mut bool,
    pub need_relayout: &'a mut bool,
    pub drawer: &'a mut Option<u32>,
    pub drawer_runtime: &'a mut DrawerRuntime,
    pub corner: &'a mut Option<u32>,
    pub corner_name: &'a mut Option<String>,
    pub corner_kitty: bool,
    pub corner_relay: &'a mut crate::kitty_relay::KittyRelay,
    pub corner_gfx: &'a mut Vec<Vec<u8>>,
    pub pending_corner_oob: &'a mut crate::preview_retry::PendingCornerOob,
    pub corner_occluded: &'a mut bool,
    pub supervisor: &'a mut crate::pins::PinSupervisor,
    pub loading_state: &'a mut crate::loading::track::LoadingTracker,
    pub loading_remote: &'a mut HashMap<(String, usize), bool>,
    pub loading_retired: &'a mut HashSet<(String, usize)>,
    pub materialize_inflight: &'a mut HashSet<(String, usize)>,
    pub materialize_failed: &'a mut HashSet<(String, usize)>,
    pub prewarm_inflight: &'a mut HashSet<(String, usize)>,
    pub prewarm_failed: &'a mut HashSet<(String, usize)>,
    pub halt_dismissed: &'a mut HashSet<(String, usize)>,
    pub creating_tabs: &'a mut HashSet<(String, usize)>,
    pub respawn_crash_count: &'a mut HashMap<(usize, usize), u32>,
    pub shell_watchdog_fired: &'a mut HashSet<(usize, usize)>,
    pub shell_watchdog_extended: &'a mut HashSet<(usize, usize)>,
    /// Fast provider failures waiting for the matching leaf's materialize
    /// worker. Keyed by stable pane id so a stale failure cannot mark a later
    /// tab or worktree unhealthy.
    pub pending_connect_failures: &'a mut HashMap<u32, PendingConnectFailure>,
    /// Degrade moments (`Instant::now()` at the `SessionFallback`) per pane: a
    /// degraded pane's session is FRESH and may never print (cold rc eval / rc
    /// hang), so the degraded-session watchdog sweeps this map (see
    /// `crate::handlers::startup_watchdog::tick`). Exited panes prune in the
    /// exits loop; panes that printed anything drop their entry lazily
    /// (`prune_output_degraded`). Pane ids are monotonic and never reused, so
    /// a missed prune is harmless memory, not a correctness bug.
    pub degraded_at: &'a mut HashMap<u32, std::time::Instant>,
    pub center_dormant: &'a mut bool,
    /// The loop's shutdown flag. A terminal shell exiting while this is set is
    /// teardown, not a user close — its `terminals` registry row must be kept so
    /// the terminal survives to the next launch (see `close_exited_terminal`).
    pub shutdown: &'a std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub event_bus: &'a thegn_core::event_bus::EventBus,
    pub notify_state: &'a std::sync::Arc<crate::notify::NotifyState>,
    /// Live browser-preview lifecycle. Pane bytes are inspected only after
    /// normal receipt and remain pane-only damage unless the projection changes.
    pub preview: &'a mut crate::preview::PreviewSupervisor,
    /// All stdout bytes route through the writer thread — a direct write here
    /// could interleave with an in-flight frame.
    pub writer: &'a crate::frame_writer::FrameWriter,
    pub waker: &'a termwiz::terminal::TerminalWaker,
}

/// Commit one exit after its final output slice has been parsed. The exit map
/// is removed before this runs, so duplicate notifications cannot run cleanup
/// or `handle_exit` twice. Reader channels preserve per-pane output-before-exit
/// order; the receive path also ignores output for panes already removed.
fn finish_exit(
    ctx: &mut DrainCtx<'_>,
    id: u32,
    exit_code: Option<i32>,
    summary: &mut DrainSummary,
) {
    let discarded = if let Some(p) = ctx.panes.table.get_mut(&id) {
        let refusal_was_reported = p.clipboard.refusal_was_reported();
        let refused = p
            .clipboard
            .submit(|bytes| ctx.writer.try_submit_clipboard(bytes, || {}));
        let discarded = reset_terminal_streams(&mut p.clipboard, &mut p.query_parser);
        p.reset_command_capture(false);
        discarded && (!refusal_was_reported || refused)
    } else {
        false
    };
    if ctx.preview.pane_exit(id) {
        *ctx.dirty = true;
    }
    // A degraded pane that exited needs no watchdog entry. (A missed prune
    // is harmless memory — pane ids are monotonic and never reused.)
    ctx.degraded_at.remove(&id);
    let status_before_exit = discarded.then(|| ctx.model.status.clone());
    // handle_exit owns the exit status; append the clipboard notice only after it returns.
    summary.left_for_materialize |= handle_exit(ctx, id, exit_code);
    if let Some(status_before_exit) = status_before_exit {
        let status_changed = ctx.model.status != status_before_exit;
        note_discarded_clipboard(&mut *ctx.model, &mut *ctx.dirty, true, status_changed);
    }
    summary.exited.push(id);
}

/// Reset every per-pane parser that consumes the terminal output stream.
/// Lifecycle boundaries must use this function so the OSC 52 and query
/// scanners cannot retain different prefixes across a pane generation.
/// Register every future streaming parser here. Returns whether an unadmitted
/// clipboard set was discarded.
fn reset_terminal_streams(
    clipboard: &mut crate::queries::clipboard::Clipboard,
    query_parser: &mut crate::queries::QueryParser,
) -> bool {
    let discarded = clipboard.reset();
    query_parser.reset();
    discarded
}

/// Fixed, payload-free status for a pane clipboard set that was still waiting
/// for writer capacity when its pane exited, fell back or reattached.
const PANE_CLIPBOARD_DISCARDED: &str =
    "Copy from a pane was not sent to the terminal clipboard (the pane exited or restarted first)";

pub(crate) fn note_discarded_clipboard(
    model: &mut FrameModel,
    dirty: &mut bool,
    discarded: bool,
    append_to_status: bool,
) {
    if discarded {
        // Several panes can discard in one drain (a daemon restart degrades
        // every pane at once), and the status survives across drains: say it
        // once rather than growing the line with repeats.
        let already_noted = append_to_status && model.status.contains(PANE_CLIPBOARD_DISCARDED);
        if !already_noted {
            if append_to_status && !model.status.is_empty() {
                model.status.push_str("; ");
                model.status.push_str(PANE_CLIPBOARD_DISCARDED);
            } else {
                model.status = PANE_CLIPBOARD_DISCARDED.to_string();
            }
        }
        *dirty = true;
    }
}

fn note_discarded_clipboard_after_fallbacks(
    model: &mut FrameModel,
    dirty: &mut bool,
    discarded: bool,
) {
    if discarded {
        note_discarded_clipboard(model, dirty, true, true);
    }
}

#[derive(Default)]
pub(crate) struct BacklogDrainSummary {
    fed_panes: Vec<u32>,
    completed_exits: Vec<(u32, Option<i32>)>,
    preempted: bool,
}

/// The production byte/deadline/input seam for both ordinary output and exit
/// tails. The full drain supplies the emulator/clipboard callback; tests can
/// supply a recording parser and deterministic input source without bypassing
/// the scheduling path itself.
pub(crate) fn drain_backlog_work(
    backlog: &mut PtyBacklog,
    max_bytes: usize,
    deadline: Duration,
    started: Instant,
    mut feed: impl FnMut(u32, &[u8], bool),
    mut input_pending: impl FnMut() -> bool,
) -> BacklogDrainSummary {
    let mut out = BacklogDrainSummary::default();
    let mut spent = 0usize;
    let mut merged = Vec::new();
    while backlog.has_work() {
        if spent >= max_bytes || started.elapsed() >= deadline {
            break;
        }
        let Some(id) = backlog.next_pane() else {
            break;
        };
        // The one RR queue reaches an exiting pane once per slice. Once its
        // tail is gone, the next visit commits the exit without consuming
        // byte budget; a zero-tail exit follows the same path immediately.
        if backlog.pending_exits.contains_key(&id) && !backlog.per_pane.contains_key(&id) {
            if let Some(code) = backlog.take_exit(id) {
                backlog.retire(id);
                out.completed_exits.push((id, code));
            }
            continue;
        }
        let slice = crate::loop_policy::pane_slice(max_bytes - spent, backlog.panes_with_backlog());
        let generation = backlog.take_tagged_slice_into(id, slice, &mut merged);
        if merged.is_empty() {
            continue;
        }
        spent += merged.len();
        let current = *backlog.generations.get(&id).unwrap_or(&0);
        feed(id, &merged, generation == current);
        out.fed_panes.push(id);
        if input_pending() {
            out.preempted = true;
            break;
        }
    }
    out
}

/// One budgeted drain pass. See the module docs for the shape.
pub(crate) fn drain<T: Terminal>(
    ctx: &mut DrainCtx<'_>,
    buf: &mut BufferedTerminal<T>,
    rx: &mut tokio_mpsc::Receiver<PaneEvent>,
    backlog: &mut PtyBacklog,
    pending_input: &mut VecDeque<termwiz::input::InputEvent>,
    input_at: &mut Option<Instant>,
) -> DrainSummary {
    let budget = crate::loop_policy::drain_budget(input_at.is_some() || !pending_input.is_empty());
    // Hand the live pane set to the memory sampler (throttled, no I/O).
    crate::mem_watch::publish(&ctx.panes.table, ctx.session);
    // Type a queued post-OOM agent relaunch into its respawned pane once that
    // pane is in the foreground tab.
    crate::mem_watch::deliver_relaunches(&mut ctx.panes.table, ctx.visible);
    // The receive phase and parser phase share this start. In particular, a
    // large ready channel cannot reset the parser's wall-clock allowance.
    let started = Instant::now();
    let mut summary = DrainSummary::default();
    let live_ids: HashSet<u32> = ctx.panes.table.keys().copied().collect();
    backlog.retain_live(&live_ids);
    ctx.degraded_at.retain(|id, _| live_ids.contains(id));

    // 1. Receive — stash raw chunks, no parsing. Stop at the high-water so the
    // bounded channel backpressures the reader threads (and the child).
    let mut fallbacks: Vec<(u32, bool)> = Vec::new();
    let mut reattached: Vec<u32> = Vec::new();
    let mut daemon_failed: Vec<(u32, String)> = Vec::new();
    while backlog.total < crate::loop_policy::BACKLOG_HIGH_WATER {
        match rx.try_recv() {
            Ok(PaneEvent::Output(id, chunk)) => {
                if crate::snapshot::capture_pane_session(ctx.session, ctx.panes, id) {
                    // The daemon assigns its id asynchronously. Persist this
                    // association on the first output so a hard-killed UI can
                    // warm-reattach without waiting for a later layout save.
                    crate::run::persist_session_layout_cached(ctx.session);
                }
                // A pane removed by an earlier lifecycle action has no
                // consumer left for its bytes. Reader ordering guarantees a
                // live pane's output precedes its Exit; an already-pending
                // exit is still accepted until its tail is complete.
                if ctx.panes.table.contains_key(&id) || backlog.pending_exits.contains_key(&id) {
                    summary.chunks += 1;
                    summary.bytes += chunk.len() as u64;
                    backlog.push(id, chunk);
                }
            }
            Ok(PaneEvent::Exit(id, code)) => {
                backlog.queue_exit_if_live(id, code, ctx.panes.table.contains_key(&id));
            }
            Ok(PaneEvent::SessionFallback(id)) => {
                if !ctx.panes.table.contains_key(&id) {
                    backlog.retire(id);
                    continue;
                }
                backlog.barrier(id);
                let discarded = ctx
                    .panes
                    .table
                    .get_mut(&id)
                    .map(|p| {
                        let refusal_was_reported = p.clipboard.refusal_was_reported();
                        let discarded =
                            reset_terminal_streams(&mut p.clipboard, &mut p.query_parser);
                        p.reset_command_capture(true);
                        discarded && !refusal_was_reported
                    })
                    .unwrap_or(false);
                fallbacks.push((id, discarded));
            }
            Ok(PaneEvent::Reattached(id)) => {
                if !ctx.panes.table.contains_key(&id) {
                    backlog.retire(id);
                    continue;
                }
                backlog.barrier(id);
                let discarded = ctx
                    .panes
                    .table
                    .get_mut(&id)
                    .map(|p| {
                        let refusal_was_reported = p.clipboard.refusal_was_reported();
                        let discarded =
                            reset_terminal_streams(&mut p.clipboard, &mut p.query_parser);
                        p.reset_command_capture(false);
                        discarded && !refusal_was_reported
                    })
                    .unwrap_or(false);
                note_discarded_clipboard(&mut *ctx.model, &mut *ctx.dirty, discarded, false);
                reattached.push(id);
            }
            Ok(PaneEvent::DaemonOpenFailed(id, reason)) => {
                if !ctx.panes.table.contains_key(&id) {
                    backlog.retire(id);
                    continue;
                }
                backlog.barrier(id);
                daemon_failed.push((id, reason));
            }
            Ok(PaneEvent::DaemonOutage(id, outage)) => {
                crate::handlers::daemon_lifecycle::apply_daemon_outage(
                    ctx.panes, ctx.model, ctx.dirty, id, &outage,
                );
            }
            Err(tokio_mpsc::error::TryRecvError::Empty) => break,
            Err(tokio_mpsc::error::TryRecvError::Disconnected) => {
                summary.disconnected = true;
                break;
            }
        }
    }

    // A reattach replays server-side scrollback, which arrives as ordinary
    // output. Mark it solicited BEFORE the chunks below are fed, so the burst
    // can't register as unsolicited agent work and drag the worktree's activity
    // dot busy (or clear a genuine needs-you dot). The pane itself is old, so
    // `agent_output`'s spawn grace cannot cover this case.
    for id in reattached {
        if let Some(p) = ctx.panes.table.get_mut(&id) {
            p.mark_output_solicited();
        }
    }

    for (id, reason) in daemon_failed {
        crate::handlers::daemon_lifecycle::handle_daemon_open_failed(ctx, backlog, id, &reason);
    }

    // A warm reattach degraded to a fresh session: repaint the persisted
    // scrollback tail + arm the relaunch overlay (before parsing the fresh
    // session's output, so the restored history lands underneath it).
    let discarded_clipboard = fallbacks.iter().any(|(_, discarded)| *discarded);
    for (id, _) in fallbacks {
        crate::handlers::daemon_lifecycle::handle_session_fallback(ctx, id);
    }
    // Each fallback replaces the status, so append once after the whole batch
    // to retain the final pane's fresh-session/relaunch status.
    note_discarded_clipboard_after_fallbacks(&mut *ctx.model, &mut *ctx.dirty, discarded_clipboard);

    // 2+3+4. Parse ordinary and pending-exit panes under one shared budget,
    // with input preemption between every parser slice. An exit is finalized
    // only after its stashed tail reaches the emulator.
    let work = drain_backlog_work(
        backlog,
        budget.max_bytes,
        budget.deadline,
        started,
        |id, merged, admit_generation| {
            handle_output(ctx, id, merged, admit_generation);
        },
        || {
            // Input preemption: a keystroke found here aborts the drain — its
            // dispatch must not wait out the backlog. Wake/Resized events just
            // queue; they don't abort.
            if let Ok(Some(ev)) = buf.terminal().poll_input(Some(Duration::ZERO)) {
                use termwiz::input::InputEvent;
                let interactive = matches!(
                    ev,
                    InputEvent::Key(_) | InputEvent::Mouse(_) | InputEvent::Paste(_)
                );
                pending_input.push_back(ev);
                if interactive {
                    crate::perf_timing::observe_input(input_at, Instant::now());
                    return true;
                }
            }
            false
        },
    );
    for id in work.fed_panes {
        if ctx
            .panes
            .table
            .get(&id)
            .is_some_and(|p| p.clipboard.has_pending())
        {
            backlog.clipboard_pending(id);
        }
    }
    summary.preempted = work.preempted;
    for (id, code) in work.completed_exits {
        finish_exit(ctx, id, code, &mut summary);
    }

    // Retry a bounded round-robin pass. Writer capacity release supplies the
    // next wake; no timer runs merely because the clipboard is idle.
    let more_ready = backlog.retry_clipboards(64, |id| {
        let (refused, pending) = {
            let p = ctx.panes.table.get_mut(&id)?;
            if !p.clipboard.has_pending() {
                return None;
            }
            let refused = p.clipboard.submit(|bytes| {
                ctx.writer.try_submit_clipboard(bytes, || {
                    let _ = ctx.waker.wake(); // best-effort: retry work may outlive the terminal
                })
            });
            (refused, p.clipboard.has_pending())
        };
        if refused {
            note_discarded_clipboard(&mut *ctx.model, &mut *ctx.dirty, true, true);
        }
        Some(pending)
    });
    if more_ready {
        let _ = ctx.waker.wake(); // best-effort: unvisited admission work needs another bounded pass
    }

    // A degraded pane that printed anything is by definition not blank — its
    // watchdog entry can go. The sweep gates itself on a non-empty map (the
    // `any_clearable_splash` pattern), so this is one bool check per drain in
    // the common case.
    prune_output_degraded(ctx.degraded_at, ctx.panes);

    summary.budget_exhausted = backlog.has_work();
    summary
}

/// Drop degraded-session entries whose pane printed after it degraded: a pane
/// that produced fresh output no longer needs the watchdog. Repainted scrollback
/// is historical context and must not clear the entry. Cheap gate first — the
/// map is almost always empty.
/// Narrow params (not a `DrainCtx`) so the watchdog tests can drive it
/// directly; `drain` calls it after the parse pass, when this drain's output
/// has landed in the emulators.
pub(crate) fn prune_output_degraded(
    degraded_at: &mut HashMap<u32, std::time::Instant>,
    panes: &Panes,
) {
    if degraded_at.is_empty() {
        return;
    }
    let spoke: Vec<u32> = degraded_at
        .iter()
        .filter_map(|(id, since)| {
            panes
                .table
                .get(id)
                .is_some_and(|p| {
                    p.output_stamps()
                        .0
                        .is_some_and(|output_at| output_at >= *since)
                })
                .then_some(*id)
        })
        .collect();
    for id in spoke {
        degraded_at.remove(&id);
    }
}

/// One pane's (possibly coalesced) output buffer: feed the emulator, answer
/// terminal queries, gate pane OSC 52 writes on configured consent, route the
/// drawer control channel, and mark pane damage. Moved verbatim from the run.rs drain
/// (adapted to `ctx` borrows; per-chunk work now runs once per merged buffer).
fn handle_output(ctx: &mut DrainCtx<'_>, id: u32, b: &[u8], admit_generation: bool) {
    ctx.panes.record_first_output_proxy(id);
    // First output ⇒ THE-213 retire: the pane's spawn card (and, on the next
    // derive, its sampler target) dies now, so a card can never outlive real
    // content. A single hash lookup per chunk; a miss after the first retire.
    if let Some(retired) = ctx.panes.spawn_progress.remove(&id) {
        tracing::debug!(
            target: "thegn::startup",
            pane = id,
            waited_ms = retired.since().elapsed().as_millis() as u64,
            "spawn-progress card retired on first output"
        );
    }
    // Associate output with the session tree before borrowing the pane mutably.
    // Parsing this bounded tail is pure CPU; a full chrome repaint is raised
    // only when discovery/status changes, never for unrelated PTY bytes.
    let preview_meta = ctx
        .session
        .iter_tabs()
        .find(|(_, _, tab)| tab.center.pane_ids().contains(&id))
        .map(|(gi, _, _)| {
            let worktree = ctx.session.worktrees[gi].path.clone();
            let displayed = ctx
                .session
                .active_group()
                .is_some_and(|group| group.path == worktree);
            let session = ctx.panes.table.get(&id).and_then(|pane| pane.session_id());
            let cols = ctx.panes.table.get(&id).map(|pane| pane.size().1);
            (worktree, session, cols, displayed)
        });
    if let Some((worktree, session, cols, displayed)) = preview_meta
        && !worktree.is_empty()
        && ctx.preview.pane_output(id, &worktree, session, b, cols)
        && displayed
    {
        *ctx.dirty = true;
    }
    if let Some(p) = ctx.panes.table.get_mut(&id) {
        if admit_generation {
            feed_pane_clipboard_output(&mut p.clipboard, b, &ctx.current_config.clipboard);
        }
        // First real output ⇒ this worktree's shell is live; drop its loading
        // splash (by owner, so a background worktree that finished while away
        // shows no stale splash on return). Held while provisioning is still
        // live (the premature-shell guard); only the shell-wait shape clears.
        // `any_clearable_splash` pre-gates the tab scan: the lingering empty
        // markers parked by eager/warm-spare success keep the map non-empty,
        // so gating on `!is_empty()` rescanned + re-logged per output chunk
        // forever (the log storm). See `loading::{any_clearable_splash,
        // should_clear_splash_on_output}`.
        if crate::loading::any_clearable_splash(ctx.loading_state)
            && let Some((gi, ti)) = ctx
                .session
                .iter_tabs()
                .find(|(_, _, t)| t.center.pane_ids().contains(&id))
                .map(|(gi, ti, _)| (gi, ti))
        {
            let key = (ctx.session.worktrees[gi].name.clone(), ti);
            if crate::loading::should_clear_splash_on_output(ctx.loading_state, &key) {
                tracing::debug!(
                    target: "thegn::loading",
                    worktree = %ctx.session.worktrees[gi].name,
                    "first pane output cleared the loading splash (provisioning done, shell live)"
                );
                ctx.loading_state.remove(&key);
                ctx.loading_remote.remove(&key);
                // Shell spoke ⇒ retire: no late splash re-raise.
                ctx.loading_retired.insert(key);
            }
        }
        if Some(id) == *ctx.corner && ctx.corner_kitty {
            // CRISP CORNER VIDEO: split the corner pane's stream — text feeds
            // the emulator (so its cursor tracks the child's placement), kitty
            // image escapes are pulled out, repositioned to the corner rect,
            // and queued for the outer terminal (emitted after the frame
            // flush). See `kitty_relay`.
            let (origin, content_size) = ctx
                .current_config
                .pins
                .iter()
                .find(|pp| Some(pp.name.as_str()) == ctx.corner_name.as_deref())
                .map(|pp| {
                    let c = crate::pins::inset1(prospective_corner_rect(pp, ctx.cols, ctx.rows));
                    ((c.y as u16, c.x as u16), (c.cols, c.rows))
                })
                .unwrap_or(((0, 0), (0, 0)));
            let mut emu_text: Vec<u8> = Vec::new();
            ctx.corner_relay.feed_with_rect(b, content_size, |piece| {
                match piece {
                    crate::kitty_relay::Piece::Emulator(t) => {
                        feed_generation_output(p, &t, admit_generation);
                        emu_text.extend_from_slice(&t);
                    }
                    crate::kitty_relay::Piece::GfxDisplay(seq) => {
                        // Fix placement at the content origin. The relay fixes
                        // c/r to fit the content rect, so a child cursor cannot
                        // shift the image outside its assigned card.
                        let mut bytes = crate::kitty_relay::cup(origin, (0, 0));
                        bytes.extend_from_slice(&seq);
                        ctx.corner_gfx.push(bytes);
                    }
                    crate::kitty_relay::Piece::GfxOther(seq) => {
                        ctx.corner_gfx.push(seq);
                    }
                    crate::kitty_relay::Piece::GfxAnswer(ans) => {
                        // Must-deliver kitty graphics answer; warn on a rare
                        // Full drop (see the query-reply sites below).
                        if let Err(e) = p.write_reply(&ans) {
                            tracing::warn!(
                                target: "thegn::pane",
                                "dropped a kitty graphics reply ({e}); an inner program may hang"
                            );
                        }
                    }
                    crate::kitty_relay::Piece::GfxNoop => {}
                    crate::kitty_relay::Piece::Rejected => {}
                }
            });
            // DA/DSR/OSC replies + OSC52 passthrough on the graphics-stripped
            // bytes only (the kitty probe, if any, was answered by the relay).
            if admit_generation && !emu_text.is_empty() {
                let resp = {
                    let (fg, bg) = crate::compositor::pane_colors();
                    let (cursor, size) = {
                        let emu = p.emulator();
                        (emu.cursor(), emu.size())
                    };
                    p.query_parser.feed(
                        &emu_text,
                        cursor,
                        size,
                        crate::queries::PaneColors { fg, bg },
                    )
                };
                if !resp.is_empty() {
                    // A terminal-query reply (DA/DSR/kitty) is host-generated and
                    // must-deliver — an inner program (yazi, etc.) warns or times
                    // out without it. It shares the pane's bounded stdin queue, so
                    // a Full drop (child not reading its 256-chunk backlog) is
                    // rare but worth a warn so a hung inner app is diagnosable.
                    if let Err(e) = p.write_reply(&resp) {
                        tracing::warn!(
                            target: "thegn::pane",
                            "dropped a terminal-query reply ({e}); an inner program may hang"
                        );
                    }
                }
            }
            // Corner is in `visible`; mark it dirty so the render block runs
            // and flushes `corner_gfx`.
            ctx.dirty_panes.insert(id);
        } else {
            feed_generation_output(p, b, admit_generation);
            // Answer terminal queries (DA/DSR/OSC color, kitty probes) the app
            // just sent — without a reply, programs like yazi warn or time out.
            let resp = if admit_generation {
                let (fg, bg) = crate::compositor::pane_colors();
                let (cursor, size) = {
                    let emu = p.emulator();
                    (emu.cursor(), emu.size())
                };
                p.query_parser
                    .feed(b, cursor, size, crate::queries::PaneColors { fg, bg })
            } else {
                Vec::new()
            };
            if !resp.is_empty()
                && let Err(e) = p.write_reply(&resp)
            {
                tracing::warn!(
                    target: "thegn::pane",
                    "dropped a terminal-query reply ({e}); an inner program may hang"
                );
            }
            mark_visible_pane_damage(ctx.visible, ctx.dirty_panes, id);
        }
    }
    // Private drawer→host control channel (OSC 5379): a file manager whose caps
    // declare a control channel signals close/open-in-editor here so it keeps
    // ownership of every key (no host key-stealing). Decoded through the
    // file_manager seam — a capless manager (custom) is never scanned. The
    // runtime carries an unterminated sequence across PTY reads.
    if *ctx.drawer == Some(id) {
        let commands = ctx.drawer_runtime.decode_control(id, ctx.current_config, b);
        for cmd in commands {
            crate::actions::dispatch_drawer_command(
                cmd,
                ctx.session,
                ctx.panes,
                ctx.drawer_runtime,
                ctx.focus,
                ctx.model,
                ctx.sb,
                ctx.keymap_config,
                ctx.chrome_center,
            );
            *ctx.need_relayout = true;
            *ctx.dirty = true;
        }
    }
}

/// Preserve queued bytes across a lifecycle barrier without counting them as
/// output from the pane's current session generation.
fn feed_generation_output(pane: &mut crate::pane::PtyPane, bytes: &[u8], fresh_generation: bool) {
    pane.feed_generation(bytes, fresh_generation);
}

/// Record output damage only for panes in the current render projection.
/// Hidden panes still receive their output in `feed`, but do not schedule a
/// frame until they become visible.
fn mark_visible_pane_damage(visible: &HashSet<u32>, dirty_panes: &mut HashSet<u32>, id: u32) {
    if visible.contains(&id) {
        dirty_panes.insert(id);
    }
}

/// Feed pane OSC 52 output using the explicit opt-in in `[clipboard]`.
/// The default config denies pane writes; host copy actions use their own
/// explicit user-gesture path.
fn feed_pane_clipboard_output(
    clipboard: &mut crate::queries::clipboard::Clipboard,
    bytes: &[u8],
    config: &thegn_core::config::ClipboardConfig,
) {
    clipboard.feed(bytes, config.allow_pane_writes);
}

/// Pure exit classification for `handle_exit`: an *agent session exit* is a
/// daemon-backed pane running a non-routine, non-wrapper program
/// (`pane::is_routine_pane` — interactive shells and unnamed panes are
/// routine; `pane::is_runtime_wrapper` — bwrap/ssh/systemd-run/… — is what a
/// SANDBOXED or remote pane's spawn argv names, so without the wrapper
/// exclusion every shell exit on such a worktree would misread as an agent).
/// Plain daemon shells keep today's exit behavior exactly; only agent /
/// non-routine programs take the keep-cmd + honest-status path below.
fn is_daemon_agent_exit(daemon_backed: bool, program: &str) -> bool {
    daemon_backed
        && !crate::pane::is_routine_pane(program)
        && !crate::pane::is_runtime_wrapper(program)
}

/// A pane exit is not a verdict for a pipeline row — in **either** direction.
/// The supervisor must read the report and pass the artifact/report gate
/// (`dispatch set-status done`, or `dispatch reap`); `None` means leave the row
/// as-is.
///
/// The failure arm used to be asymmetric: a non-zero exit stamped `Failed`
/// without consulting the handoff. An exit code is not evidence about a handoff,
/// and a spurious one is not rare — a worker was auto-failed on an exit 127
/// whose artifact and report were both present and verified `ok=yes`, which
/// then drew a redundant resume that had to be abandoned in turn (roster rows
/// 442 and 444). Two wasted rows and an agent round, from a signal that never
/// looked at the work.
///
/// Nothing is lost by declining to stamp here: the caller records the exit code
/// on the row unconditionally (`stamp_dispatch_exit`), which is what makes a
/// dead worker read as `exited-unverified` rather than as a live one, and
/// `pipeline_reap::classify` then decides from the artifact and report — the
/// evidence that actually says whether the stage handed off.
fn automatic_dispatch_exit_status(
    failed: bool,
    is_pipeline_row: bool,
) -> Option<thegn_core::issue::AgentDispatchStatus> {
    use thegn_core::issue::AgentDispatchStatus;
    if is_pipeline_row {
        None
    } else if failed {
        Some(AgentDispatchStatus::Failed)
    } else {
        Some(AgentDispatchStatus::Done)
    }
}

/// Apply the automatic plain-dispatch exit verdict only to the run and status
/// observed by the exit handler. A supervisor verdict or relaunch wins the CAS.
fn apply_auto_exit_status(
    db: &thegn_core::db::Db,
    run: &thegn_core::issue::DispatchRunRef,
    observed: thegn_core::issue::AgentDispatchStatus,
    status: thegn_core::issue::AgentDispatchStatus,
) -> anyhow::Result<bool> {
    db.compare_and_set_dispatch_status_run(run, observed, status, None)
}

/// Whether a layout, active or parked, still records session `sid` for pane `id`.
fn has_session_record(
    session: &crate::session::Session,
    pool: &crate::workspace_pool::WorkspacePool,
    id: u32,
    sid: &str,
) -> bool {
    session
        .worktrees
        .iter()
        .chain(pool.resident_groups())
        .flat_map(|group| &group.tabs)
        .any(|tab| {
            tab.pane_sessions
                .get(&id)
                .is_some_and(|saved| saved.session == sid)
                && tab.center.pane_ids().contains(&id)
        })
}

/// A pane's PTY closed: drawer/pool/corner/pin routing, then the owning-tab
/// respawn-or-remove logic with fast-crash detection and process-exit
/// notification routing. Moved verbatim from the run.rs drain (`continue`s
/// became early returns).
///
/// Returns `true` when an active tab's sole pane died and its dead leaf was
/// left in the tree for the off-thread materialize pipeline (see
/// `DrainSummary::left_for_materialize`). No spawn — and no sandbox
/// resolution — happens here on the loop.
fn handle_exit(ctx: &mut DrainCtx<'_>, id: u32, exit_code: Option<i32>) -> bool {
    // A lost transport (`None`) is not a dead process. Record the session the
    // pane last announced while the pane is still in the table, so its kept
    // leaf reattaches even when no layout save ran since the pane opened.
    if exit_code.is_none() {
        crate::snapshot::capture_pane_session(ctx.session, ctx.panes, id);
    }
    // Keep the spawn age before removing the pane's bookkeeping below. Exit
    // classification still needs it for crash detection and terminal cleanup.
    let pane_age = ctx.panes.pane_age(id).unwrap_or_default();
    // Did this exit follow an `oom_kill` in the pane's scope? Only then does a
    // non-sole pane keep its leaf for respawn, and the agent get relaunched.
    let last_input = ctx
        .panes
        .table
        .get(&id)
        .and_then(crate::pane::PtyPane::user_input_stamp);
    let (oom_verdict, oom_ran) = crate::mem_watch::on_pane_exit(id, exit_code, last_input);
    let oom_restart = oom_verdict == thegn_core::pane_memwatch::RestartVerdict::Restart;
    let oom_status = crate::mem_watch::exit_status(oom_verdict, oom_ran.as_deref());
    // Program name is needed for attention routing after the pane leaves the
    // table (item 524).
    let exited_program = ctx.panes.table.get(&id).map(|p| p.program().to_string());
    // The daemon session behind this pane, grabbed before it leaves the table:
    // a daemon-routed pane (and therefore every adopted `sessions.open` agent)
    // is a `Stream` pane whose server announces its session id. This is the
    // dispatch row's IDENTITY for the roster stamp below — with a pipeline
    // running several stages in one worktree, the path alone cannot say which
    // row just died. `None` for a plain local PTY pane, which falls back to the
    // most-recent-active row for the worktree.
    let exited_session = ctx.panes.table.get(&id).and_then(|p| p.session_id());
    // Whether that session may still be alive: the exit code cannot say.
    let reach = ctx
        .panes
        .table
        .get(&id)
        .map(crate::pane::PtyPane::session_reach);
    // The row a tracker dispatch launched into this pane (THE-733), if any.
    let exited_dispatch = ctx.panes.dispatch_panes.remove(&id);
    // Its session died with the local daemon and no new one opened.
    let lost_to_outage = ctx
        .panes
        .table
        .get(&id)
        .is_some_and(crate::pane::PtyPane::lost_to_outage);
    // Grab the dying pane's last output BEFORE it leaves the table — a
    // sandbox/exec failure writes its error here, and a fast crash would
    // otherwise discard it (the pane just vanishes).
    let crash_tail = ctx
        .panes
        .table
        .get(&id)
        .map(|p| p.history_tail(12))
        .unwrap_or_default();
    // A longer tail for a sole worktree pane's respawn scrollback refresh
    // (mirrors the persist-time capture in `snapshot.rs`, including its
    // server-side-replay skip) — must also be grabbed before the pane leaves
    // the table. Cheap: exits are rare and the ring is bounded. A pane that
    // never reached its session has only the relay's error to show, which must
    // not replace the saved history.
    let respawn_tail = ctx
        .panes
        .table
        .get(&id)
        .filter(|p| !p.saved_session_unreached())
        .filter(|p| p.is_daemon_backed() || p.provider_session().is_none())
        .map(|p| p.history_tail(ctx.current_config.session.scrollback_lines as usize));
    // An *agent session exit* (daemon-backed, non-routine program — e.g. an
    // attached worktree agent finishing its run), classified while the pane is
    // still in the table. Consumed by the removal arms below: the sole leaf
    // keeps its remembered command even on a clean exit (Enter relaunches the
    // agent) and the status names the program + code instead of the generic
    // "restarting shell…"; a plain daemon shell keeps today's behavior.
    let daemon_agent_exit = ctx
        .panes
        .table
        .get(&id)
        .is_some_and(|p| is_daemon_agent_exit(p.is_daemon_backed(), p.program()));
    let visible_drawer = ctx
        .drawer_runtime
        .visible
        .as_ref()
        .is_some_and(|visible| visible.pane_id == id);
    let pooled_drawer = ctx.drawer_runtime.pool.key_for_id(id).is_some();
    let was_drawer = visible_drawer || pooled_drawer;
    ctx.panes.table.remove(&id);
    ctx.panes.forget_pane_metadata(id);
    // Set only in the sole-pane leave-for-materialize branch below.
    let mut left_for_materialize = false;
    // The visible drawer manager's process ended. Clear it, mark the worktree's
    // drawer closed, hand focus back to the center, and relayout to reclaim
    // the bottom slice.
    if was_drawer {
        ctx.drawer_runtime.on_exit(id, ctx.panes);
        // A prewarmed occupant can exit while another occupant remains
        // visible. Removing that hidden pane must not steal focus or reclaim
        // the visible drawer's geometry.
        if !visible_drawer {
            return false;
        }
        *ctx.drawer = None;
        // A clean exit is the normal `q`-quit path — stay quiet. Only an
        // abnormal exit (e.g. the contained scope hit the drawer memory
        // limit) gets a hint.
        if exit_code != Some(0) {
            ctx.model.status = "Files drawer exited unexpectedly; if image \
                previews were on it may have hit the drawer memory limit."
                .into();
        }
        if ctx.focus.drawer() {
            ctx.focus.zone = crate::focus::Zone::Center;
        }
        *ctx.need_relayout = true;
        *ctx.dirty = true;
        return false;
    }
    // The corner overlay pin died (e.g. mpv quit on `q`). It's a supervised
    // pin, so still drive `on_exit` for the chip/health + restart policy, but
    // respawn into the corner rect (not the center) and re-occupy the single
    // corner slot. A clean exit stays down unless `restart = always`.
    if *ctx.corner == Some(id) {
        *ctx.corner = None;
        let name = ctx.corner_name.take();
        // The child is gone; clear its last image off the outer terminal and
        // reset the relay state.
        if ctx.corner_kitty {
            ctx.pending_corner_oob.require_delete();
            ctx.pending_corner_oob
                .retry_typed(false, |kind, bytes| ctx.writer.try_submit_oob(kind, bytes));
        }
        ctx.corner_relay.reset();
        ctx.corner_gfx.clear();
        *ctx.corner_occluded = false;
        if ctx.focus.corner() {
            ctx.focus.zone = crate::focus::Zone::Center;
        }
        if let Some(name) = name {
            let respawn = matches!(
                ctx.supervisor.on_exit(id, exit_code == Some(0)),
                crate::pins::RestartDecision::Respawn
            );
            if respawn
                && let Some(pin) = ctx
                    .current_config
                    .pins
                    .iter()
                    .find(|p| p.name == name)
                    .cloned()
            {
                let active_dir = active_cwd(ctx.session);
                let content =
                    crate::pins::inset1(prospective_corner_rect(&pin, ctx.cols, ctx.rows));
                if let Some(fresh) = respawn_pin_after_exit(
                    &pin,
                    ctx.panes,
                    ctx.supervisor,
                    active_dir,
                    content,
                    &mut ctx.model.status,
                ) {
                    *ctx.corner = Some(fresh);
                    *ctx.corner_name = Some(name);
                    // Corner panes parse on the loop (kitty relay feeds
                    // text pieces at exact cursor positions).
                    ctx.panes.enter_corner_role(fresh);
                }
            }
        }
        persist_pin_state(ctx.supervisor, &ctx.session.id);
        *ctx.need_relayout = true;
        *ctx.dirty = true;
        return false;
    }
    // Pin panes are supervised separately from tab panes: the supervisor
    // applies the restart policy. A clean exit (code 0) is reported as such so
    // `restart = on-failure` pins stay down on a normal stop; an unknown code
    // (None) is treated as a failure.
    if let Some(inst) = ctx.supervisor.instance_of_pane(id) {
        let name = inst.name.clone();
        match ctx.supervisor.on_exit(id, exit_code == Some(0)) {
            crate::pins::RestartDecision::Respawn => {
                let active_dir = active_cwd(ctx.session);
                let pin = ctx
                    .current_config
                    .pins
                    .iter()
                    .find(|p| p.name == name)
                    .cloned();
                if let Some(pin) = pin {
                    respawn_pin_after_exit(
                        &pin,
                        ctx.panes,
                        ctx.supervisor,
                        active_dir,
                        ctx.chrome_center,
                        &mut ctx.model.status,
                    );
                }
            }
            crate::pins::RestartDecision::Leave => {}
        }
        persist_pin_state(ctx.supervisor, &ctx.session.id);
        *ctx.need_relayout = true;
        *ctx.dirty = true;
        return false;
    }
    // Find the owning (group, tab) and either drop the pane from its split or,
    // if its only shell died, keep the tab and respawn a fresh shell. Explicit
    // close-pane/worktree actions remove the pane from the session before the
    // PTY exit event arrives, so this path is for external child death.
    let owner = ctx
        .session
        .iter_tabs()
        .find(|(_, _, t)| t.center.pane_ids().contains(&id))
        .map(|(gi, ti, t)| (gi, ti, t.center.pane_ids().len() == 1));
    // The relay lost a session that may be alive and that the layout still
    // records, so this is not an exit. The leaf and the record stay for a
    // reattach, whatever kind of tab holds them. A session proven absent is not
    // kept: a retry could open a second replacement beside the first.
    let session_retained = !oom_restart
        && exit_code.is_none()
        && matches!(reach, Some(SessionReach::Unreached | SessionReach::Lost))
        && exited_session
            .as_deref()
            .is_some_and(|sid| has_session_record(ctx.session, ctx.workspace_pool, id, sid));
    // The dispatch binding leaves with the pane, so write the identity to the
    // row now: the session's real exit is then attributed by its id, and a
    // different shell that ends up on this leaf can never reach the row.
    if session_retained && let (Some(row), Some(sid)) = (exited_dispatch, exited_session.clone()) {
        tokio::task::spawn_blocking(move || {
            let bound =
                thegn_core::db::Db::open().and_then(|db| db.bind_dispatch_session(row, &sid));
            if let Err(e) = bound {
                tracing::warn!(target: "thegn::dispatch", row, "bind unreachable dispatch session: {e:#}");
            }
        });
    }
    if owner.is_none()
        && !session_retained
        && let Some(exit) = ctx.workspace_pool.detach_exited_terminal_pane(
            id,
            &mut crate::handlers::tab_keys::NamedTabScopedState {
                loading_state: &mut *ctx.loading_state,
                loading_remote: &mut *ctx.loading_remote,
                loading_retired: &mut *ctx.loading_retired,
                materialize_inflight: &mut *ctx.materialize_inflight,
                materialize_failed: &mut *ctx.materialize_failed,
                prewarm_inflight: &mut *ctx.prewarm_inflight,
                prewarm_failed: &mut *ctx.prewarm_failed,
                halt_dismissed: &mut *ctx.halt_dismissed,
                creating_tabs: &mut *ctx.creating_tabs,
            },
        )
    {
        let age = pane_age;
        ctx.panes.forget_spawn_time(id);
        let shutting_down = ctx.shutdown.load(std::sync::atomic::Ordering::Relaxed);
        let interactive_close = !shutting_down && age >= CRASH_THRESHOLD;
        if exit.group_closed || exit.tab_closed {
            crate::lead::mcp::revoke_closed_tab_off_loop(
                ctx.current_config,
                &exit.name,
                if exit.group_closed { 0 } else { exit.tab_index },
            );
        }
        if exit.group_closed {
            if interactive_close
                && let Some(pos) = ctx
                    .model
                    .sidebar_db_terminals
                    .iter()
                    .position(|t| t.name == exit.name)
            {
                let id = ctx.model.sidebar_db_terminals.remove(pos).id;
                tokio::task::spawn_blocking(move || {
                    use thegn_core::store::WorkspaceStore;
                    if let Ok(db) = thegn_core::db::Db::open() {
                        let _ = db.del_terminal(id); // best-effort: cache write after live ownership was removed
                    }
                });
            }
            ctx.model.status = if interactive_close {
                format!("Closed terminal \"{}\"", exit.name)
            } else {
                format!("Terminal \"{}\" exited", exit.name)
            };
        }
        crate::run::persist_session_layout_cached(&exit.snapshot);
        crate::run::refresh_tab_model(ctx.model, ctx.session, ctx.sb);
        *ctx.need_relayout = true;
        *ctx.dirty = true;
        return false;
    }
    if let Some((gi, ti, sole)) = owner {
        // A retained session's process may be the worktree's last one: its end
        // hook waits for the real exit.
        if !session_retained {
            crate::worktree_lifecycle::session_end_after_pane_exit(
                ctx.current_config,
                ctx.session,
                ctx.panes,
                id,
                Some(ctx.waker.clone()),
            );
        }
        // A standalone terminal's sole shell exited: close the terminal rather
        // than respawning a fresh shell (a terminal's whole purpose IS that one
        // shell). Worktrees keep respawning below; terminals divert here (before
        // the crash/respawn/notification handling, which a terminal's empty
        // `path` skips anyway) so the `terminals` registry row + sidebar entry
        // are removed. The dead pane is already out of `panes.table` (top of fn).
        // An unreachable session is not a dead shell: that terminal stays.
        if sole
            && !session_retained
            && ctx.session.worktrees[gi].kind == crate::session::GroupKind::Terminal
        {
            // Delete the `terminals` registry row ONLY on a genuine interactive
            // close (Ctrl-D on a live terminal). Keep it — so the terminal
            // survives to the next launch — when the exit is teardown or a
            // non-interactive death:
            //  - shutting down: the exit is the app quitting, not a user close;
            //  - fast crash (age < CRASH_THRESHOLD): a resurrected terminal whose
            //    sandbox/remote backend is gone at launch exits immediately, and
            //    reaping its row would silently drop a persisted terminal.
            let age = pane_age;
            ctx.panes.forget_spawn_time(id);
            let shutting_down = ctx.shutdown.load(std::sync::atomic::Ordering::Relaxed);
            let interactive_close = !shutting_down && age >= CRASH_THRESHOLD;
            close_exited_terminal(ctx, gi, ti, interactive_close);
            return false;
        }
        let is_active_tab = gi == ctx.session.active && ti == ctx.session.worktrees[gi].active_tab;
        // A pane that exits within CRASH_THRESHOLD of being spawned is a
        // "fast crash" — bwrap/sandbox failures write their error to the PTY
        // before dying, so output-based detection would mis-classify them as
        // normal exits. Count consecutive fast crashes; reset when a pane
        // lives long enough (normal exit).
        let age = pane_age;
        ctx.panes.forget_spawn_time(id);
        let crash_key = (gi, ti);
        let crashes = update_crash_count(ctx.respawn_crash_count, crash_key, age, CRASH_THRESHOLD);
        // Prefer the real exit code; fall back to the fast-crash heuristic
        // when the child status couldn't be reaped. A failed exit arms the
        // relaunch overlay on the respawned shell.
        let failed = oom_restart
            || match exit_code {
                Some(c) => c != 0,
                None => crashes > 0,
            };
        // A remote env's interactive pane is a `*-ssh` self-bridge subprocess, so a
        // fast failed exit is a connect/resolve failure the compositor can't observe
        // any other way. Resolve and report it in a blocking worker now, even for an
        // inactive tab; a matching materialize worker waits for the report before its
        // `env_halt_reason` check. The worker receives the exit-time configuration.
        let mut pending_connect_failure = None;
        if failed && age < CRASH_THRESHOLD {
            let worktree = &ctx.session.worktrees[gi].path;
            if !worktree.is_empty() {
                let observed_at = Instant::now();
                let report_done = schedule_pane_connect_failure(
                    ctx.keymap_config.clone(),
                    worktree.clone(),
                    crate::agent::force_host_requested(worktree),
                    observed_at,
                );
                pending_connect_failure = Some(PendingConnectFailure {
                    leaf_id: id,
                    worktree: worktree.clone(),
                    report_done,
                });
            }
        }
        // No exit was observed for a retained session, so there is nothing to
        // notify, and its dispatch row must not be stamped as finished.
        if !session_retained {
            let wt = ctx.session.worktrees[gi].path.clone();
            if !wt.is_empty() {
                let program = exited_program.clone().unwrap_or_default();
                let is_shell = crate::pane::is_routine_pane(&program);
                let policy = thegn_core::event_bus::ProcessExitPolicy::parse(
                    &ctx.current_config.notifications.process_exit,
                );
                let outcome =
                    thegn_core::event_bus::classify_process_exit(exit_code, is_shell, policy);
                // Explicit derefs: `.clone()` on the `&T` fields would clone
                // the *reference* (which can't cross into 'static). These are
                // the owned EventBus clone + the Arc<NotifyState> handle.
                let bus = (*ctx.event_bus).clone();
                let nstate = std::sync::Arc::clone(ctx.notify_state);
                let exited_session = exited_session.clone();
                let crash_tail = crash_tail.clone();
                tokio::task::spawn_blocking(move || {
                    let Ok(db) = thegn_core::db::Db::open() else {
                        return;
                    };
                    // Agent panes keep their dedicated agent_done/failed path;
                    // everything else routes through item-524 process attention.
                    //
                    // Which run (THE-238): a non-empty daemon session id is the
                    // identity and fails closed — it names a row exactly or is
                    // Stale, never "the newest row in this worktree" (that
                    // fallback is how an old run's late exit stamped the retry
                    // that replaced it). Identity-less panes resolve only when
                    // exactly one active row exists. A session-less UI dispatch
                    // row is bound to its pane's session just below (THE-733),
                    // so a session id that matches no row is always Stale.
                    // Stale/Ambiguous/NoRow fall
                    // through to ordinary process routing: in daemon mode every
                    // pane has a session id, so a plain shell later opened in an
                    // ex-agent worktree is Stale here and must keep its process
                    // notification.
                    //
                    // DIVISION OF LABOUR: this handler stamps dispatches whose
                    // worker is an adopted *pane*. The daemon's SessionExit
                    // observer stamps headless workers. Both can observe an
                    // adopted session; the stamp is a CAS on (row, session,
                    // run_gen), first writer wins, so the duplicate is harmless.
                    // THE-733: the pane the UI launched for a dispatch row binds
                    // its announced daemon session to that row first, so
                    // attribution below is Exact. A plain shell never has a
                    // binding, so its exit cannot reach the agent's row.
                    if let (Some(row), Some(sid)) = (exited_dispatch, exited_session.as_deref())
                        && let Err(e) = db.bind_dispatch_session(row, sid)
                    {
                        tracing::warn!(target: "thegn::dispatch", worktree = %wt, "bind dispatch session: {e:#}");
                    }
                    let attribution = db.dispatch_for_exit(&wt, exited_session.as_deref());
                    let run = match attribution {
                        Ok(
                            thegn_core::issue::ExitAttribution::Exact(run)
                            | thegn_core::issue::ExitAttribution::Legacy(run),
                        ) => Some(run),
                        Ok(thegn_core::issue::ExitAttribution::Ambiguous) => {
                            tracing::warn!(
                                target: "thegn::dispatch",
                                worktree = %wt,
                                "identity-less pane exit matches several active dispatch rows; not stamping"
                            );
                            None
                        }
                        Ok(
                            thegn_core::issue::ExitAttribution::Stale
                            | thegn_core::issue::ExitAttribution::NoRow,
                        ) => None,
                        Err(e) => {
                            tracing::warn!(target: "thegn::dispatch", worktree = %wt, "exit attribution: {e:#}");
                            None
                        }
                    };
                    if let Some(run) = run {
                        let dispatch_id = run.id;
                        let issue_id = run.issue_id.clone();
                        // Resolve the row first: an already-terminal row is
                        // finished work, so a re-observed exit must neither
                        // re-notify nor move its status.
                        let row = db.get_dispatch(dispatch_id).ok().flatten();
                        let already_terminal = row.as_ref().is_some_and(|r| r.status.is_terminal());
                        // Write the roster status through the TYPED enum, not a
                        // free string: the old `"failed"`/`"done"` string writes
                        // were not members of the parseable set a supervisor
                        // resumes from (`AgentDispatchStatus`), so exactly the
                        // rows that mattered were unreadable. `Done`/`Failed`
                        // round-trip through `AgentDispatchStatus::parse`.
                        // A pane exit is attribution, not permission to close a
                        // pipeline handoff. In particular, a fast worker may
                        // exit before open_stage stamps its artifact path, so
                        // checking only that column here has a race. Leave every
                        // pipeline/artifact row for the supervisor's verified
                        // `set-status done`; only plain dispatches retain the
                        // legacy automatic Done stamp.
                        let auto_status = if already_terminal {
                            None
                        } else {
                            row.as_ref().and_then(|row| {
                                automatic_dispatch_exit_status(
                                    failed,
                                    row.stage.is_some() || row.artifact_path.is_some(),
                                )
                            })
                        };
                        // Stamp the exit on the row REGARDLESS of whether the
                        // status moves (v63). A pipeline row deliberately keeps
                        // its `running` status here — closing it is the
                        // supervisor's verified call — and that is exactly the
                        // row whose worker is gone with nothing to say so. The
                        // stamp is what makes it read as `exited-unverified`
                        // instead of masquerading as a live worker.
                        match db.stamp_dispatch_exit(&run, exit_code.map(i64::from)) {
                            Ok(
                                thegn_core::issue::ExitStamp::Stamped
                                | thegn_core::issue::ExitStamp::AlreadyStamped,
                            ) => {}
                            Ok(
                                outcome @ (thegn_core::issue::ExitStamp::Stale
                                | thegn_core::issue::ExitStamp::Missing),
                            ) => {
                                // The run moved on (a relaunch) or the row
                                // vanished between attribution and stamp: this
                                // exit belongs to no live run. Don't move status.
                                tracing::warn!(
                                    target: "thegn::dispatch",
                                    row = dispatch_id,
                                    ?outcome,
                                    "pane exit did not stamp its run"
                                );
                                crate::monitor_pipeline::mark_roster_dirty();
                                return;
                            }
                            // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                            Err(e) => tracing::debug!(
                                target: "thegn::dispatch",
                                row = dispatch_id,
                                "exit stamp: {e:#}"
                            ),
                        }
                        // Stamp first, notify only for a run this exit really
                        // closed (the daemon observer does not notify). An
                        // already-terminal row is finished work: no
                        // re-notification.
                        if !already_terminal {
                            if !failed
                                && let Err(error) =
                                    supersede_failures_after_success(&db, "agent_failed", &wt)
                            {
                                tracing::debug!(
                                    target: "thegn::attention",
                                    worktree = %wt,
                                    %error,
                                    "could not retire agent failure after clean run"
                                );
                            }
                            let kind = if failed { "agent_failed" } else { "agent_done" };
                            let base = thegn_core::util::basename(&wt);
                            let msg = format!(
                                "agent {} in {base}",
                                if failed { "crashed" } else { "finished" }
                            );
                            // Routing gate: a rule may drop this from the inbox;
                            // a sound fires per the decision (agent panes have
                            // no desktop event, matching prior behavior).
                            let (_dec, _) =
                                crate::notify::record(&db, &nstate, kind, &issue_id, &msg, &wt);
                        }
                        if let Some(status) = auto_status
                            && let Some(row) = row.as_ref()
                        {
                            match apply_auto_exit_status(&db, &run, row.status, status) {
                                Ok(true) => {}
                                Ok(false) => tracing::debug!(
                                    target: "thegn::dispatch",
                                    row = dispatch_id,
                                    "automatic exit status lost a concurrent state or run change"
                                ),
                                Err(error) => tracing::debug!(
                                    target: "thegn::dispatch",
                                    row = dispatch_id,
                                    %error,
                                    "automatic exit status write failed"
                                ),
                            }
                        }
                        // Tell the pipeline board its roster moved. A flag, not
                        // a channel send: this task holds no refresh sender, and
                        // the exit has already dirtied the frame — so the board
                        // re-samples on the next loop turn with no wake source
                        // of its own (`monitor_pipeline::take_roster_dirty`).
                        crate::monitor_pipeline::mark_roster_dirty();
                        return;
                    }
                    // Non-agent pane: route per policy.
                    if let Err(error) =
                        supersede_clean_process_failure(&db, exit_code, &wt, &program)
                    {
                        tracing::debug!(
                            target: "thegn::attention",
                            worktree = %wt,
                            program = %program,
                            %error,
                            "could not retire process failure after clean rerun"
                        );
                    }
                    let Some(outcome) = outcome else {
                        return;
                    };
                    use thegn_core::event_bus::ProcessOutcome;
                    let kind = match outcome {
                        ProcessOutcome::Failed => "process_failed",
                        ProcessOutcome::TaskDone => "process_exited",
                    };
                    let label = if program.is_empty() {
                        "process"
                    } else {
                        &program
                    };
                    let msg = match outcome {
                        ProcessOutcome::Failed => {
                            let log = thegn_core::util::xdg_state_home()
                                .join("thegn/logs/thegn.log")
                                .display()
                                .to_string();
                            crate::handlers::crash::process_failed_message(
                                &program,
                                exit_code,
                                &crash_tail,
                                &log,
                            )
                        }
                        ProcessOutcome::TaskDone => format!("{label} finished"),
                    };
                    // Diagnostic hook: with routine shells + unreapable `None`
                    // exits suppressed in `classify_process_exit`, a
                    // `process_failed` here is a genuine task-pane failure. If a
                    // spurious pile ever recurs, `THEGN_LOG=thegn::attention=debug`
                    // pins the worktree + exit_code + program that minted it
                    // (e.g. to confirm a remote-bridge relay-lost trigger).
                    if matches!(outcome, ProcessOutcome::Failed) {
                        tracing::debug!(
                            target: "thegn::attention",
                            worktree = %wt,
                            program = %program,
                            ?exit_code,
                            "recording process_failed notification"
                        );
                    }
                    // Routing gate: record (unless dropped), then desktop
                    // toast + sound only when the decision allows (rules /
                    // DND / modes).
                    let (dec, _) = crate::notify::record(&db, &nstate, kind, &program, &msg, &wt);
                    let event = thegn_core::event_bus::Event::ProcessExited {
                        worktree: wt.clone(),
                        program: program.clone(),
                        exit_code,
                        failed: matches!(outcome, ProcessOutcome::Failed),
                    };
                    // Desktop urgency gating still applies in the notifier
                    // thread; the decision decides whether it is eligible at
                    // all.
                    if dec.desktop {
                        bus.publish_with_notification(&event);
                    } else {
                        bus.publish(&event);
                    }
                });
            }
        }
        // `exit_code == None` is a transport-loss exit (the relay's reconnect
        // ladder or initial attach exhausted, pane.rs): the daemon/provider
        // session may still be alive. Keep its record so materialize can
        // warm-reattach instead of orphaning it, unless its host proved it
        // absent.
        let transport_loss = exit_code.is_none() && reach != Some(SessionReach::Gone);
        if sole {
            // NO respawn happens here. The dead id already left `panes.table`
            // (top of fn) and its leaf stays in `tab.center`, so it is now a
            // "missing leaf" the loop's off-thread materialize pipeline
            // (`maybe_materialize` → spec channel → `materialize_with_specs`)
            // respawns — sandbox resolution (DB open, container ensure:
            // seconds to minutes on a wedged podman) runs on a blocking task,
            // never on the loop. A sandbox halt (`env_halt_reason`) surfaces
            // via the same pipeline's Err arm (`drain_specs` raises the
            // once-per-key modal), replacing the inline handling that lived
            // here. The bookkeeping runs for EVERY sole exit — active tab or
            // not — so a background tab's switch-back materialize sees the
            // same prepared state (no dead-daemon-session reattach, no stale
            // relaunch after a clean exit).
            // Was a relaunchable foreground command captured for this leaf?
            // `pane_cmds` is persist-time capture (workspace switch / quit /
            // rename) — an agent watched straight through its run may have
            // none, and Enter could not retype anything, so the status must
            // not promise it. (A captured command also implies the host
            // backend: `foreground_command` skips wrapper children, so this
            // agrees with the overlay's host-only arming rule.) Computed
            // before `prep_leaf_for_respawn`, whose `keep_cmd` decision
            // preserves exactly the entries that exist here.
            let relaunchable = ctx
                .session
                .tab_mut(gi, ti)
                .is_some_and(|t| t.pane_cmds.contains_key(&id));
            if let Some(tab) = ctx.session.tab_mut(gi, ti) {
                // Transport loss keeps the session record, so switch-back
                // materialize can warm-reattach instead of orphaning it.
                crate::handlers::crash::prep_leaf_for_respawn(
                    tab,
                    id,
                    failed,
                    transport_loss,
                    // An agent's clean exit still keeps the remembered
                    // command: the respawned shell must arm the
                    // Enter-to-relaunch overlay the status line promises.
                    // A retained session did not exit cleanly either.
                    daemon_agent_exit || session_retained,
                    respawn_tail,
                );
            }
            if is_active_tab {
                match crate::handlers::crash::respawn_action(crashes, failed) {
                    crate::handlers::crash::RespawnAction::GiveUp => {
                        // Crashing on every startup — stop respawning and surface
                        // the pane's real last error (e.g. a container/exec
                        // failure) so it isn't a silent black hole. `center_dormant`
                        // also gates the materialize block off.
                        tracing::error!(
                            worktree = %ctx.session.worktrees[gi].name,
                            tail = %crash_tail,
                            "sandbox pane kept crashing; not respawning"
                        );
                        ctx.loading_state
                            .remove(&(ctx.session.worktrees[gi].name.clone(), ti));
                        ctx.model.load_steps.clear();
                        *ctx.center_dormant = true;
                        ctx.model.status =
                            crate::handlers::crash::keeps_crashing_status(&crash_tail);
                        ctx.pending_connect_failures.remove(&id);
                    }
                    crate::handlers::crash::RespawnAction::LeaveForMaterialize { .. } => {
                        // The materialize half owns the relaunch offer: it arms
                        // `set_pending_relaunch` (host backend + remembered cmd
                        // only), so no Enter-to-relaunch promise here — except
                        // for an attached agent's exit with a captured
                        // command, which `keep_cmd` preserved precisely so
                        // that promise holds (no capture — e.g. the common
                        // open-and-watch flow, which never persisted — means
                        // the bare line only). Note: on a native-exec provider
                        // worktree the respawn relaunches the worktree's
                        // remembered AGENT (materialize's `db.worktree_agent`
                        // rule), not the forced plain shell the old inline
                        // path spawned — an agent crash loop stays bounded by
                        // the 3-crash give-up above.
                        let agent_exit = daemon_agent_exit.then(|| {
                            crate::handlers::crash::agent_exit_status(
                                exited_program.as_deref().unwrap_or(""),
                                exit_code,
                                relaunchable,
                            )
                        });
                        ctx.model.status = if oom_restart && let Some(note) = oom_status.as_ref() {
                            note.to_string()
                        } else if session_retained {
                            SESSION_UNREACHABLE.into()
                        } else if let Some(status) =
                            respawn_status(None, lost_to_outage, agent_exit, failed)
                        {
                            status
                        } else {
                            ctx.model.status.clone()
                        };
                        left_for_materialize = true;
                        if let Some(failure) = pending_connect_failure.take() {
                            queue_fast_connect_failure(
                                ctx.pending_connect_failures,
                                id,
                                &failure.worktree,
                                failure.report_done,
                            );
                        }
                        *ctx.need_relayout = true;
                    }
                }
            }
        } else if let Some(tab) = ctx.session.tab_mut(gi, ti) {
            // Split-pane exits do not use the provider materialize respawn
            // path for ordinary exits; OOM exits, dropped transports, and
            // unreachable sessions keep the leaf for materialize.
            if session_retained {
                crate::handlers::crash::prep_leaf_for_respawn(
                    tab,
                    id,
                    failed,
                    true,
                    true,
                    respawn_tail,
                );
                ctx.pending_connect_failures.remove(&id);
                match crate::handlers::crash::respawn_action(crashes, failed) {
                    crate::handlers::crash::RespawnAction::GiveUp => {
                        // An attach that is refused at once would retry in a
                        // hot loop. Stop it for this tab only: `center_dormant`
                        // would also cover the split's live panes.
                        let key = (ctx.session.worktrees[gi].name.clone(), ti);
                        ctx.materialize_failed.insert(key.clone());
                        ctx.prewarm_failed.insert(key);
                        if is_active_tab {
                            ctx.model.status =
                                crate::handlers::crash::keeps_crashing_status(&crash_tail);
                        }
                    }
                    crate::handlers::crash::RespawnAction::LeaveForMaterialize { .. } => {
                        left_for_materialize = is_active_tab;
                        if is_active_tab {
                            ctx.model.status = SESSION_UNREACHABLE.into();
                        }
                    }
                }
            } else if settle_split_exit(
                tab,
                id,
                exit_code,
                transport_loss,
                oom_restart,
                respawn_tail,
            ) {
                if let Some(failure) = pending_connect_failure.take() {
                    queue_fast_connect_failure(
                        ctx.pending_connect_failures,
                        id,
                        &failure.worktree,
                        failure.report_done,
                    );
                }
                // Same brake as the sole pane: a leaf that keeps dying at
                // startup stays in the layout but is not respawned again until
                // the user presses a key or clicks the center. The flag is not
                // per leaf: until then, the live sibling panes also ignore
                // middle-click paste and file drops.
                let give_up = !oom_restart
                    && crate::handlers::crash::respawn_action(crashes, failed)
                        == crate::handlers::crash::RespawnAction::GiveUp;
                // No exit code and no session to reattach: the host proved it
                // absent, and a replacement may still have started.
                if exit_code.is_none() && !transport_loss {
                    ctx.panes.held_leaves.insert(id);
                    ctx.pending_connect_failures.remove(&id);
                    if is_active_tab {
                        ctx.model.status =
                            "Session ended; no replacement confirmed. Close this pane.".into();
                    }
                } else if is_active_tab && give_up {
                    *ctx.center_dormant = true;
                    ctx.model.status = crate::handlers::crash::keeps_crashing_status(&crash_tail);
                    ctx.pending_connect_failures.remove(&id);
                } else if is_active_tab {
                    left_for_materialize = true;
                    ctx.model.status = match oom_status.as_ref() {
                        Some(note) if oom_restart => note.to_string(),
                        _ => "Pane lost its connection; reconnecting…".into(),
                    };
                }
            } else {
                ctx.pending_connect_failures.remove(&id);
                // An attached agent finishing inside a split still removes its
                // leaf (a fan-out tab must not accumulate one husk per finished
                // stage — design §D3's documented tradeoff) but is announced on
                // the active tab's status line, never a silent vanish. No
                // Enter/Esc hint: the leaf is gone — there is no respawned shell
                // for the overlay to intercept in.
                if daemon_agent_exit && is_active_tab && !lost_to_outage {
                    ctx.model.status = crate::handlers::crash::agent_exit_status(
                        exited_program.as_deref().unwrap_or(""),
                        exit_code,
                        false,
                    );
                }
                // Lost to an OOM kill again inside the cooldown: say why the
                // pane is not coming back.
                if is_active_tab && let Some(note) = oom_status.as_ref() {
                    ctx.model.status = note.to_string();
                }
            }
            *ctx.need_relayout = true;
        }
    }
    *ctx.dirty = true;
    left_for_materialize
}

/// The status for an exited pane whose shell is about to be respawned. `None`
/// keeps the current one: a pane lost to a daemon outage is already named by
/// the outage's status, and calling it crashed would hide the cause.
fn respawn_status(
    oom_note: Option<String>,
    lost_to_outage: bool,
    agent_exit: Option<String>,
    failed: bool,
) -> Option<String> {
    if oom_note.is_some() {
        return oom_note;
    }
    if lost_to_outage {
        return None;
    }
    agent_exit.or_else(|| {
        Some(if failed {
            "Pane crashed; restarting shell…".into()
        } else {
            "Pane exited; restarting shell…".into()
        })
    })
}

/// Settle the exit of a pane that shares its tab with others. Returns whether
/// its leaf stays in the layout, for the materialize pipeline to respawn or
/// reattach in place.
///
/// An OOM kill keeps the leaf (`mem_watch::carry_over` hands the agent's
/// continue command to the fresh shell). So does any exit without a code. A
/// lost transport may still have a running session, so its record stays; for
/// a session proven absent the record is dropped and the caller holds the leaf
/// out of materialize. A reported exit removes the leaf.
fn settle_split_exit(
    tab: &mut crate::session::Tab,
    id: u32,
    exit_code: Option<i32>,
    transport_loss: bool,
    oom_restart: bool,
    scrollback_tail: Option<String>,
) -> bool {
    if !oom_restart && exit_code.is_some() {
        tab.remove_pane_and_refocus(id);
        return false;
    }
    crate::handlers::crash::prep_leaf_for_respawn(
        tab,
        id,
        true,
        transport_loss,
        false,
        scrollback_tail,
    );
    true
}

/// A standalone terminal's last shell exited: tear the terminal down instead of
/// respawning. Mirrors `handlers::sidebar_actions::close_terminal` for the drain
/// context — a multi-tab terminal loses just the dead tab, and when its last tab
/// goes the whole group is removed and the sidebar rebuilt so it stops rendering.
///
/// `delete_registry` controls whether the durable `terminals` row is also
/// removed: `true` for a genuine interactive close (Ctrl-D on a live terminal),
/// `false` when the exit is teardown/shutdown or a non-interactive fast crash —
/// there the terminal must persist to the next launch, so the row stays and the
/// dead group is simply dropped from the live session (it re-materializes on
/// activation). Best-effort DB delete: the live session + model are the source
/// of truth here; the DB is a cache.
fn close_exited_terminal(ctx: &mut DrainCtx<'_>, gi: usize, ti: usize, delete_registry: bool) {
    // Bound before the detach: on the multi-tab path only tab `ti` is removed,
    // and the loop's `(group, tab index)` / `(group index, tab index)` keyed
    // state has to be re-keyed with it (see `handlers::tab_keys`). DrainCtx
    // carries all tab-scoped keys used by the exit and watchdog paths.
    let group_name = ctx.session.worktrees.get(gi).map(|g| g.name.clone());
    let closed_group = detach_exited_terminal(
        ctx.session,
        &mut ctx.model.sidebar_db_terminals,
        gi,
        ti,
        delete_registry,
        &mut crate::handlers::tab_keys::GroupIndexedState {
            respawn_crash_count: &mut *ctx.respawn_crash_count,
            shell_watchdog_fired: &mut *ctx.shell_watchdog_fired,
            shell_watchdog_extended: &mut *ctx.shell_watchdog_extended,
        },
    );
    if let Some(group) = &group_name {
        crate::lead::mcp::revoke_closed_tab_off_loop(
            ctx.current_config,
            group,
            if closed_group.is_some() { 0 } else { ti },
        );
    }
    if closed_group.is_none()
        && let Some(group) = group_name
    {
        crate::handlers::tab_keys::TabScopedState {
            loading_state: &mut *ctx.loading_state,
            loading_remote: &mut *ctx.loading_remote,
            loading_retired: &mut *ctx.loading_retired,
            materialize_inflight: &mut *ctx.materialize_inflight,
            materialize_failed: &mut *ctx.materialize_failed,
            prewarm_inflight: &mut *ctx.prewarm_inflight,
            prewarm_failed: &mut *ctx.prewarm_failed,
            halt_dismissed: &mut *ctx.halt_dismissed,
            creating_tabs: &mut *ctx.creating_tabs,
            respawn_crash_count: &mut *ctx.respawn_crash_count,
            shell_watchdog_fired: &mut *ctx.shell_watchdog_fired,
            shell_watchdog_extended: &mut *ctx.shell_watchdog_extended,
        }
        .on_named_tab_closed(&group, ti);
        ctx.panes.on_tab_closed(&group, ti);
    }
    if let Some((name, db_id)) = closed_group {
        // Keep-case leaves the registry row in the snapshot (above), so the
        // persisted terminal keeps rendering — now as an inactive, materializable
        // entry — after its dead group is dropped from the live session.
        ctx.model.status = if delete_registry {
            format!("Closed terminal \"{name}\"")
        } else {
            format!("Terminal \"{name}\" exited")
        };
        if let Some(id) = db_id
            && delete_registry
        {
            tokio::task::spawn_blocking(move || {
                use thegn_core::store::WorkspaceStore;
                // best-effort: cache-only; the group is already gone from the
                // live session + model above.
                if let Ok(db) = thegn_core::db::Db::open() {
                    let _ = db.del_terminal(id); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                }
            });
        }
    }
    crate::run::persist_session_layout(ctx.session, ctx.panes);
    crate::run::refresh_tab_model(ctx.model, ctx.session, ctx.sb);
    ctx.sb.focus_active_row(ctx.model);
    *ctx.need_relayout = true;
    *ctx.dirty = true;
}

/// Detach an exited terminal's dead tab from the live `session` + (optionally)
/// the sidebar's `db_terminals` registry snapshot, restoring focus to the
/// pre-exit active group when it survives. A multi-tab terminal loses only tab
/// `ti` and returns `None`; the last tab removes the whole group and returns
/// `Some((name, db_row_id))`. `remove_from_snapshot` drops the row from the
/// sidebar snapshot (the interactive-close path, which also deletes the DB row);
/// when `false` the row is left in place so the persisted terminal keeps
/// rendering after a non-interactive/teardown exit. Pure session/model
/// bookkeeping so the last-tab vs multi-tab split is unit-tested without a
/// `DrainCtx`.
fn detach_exited_terminal(
    session: &mut crate::session::Session,
    db_terminals: &mut Vec<thegn_core::models::TerminalRow>,
    gi: usize,
    ti: usize,
    remove_from_snapshot: bool,
    group_indexed_state: &mut crate::handlers::tab_keys::GroupIndexedState<'_>,
) -> Option<(String, Option<i64>)> {
    // Keep focus on whatever group the user was on (the terminal may have been a
    // background one); restore it by name after the remove shifts indices.
    let prior_active = session.active_group().map(|g| g.name.clone());

    let closed = if session.worktrees[gi].tabs.len() > 1 {
        // Other tabs are still alive — close just this one, keep the terminal.
        let g = &mut session.worktrees[gi];
        g.tabs.remove(ti);
        // `Vec::remove` shifts every later tab down one slot: keep the same
        // tab focused when the dead one sat before it, then clamp.
        if ti < g.active_tab {
            g.active_tab -= 1;
        }
        if g.active_tab >= g.tabs.len() {
            g.active_tab = g.tabs.len().saturating_sub(1);
        }
        group_indexed_state.on_tab_closed(gi, ti);
        g.renumber();
        None
    } else {
        // Last tab: drop the group. On an interactive close also remove the
        // registry row from the snapshot (optimistic, so the rebuild stops
        // listing it); otherwise leave it so the persisted terminal keeps
        // rendering as an inactive entry.
        let name = session.worktrees[gi].name.clone();
        let pos = db_terminals.iter().position(|t| t.name == name);
        let db_id = if remove_from_snapshot {
            pos.map(|i| db_terminals.remove(i).id)
        } else {
            pos.map(|i| db_terminals[i].id)
        };
        session.switch_to(gi);
        session.close_active_group();
        group_indexed_state.on_group_removed(gi);
        Some((name, db_id))
    };

    // Restore the pre-exit active group if it survived the index shift (a closed
    // active terminal won't be found — `close_active_group` already clamped).
    if let Some(name) = prior_active
        && let Some(idx) = session.worktrees.iter().position(|g| g.name == name)
    {
        session.switch_to(idx);
    }

    closed
}

fn supersede_clean_process_failure(
    db: &thegn_core::db::Db,
    exit_code: Option<i32>,
    worktree: &str,
    program: &str,
) -> anyhow::Result<()> {
    if exit_code == Some(0) {
        db.mark_notification_read_by_source("process_failed", program, worktree)?;
        if is_test_runner(program) {
            supersede_failures_after_success(db, "test_failed", worktree)?;
        }
    }
    Ok(())
}

/// A clean run of a test runner retires the worktree's earlier `test_failed`
/// rows. Matches the program basename only; the argv is not available here.
fn is_test_runner(program: &str) -> bool {
    let base = program.rsplit('/').next().unwrap_or(program);
    matches!(
        base,
        "nextest" | "cargo-nextest" | "pytest" | "jest" | "vitest" | "go-test" | "rspec"
    )
}

/// Mark a worktree's unread `kind` failure rows read once a later run of the
/// same kind succeeded, so the sidebar alert badge drops.
fn supersede_failures_after_success(
    db: &thegn_core::db::Db,
    kind: &str,
    worktree: &str,
) -> anyhow::Result<()> {
    db.mark_kind_read_for_worktree(kind, worktree)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emulator::{AlacrittyEmulator, PaneEmulator};
    use crate::session::{GroupKind, Session, WorktreeGroup};
    use thegn_core::db::Db;
    use thegn_core::issue::{AgentDispatchStatus, DispatchRunRef, NewDispatch};
    use thegn_core::store::NotificationStore;

    /// A pane whose reopen failed after a daemon outage exits like a crash. The
    /// outage's status must survive that; an OOM kill is a cause of its own.
    #[test]
    fn a_respawn_after_a_daemon_outage_keeps_the_outage_status() {
        let agent = || Some("agent exited".to_string());
        assert_eq!(respawn_status(None, true, agent(), true), None);
        assert_eq!(
            respawn_status(Some("oom".into()), true, None, true).as_deref(),
            Some("oom")
        );
        assert_eq!(respawn_status(None, false, agent(), true), agent());
        for (failed, expected) in [(true, "Pane crashed"), (false, "Pane exited")] {
            let status = respawn_status(None, false, None, failed).unwrap();
            assert!(status.starts_with(expected), "{status}");
        }
    }

    #[test]
    fn strip_and_corner_pin_respawn_failures_report_cause_and_stay_unregistered() {
        for location in [
            thegn_core::config::PinLocation::Strip,
            thegn_core::config::PinLocation::Corner,
        ] {
            let temp = tempfile::tempdir().unwrap();
            let pin = thegn_core::config::Pin {
                name: "watcher".into(),
                command: temp
                    .path()
                    .join("missing-pin-executable")
                    .to_string_lossy()
                    .into_owned(),
                args: vec!["positional-secret".into()],
                cwd: None,
                location,
                scope: thegn_core::config::PinScope::Global,
                workspace: None,
                start: thegn_core::config::PinStart::Lazy,
                restart: thegn_core::config::PinRestart::Always,
                singleton: true,
                env: Default::default(),
                label: None,
                ratio: None,
                corner: thegn_core::config::PinCorner::BottomRight,
                corner_width: None,
                corner_height: None,
            };
            let cfg = thegn_core::config::Config {
                pins: vec![pin.clone()],
                ..Default::default()
            };
            let (tx, _rx) = tokio_mpsc::channel(1);
            let mut panes = Panes::new(tx);
            let mut supervisor = crate::pins::PinSupervisor::new(true, 0.2);
            supervisor.attach(&pin, 1);
            assert_eq!(
                supervisor.on_exit(1, false),
                crate::pins::RestartDecision::Respawn
            );
            let mut status = String::new();

            assert_eq!(
                respawn_pin_after_exit(
                    &pin,
                    &mut panes,
                    &mut supervisor,
                    None,
                    Rect {
                        x: 0,
                        y: 0,
                        cols: 80,
                        rows: 24,
                    },
                    &mut status,
                ),
                None
            );

            assert!(status.contains("Pin 'watcher' failed to respawn"));
            assert!(
                status.contains("No such file or directory")
                    || status.contains("os error 2")
                    || status.contains("The system cannot find the file specified"),
                "status must retain the OS cause: {status}"
            );
            assert!(!status.contains("positional-secret"));
            assert_eq!(
                panes.table.len(),
                0,
                "failed respawn must not register a pane"
            );
            assert_eq!(supervisor.chips(&cfg, None)[0].glyph, '✖');
        }
    }

    #[test]
    fn queued_pre_fallback_output_stays_visible_without_counting_as_fresh_output() {
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel::<thegn_svc::provider::ExecControl>(8);
        let (pane_tx, _pane_rx) = tokio_mpsc::channel::<PaneEvent>(8);
        let mut panes = Panes::new(pane_tx);
        panes
            .table
            .insert(9, crate::pane::PtyPane::test_stream(ctrl_tx, 24, 80));
        let mut degraded_at = HashMap::from([(9, Instant::now())]);
        let mut backlog = PtyBacklog::default();
        backlog.push(9, b"old session output\n".to_vec());
        backlog.barrier(9);

        let result = drain_backlog_work(
            &mut backlog,
            1024,
            Duration::from_secs(1),
            Instant::now(),
            |id, bytes, fresh_generation| {
                let pane = panes.table.get_mut(&id).expect("fixture pane is live");
                feed_generation_output(pane, bytes, fresh_generation);
            },
            || false,
        );

        assert_eq!(result.fed_panes, [9]);
        assert!(
            panes.table[&9]
                .history_tail(1)
                .contains("old session output"),
            "pre-fallback bytes remain visible in history"
        );
        prune_output_degraded(&mut degraded_at, &panes);
        assert!(
            degraded_at.contains_key(&9),
            "queued old-session bytes do not count as output from the silent fresh session"
        );
    }

    #[test]
    fn prior_generation_output_does_not_retire_degraded_watchdog() {
        let (event_tx, _event_rx) = tokio_mpsc::channel(1);
        let (control_tx, _control_rx) = tokio_mpsc::channel(1);
        let mut panes = Panes::new(event_tx);
        let pane = crate::pane::PtyPane::test_stream(control_tx, 24, 80);
        pane.set_loop_fed(true);
        panes.table.insert(9, pane);
        let mut backlog = PtyBacklog::default();
        backlog.push(9, b"old-session-fragment".to_vec());
        // The receive loop handles SessionFallback after this fragment was
        // queued, advancing the generation before the parse pass.
        backlog.barrier(9);
        let mut degraded_at = HashMap::from([(9, Instant::now())]);

        drain_backlog_work(
            &mut backlog,
            1024,
            Duration::from_secs(1),
            Instant::now(),
            |id, bytes, admitted| {
                let pane = panes.table.get_mut(&id).unwrap();
                pane.feed_generation(bytes, admitted);
            },
            || false,
        );
        prune_output_degraded(&mut degraded_at, &panes);

        assert!(
            panes.table[&9].output_stamps().0.is_none(),
            "old-generation bytes do not stamp the fresh shell as active"
        );
        assert!(
            degraded_at.contains_key(&9),
            "the silent replacement remains eligible for watchdog expiry"
        );
    }

    #[test]
    fn hidden_pane_output_does_not_schedule_render_damage() {
        let tree = crate::center::CenterTree::Stack {
            panes: vec![1, 2],
            active: 1,
        };
        let visible: HashSet<u32> = tree
            .layout(crate::compositor::Rect::full(80, 24))
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let mut dirty_panes = HashSet::new();

        mark_visible_pane_damage(&visible, &mut dirty_panes, 1);
        assert!(
            dirty_panes.is_empty(),
            "hidden output must not damage the frame"
        );

        mark_visible_pane_damage(&visible, &mut dirty_panes, 2);
        assert_eq!(dirty_panes, HashSet::from([2]));
    }

    #[test]
    fn pane_output_drain_requires_clipboard_write_consent() {
        let output = b"\x1b]52;c;U0VDUkVU\x07";
        let mut clipboard = crate::queries::clipboard::Clipboard::default();
        let denied = thegn_core::config::ClipboardConfig::default();
        feed_pane_clipboard_output(&mut clipboard, output, &denied);
        assert!(!clipboard.has_pending(), "default config is not consent");

        let consented = thegn_core::config::ClipboardConfig {
            allow_pane_writes: true,
            ..Default::default()
        };
        feed_pane_clipboard_output(&mut clipboard, output, &consented);
        assert!(
            clipboard.has_pending(),
            "explicit opt-in admits a valid set"
        );
    }

    #[test]
    fn clean_rerun_supersedes_failure() {
        let db = Db::open_memory().unwrap();
        db.put_notification("process_failed", "make", "failed", "/wt/a")
            .unwrap();

        supersede_clean_process_failure(&db, Some(0), "/wt/a", "make").unwrap();

        assert!(db.get_unread_notifications().unwrap().is_empty());
    }

    #[test]
    fn clean_test_run_supersedes_only_that_worktrees_test_failures() {
        let db = Db::open_memory().unwrap();
        db.put_notification("test_failed", "t", "3 failed", "/wt/a")
            .unwrap();
        db.put_notification("test_failed", "t", "3 failed", "/wt/b")
            .unwrap();
        db.put_notification("agent_failed", "x", "died", "/wt/a")
            .unwrap();

        supersede_clean_process_failure(&db, Some(1), "/wt/a", "pytest").unwrap();
        assert_eq!(db.get_unread_notifications().unwrap().len(), 3);
        supersede_clean_process_failure(&db, Some(0), "/wt/a", "make").unwrap();
        assert_eq!(db.get_unread_notifications().unwrap().len(), 3);
        supersede_clean_process_failure(&db, Some(0), "/wt/a", "/usr/bin/pytest").unwrap();

        let unread = db.get_unread_notifications().unwrap();
        assert_eq!(unread.len(), 2);
        assert!(unread.iter().any(|n| n.worktree_path == "/wt/b"));
        assert!(unread.iter().any(|n| n.kind.as_str() == "agent_failed"));
    }

    #[test]
    fn clean_agent_run_supersedes_agent_failures() {
        let db = Db::open_memory().unwrap();
        db.put_notification("agent_failed", "x", "died", "/wt/a")
            .unwrap();
        db.put_notification("agent_failed", "x", "died", "/wt/b")
            .unwrap();

        supersede_failures_after_success(&db, "agent_failed", "/wt/a").unwrap();

        let unread = db.get_unread_notifications().unwrap();
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].worktree_path, "/wt/b");
    }

    #[test]
    fn report_pane_connect_failure_opens_the_database_once() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let cfg = thegn_core::config::Config::default();
        let before = thegn_core::db_open_stats::total_opens();
        report_pane_connect_failure(&cfg, "/fixture/wt", false);
        assert_eq!(thegn_core::db_open_stats::total_opens() - before, 1);
    }

    #[tokio::test]
    async fn scheduled_failure_report_completes_off_loop_and_preserves_newer_recovery() {
        use thegn_core::store::WorkspaceStore;

        let state =
            thegn_core::testenv::IsolatedState::with_env(&[("TG_TEST_THE_2001_TOKEN", "present")]);
        let cfg: thegn_core::config::Config = toml::from_str(
            "[sandbox]\nprofile = \"standard\"\nnetwork = \"nat\"\n\
             [env.m0c]\nplacement = \"provider\"\n\
             [env.m0c.provider]\nprovider = \"hetzner\"\n\
             api_key_env = \"TG_TEST_THE_2001_TOKEN\"\n",
        )
        .expect("parse test provider config");
        let worktree = state.root().join("worktree").to_string_lossy().into_owned();
        let db = thegn_core::db::Db::open().expect("open isolated database");
        db.put_worktree(
            "app/the-2001",
            "/fixture/repo",
            &worktree,
            "tg/the-2001",
            None,
            None,
        )
        .expect("record test worktree");
        db.set_worktree_env(&worktree, "m0c")
            .expect("select provider env");

        let observed_at = Instant::now();
        let exit_thread = std::thread::current().id();
        let report_done = schedule_pane_connect_failure(cfg, worktree, false, observed_at);
        let report_thread = report_done
            .recv()
            .expect("blocking worker reports before releasing the respawn");
        assert_ne!(report_thread, exit_thread);
        assert!(!crate::agent::native_exec_healthy("hetzner"));

        crate::agent::native_exec_report_at("hetzner", true, observed_at + Duration::from_secs(1));
        crate::agent::native_exec_report_at("hetzner", false, observed_at);
        assert!(crate::agent::native_exec_healthy("hetzner"));
    }

    #[test]
    fn fast_failure_handoff_is_keyed_by_its_leaf() {
        let mut pending = HashMap::new();

        for leaf_id in 1..=8 {
            let (_report_tx, report_rx) = std::sync::mpsc::channel();
            queue_fast_connect_failure(&mut pending, leaf_id, "/fixture/worktree", report_rx);
        }

        assert_eq!(pending.len(), 8);
        assert!(pending.contains_key(&1));
    }

    fn running_dispatch(db: &Db) -> (i64, DispatchRunRef) {
        let id = db
            .put_agent_dispatch(NewDispatch::new("linear:THE-242", "/wt/242", "claude"))
            .expect("insert dispatch");
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .expect("start dispatch");
        let run = db
            .dispatch_run_ref(id)
            .expect("read run")
            .expect("dispatch run exists");
        (id, run)
    }

    #[test]
    fn automatic_exit_status_preserves_a_concurrent_abandonment() {
        let db = Db::open_memory().expect("memory db");
        let (id, run) = running_dispatch(&db);
        db.set_dispatch_status_checked(
            id,
            AgentDispatchStatus::Running,
            AgentDispatchStatus::Abandoned,
            None,
        )
        .expect("concurrent abandonment");

        assert!(
            !apply_auto_exit_status(
                &db,
                &run,
                AgentDispatchStatus::Running,
                AgentDispatchStatus::Failed,
            )
            .expect("fenced status update")
        );
        assert_eq!(
            db.get_dispatch(id).expect("read dispatch").unwrap().status,
            AgentDispatchStatus::Abandoned
        );
    }

    #[test]
    fn automatic_exit_status_does_not_write_through_a_relaunch() {
        let db = Db::open_memory().expect("memory db");
        let (id, old_run) = running_dispatch(&db);
        assert!(
            db.bind_dispatch_session(id, "new-session")
                .expect("bind relaunched session")
        );

        assert!(
            !apply_auto_exit_status(
                &db,
                &old_run,
                AgentDispatchStatus::Running,
                AgentDispatchStatus::Done,
            )
            .expect("fenced status update")
        );
        let row = db.get_dispatch(id).expect("read dispatch").unwrap();
        assert_eq!(row.status, AgentDispatchStatus::Running);
        assert_eq!(row.session_id.as_deref(), Some("new-session"));
    }

    #[test]
    fn automatic_exit_status_updates_an_unchanged_run() {
        let db = Db::open_memory().expect("memory db");
        let (id, run) = running_dispatch(&db);

        assert!(
            apply_auto_exit_status(
                &db,
                &run,
                AgentDispatchStatus::Running,
                AgentDispatchStatus::Done,
            )
            .expect("fenced status update")
        );
        assert_eq!(
            db.get_dispatch(id).expect("read dispatch").unwrap().status,
            AgentDispatchStatus::Done
        );
    }

    fn term_row(id: i64, name: &str) -> thegn_core::models::TerminalRow {
        thegn_core::models::TerminalRow {
            id,
            name: name.to_string(),
            kind: "local".into(),
            connection_string: String::new(),
            folder_id: None,
            created_at: 0,
            last_active: 0,
            position: 0,
            sandbox_backend: String::new(),
            observed_backend: String::new(),
            env_name: String::new(),
        }
    }

    #[test]
    fn detach_exited_terminal_last_tab_removes_group_and_returns_db_id() {
        // A single-tab terminal whose sole shell died: the whole group leaves the
        // session, its registry snapshot row is dropped, and its DB id comes back
        // for deletion — so the sidebar (built from that snapshot) stops showing it.
        let mut session = Session::default();
        session.add_group(WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app"));
        session.add_group(WorktreeGroup::terminal("local")); // gi 1, single "main" tab
        session.switch_to(1);
        let mut db_terminals = vec![term_row(7, "local")];

        let mut crash_count = std::collections::HashMap::from([((1, 0), 8), ((1, 1), 3)]);
        let mut watchdog_fired = std::collections::HashSet::from([(1, 0), (1, 1)]);
        let mut watchdog_extended = watchdog_fired.clone();
        let closed = detach_exited_terminal(
            &mut session,
            &mut db_terminals,
            1,
            0,
            true,
            &mut crate::handlers::tab_keys::GroupIndexedState {
                respawn_crash_count: &mut crash_count,
                shell_watchdog_fired: &mut watchdog_fired,
                shell_watchdog_extended: &mut watchdog_extended,
            },
        );

        assert_eq!(closed, Some(("local".to_string(), Some(7))));
        assert!(session.worktrees.iter().all(|g| g.name != "local"));
        assert_eq!(session.worktrees.len(), 1, "only the home worktree remains");
        assert!(db_terminals.is_empty(), "registry snapshot row removed");
        assert!(crash_count.is_empty());
        assert!(watchdog_fired.is_empty());
        assert!(watchdog_extended.is_empty());
    }

    #[test]
    fn detach_exited_terminal_keep_case_drops_group_but_retains_registry_row() {
        // Non-interactive / teardown exit (`remove_from_snapshot = false`): the
        // dead group leaves the live session, but the registry snapshot row stays
        // so the persisted terminal keeps rendering (as an inactive, re-openable
        // entry) and its DB row is NOT deleted on the next launch.
        let mut session = Session::default();
        session.add_group(WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app"));
        session.add_group(WorktreeGroup::terminal("local")); // gi 1
        session.switch_to(1);
        let mut db_terminals = vec![term_row(7, "local")];

        let mut crash_count = std::collections::HashMap::new();
        let mut watchdog_fired = std::collections::HashSet::new();
        let mut watchdog_extended = std::collections::HashSet::new();
        let closed = detach_exited_terminal(
            &mut session,
            &mut db_terminals,
            1,
            0,
            false,
            &mut crate::handlers::tab_keys::GroupIndexedState {
                respawn_crash_count: &mut crash_count,
                shell_watchdog_fired: &mut watchdog_fired,
                shell_watchdog_extended: &mut watchdog_extended,
            },
        );

        // Still reports the closed terminal (for status), but keeps the snapshot.
        assert_eq!(closed, Some(("local".to_string(), Some(7))));
        assert!(
            session.worktrees.iter().all(|g| g.name != "local"),
            "dead group dropped from the live session"
        );
        assert_eq!(db_terminals.len(), 1, "registry snapshot row retained");
        assert_eq!(db_terminals[0].id, 7);
    }

    #[test]
    fn detach_exited_terminal_multi_tab_closes_only_the_dead_tab() {
        // A terminal with a second tab keeps living when one tab's shell exits:
        // just that tab goes, the group and its DB row stay.
        let mut session = Session::default();
        session.add_group(WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app"));
        let mut term = WorktreeGroup::terminal("local");
        term.add_tab(); // now 2 tabs
        session.add_group(term); // gi 1
        session.switch_to(1);
        let mut db_terminals = vec![term_row(7, "local")];
        let mut crash_count = std::collections::HashMap::from([((1, 0), 8), ((1, 1), 3)]);
        let mut watchdog_fired = std::collections::HashSet::from([(1, 0), (1, 1)]);
        let mut watchdog_extended = watchdog_fired.clone();

        let closed = detach_exited_terminal(
            &mut session,
            &mut db_terminals,
            1,
            0,
            true,
            &mut crate::handlers::tab_keys::GroupIndexedState {
                respawn_crash_count: &mut crash_count,
                shell_watchdog_fired: &mut watchdog_fired,
                shell_watchdog_extended: &mut watchdog_extended,
            },
        );

        assert_eq!(closed, None, "the terminal survives, so nothing to delete");
        let g = session
            .worktrees
            .iter()
            .find(|g| g.name == "local")
            .expect("terminal still present");
        assert_eq!(g.tabs.len(), 1, "only the dead tab was closed");
        assert_eq!(db_terminals.len(), 1, "DB registry row untouched");
        assert_eq!(crash_count, std::collections::HashMap::from([((1, 0), 3)]));
        assert_eq!(watchdog_fired, std::collections::HashSet::from([(1, 0)]));
        assert_eq!(watchdog_extended, std::collections::HashSet::from([(1, 0)]));
    }

    #[test]
    fn detach_exited_terminal_keeps_focus_on_the_active_tab_when_an_earlier_tab_dies() {
        // Tabs [main, 2, 3] with "2" focused. The background "main" tab's
        // shell dies: the focused tab must stay focused (its index shifts
        // down with the removal) and the ordinal chips renumber like an
        // interactive close does.
        let mut session = Session::default();
        session.add_group(WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app"));
        let mut term = WorktreeGroup::terminal("local");
        term.add_tab();
        term.add_tab();
        for (ti, tab) in term.tabs.iter_mut().enumerate() {
            let id = 10 + ti as u32;
            tab.center = crate::center::CenterTree::Leaf(id);
            tab.focused_pane = id;
        }
        term.active_tab = 1;
        session.add_group(term); // gi 1
        session.switch_to(1);
        let mut db_terminals = vec![term_row(7, "local")];

        let closed = detach_exited_terminal(
            &mut session,
            &mut db_terminals,
            1,
            0,
            true,
            &mut crate::handlers::tab_keys::GroupIndexedState {
                respawn_crash_count: &mut Default::default(),
                shell_watchdog_fired: &mut Default::default(),
                shell_watchdog_extended: &mut Default::default(),
            },
        );

        assert_eq!(closed, None);
        let g = session.active_group().expect("terminal still active");
        assert_eq!(g.name, "local");
        assert_eq!(g.tabs.len(), 2);
        assert_eq!(
            g.tabs[g.active_tab].focused_pane, 11,
            "the tab the user was on stays focused"
        );
        let titles: Vec<&str> = g.tabs.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(
            titles,
            ["1", "2"],
            "ordinal chips renumber after the removal"
        );
    }

    #[test]
    fn detach_exited_terminal_keeps_focus_on_the_prior_active_group() {
        // A background terminal's shell dies while the user is on the home
        // worktree: focus must stay on home, not jump to whatever slid into the
        // removed slot.
        let mut session = Session::default();
        session.add_group(WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app"));
        session.add_group(WorktreeGroup::terminal("local")); // gi 1 (background)
        session.switch_to(0);
        let mut db_terminals = vec![term_row(7, "local")];
        let mut crash_count = std::collections::HashMap::new();
        let mut watchdog_fired = std::collections::HashSet::new();
        let mut watchdog_extended = std::collections::HashSet::new();

        detach_exited_terminal(
            &mut session,
            &mut db_terminals,
            1,
            0,
            true,
            &mut crate::handlers::tab_keys::GroupIndexedState {
                respawn_crash_count: &mut crash_count,
                shell_watchdog_fired: &mut watchdog_fired,
                shell_watchdog_extended: &mut watchdog_extended,
            },
        );

        assert_eq!(
            session.active_group().map(|g| g.name.as_str()),
            Some("app/home"),
            "focus restored to the pre-exit active group"
        );
    }

    #[test]
    fn daemon_agent_exit_classifies_attached_agent_panes() {
        // Daemon-backed + non-routine program (an attached agent): the new
        // keep-cmd + honest-status path.
        // A non-routine program NOT behind the daemon (plain PTY pane) is not
        // an agent session exit either. A runtime wrapper (bwrap/ssh/…) is —
        // it's what a sandboxed/remote pane's spawn argv NAMES, and its exits
        // are ordinary shell exits.
        assert!(is_daemon_agent_exit(true, "claude"));
        // Interactive shells — and unnamed panes — keep today's behavior.
        assert!(!is_daemon_agent_exit(true, "bash"));
        assert!(!is_daemon_agent_exit(true, "zsh"));
        assert!(!is_daemon_agent_exit(true, ""));
        // A non-routine program NOT behind the daemon (plain PTY pane) is not
        // an agent session exit either.
        assert!(!is_daemon_agent_exit(false, "claude"));
        // Sandbox/remote transports: the argv label is the wrapper, not an
        // agent — misclassifying these would turn every shell exit on a
        // sandboxed or remote worktree into a fake "agent bwrap exited" line.
        assert!(!is_daemon_agent_exit(true, "bwrap"));
        assert!(!is_daemon_agent_exit(true, "ssh"));
        assert!(!is_daemon_agent_exit(true, "systemd-run"));
    }

    #[test]
    fn pane_exit_cannot_auto_complete_a_pipeline_row() {
        use thegn_core::issue::AgentDispatchStatus;

        assert_eq!(
            automatic_dispatch_exit_status(false, true),
            None,
            "a successful pipeline exit still needs supervisor verification"
        );
        assert_eq!(
            automatic_dispatch_exit_status(false, false),
            Some(AgentDispatchStatus::Done)
        );
        assert_eq!(
            automatic_dispatch_exit_status(true, true),
            None,
            "a non-zero exit is not a verdict either: roster row 442 was auto-failed \
             on a spurious exit 127 with its artifact and report both present, which \
             drew a redundant resume (444). The exit is still stamped by the caller; \
             `pipeline_reap` decides from the handoff."
        );
        assert_eq!(
            automatic_dispatch_exit_status(true, false),
            Some(AgentDispatchStatus::Failed),
            "a plain (non-pipeline) dispatch keeps the legacy automatic stamp"
        );
    }

    #[test]
    fn backlog_take_fills_the_slice_exactly_and_carries_the_rest() {
        let mut b = PtyBacklog::default();
        b.push(1, vec![0u8; 8 * 1024]);
        b.push(1, vec![1u8; 8 * 1024]);
        b.push(1, vec![2u8; 8 * 1024]);
        assert_eq!(b.total, 24 * 1024);
        // A 12KB slice takes the first chunk whole plus half the second (the
        // remainder returns to the queue front, order preserved).
        let s = b.take_slice(1, 12 * 1024);
        assert_eq!(s.len(), 12 * 1024);
        assert_eq!((s[0], s[11 * 1024]), (0u8, 1u8));
        assert_eq!(b.total, 12 * 1024);
        // The remainder coalesces and carries over FIFO, byte-exact.
        let s2 = b.take_slice(1, usize::MAX);
        assert_eq!(s2.len(), 12 * 1024);
        assert_eq!((s2[0], s2[s2.len() - 1]), (1u8, 2u8), "FIFO order");
        assert!(b.is_empty());
    }

    #[test]
    fn backlog_slice_reuses_the_coalescing_buffer_capacity() {
        let mut b = PtyBacklog::default();
        let mut scratch = Vec::new();
        b.push(1, b"first ".to_vec());
        b.push(1, b"chunk".to_vec());
        let generation = b.take_tagged_slice_into(1, usize::MAX, &mut scratch);
        assert_eq!(generation, 0);
        assert_eq!(scratch, b"first chunk");
        let capacity = scratch.capacity();
        let storage = scratch.as_ptr();

        b.push(1, b"next ".to_vec());
        b.push(1, b"chunk".to_vec());
        let generation = b.take_tagged_slice_into(1, usize::MAX, &mut scratch);
        assert_eq!(generation, 0);
        assert_eq!(scratch, b"next chunk");
        assert_eq!(
            scratch.capacity(),
            capacity,
            "the next slice reuses storage"
        );
        assert_eq!(
            scratch.as_ptr(),
            storage,
            "the coalescing allocation is reused"
        );
    }

    #[test]
    fn backlog_drain_preserves_later_single_chunk_storage() {
        let mut backlog = PtyBacklog::default();
        let first = vec![1u8; 1024];
        let second = vec![2u8; 8 * 1024];
        let second_ptr = second.as_ptr();
        backlog.push(1, first);
        backlog.push(2, second);
        let mut seen = Vec::new();

        let pass = drain_backlog_work(
            &mut backlog,
            16 * 1024,
            Duration::from_secs(1),
            Instant::now(),
            |id, bytes, _| seen.push((id, bytes.as_ptr(), bytes.len())),
            || false,
        );

        assert_eq!(pass.fed_panes, vec![1, 2]);
        assert_eq!(seen[0].0, 1);
        assert_eq!(seen[1], (2, second_ptr, 8 * 1024));
    }

    #[test]
    fn backlog_splits_an_oversized_chunk_at_the_cap() {
        let mut b = PtyBacklog::default();
        b.push(7, vec![0u8; 64 * 1024]);
        // The slice cap bounds one feed even when a single chunk exceeds it —
        // that's what gives the drain deadline its granularity.
        let s = b.take_slice(7, 8 * 1024);
        assert_eq!(s.len(), 8 * 1024);
        assert_eq!(b.total, 56 * 1024);
        let s2 = b.take_slice(7, usize::MAX);
        assert_eq!(s2.len(), 56 * 1024);
        assert!(b.is_empty());
    }

    #[test]
    fn backlog_round_robin_rotates_across_panes() {
        let mut b = PtyBacklog::default();
        b.push(1, vec![0u8; 1024]);
        b.push(2, vec![0u8; 1024]);
        b.push(1, vec![0u8; 1024]);
        let first = b.next_pane().unwrap();
        // best-effort: test: the slice's effect is the point; the asserts below check it
        let _ = b.take_slice(first, 512); // takes one whole chunk
        let second = b.next_pane().unwrap();
        assert_ne!(first, second, "the second slice goes to the other pane");
    }

    #[test]
    fn backlog_drain_pane_returns_everything_for_exit() {
        let mut b = PtyBacklog::default();
        b.push(3, vec![0u8; 100]);
        b.push(3, vec![1u8; 100]);
        b.push(4, vec![2u8; 100]);
        let tail = b.drain_pane(3);
        assert_eq!(tail.len(), 200);
        assert_eq!(b.total, 100, "other panes' backlog is untouched");
        assert!(b.drain_pane(3).is_empty());
    }

    #[test]
    fn production_backlog_seam_bounds_a_multimeg_exit_tail_and_retires_once() {
        let mut backlog = PtyBacklog::default();
        let bytes = (0..2 * 1024 * 1024)
            .map(|n| b'a' + (n % 26) as u8)
            .collect::<Vec<_>>();
        backlog.push(7, bytes.clone());
        backlog.pending_exit(7, Some(23));
        backlog.pending_exit(7, Some(99));
        assert_eq!(backlog.pending_exits.get(&7), Some(&Some(23)));

        let mut parsed = Vec::new();
        let first = drain_backlog_work(
            &mut backlog,
            128 * 1024,
            Duration::from_secs(5),
            Instant::now(),
            |_, slice, _| parsed.extend_from_slice(slice),
            || false,
        );
        assert!(parsed.len() <= 128 * 1024);
        assert!(first.completed_exits.is_empty());
        assert!(backlog.pending_exits.contains_key(&7));

        let mut completed = first.completed_exits;
        while backlog.has_work() {
            let pass = drain_backlog_work(
                &mut backlog,
                128 * 1024,
                Duration::from_secs(5),
                Instant::now(),
                |_, slice, _| parsed.extend_from_slice(slice),
                || false,
            );
            completed.extend(pass.completed_exits);
        }
        assert_eq!(parsed, bytes, "exit tail remains FIFO and byte exact");
        assert_eq!(completed, vec![(7, Some(23))]);
        assert!(backlog.pending_exits.is_empty());

        assert!(backlog.is_empty());
    }

    #[test]
    fn production_backlog_seam_rejects_duplicate_exit_after_retirement() {
        let mut backlog = PtyBacklog::default();
        backlog.queue_exit_if_live(7, Some(23), true);
        backlog.queue_exit_if_live(7, Some(99), true);
        assert_eq!(backlog.pending_exits.get(&7), Some(&Some(23)));
        backlog.retire(7);
        backlog.queue_exit_if_live(7, Some(99), false);
        assert!(backlog.pending_exits.is_empty());
    }

    #[test]
    fn production_backlog_seam_preempts_a_pending_exit_and_keeps_it_queued() {
        let mut backlog = PtyBacklog::default();
        backlog.push(3, vec![b'x'; 64 * 1024]);
        backlog.pending_exit(3, Some(1));
        let mut polls = 0;
        let pass = drain_backlog_work(
            &mut backlog,
            128 * 1024,
            Duration::from_secs(5),
            Instant::now(),
            |_, _, _| {},
            || {
                polls += 1;
                true
            },
        );
        assert!(pass.preempted);
        assert_eq!(polls, 1);
        assert!(pass.completed_exits.is_empty());
        assert!(backlog.pending_exits.contains_key(&3));
        assert!(backlog.total > 0);
    }

    #[test]
    fn production_backlog_seam_keeps_pending_exit_when_deadline_is_already_spent() {
        let mut backlog = PtyBacklog::default();
        backlog.push(5, vec![b'x'; 32 * 1024]);
        backlog.pending_exit(5, Some(2));
        let mut parsed = Vec::new();
        let started = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .expect("test instant supports subtraction");
        let pass = drain_backlog_work(
            &mut backlog,
            128 * 1024,
            Duration::from_millis(1),
            started,
            |_, slice, _| parsed.extend_from_slice(slice),
            || false,
        );
        assert!(
            parsed.is_empty(),
            "an expired shared deadline feeds nothing"
        );
        assert!(pass.completed_exits.is_empty());
        assert!(backlog.pending_exits.contains_key(&5));
        assert_eq!(backlog.total, 32 * 1024);
    }

    #[test]
    fn production_backlog_seam_interleaves_quiet_pane_with_exit_flood() {
        let mut backlog = PtyBacklog::default();
        backlog.push(1, vec![b'f'; 2 * 1024 * 1024]);
        backlog.pending_exit(1, Some(0));
        backlog.push(2, b"quiet pane\n".to_vec());
        let mut order = Vec::new();
        let pass = drain_backlog_work(
            &mut backlog,
            128 * 1024,
            Duration::from_secs(5),
            Instant::now(),
            |id, slice, _| order.push((id, slice.to_vec())),
            || false,
        );
        assert!(pass.completed_exits.is_empty());
        assert!(order.iter().any(|(id, _)| *id == 2));
        assert!(
            order
                .iter()
                .any(|(id, bytes)| *id == 1 && bytes.len() <= 16 * 1024)
        );
        assert!(backlog.pending_exits.contains_key(&1));
    }

    #[test]
    fn production_backlog_seam_preserves_split_utf8_and_feed_order() {
        let mut backlog = PtyBacklog::default();
        let mut bytes = b"\x1b[2J\x1b[H".to_vec();
        bytes.extend(vec![b'a'; 16_375]);
        bytes.extend("🙂\n".as_bytes());
        bytes.extend(b"\x1b[1;1HX\n");
        // The emoji begins at byte 16,382, so MAX_SLICE splits its UTF-8
        // sequence across two production parser feeds.
        assert_eq!(bytes[16_382], 0xf0);
        backlog.push(4, bytes.clone());
        backlog.pending_exit(4, Some(0));
        let mut feed_chunks = Vec::new();
        let mut admitted = Vec::new();
        let mut emulator = AlacrittyEmulator::new(24, 80, 1000);
        let mut expected = AlacrittyEmulator::new(24, 80, 1000);
        expected.advance(&bytes);
        let pass = drain_backlog_work(
            &mut backlog,
            128 * 1024,
            Duration::from_secs(5),
            Instant::now(),
            |_, slice, admit| {
                emulator.advance(slice);
                feed_chunks.push(slice.to_vec());
                admitted.push(admit);
            },
            || false,
        );
        assert_eq!(pass.completed_exits, vec![(4, Some(0))]);
        assert!(!admitted.is_empty());
        assert!(admitted.into_iter().all(|admit| admit));
        assert!(feed_chunks.len() >= 2, "MAX_SLICE must split the tail");
        assert_eq!(feed_chunks[0].len(), 16 * 1024);
        assert_eq!(feed_chunks.into_iter().flatten().collect::<Vec<_>>(), bytes);
        for row in 0..24 {
            for col in 0..80 {
                assert_eq!(
                    emulator.cell(row, col),
                    expected.cell(row, col),
                    "split parser differs at ({row},{col})"
                );
            }
        }
    }

    #[test]
    fn generation_boundary_resets_clipboard_and_query_streams_together() {
        let mut backlog = PtyBacklog::default();
        let mut clipboard = crate::queries::clipboard::Clipboard::default();
        let mut query_parser = crate::queries::QueryParser::default();
        let colors = crate::queries::PaneColors {
            fg: (1, 2, 3),
            bg: (4, 5, 6),
        };
        clipboard.feed(b"\x1b]52;c;eA==\x07\x1b]52;c;", true);
        clipboard.submit(Err);
        assert!(
            query_parser
                .feed(b"\x1b[", (4, 9), (24, 80), colors)
                .is_empty()
        );
        backlog.push(1, b"eQ==\x07".to_vec()); // old suffix waiting before fallback
        backlog.barrier(1);
        reset_terminal_streams(&mut clipboard, &mut query_parser);
        assert!(
            query_parser
                .feed(b"5n", (4, 9), (24, 80), colors)
                .is_empty()
        );
        assert_eq!(
            query_parser.feed(b"\x1b[5n", (4, 9), (24, 80), colors),
            b"\x1b[0n"
        );
        clipboard.feed(b"eQ==\x07", true);
        let mut stale = Vec::new();
        clipboard.submit(|bytes| {
            stale = bytes;
            Ok(())
        });
        assert!(stale.is_empty(), "OSC 52 suffix cannot cross the boundary");
        backlog.push(1, b"\x1b]52;c;eg==\x07".to_vec());
        let (old, first) = backlog.take_tagged_slice(1, usize::MAX);
        let (new, second) = backlog.take_tagged_slice(1, usize::MAX);
        assert_eq!(first, b"eQ==\x07");
        assert_eq!(old, 0);
        assert_eq!(new, 1);
        let current = backlog.generations[&1];
        if old == current {
            clipboard.feed(&first, true);
        }
        if new == current {
            clipboard.feed(&second, true);
        }
        let mut admitted = Vec::new();
        clipboard.submit(|bytes| {
            admitted = bytes;
            Ok(())
        });
        assert_eq!(admitted, b"\x1b]52;c;eg==\x07");
        assert!(backlog.is_empty());
    }

    #[test]
    fn drain_fairness_slice_keeps_a_split_query_and_answers_once() {
        let mut backlog = PtyBacklog::default();
        let mut bytes = vec![b'x'; 16 * 1024 - 1];
        bytes.extend_from_slice(b"\x1b[5n");
        backlog.push(7, bytes);
        let mut parser = crate::queries::QueryParser::default();
        let mut replies = Vec::new();
        let pass = drain_backlog_work(
            &mut backlog,
            64 * 1024,
            Duration::from_secs(5),
            Instant::now(),
            |_, slice, current| {
                if current {
                    replies.extend(parser.feed(
                        slice,
                        (4, 9),
                        (24, 80),
                        crate::queries::PaneColors {
                            fg: (1, 2, 3),
                            bg: (4, 5, 6),
                        },
                    ));
                }
            },
            || false,
        );
        assert!(pass.fed_panes.contains(&7));
        assert_eq!(replies, b"\x1b[0n");
    }

    #[test]
    fn every_query_survives_every_drain_fairness_boundary_once() {
        const QUERIES: &[&[u8]] = &[
            b"\x1b[c",
            b"\x1b[0c",
            b"\x1b[>c",
            b"\x1b[>0c",
            b"\x1b[5n",
            b"\x1b[6n",
            b"\x1b[?u",
            b"\x1b[>q",
            b"\x1b[>0q",
            b"\x1b[18t",
            b"\x1b[14t",
            b"\x1b]10;?\x07",
            b"\x1b]11;?\x07",
            b"\x1b]10;?\x1b\\",
            b"\x1b]11;?\x1b\\",
            b"\x1b_Gi=31,s=1,a=q\x1b\\",
            b"\x1b_Ga=q\x1b\\",
        ];
        let colors = crate::queries::PaneColors {
            fg: (237, 240, 248),
            bg: (11, 14, 22),
        };

        for query in QUERIES {
            let mut expected_parser = crate::queries::QueryParser::default();
            let expected = expected_parser.feed(query, (4, 9), (24, 80), colors);
            assert!(!expected.is_empty(), "fixture has no reply: {query:?}");
            for split in 1..query.len() {
                let mut backlog = PtyBacklog::default();
                let mut bytes = vec![b'x'; crate::loop_policy::MAX_SLICE - split];
                bytes.extend_from_slice(query);
                backlog.push(7, bytes);
                let mut parser = crate::queries::QueryParser::default();
                let mut replies = Vec::new();
                let mut slices = Vec::new();
                let pass = drain_backlog_work(
                    &mut backlog,
                    128 * 1024,
                    Duration::from_secs(5),
                    Instant::now(),
                    |_, slice, current| {
                        assert!(current);
                        slices.push(slice.len());
                        replies.extend(parser.feed(slice, (4, 9), (24, 80), colors));
                    },
                    || false,
                );
                assert!(pass.fed_panes.contains(&7));
                assert_eq!(slices.first(), Some(&crate::loop_policy::MAX_SLICE));
                assert_eq!(replies, expected, "split {split} of {query:?}");
            }
        }
    }

    #[test]
    fn stale_generation_tail_cannot_complete_a_query_after_barrier() {
        let mut backlog = PtyBacklog::default();
        let mut parser = crate::queries::QueryParser::default();
        let colors = crate::queries::PaneColors {
            fg: (1, 2, 3),
            bg: (4, 5, 6),
        };
        assert!(parser.feed(b"\x1b[", (4, 9), (24, 80), colors).is_empty());
        backlog.push(7, b"5n".to_vec());
        backlog.barrier(7);
        parser.reset();
        backlog.push(7, b"5n\x1b[5n".to_vec());
        let mut replies = Vec::new();
        drain_backlog_work(
            &mut backlog,
            64 * 1024,
            Duration::from_secs(5),
            Instant::now(),
            |_, slice, current| {
                if current {
                    replies.extend(parser.feed(slice, (4, 9), (24, 80), colors));
                }
            },
            || false,
        );
        assert_eq!(replies, b"\x1b[0n");
    }

    #[test]
    fn backlog_clipboard_retry_order_is_unique_and_barriers_retire_old_work() {
        let mut backlog = PtyBacklog::default();
        for id in [3, 1, 2, 3, 2] {
            backlog.clipboard_pending(id);
        }
        assert_eq!(backlog.clipboard_ready, [3, 1, 2]);
        backlog.barrier(1);
        assert_eq!(backlog.clipboard_ready, [3, 2]);
        backlog.clipboard_pending(1);
        assert_eq!(backlog.clipboard_ready, [3, 2, 1]);
    }
    #[test]
    fn backlog_retry_stale_prefix_cannot_strand_a_later_valid_set() {
        let mut backlog = PtyBacklog::default();
        for id in 1..=100 {
            backlog.clipboard_pending(id);
        }
        let mut attempted = Vec::new();
        let wake = backlog.retry_clipboards(64, |id| {
            if id < 100 {
                None
            } else {
                attempted.push(id);
                Some(true)
            }
        });
        assert_eq!(attempted, [100]);
        assert_eq!(backlog.clipboard_ready, [100]);
        assert!(
            !wake,
            "a refused live set gets the writer's capacity/lock wake"
        );
    }

    #[test]
    fn backlog_retry_successful_budget_yields_wake_for_unvisited_work() {
        let mut backlog = PtyBacklog::default();
        for id in 1..=100 {
            backlog.clipboard_pending(id);
        }
        assert!(backlog.retry_clipboards(64, |_| Some(false)));
        assert_eq!(backlog.clipboard_ready.len(), 36);
        assert!(!backlog.retry_clipboards(64, |_| Some(false)));
        assert!(backlog.clipboard_ready.is_empty());
    }

    #[test]
    fn single_released_slot_serves_every_competing_pane_in_bounded_passes() {
        let mut backlog = PtyBacklog::default();
        for id in 1..=4 {
            backlog.clipboard_pending(id);
        }
        let mut admitted = Vec::new();
        for _ in 0..4 {
            let mut slot_taken = false;
            backlog.retry_clipboards(4, |id| {
                if slot_taken {
                    Some(true)
                } else {
                    slot_taken = true;
                    admitted.push(id);
                    Some(false)
                }
            });
            let accepted = *admitted.last().expect("one slot is released each pass");
            // Model a flooding pane that publishes another set after admission.
            backlog.clipboard_pending(accepted);
        }

        assert_eq!(admitted, [1, 2, 3, 4]);
    }

    #[test]
    fn flooding_pane_cannot_delay_another_panes_exit_barrier() {
        let mut backlog = PtyBacklog::default();
        backlog.push(1, vec![b'f'; 2 * 1024 * 1024]);
        backlog.clipboard_pending(1);
        backlog.push(2, b"short tail\n".to_vec());
        backlog.pending_exit(2, Some(0));
        let mut completed = Vec::new();

        for _ in 0..4 {
            let pass = drain_backlog_work(
                &mut backlog,
                128 * 1024,
                Duration::from_secs(5),
                Instant::now(),
                |_, _, _| {},
                || false,
            );
            completed.extend(pass.completed_exits);
            backlog.retry_clipboards(1, |_| Some(true));
            backlog.clipboard_pending(1);
            if completed.iter().any(|(id, _)| *id == 2) {
                break;
            }
        }

        assert_eq!(completed, [(2, Some(0))]);
        assert!(backlog.clipboard_ready.contains(&1));
    }

    #[test]
    fn seeded_hostile_clipboard_trace_stays_bounded_and_fair() {
        const PANES: u32 = 8;
        let mut backlog = PtyBacklog::default();
        let mut retired = HashSet::new();
        let mut seed = 0x6d2b_79f5_u32;

        for _ in 0..3000 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let id = seed % PANES + 1;
            match (seed >> 8) % 4 {
                0 => {
                    if !retired.contains(&id) {
                        backlog.clipboard_pending(id);
                    }
                }
                1 => backlog.barrier(id),
                2 => {
                    backlog.retire(id);
                    retired.insert(id);
                }
                _ => {
                    let budget = ((seed >> 16) as usize % 3) + 1;
                    let mut calls = 0;
                    backlog.retry_clipboards(budget, |pending_id| {
                        calls += 1;
                        if (seed.wrapping_add(pending_id) & 1) == 0 {
                            Some(false)
                        } else {
                            Some(true)
                        }
                    });
                    assert!(calls <= budget, "retry call exceeded its attempt budget");
                }
            }

            let unique = backlog
                .clipboard_ready
                .iter()
                .copied()
                .collect::<HashSet<_>>();
            assert_eq!(unique.len(), backlog.clipboard_ready.len());
            assert!(
                backlog
                    .clipboard_ready
                    .iter()
                    .all(|pending_id| !retired.contains(pending_id))
            );
        }

        let expected = backlog
            .clipboard_ready
            .iter()
            .copied()
            .collect::<HashSet<_>>();
        let mut admissions = Vec::new();
        for _ in 0..expected.len() {
            let mut slot_taken = false;
            let mut accepted = None;
            backlog.retry_clipboards(1, |id| {
                if slot_taken {
                    Some(true)
                } else {
                    slot_taken = true;
                    accepted = Some(id);
                    Some(false)
                }
            });
            let id = accepted.expect("one slot is released per fairness pass");
            admissions.push(id);
            backlog.clipboard_pending(id);
        }
        assert_eq!(admissions.iter().copied().collect::<HashSet<_>>(), expected);
        assert_eq!(admissions.len(), expected.len());
    }

    #[test]
    fn connect_failure_selection_skips_an_unreadable_selection() {
        assert!(
            connect_failure_selection("/wt", Err(anyhow::anyhow!("database is locked"))).is_none()
        );
    }

    #[test]
    fn connect_failure_selection_passes_a_read_through() {
        assert_eq!(
            connect_failure_selection("/wt", Ok(Some("m0".into()))),
            Some(Some("m0".into()))
        );
        assert_eq!(connect_failure_selection("/wt", Ok(None)), Some(None));
    }

    #[test]
    fn reset_terminal_streams_reports_a_discarded_pending_clipboard_set() {
        let mut clipboard = crate::queries::clipboard::Clipboard::default();
        let mut query_parser = crate::queries::QueryParser::default();
        clipboard.feed(b"\x1b]52;c;eA==\x07", true);
        clipboard.submit(Err);

        assert!(reset_terminal_streams(&mut clipboard, &mut query_parser));
        assert!(!reset_terminal_streams(&mut clipboard, &mut query_parser));

        clipboard.feed(b"\x1b]52;c;", true);
        assert!(!reset_terminal_streams(&mut clipboard, &mut query_parser));
    }

    #[test]
    fn discarded_clipboard_note_is_fixed_and_payload_free() {
        let mut model = FrameModel::default();
        let mut dirty = false;
        note_discarded_clipboard(&mut model, &mut dirty, false, false);
        assert!(model.status.is_empty());
        assert!(!dirty);

        note_discarded_clipboard(&mut model, &mut dirty, true, false);
        assert_eq!(model.status, PANE_CLIPBOARD_DISCARDED);
        assert!(dirty);
        assert!(!model.status.contains("eA=="));
        assert!(!model.status.chars().any(char::is_control));
    }

    #[test]
    fn discarded_clipboard_note_is_not_repeated_on_the_status_line() {
        // Two panes discard in one drain (or a second refusal lands while the
        // first notice is still shown): the notice appears once.
        let mut model = FrameModel {
            status: "Session restarted; press Enter to relaunch".into(),
            ..FrameModel::default()
        };
        let mut dirty = false;
        note_discarded_clipboard(&mut model, &mut dirty, true, true);
        note_discarded_clipboard(&mut model, &mut dirty, true, true);
        assert_eq!(model.status.matches(PANE_CLIPBOARD_DISCARDED).count(), 1);
        assert!(model.status.contains("press Enter to relaunch"));

        note_discarded_clipboard(&mut model, &mut dirty, true, false);
        assert_eq!(model.status, PANE_CLIPBOARD_DISCARDED);
        assert!(dirty);
    }

    #[test]
    fn fallback_status_keeps_relaunch_instruction_and_adds_clipboard_discard_notice() {
        let (pane_tx, _pane_rx) = tokio_mpsc::channel::<PaneEvent>(16);
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel::<thegn_svc::provider::ExecControl>(8);
        let mut panes = Panes::new(pane_tx);
        let mut pane = crate::pane::PtyPane::test_stream(ctrl_tx, 24, 80);
        pane.set_fallback_restore(None, Some("claude --continue".into()));
        panes.table.insert(9, pane);
        let mut model = FrameModel::default();
        let mut degraded_at = std::collections::HashMap::new();
        let visible = std::collections::HashSet::from([9]);
        let mut dirty_panes = std::collections::HashSet::new();
        let mut dirty = false;

        crate::handlers::daemon_lifecycle::apply_session_fallback(
            &mut degraded_at,
            &mut panes,
            &mut model,
            &visible,
            &mut dirty_panes,
            &mut dirty,
            9,
        );
        note_discarded_clipboard(&mut model, &mut dirty, true, true);

        assert!(model.status.contains("press Enter to relaunch"));
        assert!(
            model
                .status
                .contains("Copy from a pane was not sent to the terminal clipboard")
        );
        assert!(dirty);
    }

    #[test]
    fn split_pane_transport_loss_keeps_its_leaf_and_session_record() {
        use crate::center::{Branch, CenterTree, Dir};
        let split = || {
            let mut tab = crate::session::Tab::new("1");
            tab.center = CenterTree::Split {
                dir: Dir::Row,
                children: [1, 2]
                    .into_iter()
                    .map(|id| Branch {
                        weight: 1.0,
                        child: CenterTree::Leaf(id),
                    })
                    .collect(),
            };
            tab.focused_pane = 2;
            tab.pane_sessions.insert(
                2,
                crate::session::ProviderSession {
                    provider: "daemon".into(),
                    id: "remote".into(),
                    session: "agent-sid".into(),
                },
            );
            tab
        };

        let mut lost = split();
        assert!(settle_split_exit(&mut lost, 2, None, true, false, None));
        assert_eq!(lost.center.pane_ids(), vec![1, 2]);
        assert_eq!(lost.focused_pane, 2);
        assert_eq!(lost.pane_sessions[&2].session, "agent-sid");

        // A reported exit still closes the pane, unless it was an OOM kill;
        // that respawns in place but has no session left to reattach.
        let mut exited = split();
        let code = Some(0);
        assert!(!settle_split_exit(&mut exited, 2, code, false, false, None));
        assert_eq!(exited.center.pane_ids(), vec![1]);
        assert!(exited.pane_sessions.is_empty());
        let mut oom = split();
        assert!(settle_split_exit(&mut oom, 2, Some(137), false, true, None));
        assert_eq!(oom.center.pane_ids(), vec![1, 2]);
        assert!(oom.pane_sessions.is_empty());
        // A proven-absent session keeps the leaf but not the record.
        let mut absent = split();
        assert!(settle_split_exit(&mut absent, 2, None, false, false, None));
        assert_eq!(absent.center.pane_ids(), vec![1, 2]);
        assert!(absent.pane_sessions.is_empty());
    }

    #[test]
    fn exited_terminal_tab_rekeys_pending_spawn_trackers() {
        // Terminal "term" has tabs [0, 1, 2]; tab 1's shell exits. Tab 2's
        // pending spawn card must follow it to index 1, and tab 1's own
        // tracker retires with it.
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
        let mut panes = Panes::new(tx);
        let now = std::time::Instant::now();
        for (group, tab, reason) in [
            ("term", 0, "tab zero"),
            ("term", 1, "exiting tab"),
            ("term", 2, "surviving tab"),
            ("other", 2, "other group"),
        ] {
            let mut progress = crate::spawn_progress::SpawnProgress::kicked(now);
            progress.fail(reason, now);
            panes.spawn_pending.insert((group.into(), tab, 7), progress);
        }
        // The exit path re-keys loop state through `TabScopedState` and then
        // the pending spawn cards through `Panes::on_tab_closed`.
        panes.on_tab_closed("term", 1);

        let mut keys: Vec<_> = panes.spawn_pending.keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                ("other".to_string(), 2, 7),
                ("term".to_string(), 0, 7),
                ("term".to_string(), 1, 7),
            ]
        );
        let survivor = panes
            .spawn_pending
            .get(&("term".to_string(), 1, 7))
            .expect("renumbered tab tracker");
        assert!(format!("{survivor:?}").contains("surviving tab"));
        assert!(
            !panes
                .spawn_pending
                .values()
                .any(|progress| format!("{progress:?}").contains("exiting tab"))
        );
    }

    #[test]
    fn mixed_fallback_batch_keeps_one_discard_notice_with_the_last_fallback_status() {
        let (pane_tx, _pane_rx) = tokio_mpsc::channel::<PaneEvent>(16);
        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel::<thegn_svc::provider::ExecControl>(8);
        let mut panes = Panes::new(pane_tx);
        panes.table.insert(
            9,
            crate::pane::PtyPane::test_stream(ctrl_tx.clone(), 24, 80),
        );
        panes
            .table
            .insert(10, crate::pane::PtyPane::test_stream(ctrl_tx, 24, 80));
        let mut model = FrameModel::default();
        let mut degraded_at = std::collections::HashMap::new();
        let visible = std::collections::HashSet::from([9, 10]);
        let mut dirty_panes = std::collections::HashSet::new();
        let mut dirty = false;
        let discarded_flags = [(9, true), (10, false)];

        for &(id, _) in &discarded_flags {
            crate::handlers::daemon_lifecycle::apply_session_fallback(
                &mut degraded_at,
                &mut panes,
                &mut model,
                &visible,
                &mut dirty_panes,
                &mut dirty,
                id,
            );
        }
        let discarded_clipboard = discarded_flags.iter().any(|(_, discarded)| *discarded);
        note_discarded_clipboard_after_fallbacks(&mut model, &mut dirty, discarded_clipboard);

        assert!(model.status.contains("opened a fresh shell"));
        assert_eq!(model.status.matches(PANE_CLIPBOARD_DISCARDED).count(), 1);
    }
}

#[cfg(test)]
#[path = "pty_drain_flood_tests.rs"]
mod flood_tests;

/// The state database of a test that holds an `IsolatedState`.
#[cfg(test)]
fn isolated_test_db() -> thegn_core::db::Db {
    thegn_core::db::Db::open().expect("open isolated database")
}

#[cfg(test)]
#[path = "pty_drain_reattach_tests.rs"]
mod reattach_tests;
