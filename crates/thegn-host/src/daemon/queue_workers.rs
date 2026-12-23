//! The service's merge-queue workers (THE-3713): the queue driver, the fold
//! actor and the merged-worktree sweep, run by the daemon so they progress
//! with no client attached.
//!
//! Each worker is the same blocking body the terminal UI and the CLI run
//! (`merge_driver::drive_queue`, `integrate::fold_active_repo`,
//! `merge_sweep::sweep`), started on the blocking pool. Nothing here depends on
//! a subscriber: the queue rows the bodies write are the progress, settled
//! transitions are recorded in the notification inbox exactly as a CLI drain
//! records them, and each recorded row is announced on the daemon's event feed
//! best-effort (a feed with zero subscribers drops the frame and the worker
//! carries on).
//!
//! - **Single-flight.** The driver and the fold actor both move the target
//!   ref, so one repository runs at most one of them at a time; they share the
//!   slot `merge.drain` takes, so its capped child and a worker here never
//!   race for one ref. A sweep never touches the target ref and has its own
//!   per-repository slot.
//! - **Shutdown.** A worker carries the daemon's shutdown token as its
//!   cancellation probe (`fold_cancel`), and teardown waits a bounded time for
//!   running workers ([`wait_idle`]).
//! - **Sweep cadence.** [`sweep_due`] rides the daemon's existing maintenance
//!   tick and only selects registered local landed rows past their grace
//!   period. No timer of its own.
//!
//! The PR-queue driver is the fourth queue worker; it lives with the other
//! leased producers (`producers::queues`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use thegn_core::config::{Config, OnLanded};
use thegn_core::db::{Db, MergeQueueRow};
use thegn_core::merge_sweep::{CleanupHold, CleanupRetry, MergedEntry};
use thegn_core::notification::{NotificationKind, Priority};
use thegn_core::store::{NotificationStore, WorkspaceStore, WorktreeAuxStore};
use tokio_util::sync::CancellationToken;

use super::lead_caps::feed::{self, EventsTx};
use super::lead_caps::merge_drain;
use super::service::DaemonService;

/// One queue worker the service can run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    dead_code,
    reason = "Drive and Fold are started by the merge.integrate and owner merge.drain rows (inventory slice 10); the daemon itself starts only Sweep today"
)]
pub(crate) enum Job {
    /// The merge-queue driver: drain the repository's pending rows, with the
    /// agent autopilot (`thegn merge drain`, the `merge-drain` action).
    Drive,
    /// The fold actor: batch-fold the queued branches, no agent
    /// (`thegn integrate`, the `integrate` action).
    Fold,
    /// Collect merged worktrees past their grace period (`thegn merge sweep`,
    /// the `sweep-merged` action). `force` ignores the grace period.
    Sweep { force: bool },
}

/// How a worker ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Finished {
    /// Nothing ran: an entry gate refused, or the repository is busy.
    Refused(String),
    /// The driver drained the queue.
    Drive {
        landed: usize,
        ready: usize,
        /// Deferred, gate-held, agent-blocked or needing a human.
        held: usize,
    },
    /// The fold actor ran. `complete` is false when a requested branch is
    /// still held or the gate was red.
    Fold {
        landed: usize,
        deferred: usize,
        complete: bool,
    },
    /// The sweep ran. `incomplete` is true when a cleanup was refused or left
    /// partial.
    Sweep { collected: usize, incomplete: bool },
}

/// What a worker needs from the service. Cheap to clone; holds no database
/// handle (each worker opens its own inside its blocking task).
#[derive(Clone)]
pub(crate) struct WorkerCtx {
    pub cfg: Arc<Config>,
    pub events: EventsTx,
    pub shutdown: CancellationToken,
}

impl WorkerCtx {
    /// A snapshot of the service's *current* configuration (the boot snapshot
    /// until a reload, the reloaded one after); build one per pass.
    pub(crate) fn of(svc: &DaemonService) -> Self {
        Self {
            cfg: super::view_config::current(svc),
            events: svc.events.clone(),
            shutdown: svc.shutdown.clone(),
        }
    }
}

/// Start `job` for the repository holding `any_path` on the blocking pool and
/// return at once. The worker runs to its end whether or not anyone awaits the
/// handle or subscribes to the feed. Call inside the runtime.
#[allow(
    dead_code,
    reason = "the merge.integrate, merge.sweep and owner merge.drain rows (inventory slice 10) start workers here; the daemon's own caller today is sweep_due"
)]
pub(crate) fn start(
    ctx: WorkerCtx,
    job: Job,
    any_path: PathBuf,
) -> tokio::task::JoinHandle<Finished> {
    tokio::task::spawn_blocking(move || run(&ctx, job, &any_path))
}

/// The blocking body of [`start`]. **Blocking** (git, the database, and for a
/// drain possibly a gate and a fixing agent): never call it on the runtime.
pub(crate) fn run(ctx: &WorkerCtx, job: Job, any_path: &Path) -> Finished {
    // Register before observing cancellation. Teardown can then never see an
    // idle count between a worker's check and its admission.
    let _active = ActiveGuard::enter();
    if ctx.shutdown.is_cancelled() {
        return Finished::Refused("the daemon is shutting down".into());
    }
    let shutdown = ctx.shutdown.clone();
    // The gate and fold paths poll this probe, so a daemon shutdown stops a
    // running gate instead of orphaning it.
    let _cancel = crate::fold_cancel::scope(move || shutdown.is_cancelled());
    match job {
        Job::Drive => drive(ctx, any_path),
        Job::Fold => fold(ctx, any_path),
        Job::Sweep { force } => sweep(ctx, any_path, force),
    }
}

/// The merge-queue driver.
fn drive(ctx: &WorkerCtx, any_path: &Path) -> Finished {
    let plan = match crate::handlers::merge_queue::plan_drive(&ctx.cfg, any_path) {
        Ok(plan) => plan,
        Err(refusal) => return Finished::Refused(refusal.into()),
    };
    let _slot = match merge_drain::claim_repo(&plan.root) {
        Ok(slot) => slot,
        Err(busy) => return Finished::Refused(busy),
    };
    if plan.items.is_empty() {
        return Finished::Drive {
            landed: 0,
            ready: 0,
            held: 0,
        };
    }
    let mut steps = Vec::new();
    let out = crate::merge_driver::drive_queue(
        &plan.mq,
        &ctx.cfg,
        &plan.root,
        &plan.db,
        plan.items,
        |step| {
            // `json = true`: collect only, never print.
            crate::merge_notify::collect_step(&mut steps, step, true);
        },
    );
    for id in crate::merge_notify::record_headless_drain(&ctx.cfg, &plan.db, &steps, &out) {
        feed::notification(&ctx.events, id);
    }
    for warning in &out.warnings {
        tracing::warn!(target: "thegn::merge", repo = %plan.root.display(), %warning, "service merge drain");
    }
    Finished::Drive {
        landed: out.landed.len(),
        ready: out.ready.len(),
        held: out.deferred.len()
            + out.agent_blocked.len()
            + out.needs_human.len()
            + out.gate_error.len(),
    }
}

/// The fold actor.
fn fold(ctx: &WorkerCtx, any_path: &Path) -> Finished {
    let Some(root) = crate::integrate::main_checkout(any_path) else {
        return Finished::Refused("not inside a git repository".into());
    };
    // The UI arms this on `[merge_queue] enabled`; `fold_active_repo` applies
    // the overlay refusal, the target guard and `require_enqueue` itself.
    if !ctx.cfg.repo_merge_queue(&root).enabled {
        return Finished::Refused("Merge queue disabled — set [merge_queue] enabled = true".into());
    }
    let _slot = match merge_drain::claim_repo(&root) {
        Ok(slot) => slot,
        Err(busy) => return Finished::Refused(busy),
    };
    let report = match crate::integrate::fold_active_repo(&ctx.cfg, &root) {
        Ok(report) => report,
        Err(error) => return Finished::Refused(format!("Integrate failed: {error:#}")),
    };
    let completion = report.request_result();
    let (landed, deferred) = (report.landed.len(), report.deferred.len());
    if landed + deferred > 0 || completion.is_err() {
        let summary =
            crate::handlers::merge_queue::fold_summary(landed, deferred, completion.is_ok());
        let message = match &completion {
            Ok(()) => summary,
            Err(error) => format!(
                "{summary}; {}",
                crate::merge_notify::bounded_headline(&format!("{error:#}"))
            ),
        };
        let kind = if completion.is_ok() && landed > 0 {
            NotificationKind::QueueLanded
        } else {
            NotificationKind::QueueHeld
        };
        record(
            ctx,
            kind,
            &format!("integrate:{}", root.display()),
            &message,
            &root,
            Dedupe::Never,
        );
    }
    Finished::Fold {
        landed,
        deferred,
        complete: completion.is_ok(),
    }
}

/// The merged-worktree sweep.
fn sweep(ctx: &WorkerCtx, any_path: &Path, force: bool) -> Finished {
    let Some(root) = crate::merge_sweep::sweep_root(any_path) else {
        return Finished::Refused("not inside a git repository".into());
    };
    let Some(_slot) = RepoSlot::claim(&SWEEPS, &root) else {
        return Finished::Refused(format!("a sweep is already running for {}", root.display()));
    };
    let report = crate::merge_sweep::sweep(&ctx.cfg, &root, force);
    let mut alerts = Vec::new();
    for (priority, line) in crate::merge_sweep::report_lines(&report) {
        match priority {
            Priority::Alert => {
                tracing::warn!(target: "thegn::merge_sweep", repo = %root.display(), "{line}");
                alerts.push(line);
            }
            _ => tracing::info!(target: "thegn::merge_sweep", repo = %root.display(), "{line}"),
        }
    }
    // A headless sweep has no toast: a worktree it had to keep is recorded,
    // once per unread message, so a later pass does not repeat it.
    if !alerts.is_empty() {
        record(
            ctx,
            NotificationKind::QueueHeld,
            &format!("merge-sweep:{}", root.display()),
            &alerts.join("\n"),
            &root,
            Dedupe::WhileUnread,
        );
    }
    Finished::Sweep {
        collected: report.collected.len(),
        incomplete: report.is_incomplete(),
    }
}

/// Whether a repeated summary is recorded again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dedupe {
    Never,
    /// Skip while an unread row with the same message exists.
    WhileUnread,
}

/// Record one summary notification under the configured routing and announce
/// it on the feed. Best-effort: the queue rows are the record.
fn record(
    ctx: &WorkerCtx,
    kind: NotificationKind,
    source: &str,
    message: &str,
    root: &Path,
    dedupe: Dedupe,
) {
    let worktree = root.to_string_lossy();
    let effective = ctx.cfg.effective_notifications(None);
    let route = thegn_core::notification_route::RouteCtx {
        now_local: Some(chrono::Local::now().naive_local()),
        active_mode: effective.active_mode.clone(),
        active_profile: ctx.cfg.profile.clone(),
        ..Default::default()
    };
    let decision = thegn_core::notification_route::decide(
        kind, source, message, &worktree, &effective, &route,
    );
    if !decision.record {
        return;
    }
    let written = Db::open().and_then(|db| match dedupe {
        Dedupe::Never => db
            .put_notification(kind.as_str(), source, message, &worktree)
            .map(Some),
        Dedupe::WhileUnread => {
            db.put_notification_if_unread_absent(kind.as_str(), source, message, &worktree)
        }
    });
    match written {
        Ok(Some(id)) => feed::notification(&ctx.events, id),
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(target: "thegn::merge", %error, source, "queue worker summary notification failed");
        }
    }
}

// --- the sweep's cadence ---------------------------------------------------------

/// One maintenance pass: sweep every repository that has a landed worktree
/// past its grace period. Returns how many repositories were swept.
/// **Blocking**; the daemon calls it from its maintenance tick's blocking job.
pub(crate) fn sweep_due(ctx: &WorkerCtx) -> usize {
    sweep_due_at(ctx, thegn_core::util::now())
}

/// [`sweep_due`] with the clock (unix seconds) that decides which grace
/// periods are up passed in. The sweep itself re-checks against the real one.
fn sweep_due_at(ctx: &WorkerCtx, now: i64) -> usize {
    let _active = ActiveGuard::enter();
    let (rows, registry) = match Db::open().and_then(|db| {
        let rows = db.list_merge_queue()?;
        // No landed row, no registry read.
        let registry = if rows.iter().any(|row| row.status == "landed") {
            db.worktrees()?
        } else {
            Vec::new()
        };
        Ok((rows, registry))
    }) {
        Ok(read) => read,
        Err(error) => {
            tracing::debug!(target: "thegn::merge_sweep", %error, "service sweep: queue unreadable; skipping this pass");
            return 0;
        }
    };
    let mut swept = 0;
    let repo_roots: HashMap<&str, &str> = registry
        .iter()
        .filter(|known| known.location.trim().is_empty() || known.location.trim() == "local")
        .map(|known| (known.worktree.as_str(), known.repo_root.as_str()))
        .collect();
    for (root, entries) in
        sweep_candidates(&rows, |worktree| repo_roots.get(worktree).copied(), now)
    {
        if ctx.shutdown.is_cancelled() {
            break;
        }
        // A refused overlay keeps its worktrees; the sweep would only report
        // the refusal again on every pass.
        if ctx.cfg.workspace_overlay_refusal(&root).is_some() {
            continue;
        }
        let mq = ctx.cfg.repo_merge_queue(&root);
        let due = thegn_core::merge_sweep::due(&entries, now, mq.merged_ttl_secs);
        if mq.on_landed != OnLanded::Expire || due.is_empty() {
            continue;
        }
        if let Some(_slot) = RepoSlot::claim(&SWEEPS, &root) {
            let due_entries = due.into_iter().cloned().collect::<Vec<_>>();
            let report = crate::merge_sweep::sweep_selected(&ctx.cfg, &root, &due_entries, || {
                ctx.shutdown.is_cancelled()
            });
            if !report.collected.is_empty() || report.is_incomplete() {
                swept += 1;
            }
        }
    }
    swept
}

/// The repositories a non-forced sweep could collect from, with their landed
/// entries: local landed rows whose worktree is registered (`repo_root_of`
/// answers its repository), that are not already collected (a retained-branch
/// hold) and whose cleanup retry, if any, is due. Pure: no git, no filesystem.
/// The grace period is the caller's check, since it is resolved per
/// repository.
fn sweep_candidates<'a>(
    rows: &[MergeQueueRow],
    repo_root_of: impl Fn(&str) -> Option<&'a str>,
    now: i64,
) -> BTreeMap<PathBuf, Vec<MergedEntry>> {
    let mut by_repo: BTreeMap<PathBuf, Vec<MergedEntry>> = BTreeMap::new();
    for row in rows {
        let local = row.location.is_empty() || row.location == "local";
        if row.status != "landed" || !local {
            continue;
        }
        let detail = row.error_detail.as_deref();
        if CleanupHold::from_detail(detail).is_some()
            || CleanupRetry::from_detail(detail).is_some_and(|retry| !retry.is_due(now))
        {
            continue;
        }
        let Some(repo_root) = repo_root_of(&row.worktree)
            .filter(|root| !root.trim().is_empty())
            .map(PathBuf::from)
        else {
            continue;
        };
        by_repo.entry(repo_root).or_default().push(MergedEntry {
            worktree: row.worktree.clone(),
            branch: row.branch.clone(),
            landed_at: row.updated_at,
        });
    }
    by_repo
}

// --- slots and shutdown ----------------------------------------------------------

/// Repositories with a sweep running in this service.
static SWEEPS: LazyLock<Mutex<BTreeSet<PathBuf>>> = LazyLock::new(Default::default);

/// RAII membership of one repository in a slot set; released on drop.
struct RepoSlot {
    set: &'static Mutex<BTreeSet<PathBuf>>,
    repo: PathBuf,
}

impl RepoSlot {
    fn claim(set: &'static Mutex<BTreeSet<PathBuf>>, repo: &Path) -> Option<Self> {
        let inserted = set
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(repo.to_path_buf());
        inserted.then(|| Self {
            set,
            repo: repo.to_path_buf(),
        })
    }
}

impl Drop for RepoSlot {
    fn drop(&mut self) {
        self.set
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.repo);
    }
}

/// The workers running right now, and the condvar a shutdown waits on.
struct Active {
    count: Mutex<usize>,
    idle: Condvar,
}

static ACTIVE: Active = Active {
    count: Mutex::new(0),
    idle: Condvar::new(),
};

struct ActiveGuard;

impl ActiveGuard {
    fn enter() -> Self {
        *ACTIVE.count.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        Self
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let mut count = ACTIVE.count.lock().unwrap_or_else(PoisonError::into_inner);
        *count = count.saturating_sub(1);
        ACTIVE.idle.notify_all();
    }
}

/// Wait, at most `deadline`, for every running worker to end; `true` when
/// none is running. A graceful shutdown cancels the daemon's token first (the
/// workers' probe) and then calls this, so a gate is not cut off mid-write.
/// **Blocking.**
pub(crate) fn wait_idle(deadline: Duration) -> bool {
    let end = Instant::now() + deadline;
    let mut count = ACTIVE.count.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        if *count == 0 {
            return true;
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        count = ACTIVE
            .idle
            .wait_timeout(count, left)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}

#[cfg(test)]
#[path = "queue_workers_tests.rs"]
mod tests;
