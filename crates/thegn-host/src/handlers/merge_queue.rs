//! Merge-queue (fold-actor) loop glue: the off-loop spawners for the batch
//! fold (`spawn_fold`) and the agent-driven queue drain (`spawn_drive`), the
//! loop-side drains of their result channels, and the panel section's action
//! keys (`a/A/x/l/r/c/D`). Extracted from the ratchet-pinned `run.rs`.
//!
//! Threading contract: every spawner runs its git/DB/agent work on
//! `spawn_blocking` and reports back on a tokio mpsc channel **plus a waker
//! pulse**; the `drain_*` functions run ON the loop and are I/O-free (inbox
//! records are themselves written on `spawn_blocking`).
//!
//! Quit-mid-drain: the fixing agent runs in its own process group with a
//! plain-thread watchdog, so if thegn exits the agent is orphaned (it keeps
//! running, unsupervised) and the queue row is left at a transient status
//! (`folding`/`agent_running`). That is accepted: re-adding resets it to
//! `queued` (the enqueue upsert), and panel retry rearms only the held row it
//! actually displayed. Hydration never auto-resets transient rows because a
//! concurrent CLI `merge drain` legitimately owns them.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

use termwiz::terminal::TerminalWaker;
use thegn_core::attention::MqStatus;
use thegn_core::config::Config;
use thegn_core::db::{Db, MergeQueueRow};
use thegn_core::merge_lifecycle::LifecycleEvent;
use thegn_core::notification::NotificationKind;
use thegn_core::store::{MergeStatusFields, WorktreeAuxStore};
use thegn_core::util;
use tokio::sync::mpsc as tokio_mpsc;

use crate::hydrate::RefreshKind;
use crate::integrate::{self, AttemptOutcome, FoldReport};
use crate::merge_driver::{self, DriveOutcome, QueueItem};
use crate::merge_notify::{
    done_notifications, hold_already_unread, hold_signature, step_notification,
};
use crate::toast::Toasts;

pub(crate) type DriveTx = tokio_mpsc::UnboundedSender<DriveMsg>;
pub(crate) type DriveRx = tokio_mpsc::UnboundedReceiver<DriveMsg>;
pub(crate) type FoldTx = tokio_mpsc::UnboundedSender<anyhow::Result<FoldReport>>;
pub(crate) type FoldRx = tokio_mpsc::UnboundedReceiver<anyhow::Result<FoldReport>>;

/// What the off-loop drive (or a one-shot queue mutation) reports back.
pub(crate) enum DriveMsg {
    /// One attempted driver transition. The cache write is best-effort; these
    /// exact fields permit a live projection, not a durability/ownership claim.
    Step {
        worktree: String,
        branch: String,
        status: String,
        detail: String,
        fields: MergeStatusFields,
    },
    /// The drain finished; clears the inflight flag and toasts the summary.
    Done(DriveOutcome),
    /// A one-line outcome from an off-loop queue mutation (add/land/…).
    Note(String),
    /// The drive (or a pre-drive step) failed outright.
    Failed(String),
    /// The drive was refused by a configuration diagnostic (a refused trusted
    /// overlay). Terminal like [`DriveMsg::Failed`], but toasted at most once
    /// per configuration (THE-4024).
    ConfigRefused(String),
}

/// Ensures an off-loop land or drain releases the shared inflight flag even
/// when its worker unwinds before reporting a terminal result.
struct DriveTerminalGuard<'a> {
    send: &'a mut dyn FnMut(DriveMsg),
    terminal_sent: bool,
}

impl<'a> DriveTerminalGuard<'a> {
    fn new(send: &'a mut dyn FnMut(DriveMsg)) -> Self {
        Self {
            send,
            terminal_sent: false,
        }
    }

    fn send(&mut self, message: DriveMsg) {
        if matches!(
            &message,
            DriveMsg::Done(_) | DriveMsg::Failed(_) | DriveMsg::ConfigRefused(_)
        ) {
            self.terminal_sent = true;
        }
        (self.send)(message);
    }
}

impl Drop for DriveTerminalGuard<'_> {
    fn drop(&mut self) {
        if !self.terminal_sent {
            (self.send)(DriveMsg::Failed("worker ended unexpectedly".into()));
        }
    }
}

/// The loop locals the channel drains mutate, borrowed for one drain pass.
pub(crate) struct DrainCtx<'a> {
    pub model: &'a mut crate::chrome::FrameModel,
    pub toasts: &'a mut Toasts,
    pub notify_state: &'a crate::notify::NotifyState,
    pub event_bus: &'a thegn_core::event_bus::EventBus,
    pub fold_inflight: &'a mut bool,
    pub want_model_refresh: &'a mut bool,
    pub dirty: &'a mut bool,
    pub loop_perf: &'a mut crate::perf::LoopPerf,
    // For the sidebar-folder lifecycle's `on_landed = remove/detach`: after a
    // land removes a worktree dir off-loop, probe for the orphaned tab on a
    // worker and deliver a typed completion to the compositor.
    pub session: &'a crate::session::Session,
    pub waker: &'a TerminalWaker,
}

impl DrainCtx<'_> {
    /// Reap any tab whose worktree dir vanished (an `on_landed = remove/detach`
    /// land). No-op when nothing was removed. Kept here so both drains share it.
    fn reap_removed_tabs(&mut self) {
        crate::merge_lifecycle::spawn_reconcile_removed_tabs(
            self.session,
            Some(self.waker.clone()),
        );
    }
}

// ---------------------------------------------------------------------------
// Off-loop spawners
// ---------------------------------------------------------------------------

/// Kick a one-shot batch fold (the `integrate` action) off the loop. The fold
/// does git plumbing plus an optional multi-second test-gate, so it must never
/// run on the loop; the result comes back on `fold_tx` and pulses the waker.
/// `any_path` is any path inside the repo (the runner resolves the main
/// checkout itself).
pub(crate) fn spawn_fold(fold_tx: &FoldTx, waker: &TerminalWaker, cfg: Config, any_path: PathBuf) {
    let tx = fold_tx.clone();
    let waker = waker.clone();
    tokio::task::spawn_blocking(move || {
        crate::fold_cancel::run_app_worker(|| {
            let r = fold_blocking(&cfg, &any_path);
            if tx.send(r).is_ok() {
                let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
            }
        });
    });
}

/// The blocking body of [`spawn_fold`]: run the shared fold, which enforces the
/// actual repository's effective queue policy before any DB access or fold.
fn fold_blocking(cfg: &Config, any_path: &Path) -> anyhow::Result<FoldReport> {
    integrate::fold_active_repo(cfg, any_path)
}

/// Kick the agent-driven queue drain (`merge drain`) off the loop: collect the
/// repo's pending queue rows, run [`merge_driver::drive_queue`] (which may
/// dispatch headless fixing agents), and stream every status transition back
/// as a [`DriveMsg::Step`] so the panel repaints live.
pub(crate) fn spawn_drive(
    drive_tx: &DriveTx,
    waker: &TerminalWaker,
    cfg: Config,
    any_path: PathBuf,
) {
    let tx = drive_tx.clone();
    let waker = waker.clone();
    tokio::task::spawn_blocking(move || {
        crate::fold_cancel::run_app_worker(|| {
            let mut send = |m: DriveMsg| {
                if tx.send(m).is_ok() {
                    let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
                }
            };
            with_drive_terminal(&mut send, |send| {
                drive_blocking(&cfg, &any_path, |m: DriveMsg| send(m));
            });
        });
    });
}

/// Run a drive body with the same terminal-failure guard used by the worker.
fn with_drive_terminal(
    send: &mut dyn FnMut(DriveMsg),
    drive: impl FnOnce(&mut dyn FnMut(DriveMsg)),
) {
    let mut terminal = DriveTerminalGuard::new(send);
    let mut guarded_send = |message| terminal.send(message);
    drive(&mut guarded_send);
}

/// What a queue drain will work on once its entry gates have passed.
pub(crate) struct DrivePlan {
    /// The repository's main checkout.
    pub root: PathBuf,
    /// The repo-resolved `[merge_queue]` policy.
    pub mq: thegn_core::config::MergeQueueConfig,
    /// The handle the driver writes its status transitions through.
    pub db: Db,
    /// The pending rows, in queue order. Empty when there is nothing to drain.
    pub items: Vec<QueueItem>,
}

/// Why a drain was not planned. A refused trusted overlay is a configuration
/// diagnostic: it is recomputed on every pass until the config changes, so the
/// UI shows it once rather than toasting it on every pass (THE-4024).
pub(crate) enum PlanRefusal {
    Config(String),
    Other(String),
}

impl From<String> for PlanRefusal {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<PlanRefusal> for String {
    fn from(refusal: PlanRefusal) -> Self {
        match refusal {
            PlanRefusal::Config(message) | PlanRefusal::Other(message) => message,
        }
    }
}

/// The entry gates of a queue drain, shared by the UI's off-loop drain and the
/// daemon's service worker: resolve the main checkout, apply the THE-515
/// overlay refusal and the repo's own `enabled` switch, the remote-target
/// guard, and collect the rows still to drain. `Err` is the refusal to report.
/// **Blocking** (git and the database).
pub(crate) fn plan_drive(
    cfg: &Config,
    any_path: &std::path::Path,
) -> Result<DrivePlan, PlanRefusal> {
    let Some(root) = integrate::main_checkout(any_path) else {
        return Err(PlanRefusal::Other("not inside a git repository".into()));
    };
    // THE-515: the dispatch is armed on the GLOBAL `enabled` flag; the
    // repo's resolved policy decides here. A refused (ambiguous) trusted
    // overlay, or a queue the repo's own overlay turned off, drains
    // nothing — no gates, no conflict agents.
    if let Some(refusal) = cfg.workspace_overlay_refusal(&root) {
        return Err(PlanRefusal::Config(record_overlay_refusal(&root, &refusal)));
    }
    clear_overlay_refusal(&root);
    // Repo-resolved, inside the blocking task: the loop must not pay for the
    // git call that derives the workspace slug.
    let mq = cfg.repo_merge_queue(&root);
    if !mq.enabled {
        return Err(PlanRefusal::Other(format!(
            "Merge queue disabled for {} by its [project.*.merge_queue] block",
            root.display()
        )));
    }
    let db = Db::open().map_err(|e| format!("db: {e}"))?;
    // The fold runs in the target repo's object store; a remote target must
    // be drained on its own host (see the guidance).
    let push_mode = mq.remote_mode == thegn_core::config::MergeRemoteMode::Push;
    match crate::merge_ops::target_guard_for_mode(&db, &root, push_mode) {
        Ok(Some(msg)) => return Err(msg.into()),
        Err(error) => return Err(format!("remote-target guard: {error}").into()),
        Ok(None) => {}
    }
    let rows = merge_driver::rows_for_repo(&db, &root)
        .map_err(|error| format!("merge queue unavailable: {error}"))?;
    let items: Vec<QueueItem> = rows
        .into_iter()
        .filter(|r| r.status != "landed" && r.status != "ready")
        .map(|r| QueueItem {
            worktree: r.worktree,
            branch: r.branch,
            location: r.location,
        })
        .collect();
    Ok(DrivePlan {
        root,
        mq,
        db,
        items,
    })
}

/// The blocking body of [`spawn_drive`], separated so the entry gates are
/// testable without a runtime.
fn drive_blocking(cfg: &Config, any_path: &std::path::Path, mut send: impl FnMut(DriveMsg)) {
    let plan = match plan_drive(cfg, any_path) {
        Ok(plan) => plan,
        Err(PlanRefusal::Config(refusal)) => {
            send(DriveMsg::ConfigRefused(refusal));
            return;
        }
        Err(PlanRefusal::Other(refusal)) => {
            send(DriveMsg::Failed(refusal));
            return;
        }
    };
    if plan.items.is_empty() {
        send(DriveMsg::Done(DriveOutcome::default()));
        return;
    }
    let out = merge_driver::drive_queue(&plan.mq, cfg, &plan.root, &plan.db, plan.items, |s| {
        send(DriveMsg::Step {
            worktree: s.worktree.to_string(),
            branch: s.branch.to_string(),
            status: s.status.to_string(),
            detail: s.detail.to_string(),
            fields: s.fields.clone(),
        });
    });
    send(DriveMsg::Done(out));
}

/// The inbox source key of a refused trusted overlay. One row per checkout,
/// shared by the merge queue and the PR queue so enabling both never doubles
/// the diagnostic.
fn overlay_refusal_source(root: &Path) -> String {
    format!("config-overlay:{}", root.display())
}

/// The one diagnostic text both queues report for a refused overlay. It names
/// the checkout, the refusal, and where to see and fix it, and carries no
/// surface prefix so the toast cache identifies it across queues.
pub(crate) fn config_notice_text(diagnostic: &str) -> String {
    format!(
        "{diagnostic} (fix the [project.*] block in your config; `thegn config doctor` lists it)"
    )
}

/// Keep a refused overlay in the inbox until it is fixed, and return the
/// diagnostic text to report. Idempotent: an unread row with the same text is
/// not duplicated, so repeated passes and worktree switches add nothing.
/// **Blocking** (opens the database); best-effort.
pub(crate) fn record_overlay_refusal(root: &Path, refusal: &impl std::fmt::Display) -> String {
    use thegn_core::store::NotificationStore as _;
    let text = config_notice_text(&format!("{}: {refusal}", root.display()));
    match Db::open() {
        Ok(db) => {
            if let Err(error) = db.put_notification_if_unread_absent(
                NotificationKind::QueueNeedsHuman.as_str(),
                &overlay_refusal_source(root),
                &text,
                "",
            ) {
                tracing::debug!(target: "thegn::config", %error, "overlay refusal not recorded");
            }
        }
        Err(error) => {
            tracing::debug!(target: "thegn::config", %error, "overlay refusal not recorded");
        }
    }
    text
}

/// The overlay for `root` resolves cleanly: resolve its inbox row. A later
/// reintroduction files a fresh unread row. **Blocking**; best-effort.
pub(crate) fn clear_overlay_refusal(root: &Path) {
    use thegn_core::store::NotificationStore as _;
    // No database yet means no row to resolve: do not create one for that.
    if !thegn_core::db::state_db_path().exists() {
        return;
    }
    let Ok(db) = Db::open() else {
        return;
    };
    if let Err(error) = db.mark_notification_read_by_source(
        NotificationKind::QueueNeedsHuman.as_str(),
        &overlay_refusal_source(root),
        "",
    ) {
        tracing::debug!(target: "thegn::config", %error, "overlay refusal not resolved");
    }
}

// ---------------------------------------------------------------------------
// Action dispatch (the loop's Integrate / DrainMergeQueue arms)
// ---------------------------------------------------------------------------

/// Toast why `action` cannot run on a remote connection, where the active path
/// is the server's and must not be resolved on this machine. Returns whether it
/// was refused.
fn refuse_remote(toasts: &mut Toasts, action: &str) -> bool {
    let Some(refusal) = crate::worktree_lifecycle::remote_connection_refusal(action) else {
        return false;
    };
    toasts.info_ttl(
        refusal,
        std::time::Instant::now(),
        std::time::Duration::from_secs(6),
    );
    true
}

/// Guards shared by both fold-actor dispatches: a remote connection, the master
/// switch and the single inflight flag (batch fold and queue drain mutate the
/// same target ref, so they are mutually exclusive by construction). Returns
/// whether the caller may proceed (the flag is already set when it does).
fn arm_fold(enabled: bool, fold_inflight: &mut bool, toasts: &mut Toasts, verb: &str) -> bool {
    if refuse_remote(toasts, verb) {
        return false;
    }
    let now = std::time::Instant::now();
    if !enabled {
        toasts.info_ttl(
            "Merge queue disabled — set [merge_queue] enabled = true".to_string(),
            now,
            std::time::Duration::from_secs(6),
        );
        return false;
    }
    if *fold_inflight {
        toasts.info_ttl(
            "Already integrating…".to_string(),
            now,
            std::time::Duration::from_secs(3),
        );
        return false;
    }
    *fold_inflight = true;
    toasts.success(format!("{verb}…"), now);
    true
}

/// The `sweep-merged` action: collect merged worktrees whose grace period is up
/// (CLI symmetry with `thegn merge sweep`). Not gated by `fold_inflight` — it
/// removes already-landed worktrees and never touches the target ref, so it
/// cannot race a fold for it.
pub(crate) fn dispatch_sweep_merged(
    enabled: bool,
    toasts: &mut Toasts,
    cfg: Config,
    any_path: PathBuf,
    notify: crate::merge_sweep::SweepNotify,
) {
    if refuse_remote(toasts, "Sweeping merged worktrees") {
        return;
    }
    let now = std::time::Instant::now();
    if !enabled {
        toasts.info_ttl(
            "Merge queue disabled — set [merge_queue] enabled = true".to_string(),
            now,
            std::time::Duration::from_secs(6),
        );
        return;
    }
    toasts.success("Sweeping merged worktrees…".to_string(), now);
    // Off-loop: stats worktrees and shells out to git.
    crate::merge_sweep::spawn(cfg, any_path, notify);
}

/// The `integrate` action: batch-fold the queued branches (no agent — CLI
/// symmetry with `thegn integrate`). Widened to every eligible branch only by
/// `[merge_queue] require_enqueue = false`; `fold_active_repo` applies that
/// guard, so this keypress cannot land a branch nobody nominated.
pub(crate) fn dispatch_integrate(
    enabled: bool,
    fold_inflight: &mut bool,
    toasts: &mut Toasts,
    fold_tx: &FoldTx,
    waker: &TerminalWaker,
    cfg: Config,
    any_path: PathBuf,
) {
    if arm_fold(enabled, fold_inflight, toasts, "Integrating") {
        spawn_fold(fold_tx, waker, cfg, any_path);
    }
}

/// The `merge-drain` action: drain the queue with the full agent autopilot
/// (CLI symmetry with `thegn merge drain`).
pub(crate) fn dispatch_drain(
    enabled: bool,
    fold_inflight: &mut bool,
    toasts: &mut Toasts,
    drive_tx: &DriveTx,
    waker: &TerminalWaker,
    cfg: Config,
    any_path: PathBuf,
) {
    if arm_fold(enabled, fold_inflight, toasts, "Draining merge queue") {
        spawn_drive(drive_tx, waker, cfg, any_path);
    }
}

// ---------------------------------------------------------------------------
// Loop-side channel drains
// ---------------------------------------------------------------------------

pub(crate) fn fold_summary(landed: usize, deferred: usize, complete: bool) -> String {
    let prefix = if complete {
        "Integrated"
    } else {
        "Integration incomplete"
    };
    if deferred == 0 {
        format!("{prefix}: {landed} landed")
    } else {
        format!("{prefix}: {landed} landed, {deferred} deferred")
    }
}

/// Drain batch-fold results: report what landed/deferred and re-hydrate so the
/// advanced target tip and cleared activity dots show immediately.
pub(crate) fn drain_fold_results(rx: &mut FoldRx, ctx: &mut DrainCtx) {
    while let Ok(result) = rx.try_recv() {
        ctx.loop_perf.tick(crate::perf::WakeSource::Fold);
        *ctx.fold_inflight = false;
        let now = std::time::Instant::now();
        match result {
            Ok(r) => {
                let completion = r.request_result();
                let msg = fold_summary(r.landed.len(), r.deferred.len(), completion.is_ok());
                let landed = r.advanced && !r.landed.is_empty();
                if let Err(error) = completion {
                    ctx.toasts.info_ttl(
                        format!("{msg}; {error}"),
                        now,
                        std::time::Duration::from_secs(6),
                    );
                } else {
                    ctx.toasts.success(msg, now);
                }
                *ctx.want_model_refresh = true;
                // A batch fold's `persist` may have removed landed worktrees.
                if landed {
                    ctx.reap_removed_tabs();
                }
            }
            Err(e) => {
                ctx.toasts.info_ttl(
                    format!("Integrate failed: {e}"),
                    now,
                    std::time::Duration::from_secs(6),
                );
            }
        }
        *ctx.dirty = true;
    }
}

/// Drain drive messages: patch the panel row in place (live repaint, no wait
/// for the model tick), toast the settled transitions, and route them to the
/// notification inbox.
///
/// Budgeted per drain (THE-657): at most [`MERGE_DRIVE_SOURCE`]'s 64 messages
/// or the iteration deadline, whichever comes first, with at least one message
/// always taken. Nothing is dropped or reordered; what is left stays queued and
/// the returned `more_pending` tells the loop to re-arm one wake.
///
/// [`MERGE_DRIVE_SOURCE`]: crate::ingress_budget::MERGE_DRIVE_SOURCE
pub(crate) fn drain_drive_msgs(
    rx: &mut DriveRx,
    ctx: &mut DrainCtx,
    budget: &mut crate::ingress_budget::IterationBudget,
    rotation: &mut usize,
) -> bool {
    let (batch, more_pending) = crate::ingress_budget::take_batch(
        rx,
        crate::ingress_budget::MERGE_DRIVE_SOURCE,
        budget,
        rotation,
        Instant::now,
    );
    for msg in batch {
        ctx.loop_perf.tick(crate::perf::WakeSource::Fold);
        let now = std::time::Instant::now();
        match msg {
            DriveMsg::Step {
                worktree,
                branch,
                status,
                detail,
                fields,
            } => {
                apply_step(&mut ctx.model.panel, &worktree, &branch, &status, &fields);
                match MqStatus::parse(&status) {
                    Some(status) => {
                        match step_reaction(status) {
                            StepReaction::Landed => {
                                ctx.toasts.success(format!("Landed {branch}"), now);
                                *ctx.want_model_refresh = true;
                                // The drive's `apply` may have removed this worktree.
                                ctx.reap_removed_tabs();
                            }
                            StepReaction::Ready => {
                                ctx.toasts
                                    .success(format!("{branch} ready — gated green"), now);
                                *ctx.want_model_refresh = true;
                            }
                            StepReaction::NeedsHuman => {
                                ctx.toasts.info_ttl(
                                    format!("{branch} needs a human — {detail}"),
                                    now,
                                    std::time::Duration::from_secs(6),
                                );
                                *ctx.want_model_refresh = true;
                            }
                            StepReaction::InfrastructureHeld => {
                                let message = format!(
                                    "{branch} held: environment/policy, not a code verdict: `{detail}`"
                                );
                                ctx.toasts.info_ttl(
                                    message,
                                    now,
                                    std::time::Duration::from_secs(8),
                                );
                                *ctx.want_model_refresh = true;
                            }
                            StepReaction::Held => {
                                *ctx.want_model_refresh = true;
                            }
                            StepReaction::Transient => {}
                        }
                        match status {
                            MqStatus::Deferred | MqStatus::GateFailed => {
                                if ctx
                                    .notify_state
                                    .latch_queue_hold(&worktree, Some(status.as_str()))
                                    && let Some((kind, message)) =
                                        step_notification(status, &branch, &detail)
                                {
                                    notify_queue_hold(
                                        ctx,
                                        kind,
                                        &worktree,
                                        hold_signature(status, &branch),
                                        message,
                                    );
                                }
                            }
                            MqStatus::Queued
                            | MqStatus::Folding
                            | MqStatus::Verifying
                            | MqStatus::AgentRunning => {}
                            MqStatus::Landed
                            | MqStatus::Ready
                            | MqStatus::NeedsHuman
                            | MqStatus::GateError
                            | MqStatus::AgentBlocked => {
                                ctx.notify_state.latch_queue_hold(&worktree, None);
                                if let Some((kind, message)) =
                                    step_notification(status, &branch, &detail)
                                {
                                    notify_queue(ctx, kind, &worktree, message);
                                }
                            }
                        }
                    }
                    None => {
                        tracing::debug!(
                            target: "thegn::merge",
                            %branch,
                            status,
                            "unknown merge queue status in drive step"
                        );
                        *ctx.want_model_refresh = true;
                    }
                }
            }
            DriveMsg::Done(out) => {
                *ctx.fold_inflight = false;
                // A configured-but-unresolvable agent turns the drain into
                // "defer everything"; without this it looks like a clean no-op.
                for w in &out.warnings {
                    ctx.toasts
                        .info_ttl(w.clone(), now, std::time::Duration::from_secs(8));
                }
                for error in &out.persistence_errors {
                    ctx.toasts.info_ttl(
                        format!("Merge queue state write failed: {error}"),
                        now,
                        std::time::Duration::from_secs(10),
                    );
                }
                for failure in &out.bookkeeping_failed {
                    ctx.toasts.info_ttl(
                        format!(
                            "Ref advanced, bookkeeping failed for {} on {}: {} → {}; queue DB error: {}; rerun `merge drain` to reconcile",
                            failure.branch,
                            failure.target,
                            failure.old_oid,
                            failure.new_oid,
                            failure.error
                        ),
                        now,
                        std::time::Duration::from_secs(10),
                    );
                }
                for (kind, key, message) in done_notifications(&out) {
                    if key.starts_with("persistence:") {
                        notify_queue_hold(ctx, kind, "", Some(message.clone()), message);
                        continue;
                    }
                    let state = "bookkeeping_failed";
                    if ctx.notify_state.latch_queue_hold(&key, Some(state)) {
                        notify_queue_hold(ctx, kind, "", None, message);
                    }
                }
                let (msg, success) = drive_summary(&out);
                ctx.model.status = msg.clone();
                if success {
                    ctx.toasts.success(msg, now);
                } else {
                    ctx.toasts
                        .info_ttl(msg, now, std::time::Duration::from_secs(6));
                }
                *ctx.want_model_refresh = true;
                // A land (`l`) records `landed` here without a Step; its `apply`
                // may have removed the worktree.
                if !out.landed.is_empty() {
                    ctx.reap_removed_tabs();
                }
            }
            DriveMsg::Note(msg) => {
                ctx.model.status = msg.clone();
                ctx.toasts.info(msg, now);
                *ctx.want_model_refresh = true;
            }
            DriveMsg::Failed(e) => {
                *ctx.fold_inflight = false;
                ctx.model.status = format!("Merge queue: {e}");
                ctx.toasts.info_ttl(
                    format!("Merge queue: {e}"),
                    now,
                    std::time::Duration::from_secs(6),
                );
            }
            DriveMsg::ConfigRefused(e) => {
                // THE-4024: the full text stays in the status line; the toast
                // fires once per configuration, not on every drain.
                *ctx.fold_inflight = false;
                let text = e;
                ctx.model.status = text.clone();
                ctx.toasts
                    .notice_once(text, now, std::time::Duration::from_secs(10));
            }
        }
        *ctx.dirty = true;
    }
    more_pending
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepReaction {
    Landed,
    Ready,
    NeedsHuman,
    InfrastructureHeld,
    Held,
    Transient,
}

fn step_reaction(status: MqStatus) -> StepReaction {
    match status {
        MqStatus::Landed => StepReaction::Landed,
        MqStatus::Ready => StepReaction::Ready,
        MqStatus::NeedsHuman => StepReaction::NeedsHuman,
        MqStatus::GateError | MqStatus::AgentBlocked => StepReaction::InfrastructureHeld,
        MqStatus::Deferred | MqStatus::GateFailed => StepReaction::Held,
        MqStatus::Queued | MqStatus::Folding | MqStatus::Verifying | MqStatus::AgentRunning => {
            StepReaction::Transient
        }
    }
}

/// Patch (or insert) the panel's queue row for `worktree` so a drive step
/// paints on the very next frame instead of waiting for the model tick. Pure —
/// unit-tested below.
pub(crate) fn apply_step(
    panel: &mut crate::panel::PanelData,
    worktree: &str,
    branch: &str,
    status: &str,
    fields: &MergeStatusFields,
) {
    let now = util::now();
    let row = match panel
        .merge_queue
        .iter_mut()
        .find(|r| r.worktree == worktree)
    {
        Some(r) => r,
        None => {
            // A drain kicked off before hydration caught up (e.g. CLI-enqueued
            // moments ago): materialize the row so progress is still visible.
            panel.merge_queue.push(thegn_core::db::MergeQueueRow {
                worktree: worktree.to_string(),
                branch: branch.to_string(),
                target_branch: String::new(),
                status: String::new(),
                queued_at: now,
                updated_at: now,
                result_oid: None,
                conflict_paths: None,
                error_detail: None,
                location: String::new(),
                agent_attempts: 0,
                isolated: false,
            });
            panel.merge_queue.last_mut().expect("just pushed")
        }
    };
    row.status = status.to_string();
    row.updated_at = now;
    row.result_oid.clone_from(&fields.result_oid);
    row.conflict_paths.clone_from(&fields.conflict_paths);
    row.error_detail.clone_from(&fields.error_detail);
}

fn drive_summary(out: &DriveOutcome) -> (String, bool) {
    let total = out.landed.len()
        + out.ready.len()
        + out.deferred.len()
        + out.agent_blocked.len()
        + out.needs_human.len()
        + out.gate_error.len();
    let message = if !out.persistence_errors.is_empty() || !out.bookkeeping_failed.is_empty() {
        format!(
            "Merge queue partially completed: {} persistence errors, {} landed refs need bookkeeping recovery",
            out.persistence_errors.len(),
            out.bookkeeping_failed.len()
        )
    } else if total == 0 {
        "Merge queue: nothing to drain".to_owned()
    } else {
        format!(
            "Drained: {} landed, {} ready, {} deferred, {} agent-blocked, {} need a human, {} gate errors",
            out.landed.len(),
            out.ready.len(),
            out.deferred.len(),
            out.agent_blocked.len(),
            out.needs_human.len(),
            out.gate_error.len(),
        )
    };
    (
        message,
        out.deferred.is_empty()
            && out.agent_blocked.is_empty()
            && out.needs_human.is_empty()
            && out.gate_error.is_empty()
            && out.persistence_errors.is_empty()
            && out.bookkeeping_failed.is_empty(),
    )
}

/// Route a settled queue transition to the notification machinery: rules/DND
/// decide desktop + sound; the inbox record is written off-loop.
fn notify_queue(ctx: &mut DrainCtx, kind: NotificationKind, worktree: &str, message: String) {
    let dec = crate::notify::route(
        ctx.notify_state,
        kind.as_str(),
        worktree,
        &message,
        worktree,
    );
    if dec.desktop {
        let n = thegn_core::notification::Notification {
            id: 0,
            kind,
            source_ref: worktree.to_string(),
            message: message.clone(),
            created_at_ms: util::now(),
            read: false,
            worktree_path: worktree.to_string(),
        };
        ctx.event_bus.publish_with_notification(
            &thegn_core::event_bus::Event::NotificationReceived {
                notification: n,
                priority: dec.effective_priority,
            },
        );
    }
    let (kind, wt, msg) = (kind.as_str(), worktree.to_string(), message);
    let routed = dec.clone();
    tokio::task::spawn_blocking(move || {
        let Ok(db) = Db::open() else { return };
        if routed.record {
            // best-effort: the inbox is a cache; the queue row is the record.
            let _ = crate::automation_events::insert_routed(
                &db,
                kind,
                &wt,
                &msg,
                &wt,
                Default::default(),
                &routed,
                false,
            );
        }
        // Preserve the typed merge edge even when notification routing drops
        // the accompanying human-facing queue notification.
        if kind == "queue_landed" {
            let origin = crate::automation_events::take_merge_origin(&db, &wt);
            crate::automation_events::submit_fact(
                thegn_core::automation::AutomationEventKind::MergeLanded,
                format!("merge:{wt}"),
                Some(wt.clone()),
                Some(msg),
                crate::automation_events::EventFacts {
                    origin,
                    ..Default::default()
                },
            );
        }
    });
}

/// Route hold/bookkeeping notifications to the inbox by default. Desktop sinks
/// remain available behind the explicit queue-hold setting.
fn notify_queue_hold(
    ctx: &mut DrainCtx,
    kind: NotificationKind,
    worktree: &str,
    signature: Option<String>,
    message: String,
) {
    if ctx.notify_state.merge_queue_hold_desktop() {
        if signature
            .as_deref()
            .is_some_and(|value| value == message.as_str())
        {
            notify_queue_hold_with_unread_dedupe(ctx, kind, worktree, message);
            return;
        }
        notify_queue(ctx, kind, worktree, message);
        return;
    }
    let dec = crate::notify::route_inbox_only(
        ctx.notify_state,
        kind.as_str(),
        worktree,
        &message,
        worktree,
    );
    let kind_name = kind.as_str().to_string();
    let wt = worktree.to_string();
    tokio::task::spawn_blocking(move || match Db::open() {
        Ok(db) if dec.record => {
            if let Some(signature) = signature.as_deref()
                && signature != message
            {
                match hold_already_unread(&db, kind, &wt, signature) {
                    Ok(true) => return,
                    Ok(false) => {}
                    Err(error) => tracing::debug!(
                        target: "thegn::merge",
                        %error,
                        "could not check unread merge queue hold; recording notice"
                    ),
                }
            }
            let inserted = if signature.as_deref() == Some(message.as_str()) {
                crate::automation_events::insert_routed_if_unread_absent(
                    &db,
                    &kind_name,
                    &wt,
                    &message,
                    &wt,
                    Default::default(),
                    &dec,
                )
            } else {
                crate::automation_events::insert_routed(
                    &db,
                    &kind_name,
                    &wt,
                    &message,
                    &wt,
                    Default::default(),
                    &dec,
                    signature.is_none(),
                )
            };
            if let Err(error) = inserted {
                tracing::debug!(target: "thegn::merge", %error, "could not record merge queue hold notification");
            }
        }
        Ok(_) => {}
        Err(error) => {
            tracing::debug!(target: "thegn::merge", %error, "could not open inbox DB for merge queue hold notification");
        }
    });
}

fn notify_queue_hold_with_unread_dedupe(
    ctx: &mut DrainCtx,
    kind: NotificationKind,
    worktree: &str,
    message: String,
) {
    let dec = ctx
        .notify_state
        .decide(kind.as_str(), worktree, &message, worktree);
    let kind_name = kind.as_str().to_string();
    let source_ref = worktree.to_string();
    let worktree = worktree.to_string();
    let event_bus = ctx.event_bus.clone();
    tokio::task::spawn_blocking(move || {
        let db = match Db::open() {
            Ok(db) => db,
            Err(error) => {
                tracing::debug!(target: "thegn::merge", %error, "could not open inbox DB for merge queue persistence notice");
                if let Some(state) = crate::notify::global() {
                    deliver_persistence_transient(
                        &state,
                        &event_bus,
                        kind,
                        &source_ref,
                        &message,
                        &worktree,
                    );
                }
                return;
            }
        };
        let state = crate::notify::global();
        let decision = state.as_ref().map_or(dec, |state| {
            state.decide(&kind_name, &source_ref, &message, &worktree)
        });
        if !decision.record {
            return;
        }
        match record_tui_persistence_notice(&db, kind, &source_ref, &message, &worktree, &decision)
        {
            Ok(Some(_)) => {
                if let Some(state) = state.as_ref() {
                    deliver_persistence_transient(
                        state,
                        &event_bus,
                        kind,
                        &source_ref,
                        &message,
                        &worktree,
                    );
                }
            }
            Ok(None) => {}
            Err(error) => {
                tracing::debug!(target: "thegn::merge", %error, "could not record merge queue persistence notice");
                if let Some(state) = state.as_ref() {
                    deliver_persistence_transient(
                        state,
                        &event_bus,
                        kind,
                        &source_ref,
                        &message,
                        &worktree,
                    );
                }
            }
        }
    });
}

fn deliver_persistence_transient(
    state: &crate::notify::NotifyState,
    event_bus: &thegn_core::event_bus::EventBus,
    kind: NotificationKind,
    source_ref: &str,
    message: &str,
    worktree: &str,
) {
    let decision = crate::notify::route(state, kind.as_str(), source_ref, message, worktree);
    if decision.desktop {
        let notification = thegn_core::notification::Notification {
            id: 0,
            kind,
            source_ref: source_ref.to_string(),
            message: message.to_string(),
            created_at_ms: util::now(),
            read: false,
            worktree_path: worktree.to_string(),
        };
        event_bus.publish_with_notification(&thegn_core::event_bus::Event::NotificationReceived {
            notification,
            priority: decision.effective_priority,
        });
    }
}

fn record_tui_persistence_notice(
    db: &Db,
    kind: NotificationKind,
    source_ref: &str,
    message: &str,
    worktree: &str,
    decision: &thegn_core::notification_route::RouteDecision,
) -> anyhow::Result<Option<i64>> {
    crate::automation_events::insert_routed_if_unread_absent(
        db,
        kind.as_str(),
        source_ref,
        message,
        worktree,
        Default::default(),
        decision,
    )
}

// ---------------------------------------------------------------------------
// Panel section action keys
// ---------------------------------------------------------------------------

/// What one section key resolves to, given the cursor row's status. Kept pure
/// so the status×key matrix is unit-testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MqAction {
    AddCurrent,
    AddAll,
    Remove,
    Land,
    Retry,
    ClearLanded,
    Drain,
}

/// The section's key table. `Err` carries the status-line hint for a key that
/// doesn't apply to the cursor row.
pub(crate) fn row_action_for(
    key: char,
    row_status: Option<&str>,
) -> Result<MqAction, &'static str> {
    match key {
        'a' => Ok(MqAction::AddCurrent),
        'A' => Ok(MqAction::AddAll),
        'D' => Ok(MqAction::Drain),
        'c' => Ok(MqAction::ClearLanded),
        'x' => row_status
            .map(|_| MqAction::Remove)
            .ok_or("Merge queue: no row selected"),
        'l' => match row_status {
            None => Err("Merge queue: no row selected"),
            Some("ready") => Ok(MqAction::Land),
            Some(_) => Err("Merge queue: only a ready (gated green) branch can be landed"),
        },
        'r' => match row_status {
            None => Err("Merge queue: no row selected"),
            Some(status) if MqStatus::parse(status).is_some_and(MqStatus::is_held) => {
                Ok(MqAction::Retry)
            }
            Some(_) => Err(
                "Merge queue: retry applies to held rows (deferred, gate-failed, gate error, agent-blocked, needs-human)",
            ),
        },
        _ => Err(""),
    }
}

/// The loop locals the section keys need, borrowed for one keypress.
pub(crate) struct MqKeyCtx<'a> {
    pub model: &'a mut crate::chrome::FrameModel,
    pub cfg: &'a thegn_core::config::Config,
    /// The active tab's worktree path (the `a` add target and the repo anchor).
    pub active_wt: PathBuf,
    pub refresh_tx: &'a tokio_mpsc::UnboundedSender<RefreshKind>,
    pub waker: &'a TerminalWaker,
    pub drive_tx: &'a DriveTx,
    pub fold_inflight: &'a mut bool,
    pub toasts: &'a mut Toasts,
    pub guard: &'a mut crate::panel::confirm::TwoPress,
    pub now: Instant,
}

fn clear_gate(
    rows: &[MergeQueueRow],
    guard: &mut crate::panel::confirm::TwoPress,
    key: &str,
    now: Instant,
) -> Result<(), String> {
    let count = rows.iter().filter(|row| row.status == "landed").count();
    let what = format!("clear {count} landed row(s); repo policy controls worktree sweeping");
    if guard.confirm(key, now) {
        Ok(())
    } else {
        Err(crate::panel::confirm::arm_prompt('c', &what))
    }
}

/// Handle one of the section's action keys (`a/A/x/l/r/c/D`) on the queue row
/// under the cursor. Returns whether the key was consumed. Every mutation runs
/// on `spawn_blocking`, reports its outcome as a [`DriveMsg::Note`] (or
/// `Done`/`Failed` for a land), and kicks a model refresh.
pub(crate) fn section_key(key: char, cursor: usize, ctx: MqKeyCtx) -> bool {
    // The cursor indexes the section's VISIBLE list, which a selected pipeline
    // lane narrows; indexing the unfiltered queue acted on another branch.
    let lane = crate::panel::scope::pipeline_lane();
    let row =
        crate::panel::sections::merge_queue::row_at_cursor(ctx.model, lane.as_deref(), cursor);
    let action = match row_action_for(key, row.map(|r| r.status.as_str())) {
        Ok(a) => a,
        Err(hint) => {
            if hint.is_empty() {
                return false;
            }
            ctx.model.status = hint.to_string();
            return true;
        }
    };
    // Every action below changes this machine's queue, registry or checkouts.
    if let Some(refusal) =
        crate::worktree_lifecycle::remote_connection_refusal("Changing the merge queue")
    {
        ctx.model.status = refusal;
        return true;
    }
    if !ctx.cfg.merge_queue.enabled {
        ctx.model.status = "Merge queue disabled — set [merge_queue] enabled = true".into();
        return true;
    }
    // Only the cheap global `enabled` flag is read on the loop; the repo-scoped
    // resolution happens inside the spawn_blocking closures below, because
    // deriving the workspace slug shells out to git (see `repo::repo_name`) and
    // the loop must never block on I/O. Only the arms that hand the config to
    // a worker clone it once: a refused Land, Retry, and the empty or
    // first-press ClearLanded path no longer copy the whole `Config`. Drain
    // still clones before `dispatch_drain` rejects an already-running fold.
    let note = NoteWire {
        drive_tx: ctx.drive_tx.clone(),
        refresh_tx: ctx.refresh_tx.clone(),
        waker: ctx.waker.clone(),
    };
    match action {
        MqAction::AddCurrent => {
            let mq = ctx.cfg.clone();
            let wt = ctx.active_wt.clone();
            ctx.model.status = "Merge queue: queueing current worktree…".into();
            tokio::task::spawn_blocking(move || note.send(add_worktree(&mq, &wt)));
        }
        MqAction::AddAll => {
            let mq = ctx.cfg.clone();
            let wt = ctx.active_wt.clone();
            ctx.model.status = "Merge queue: queueing all eligible branches…".into();
            tokio::task::spawn_blocking(move || note.send(add_all(&mq, &wt)));
        }
        MqAction::Remove => {
            let Some(wt) = row.map(|r| r.worktree.clone()) else {
                return true;
            };
            // Optimistic: drop the row now; the refresh confirms.
            ctx.model.panel.merge_queue.retain(|r| r.worktree != wt);
            let mq = ctx.cfg.clone();
            tokio::task::spawn_blocking(move || {
                // Dequeue + un-file, so removing from the queue also pulls the
                // worktree out of its "Merging"/"Needs attention" folder.
                note.send(match Db::open() {
                    Ok(db) => match crate::merge_ops::dequeue_stored_row(&mq, &db, &wt) {
                        Ok(()) => "Removed from queue".to_string(),
                        Err(e) => format!("Remove failed: {e}"),
                    },
                    Err(e) => format!("Remove failed: {e}"),
                });
            });
        }
        MqAction::Land => {
            // A land is a fold+gate+CAS — exclusive with any running drain.
            if *ctx.fold_inflight {
                ctx.model.status = "Merge queue: a drain is already running".into();
                return true;
            }
            let Some(wt) = row.map(|r| r.worktree.clone()) else {
                return true;
            };
            *ctx.fold_inflight = true;
            let cfg = ctx.cfg.clone();
            ctx.toasts
                .success("Landing…".to_string(), std::time::Instant::now());
            tokio::task::spawn_blocking(move || {
                crate::fold_cancel::run_app_worker(|| {
                    let mut send = |message| note.send_msg(message);
                    let mut terminal = DriveTerminalGuard::new(&mut send);
                    terminal.send(land_ready(&cfg, &wt));
                });
            });
        }
        MqAction::Retry => {
            let Some(saved_row) = row.cloned() else {
                return true;
            };
            // Optimistic: back to queued while the worker compares and rearms
            // this exact saved row in one database transaction.
            apply_step(
                &mut ctx.model.panel,
                &saved_row.worktree,
                &saved_row.branch,
                "queued",
                &MergeStatusFields::default(),
            );
            tokio::task::spawn_blocking(move || {
                note.send(
                    match Db::open().and_then(|db| {
                        match db.retry_held_merge_entry_if_matches(&saved_row)? {
                            thegn_core::store::MergeRetryOutcome::Rearmed => {
                                Ok(format!("Requeued {}", saved_row.branch))
                            }
                            thegn_core::store::MergeRetryOutcome::NotQueued => Err(
                                anyhow::anyhow!("row is still loading or was removed; refresh the queue"),
                            ),
                            thegn_core::store::MergeRetryOutcome::Stale => Err(anyhow::anyhow!(
                                "row changed since it was displayed; refresh the queue and retry"
                            )),
                            thegn_core::store::MergeRetryOutcome::MissingTarget => Err(anyhow::anyhow!(
                                "saved row has no target branch; repair or remove it with `merge rm` before retrying"
                            )),
                            thegn_core::store::MergeRetryOutcome::Claimed => Err(anyhow::anyhow!(
                                "row is being worked by a drain; retry after the drain finishes"
                            )),
                            thegn_core::store::MergeRetryOutcome::NotRetryable { status } => Err(
                                anyhow::anyhow!("row is now {status}; refresh the queue")
                            ),
                        }
                    }) {
                        Ok(message) => message,
                        Err(e) => format!("Retry failed: {e}"),
                    },
                );
            });
        }
        MqAction::ClearLanded => {
            let landed: Vec<_> = ctx
                .model
                .panel
                .merge_queue
                .iter()
                .filter(|r| r.status == "landed")
                .cloned()
                .collect();
            if landed.is_empty() {
                ctx.model.status = "Merge queue: nothing landed to clear".into();
                return true;
            }
            let key = format!("mq-clear:{}", ctx.active_wt.display());
            if let Err(prompt) = clear_gate(&landed, ctx.guard, &key, ctx.now) {
                ctx.model.status = prompt;
                return true;
            }
            // Do not optimistically erase retry rows before collection succeeds.
            // Under `expire` a landed row IS the grace-period clock, so dropping
            // it alone would strand its worktree in `merged_folder` with nothing
            // left to sweep it. Clearing therefore means "collect them now" —
            // which is also what the gesture reads as. `sweep` still refuses to
            // touch a merged worktree that has become dirty again.
            let sweep_cfg = ctx.cfg.clone();
            let sweep_root = ctx.active_wt.clone();
            tokio::task::spawn_blocking(move || {
                let Some(root) = crate::integrate::main_checkout(&sweep_root) else {
                    note.send(
                        "Clear refused: repository identity unavailable; retry records retained"
                            .into(),
                    );
                    return;
                };
                let db = match Db::open() {
                    Ok(db) => db,
                    Err(error) => {
                        note.send(format!(
                            "Clear failed: {}",
                            crate::merge_sweep::safe_display(&error.to_string())
                        ));
                        return;
                    }
                };
                let repo_landed = landed_in_repo(&db, &root, &landed);
                let n = repo_landed.len();
                if repo_landed.is_empty() {
                    note.send("Merge queue: nothing landed to clear in this project".into());
                    return;
                }
                let (ok, swept) = clear_landed_by_repo_policy(&sweep_cfg, &db, &root, &repo_landed);
                let removed = swept.collected.len() + swept.collected_partial.len();
                let tail = if removed == 0 {
                    String::new()
                } else {
                    format!(", removed {removed} worktree(s)")
                };
                let kept = if swept.kept_dirty.is_empty()
                    && swept.kept_changed.is_empty()
                    && swept.kept.is_empty()
                    && swept.collected_partial.is_empty()
                    && swept.bookkeeping_errors.is_empty()
                {
                    String::new()
                } else {
                    format!(
                        "; retained {} edited, {} changed during cleanup, {} refused, {} partial; {} bookkeeping error(s)",
                        swept.kept_dirty.len(),
                        swept.kept_changed.len(),
                        swept.kept.len(),
                        swept.collected_partial.len(),
                        swept.bookkeeping_errors.len()
                    )
                };
                note.send(match ok {
                    Ok(k) if k == n => format!("Cleared {n} landed row(s){tail}{kept}"),
                    Ok(k) => format!("Cleared {k}/{n} landed row(s){tail}{kept}"),
                    Err(e) => format!(
                        "Clear failed: {}",
                        crate::merge_sweep::safe_display(&e.to_string())
                    ),
                });
            });
        }
        MqAction::Drain => {
            dispatch_drain(
                true, // enabled checked above
                ctx.fold_inflight,
                ctx.toasts,
                ctx.drive_tx,
                ctx.waker,
                ctx.cfg.clone(),
                ctx.active_wt.clone(),
            );
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Sidebar context-menu actions
// ---------------------------------------------------------------------------

/// A merge-queue action fired from the sidebar's row / workspace context menu.
/// Mirrors the panel's `a/A/x/l/r/c/D`, but keyed by an explicit path rather
/// than the panel cursor so the two surfaces behave identically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarMq {
    /// Queue the target worktree's branch (panel `a`).
    Add,
    /// Remove the target worktree from the queue (panel `x`).
    Remove,
    /// Land a `ready` worktree — fold + gate + CAS (panel `l`).
    Land,
    /// Requeue a blocked worktree back to `queued` (panel `r`).
    Retry,
    /// Queue every eligible branch in the target's repo (panel `A`).
    AddAll,
    /// Clear the target repo's whole queue (CLI `merge clear`).
    Clear,
    /// Drain the target repo's queue with the agent autopilot (panel `D`).
    Drain,
}

/// Run a sidebar merge-queue action. `ctx.active_wt` is the target worktree
/// (per-row actions) or any path inside the repo (workspace-wide actions).
/// Every mutation runs on `spawn_blocking`, reports via [`NoteWire`] (toast +
/// model refresh), and — for Land/Drain — respects the shared `fold_inflight`.
pub(crate) fn sidebar_action(action: SidebarMq, ctx: MqKeyCtx) {
    if let Some(refusal) =
        crate::worktree_lifecycle::remote_connection_refusal("Changing the merge queue")
    {
        ctx.model.status = refusal;
        return;
    }
    if !ctx.cfg.merge_queue.enabled {
        ctx.model.status = "Merge queue disabled — set [merge_queue] enabled = true".into();
        return;
    }
    // Only the cheap global `enabled` flag is read on the loop; the repo-scoped
    // resolution happens inside the spawn_blocking closures below, because
    // deriving the workspace slug shells out to git (see `repo::repo_name`) and
    // the loop must never block on I/O. Each arm that hands the config to a
    // worker clones it once; a refused Land clones none. Drain still clones
    // before `dispatch_drain` rejects an already-running fold.
    let note = NoteWire {
        drive_tx: ctx.drive_tx.clone(),
        refresh_tx: ctx.refresh_tx.clone(),
        waker: ctx.waker.clone(),
    };
    let wt = ctx.active_wt.clone();
    match action {
        SidebarMq::Add => {
            let mq = ctx.cfg.clone();
            ctx.model.status = "Merge queue: queueing worktree…".into();
            tokio::task::spawn_blocking(move || note.send(add_worktree(&mq, &wt)));
        }
        SidebarMq::AddAll => {
            let mq = ctx.cfg.clone();
            ctx.model.status = "Merge queue: queueing all eligible branches…".into();
            tokio::task::spawn_blocking(move || note.send(add_all(&mq, &wt)));
        }
        SidebarMq::Retry => {
            // enqueue is an upsert that resets the row to `queued`, so requeuing a
            // present row is exactly the add path.
            let mq = ctx.cfg.clone();
            ctx.model.status = "Merge queue: requeueing…".into();
            tokio::task::spawn_blocking(move || note.send(add_worktree(&mq, &wt)));
        }
        SidebarMq::Remove => {
            let wt_s = wt.to_string_lossy().to_string();
            // Optimistic: drop the row now; the refresh confirms.
            ctx.model.panel.merge_queue.retain(|r| r.worktree != wt_s);
            let mq = ctx.cfg.clone();
            tokio::task::spawn_blocking(move || {
                // Dequeue + un-file: leaving the queue also leaves the folder.
                note.send(match Db::open() {
                    Ok(db) => {
                        match crate::merge_ops::dequeue_worktree(&mq, &db, Path::new(&wt_s)) {
                            Ok(()) => "Removed from queue".to_string(),
                            Err(e) => format!("Remove failed: {e}"),
                        }
                    }
                    Err(e) => format!("Remove failed: {e}"),
                });
            });
        }
        SidebarMq::Land => {
            // A land is a fold+gate+CAS — exclusive with any running drain.
            if *ctx.fold_inflight {
                ctx.model.status = "Merge queue: a drain is already running".into();
                return;
            }
            *ctx.fold_inflight = true;
            let cfg = ctx.cfg.clone();
            let wt_s = wt.to_string_lossy().to_string();
            ctx.toasts
                .success("Landing…".to_string(), std::time::Instant::now());
            tokio::task::spawn_blocking(move || {
                crate::fold_cancel::run_app_worker(|| {
                    let mut send = |message| note.send_msg(message);
                    let mut terminal = DriveTerminalGuard::new(&mut send);
                    terminal.send(land_ready(&cfg, &wt_s));
                });
            });
        }
        SidebarMq::Clear => {
            ctx.model.status = "Merge queue: clearing…".into();
            let mq = ctx.cfg.clone();
            tokio::task::spawn_blocking(move || note.send(clear_repo_note(&wt, &mq)));
        }
        SidebarMq::Drain => {
            dispatch_drain(
                true, // enabled checked above
                ctx.fold_inflight,
                ctx.toasts,
                ctx.drive_tx,
                ctx.waker,
                ctx.cfg.clone(),
                wt,
            );
        }
    }
}

/// Clear every queue row for the repo `any_path` belongs to (the workspace
/// menu's "Clear merge queue"). Mirrors the CLI `thegn merge clear`.
fn clear_repo_note(any_path: &Path, cfg: &Config) -> String {
    let Some(root) = integrate::main_checkout(any_path) else {
        return "Clear failed: not inside a git repository".into();
    };
    let db = match Db::open() {
        Ok(d) => d,
        Err(e) => return format!("Clear failed: {e}"),
    };
    match crate::merge_ops::clear_repo(cfg, &db, &root) {
        Ok(0) => "Merge queue already empty".into(),
        Ok(n) => format!("Cleared {n} queued branch(es)"),
        Err(e) => match e.downcast_ref::<crate::merge_ops::ClearKeptClaimed>() {
            Some(kept) => format!(
                "Cleared {} queued branch(es); kept {} claimed by an active drain",
                kept.removed,
                kept.kept.len()
            ),
            None => format!("Clear failed: {e}"),
        },
    }
}

/// The off-loop mutation helpers' way back to the loop: a `DriveMsg` (toast)
/// plus a model-refresh kick, each with a waker pulse.
struct NoteWire {
    drive_tx: DriveTx,
    refresh_tx: tokio_mpsc::UnboundedSender<RefreshKind>,
    waker: TerminalWaker,
}

impl NoteWire {
    fn send(&self, note: String) {
        self.send_msg(DriveMsg::Note(note));
    }
    fn send_msg(&self, msg: DriveMsg) {
        let _ = self.drive_tx.send(msg); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
        let _ = self.refresh_tx.send(RefreshKind::Model); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
        let _ = self.waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
    }
}

/// Enqueue the branch a worktree is on (the section's `a`). Mirrors
/// `cmd/merge.rs::add`'s single-worktree arm.
fn add_worktree(cfg: &Config, wt: &Path) -> String {
    let Some(root) = integrate::main_checkout(wt) else {
        return "Add failed: not inside a git repository".into();
    };
    // THE-515: rows enqueued under a refused overlay would be keyed to the
    // global target branch; refuse like `thegn merge add`.
    if let Some(refusal) = cfg.workspace_overlay_refusal(&root) {
        return format!("Add refused: {refusal}");
    }
    // Resolved HERE, off the event loop: the per-repo layer needs the repo root,
    // and deriving the workspace slug shells out to git.
    let mq = &cfg.repo_merge_queue(&root);
    if !mq.enabled {
        return format!(
            "Add refused: merge queue disabled for {} by its [project.*.merge_queue] block",
            root.display()
        );
    }
    let target = match integrate::resolve_target_checked(mq, &root) {
        Ok(target) => target,
        Err(error) => return format!("Add failed: merge target unavailable: {error}"),
    };
    let branch = match crate::merge_ops::branch_of(wt) {
        Ok(Some(branch)) => branch,
        Ok(None) => return "Add failed: not on a branch (detached HEAD?)".into(),
        Err(reason) => return format!("Add failed: branch could not be read: {reason}"),
    };
    if branch == target {
        return format!("Skipped {branch} — that's the target branch");
    }
    let db = match Db::open() {
        Ok(d) => d,
        Err(e) => return format!("Add failed: {e}"),
    };
    let wt_s = wt.to_string_lossy();
    match crate::merge_ops::enqueue_bound_local(&db, &wt_s, &branch, &target) {
        Ok(()) => {
            crate::merge_lifecycle::apply(mq, &db, &root, &wt_s, &branch, LifecycleEvent::Enqueued);
            format!("Queued {branch}")
        }
        Err(e) => format!("Add failed: {e}"),
    }
}

/// Enqueue every eligible worktree branch (the section's `A`). Mirrors
/// `cmd/merge.rs::add --all`.
fn add_all(cfg: &Config, any_path: &Path) -> String {
    let Some(root) = integrate::main_checkout(any_path) else {
        return "Add failed: not inside a git repository".into();
    };
    if let Some(refusal) = cfg.workspace_overlay_refusal(&root) {
        return format!("Add refused: {refusal}");
    }
    let mq = &cfg.repo_merge_queue(&root);
    if !mq.enabled {
        return format!(
            "Add refused: merge queue disabled for {} by its [project.*.merge_queue] block",
            root.display()
        );
    }
    let target = match integrate::resolve_target_checked(mq, &root) {
        Ok(target) => target,
        Err(error) => return format!("Add failed: merge target unavailable: {error}"),
    };
    let cands = match integrate::candidate_branches(mq, &root, &target) {
        Ok(c) => c,
        Err(e) => return format!("Add failed: {e}"),
    };
    let db = match Db::open() {
        Ok(d) => d,
        Err(e) => return format!("Add failed: {e}"),
    };
    let tally = enqueue_candidates(&cands.worktrees, |branch, wt| {
        crate::merge_ops::enqueue_bound_local(&db, wt, branch, &target)?;
        crate::merge_lifecycle::apply(mq, &db, &root, wt, branch, LifecycleEvent::Enqueued);
        Ok(())
    });
    add_all_message(&tally, cands.skipped_dirty.len())
}

/// Per-branch results of an add-all pass.
#[derive(Debug, Default)]
struct EnqueueTally {
    queued: usize,
    /// `branch: reason` for pipeline-gate refusals.
    pipeline_refusals: Vec<String>,
    /// `branch: error` for every other enqueue failure (DB, git, claimed row).
    failures: Vec<String>,
}

/// Enqueue each `(branch, worktree)` candidate, classifying every failure so
/// none is silently dropped from the summary (the CLI `merge add --all`
/// propagates non-refusal errors; the panel reports them).
fn enqueue_candidates<'a>(
    candidates: impl IntoIterator<Item = (&'a String, &'a String)>,
    mut enqueue: impl FnMut(&str, &str) -> anyhow::Result<()>,
) -> EnqueueTally {
    let mut tally = EnqueueTally::default();
    for (branch, wt) in candidates {
        match enqueue(branch, wt) {
            Ok(()) => tally.queued += 1,
            Err(error) => {
                if let Some(refusal) = error
                    .downcast_ref::<thegn_core::pipeline_merge_admission::PipelineMergeRefused>(
                ) {
                    tally.pipeline_refusals.push(format!("{branch}: {refusal}"));
                } else {
                    tally.failures.push(format!("{branch}: {error:#}"));
                }
            }
        }
    }
    tally
}

fn add_all_message(tally: &EnqueueTally, skipped_dirty: usize) -> String {
    let EnqueueTally {
        queued,
        pipeline_refusals,
        failures,
    } = tally;
    let mut message = format!(
        "Queued {queued}; {} refused; {} failed; {skipped_dirty} dirty skipped",
        pipeline_refusals.len(),
        failures.len()
    );
    let mut diagnostics = String::new();
    if !pipeline_refusals.is_empty() {
        write!(
            diagnostics,
            "; pipeline gate: {}",
            pipeline_refusals.join("; ")
        )
        .expect("writing to String cannot fail");
    }
    if !failures.is_empty() {
        write!(diagnostics, "; enqueue errors: {}", failures.join("; "))
            .expect("writing to String cannot fail");
    }
    // One batch can contain thousands of failed branches. Keep the value
    // passed to the loop's status and toast channels bounded; the leading
    // counts remain visible after width fitting, followed by as many concrete
    // per-branch reasons as fit.
    const MAX_DIAGNOSTIC_BYTES: usize = 768;
    if !diagnostics.is_empty() {
        let mut truncated = false;
        for ch in diagnostics.chars() {
            if message.len() + ch.len_utf8() > MAX_DIAGNOSTIC_BYTES {
                truncated = true;
                break;
            }
            message.push(ch);
        }
        if truncated && message.len() + '…'.len_utf8() <= MAX_DIAGNOSTIC_BYTES {
            message.push('…');
        }
    }
    message
}

/// Keep this aligned with `drive_queue_with` when classifying refused conflicts.
fn conflict_row_status(driver_refusal: Option<&str>) -> MqStatus {
    if driver_refusal.is_some() {
        MqStatus::NeedsHuman
    } else {
        MqStatus::Deferred
    }
}

/// Land a ready, local, unclaimed queue row (the section's `l`): the same
/// fold/gate/CAS core as `thegn merge land`, recording the outcome on the queue
/// row. Returns the terminal `DriveMsg` (a `Done` clears the inflight flag).
fn land_ready(cfg: &thegn_core::config::Config, wt: &str) -> DriveMsg {
    // CLI parity with `thegn merge land`: a repo whose own queue policy is off
    // (or whose overlay is refused) never runs its gate or advances its target
    // from the panel/sidebar, even though the keypress is armed globally. Require
    // a resolved checkout before admitting the operation; never skip the check
    // on a transient lookup failure.
    let Some(root) = integrate::main_checkout(Path::new(wt)) else {
        return DriveMsg::Failed("land: repository root unavailable".into());
    };
    if let Some(refusal) = integrate::repo_queue_refusal(cfg, &root) {
        return DriveMsg::Failed(format!("land: {refusal}"));
    }
    let db = Db::open().map_err(|error| error.to_string());
    let db_ref = match &db {
        Ok(db) => db,
        Err(error) => return DriveMsg::Failed(format!("land: {error}")),
    };
    let admission = match crate::merge_ops::ready_land_precheck(db_ref, wt) {
        Ok(admission) => admission,
        Err(error) => return DriveMsg::Failed(format!("land: {error}")),
    };
    let root = match integrate::main_checkout(Path::new(wt)) {
        Some(root) => root,
        None => return DriveMsg::Failed("land: repository root unavailable".into()),
    };
    if let Some(refusal) = integrate::repo_queue_refusal(cfg, &root) {
        return DriveMsg::Failed(format!("land: {refusal}"));
    }
    let push_mode =
        cfg.repo_merge_queue(&root).remote_mode == thegn_core::config::MergeRemoteMode::Push;
    match crate::merge_ops::target_guard_for_mode(db_ref, &root, push_mode) {
        Ok(Some(message)) => {
            return DriveMsg::Failed(format!("land: {message}"));
        }
        Ok(_) => {}
        Err(error) => return DriveMsg::Failed(format!("land: {error}")),
    }
    let pulled = match crate::cmd::land::land_branch_pinned_pulled(
        cfg,
        Path::new(wt),
        Some(&admission.candidate_oid),
    ) {
        Ok(r) => r,
        Err(e) => return DriveMsg::Failed(format!("land: {e}")),
    };
    let crate::cmd::land::PulledLand {
        branch,
        target,
        outcome,
        notes,
    } = pulled;
    let record = |status: MqStatus,
                  oid: Option<&str>,
                  conflict_paths: Option<&str>,
                  error_detail: Option<&str>| match &db {
        Ok(db) => record_queue_status(Ok(db), wt, status, oid, conflict_paths, error_detail),
        Err(error) => Err(error.clone()),
    };
    // Drive the sidebar-folder lifecycle for this worktree (no-op unless
    // organize_folders is on). Any removal is reaped by drain_drive_msgs.
    // `branch` is a param (not captured) so the arms can still move it below.
    let lifecycle = |event: LifecycleEvent, branch: &str| {
        if let (Ok(db), Some(root)) = (&db, integrate::main_checkout(Path::new(wt))) {
            crate::merge_lifecycle::apply_reported(
                &cfg.repo_merge_queue(&root),
                db,
                &root,
                wt,
                branch,
                event,
            )
            .into_iter()
            .map(|note| note.text().to_owned())
            .collect::<Vec<_>>()
        } else {
            Vec::new()
        }
    };
    let append_lifecycle_notes = |mut message: String, notes: Vec<String>| {
        if !notes.is_empty() {
            message.push_str("; ");
            message.push_str(&notes.join("; "));
        }
        message
    };
    match outcome {
        AttemptOutcome::Landed {
            commit,
            old_oid,
            resyncs,
        } => {
            // In-app, a checkout on the target is fast-forwarded by the ref
            // watcher (`git_watch::spawn_main_checkout_heal`); anything the fold
            // could not sync is real uncommitted work, so log it rather than
            // interrupting with a toast the user can't act on mid-drain.
            for r in &resyncs {
                if !matches!(r.outcome, thegn_core::util::ResyncOutcome::Healed) {
                    tracing::warn!(
                        target: "thegn::merge",
                        path = %r.path.display(),
                        "checkout of the target was left stale by the fold"
                    );
                }
            }
            let write = integrate::main_checkout(Path::new(wt))
                .ok_or_else(|| "repository root unavailable after land".to_owned())
                .and_then(|root| {
                    crate::merge_ops::record_ready_land(
                        db_ref,
                        &admission,
                        &crate::merge_ops::ReadyLandRecord {
                            branch: &branch,
                            repo_root: &root,
                            target_branch: &target,
                            result_oid: &commit,
                            up_to_date: false,
                        },
                    )
                    .map_err(|error| error.to_string())
                });
            let mut out = landed_outcome_after_record(write, &branch, &target, &old_oid, &commit);
            if !out.bookkeeping_failed.is_empty() {
                out.warnings.extend(notes);
                return DriveMsg::Done(out);
            }
            out.warnings.extend(notes);
            if let (Ok(db), Some(root)) = (&db, integrate::main_checkout(Path::new(wt))) {
                out.warnings.extend(
                    crate::merge_lifecycle::apply_landed_reported(
                        &cfg.repo_merge_queue(&root),
                        db,
                        &root,
                        wt,
                        &branch,
                        &commit,
                    )
                    .into_iter()
                    .map(|note| note.text().to_owned()),
                );
            }
            DriveMsg::Done(out)
        }
        AttemptOutcome::UpToDate { commit } => {
            let write = integrate::main_checkout(Path::new(wt))
                .ok_or_else(|| "repository root unavailable after land".to_owned())
                .and_then(|root| {
                    crate::merge_ops::record_ready_land(
                        db_ref,
                        &admission,
                        &crate::merge_ops::ReadyLandRecord {
                            branch: &branch,
                            repo_root: &root,
                            target_branch: &target,
                            result_oid: &commit,
                            up_to_date: true,
                        },
                    )
                    .map_err(|error| error.to_string())
                });
            let mut warnings = notes;
            if write.is_ok() {
                warnings.extend(lifecycle(LifecycleEvent::Landed, &branch));
            }
            DriveMsg::Done(DriveOutcome {
                landed: vec![branch],
                warnings,
                persistence_errors: write.err().into_iter().collect(),
                ..DriveOutcome::default()
            })
        }
        AttemptOutcome::Conflict {
            paths,
            submodule_conflicts,
            driver_refusal,
            ..
        } => {
            let detail =
                crate::integrate::conflict_details(&paths, &submodule_conflicts).join("\n");
            let message = driver_refusal
                .as_ref()
                .map(|reason| format!("{reason}\n{detail}"))
                .unwrap_or_else(|| detail.clone());
            let write = record(
                conflict_row_status(driver_refusal.as_deref()),
                None,
                Some(&detail),
                driver_refusal.as_deref(),
            );
            let notes = if write.is_ok() {
                lifecycle(LifecycleEvent::Failed, &branch)
            } else {
                Vec::new()
            };
            DriveMsg::Failed(append_write_error(
                append_lifecycle_notes(
                    format!("{branch} conflicts: {}", message.replace('\n', ", ")),
                    notes,
                ),
                write,
            ))
        }
        AttemptOutcome::GateFailed { log, .. } => {
            // Keep the gate output on the row: "breaks build" alone never told
            // the user which test failed.
            let detail = if log.trim().is_empty() {
                "breaks build".to_string()
            } else {
                format!("breaks build\n{}", log.trim())
            };
            let write = record(MqStatus::GateFailed, None, None, Some(&detail));
            let notes = if write.is_ok() {
                lifecycle(LifecycleEvent::Failed, &branch)
            } else {
                Vec::new()
            };
            DriveMsg::Failed(append_write_error(
                append_lifecycle_notes(format!("{branch} breaks the build (gate red)"), notes),
                write,
            ))
        }
        AttemptOutcome::GateError { reason, log, .. } => {
            // The gate could not run — an environment fact, not a verdict about
            // the branch, so it gets its own state and never reaches the agent.
            let detail = if log.trim().is_empty() {
                reason.clone()
            } else {
                format!("{reason}\n{}", log.trim())
            };
            let write = record(MqStatus::GateError, None, None, Some(&detail));
            let notes = if write.is_ok() {
                lifecycle(LifecycleEvent::Failed, &branch)
            } else {
                Vec::new()
            };
            DriveMsg::Failed(append_write_error(
                append_lifecycle_notes(format!("{branch} was NOT gated — {reason}"), notes),
                write,
            ))
        }
        AttemptOutcome::Unreachable { detail } => {
            let write = record(MqStatus::Deferred, None, Some(&detail), None);
            let notes = if write.is_ok() {
                lifecycle(LifecycleEvent::Failed, &branch)
            } else {
                Vec::new()
            };
            DriveMsg::Failed(append_write_error(
                append_lifecycle_notes(format!("{branch}: {detail}"), notes),
                write,
            ))
        }
        AttemptOutcome::Ready { tip } => {
            let write = record(
                MqStatus::Ready,
                Some(&tip),
                Some("gated green — awaiting land"),
                None,
            );
            DriveMsg::Failed(append_write_error(
                format!("{branch} is ready but was not landed"),
                write,
            ))
        }
    }
}

fn record_queue_status(
    db: Result<&Db, String>,
    wt: &str,
    status: MqStatus,
    oid: Option<&str>,
    conflict_paths: Option<&str>,
    error_detail: Option<&str>,
) -> Result<(), String> {
    db?.update_merge_status(wt, status.as_str(), oid, conflict_paths, error_detail)
        .map_err(|error| error.to_string())
}

fn landed_outcome_after_record(
    record: Result<(), String>,
    branch: &str,
    target: &str,
    old_oid: &str,
    new_oid: &str,
) -> DriveOutcome {
    let mut out = DriveOutcome {
        landed: vec![branch.to_owned()],
        ..DriveOutcome::default()
    };
    if let Err(error) = record {
        out.bookkeeping_failed
            .push(crate::merge_driver::RefAdvancedBookkeepingFailed {
                branch: branch.to_owned(),
                target: target.to_owned(),
                old_oid: old_oid.to_owned(),
                new_oid: new_oid.to_owned(),
                error,
            });
    }
    out
}

fn append_write_error(message: String, write: Result<(), String>) -> String {
    match write {
        Ok(()) => message,
        Err(error) => format!("{message}; queue state write failed: {error}"),
    }
}

fn landed_in_repo(db: &Db, repo_root: &Path, selected: &[MergeQueueRow]) -> Vec<MergeQueueRow> {
    let repo_worktrees = crate::hydrate::repo_worktree_paths(db, repo_root);
    selected
        .iter()
        .filter(|row| repo_worktrees.contains(&row.worktree))
        .cloned()
        .collect()
}

fn clear_landed_in_repo(
    db: &Db,
    repo_root: &Path,
    selected: &[MergeQueueRow],
) -> anyhow::Result<usize> {
    let scoped = landed_in_repo(db, repo_root, selected);
    crate::merge_sweep::clear_selected_landed(db, &scoped)
}

fn clear_landed_by_repo_policy(
    cfg: &Config,
    db: &Db,
    repo_root: &Path,
    selected: &[MergeQueueRow],
) -> (anyhow::Result<usize>, crate::merge_sweep::SweepReport) {
    let repo_mq = cfg.repo_merge_queue(repo_root);
    let expire =
        repo_mq.on_landed == thegn_core::config::OnLanded::Expire && repo_mq.merged_ttl_secs != 0;
    if expire {
        let swept = crate::merge_sweep::sweep(cfg, repo_root, true);
        // Only successful collector writes are ours to report; a concurrently
        // revoked or missing row is not a deletion.
        let cleared = swept
            .cleared_rows
            .iter()
            .filter(|path| selected.iter().any(|row| &row.worktree == *path))
            .count();
        (Ok(cleared), swept)
    } else {
        (
            clear_landed_in_repo(db, repo_root, selected),
            crate::merge_sweep::SweepReport::default(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::store::{CacheStore, WorkspaceStore};

    #[test]
    fn clear_landed_with_zero_ttl_removes_row_and_preserves_worktree_and_cache() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db = Db::open_memory().unwrap();
        let root = parent.join("zero-ttl-panel-clear");
        let worktree = root.join("feature");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&worktree).unwrap();
        let root_path = root.to_str().unwrap();
        let worktree_path = worktree.to_str().unwrap();
        db.put_worktree("feature", root_path, worktree_path, "feature", None, None)
            .unwrap();
        db.enqueue_merge(worktree_path, "feature", "main").unwrap();
        db.update_merge_status(worktree_path, "landed", Some("oid"), None, None)
            .unwrap();
        let mut cfg = Config::default();
        cfg.merge_queue.on_landed = thegn_core::config::OnLanded::Expire;
        cfg.merge_queue.merged_ttl_secs = 0;
        db.put_pr_cache(worktree_path, "feature", "{\"cached\":true}")
            .unwrap();
        let selected = db.list_merge_queue().unwrap();

        let (cleared, swept) = clear_landed_by_repo_policy(&cfg, &db, &root, &selected);

        assert_eq!(cleared.unwrap(), 1);
        assert!(swept.is_empty());
        assert!(worktree.exists());
        assert!(db.list_merge_queue().unwrap().is_empty());
        assert!(db.worktree_record(worktree_path).unwrap().is_some());
        assert_eq!(
            db.get_pr_cache(worktree_path)
                .unwrap()
                .map(|(json, _)| json),
            Some("{\"cached\":true}".into())
        );
    }

    fn source_arm<'a>(source: &'a str, marker: &str, next_prefix: &str) -> &'a str {
        let start = source.find(marker).expect("source arm start");
        let rest = &source[start + marker.len()..];
        let end = rest.find(next_prefix).unwrap_or(rest.len());
        &rest[..end]
    }

    #[test]
    fn key_actions_clone_config_only_on_worker_handoff_paths() {
        let source = include_str!("merge_queue.rs");
        let section_start = source
            .find("pub(crate) fn section_key(")
            .expect("section_key");
        let section_rest = &source[section_start..];
        let section_end = section_rest
            .find("pub enum SidebarMq")
            .expect("section_key end");
        let section = &section_rest[..section_end];
        let (section_prefix, _) = section
            .split_once("match action {")
            .expect("section_key action match");
        assert!(
            !section_prefix.contains("ctx.cfg.clone()"),
            "section_key must not clone Config before selecting an action arm"
        );

        let section_retry = source_arm(
            section,
            "        MqAction::Retry => {",
            "\n        MqAction::",
        );
        assert!(
            !section_retry.contains("ctx.cfg.clone()"),
            "panel Retry must not copy Config"
        );

        let section_land = source_arm(
            section,
            "        MqAction::Land => {",
            "\n        MqAction::",
        );
        let land_armed = section_land
            .find("*ctx.fold_inflight = true;")
            .expect("Land arms the fold after checking it");
        let land_clone = section_land
            .find("ctx.cfg.clone()")
            .expect("Land clones Config for its worker");
        assert!(
            land_clone > land_armed,
            "Land must clone Config only after the fold gate accepts"
        );
        assert_eq!(section_land.matches("ctx.cfg.clone()").count(), 1);

        let clear_landed = source_arm(
            section,
            "        MqAction::ClearLanded => {",
            "\n        MqAction::",
        );
        let clear_gate = clear_landed
            .find("if let Err(prompt) = clear_gate(")
            .expect("ClearLanded two-press gate");
        let clear_clone = clear_landed
            .find("ctx.cfg.clone()")
            .expect("ClearLanded clones Config for its worker");
        assert!(
            clear_clone > clear_gate,
            "ClearLanded must clone Config only after clear_gate accepts"
        );
        assert_eq!(clear_landed.matches("ctx.cfg.clone()").count(), 1);

        let section_remove = source_arm(
            section,
            "        MqAction::Remove => {",
            "\n        MqAction::",
        );
        assert_eq!(
            section_remove.matches("ctx.cfg.clone()").count(),
            1,
            "accepted panel Remove copies Config once"
        );

        let sidebar_start = source
            .find("pub(crate) fn sidebar_action(")
            .expect("sidebar_action");
        let sidebar_rest = &source[sidebar_start..];
        let sidebar_end = sidebar_rest
            .find("fn clear_repo_note(")
            .expect("sidebar_action end");
        let sidebar = &sidebar_rest[..sidebar_end];
        let (sidebar_prefix, _) = sidebar
            .split_once("match action {")
            .expect("sidebar_action action match");
        assert!(
            !sidebar_prefix.contains("ctx.cfg.clone()"),
            "sidebar_action must not clone Config before selecting an action arm"
        );

        let sidebar_land = source_arm(
            sidebar,
            "        SidebarMq::Land => {",
            "\n        SidebarMq::",
        );
        let sidebar_armed = sidebar_land
            .find("*ctx.fold_inflight = true;")
            .expect("sidebar Land arms the fold after checking it");
        let sidebar_clone = sidebar_land
            .find("ctx.cfg.clone()")
            .expect("sidebar Land clones Config for its worker");
        assert!(
            sidebar_clone > sidebar_armed,
            "sidebar Land must clone Config only after the fold gate accepts"
        );
        assert_eq!(sidebar_land.matches("ctx.cfg.clone()").count(), 1);

        let sidebar_retry = source_arm(
            sidebar,
            "        SidebarMq::Retry => {",
            "\n        SidebarMq::",
        );
        assert_eq!(
            sidebar_retry.matches("ctx.cfg.clone()").count(),
            1,
            "accepted sidebar Retry copies Config once"
        );

        let sidebar_remove = source_arm(
            sidebar,
            "        SidebarMq::Remove => {",
            "\n        SidebarMq::",
        );
        assert_eq!(
            sidebar_remove.matches("ctx.cfg.clone()").count(),
            1,
            "accepted sidebar Remove copies Config once"
        );

        let sidebar_clear = source_arm(
            sidebar,
            "        SidebarMq::Clear => {",
            "\n        SidebarMq::",
        );
        assert_eq!(
            sidebar_clear.matches("ctx.cfg.clone()").count(),
            1,
            "accepted sidebar Clear copies Config once"
        );
    }

    #[test]
    fn clear_landed_in_repo_preserves_other_repositories() {
        let db = Db::open_memory().unwrap();
        db.put_worktree("a", "/repo/a", "/repo/a/wt", "feature-a", None, None)
            .unwrap();
        db.put_worktree("b", "/repo/b", "/repo/b/wt", "feature-b", None, None)
            .unwrap();
        for (worktree, branch) in [("/repo/a/wt", "feature-a"), ("/repo/b/wt", "feature-b")] {
            db.enqueue_merge(worktree, branch, "main").unwrap();
            db.update_merge_status(worktree, "landed", Some("oid"), None, None)
                .unwrap();
        }

        let selected = db.list_merge_queue().unwrap();
        assert_eq!(
            clear_landed_in_repo(&db, Path::new("/repo/a"), &selected).unwrap(),
            1
        );

        let remaining = db.list_merge_queue().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].worktree, "/repo/b/wt");
        assert_eq!(remaining[0].status, "landed");
        assert_eq!(
            clear_landed_in_repo(&db, Path::new("/repo/a"), &remaining).unwrap(),
            0
        );
        assert_eq!(db.list_merge_queue().unwrap(), remaining);
    }

    #[test]
    fn landed_bookkeeping_failure_keeps_ref_details_and_is_degraded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.sqlite");
        let db = Db::open_at(&path).unwrap();
        db.enqueue_merge("/wt/feature", "feature", "main").unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_landed BEFORE UPDATE OF status ON merge_queue \
                 WHEN NEW.status = 'landed' BEGIN \
                 SELECT RAISE(FAIL, 'injected landed write failure'); END;",
            )
            .unwrap();

        let out = landed_outcome_after_record(
            record_queue_status(
                Ok(&db),
                "/wt/feature",
                MqStatus::Landed,
                Some("new-commit-oid"),
                None,
                None,
            ),
            "feature",
            "main",
            "old-commit-oid",
            "new-commit-oid",
        );

        assert_eq!(out.landed, vec!["feature".to_owned()]);
        assert_eq!(out.bookkeeping_failed.len(), 1);
        let failure = &out.bookkeeping_failed[0];
        assert_eq!(failure.target, "main");
        assert_eq!(failure.old_oid, "old-commit-oid");
        assert_eq!(failure.new_oid, "new-commit-oid");
        assert!(failure.error.contains("injected landed write failure"));
        assert!(!drive_summary(&out).1);
    }

    #[test]
    fn queue_status_keeps_conflict_paths_out_of_error_detail() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("queue.sqlite")).unwrap();
        db.enqueue_merge("/wt/feature", "feature", "main").unwrap();

        record_queue_status(
            Ok(&db),
            "/wt/feature",
            MqStatus::Deferred,
            None,
            Some("src/a.rs\nsrc/b.rs"),
            None,
        )
        .unwrap();

        let row = db.list_merge_queue().unwrap().remove(0);
        assert_eq!(row.conflict_paths.as_deref(), Some("src/a.rs\nsrc/b.rs"));
        assert_eq!(row.error_detail, None);
    }

    #[test]
    fn queue_status_keeps_gate_failure_in_error_detail() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("queue.sqlite")).unwrap();
        db.enqueue_merge("/wt/feature", "feature", "main").unwrap();

        record_queue_status(
            Ok(&db),
            "/wt/feature",
            MqStatus::GateError,
            None,
            None,
            Some("gate unavailable\nlog"),
        )
        .unwrap();

        let row = db.list_merge_queue().unwrap().remove(0);
        assert_eq!(row.conflict_paths, None);
        assert_eq!(row.error_detail.as_deref(), Some("gate unavailable\nlog"));
    }

    #[test]
    fn step_reaction_is_exhaustive_over_persisted_statuses() {
        for status in MqStatus::ALL {
            let expected = match status {
                MqStatus::Landed => StepReaction::Landed,
                MqStatus::Ready => StepReaction::Ready,
                MqStatus::NeedsHuman => StepReaction::NeedsHuman,
                MqStatus::GateError | MqStatus::AgentBlocked => StepReaction::InfrastructureHeld,
                MqStatus::Deferred | MqStatus::GateFailed => StepReaction::Held,
                MqStatus::Queued
                | MqStatus::Folding
                | MqStatus::Verifying
                | MqStatus::AgentRunning => StepReaction::Transient,
            };
            assert_eq!(step_reaction(status), expected, "{status:?}");
        }
    }

    #[test]
    fn step_notification_is_exhaustive_over_persisted_statuses() {
        for status in MqStatus::ALL {
            let expected_kind = match status {
                MqStatus::Landed => Some(NotificationKind::QueueLanded),
                MqStatus::Ready => Some(NotificationKind::QueueReady),
                MqStatus::NeedsHuman | MqStatus::GateError | MqStatus::AgentBlocked => {
                    Some(NotificationKind::QueueNeedsHuman)
                }
                MqStatus::Deferred | MqStatus::GateFailed => Some(NotificationKind::QueueHeld),
                MqStatus::Queued
                | MqStatus::Folding
                | MqStatus::Verifying
                | MqStatus::AgentRunning => None,
            };
            let actual = step_notification(status, "feature", "reason");
            assert_eq!(
                actual.as_ref().map(|(kind, _)| *kind),
                expected_kind,
                "{status:?}"
            );

            if let Some((_, message)) = actual {
                match status {
                    MqStatus::Landed => assert_eq!(message, "merge queue: feature landed"),
                    MqStatus::Ready => {
                        assert_eq!(message, "merge queue: feature ready to land")
                    }
                    MqStatus::NeedsHuman => {
                        assert_eq!(message, "merge queue: feature needs a human — reason")
                    }
                    MqStatus::GateError | MqStatus::AgentBlocked => assert_eq!(
                        message,
                        "merge queue: feature held (environment/policy, not a code verdict): reason"
                    ),
                    MqStatus::Deferred => assert_eq!(
                        message,
                        "merge queue: feature deferred (not landed): reason"
                    ),
                    MqStatus::GateFailed => assert_eq!(
                        message,
                        "merge queue: feature gate failed (red build): reason"
                    ),
                    MqStatus::Queued
                    | MqStatus::Folding
                    | MqStatus::Verifying
                    | MqStatus::AgentRunning => {
                        unreachable!("unexpected notification for {status:?}")
                    }
                }
            }
        }
    }

    #[test]
    fn infrastructure_hold_notification_is_one_bounded_line() {
        let detail = format!("gate unavailable\n{}", "é".repeat(5_000));
        let (kind, message) = step_notification(MqStatus::GateError, "feature", &detail)
            .expect("gate errors notify the inbox");

        assert_eq!(kind, NotificationKind::QueueNeedsHuman);
        assert!(!message.contains('\n'));
        assert!(message.contains("gate unavailable"));
        assert!(!message.contains("é"));
        assert!(message.chars().count() <= 270);

        let (kind, message) =
            step_notification(MqStatus::AgentBlocked, "feature", &"é".repeat(5_000))
                .expect("agent blocks notify the inbox");

        assert_eq!(kind, NotificationKind::QueueNeedsHuman);
        assert!(message.chars().count() <= 270);
        assert!(message.ends_with('…'));
    }

    #[test]
    fn gate_failed_notification_has_a_bounded_one_line_headline() {
        let detail = format!("{}\nsecond line", "x".repeat(5_000));
        let (kind, message) = step_notification(MqStatus::GateFailed, "feature", &detail)
            .expect("red gate holds notify the inbox");
        assert_eq!(kind, NotificationKind::QueueHeld);
        assert!(!message.contains('\n'));
        assert!(message.starts_with("merge queue: feature gate failed (red build): "));
        assert!(message.chars().count() <= 270);
        assert!(message.ends_with('…'));
    }

    #[test]
    fn done_notifications_include_bookkeeping_oids_and_persistence_error() {
        let out = crate::merge_driver::DriveOutcome {
            bookkeeping_failed: vec![crate::merge_driver::RefAdvancedBookkeepingFailed {
                branch: "feature".into(),
                target: "main".into(),
                old_oid: "4babb0901f2c3d4e5f60718293a4b5c6d7e8f901".into(),
                new_oid: "1234567890123456789012345678901234567890".into(),
                error: "database locked".into(),
            }],
            persistence_errors: vec!["status write failed".into()],
            ..crate::merge_driver::DriveOutcome::default()
        };
        let notifications = done_notifications(&out);
        assert_eq!(notifications.len(), 2);
        assert_eq!(notifications[0].0, NotificationKind::QueueNeedsHuman);
        assert_eq!(
            notifications[0].1,
            "bookkeeping:main:1234567890123456789012345678901234567890"
        );
        assert!(notifications[0].2.contains(
            "4babb0901f2c3d4e5f60718293a4b5c6d7e8f901→1234567890123456789012345678901234567890"
        ));
        assert!(notifications[0].2.contains("thegn merge drain"));
        assert_eq!(notifications[1].0, NotificationKind::QueueNeedsHuman);
        assert_eq!(notifications[1].1, "persistence:status write failed");
        assert!(notifications[1].2.contains("status write failed"));
    }

    #[test]
    fn tui_persistence_notice_dedupes_exact_unread_messages_and_rearms_after_read() {
        let db = Db::open_memory().unwrap();
        let decision = thegn_core::notification_route::RouteDecision {
            record: true,
            effective_priority: thegn_core::notification::Priority::Notice,
            desktop: false,
            toast: false,
            push_sinks: Vec::new(),
            sound: None,
        };
        let kind = NotificationKind::QueueNeedsHuman;
        let source = "";
        let first = "merge queue state write failed: database is locked (retrying)";
        let second = "merge queue state write failed: database is locked";

        assert!(
            record_tui_persistence_notice(&db, kind, source, first, "", &decision)
                .unwrap()
                .is_some()
        );
        assert!(
            record_tui_persistence_notice(&db, kind, source, second, "", &decision)
                .unwrap()
                .is_some()
        );
        assert!(
            record_tui_persistence_notice(&db, kind, source, first, "", &decision)
                .unwrap()
                .is_none()
        );
        use thegn_core::store::NotificationStore as _;
        let unread = db.get_unread_notifications().unwrap();
        assert_eq!(unread.len(), 2);
        let first_id = unread
            .iter()
            .find(|notification| notification.message == first)
            .unwrap()
            .id;
        db.mark_notification_read(first_id).unwrap();
        assert!(
            record_tui_persistence_notice(&db, kind, source, first, "", &decision)
                .unwrap()
                .is_some()
        );
        assert_eq!(db.get_unread_notifications().unwrap().len(), 2);
        assert_eq!(db.get_all_notifications(10).unwrap().len(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn tui_persistence_notice_routes_transient_channels_without_an_inbox_db() {
        let mut config = thegn_core::config::NotificationsConfig::default();
        config.rules.push(thegn_core::config::NotificationRule {
            kind: Some("queue_needs_human".into()),
            route: Some(vec![
                "inbox".into(),
                "desktop".into(),
                "toast".into(),
                "sound".into(),
            ]),
            sound: Some("bell".into()),
            stop: true,
            ..Default::default()
        });
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let state = crate::notify::NotifyState::new(config, String::new(), waker);
        let event_bus = thegn_core::event_bus::EventBus::new();
        let events = event_bus.subscribe();
        let (toast_tx, mut toast_rx) = tokio::sync::mpsc::unbounded_channel();
        state.set_toast_tx(toast_tx);

        deliver_persistence_transient(
            &state,
            &event_bus,
            NotificationKind::QueueNeedsHuman,
            "",
            "merge queue state write failed: database is locked",
            "",
        );

        assert!(matches!(
            toast_rx.try_recv(),
            Ok(crate::hydrate::RefreshKind::Toast { message, .. })
                if message == "merge queue state write failed: database is locked"
        ));
        assert!(matches!(
            events.try_recv(),
            Some(thegn_core::event_bus::Event::NotificationReceived { .. })
        ));
    }

    /// THE-515 fixture: a real git repo named `acme` plus an isolated state
    /// dir, and a config whose trusted overlay for it is ambiguous.
    fn refused_acme() -> (crate::testenv::IsolatedState, std::path::PathBuf) {
        let state = crate::testenv::IsolatedState::new();
        let repo = state.root().join("acme");
        std::fs::create_dir_all(&repo).unwrap();
        #[expect(clippy::disallowed_methods)]
        let ok = thegn_core::util::git_cmd(&repo)
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success();
        assert!(ok);
        // Canonical: `main_checkout` resolves symlinks (`/var` -> `/private/var`
        // on macOS) and the overlay binding compares paths lexically.
        let repo = repo.canonicalize().unwrap();
        (state, repo)
    }

    #[test]
    fn drain_refuses_an_ambiguous_overlay_before_any_gate() {
        let (_state, repo) = refused_acme();
        let mut cfg = Config::default();
        cfg.merge_queue.enabled = true;
        cfg.workspace.insert("acme".into(), Default::default());
        cfg.workspace.insert("ACME".into(), Default::default());
        let sent = std::cell::RefCell::new(Vec::new());
        drive_blocking(&cfg, &repo, |m| sent.borrow_mut().push(m));
        let sent = sent.into_inner();
        assert_eq!(sent.len(), 1);
        assert!(matches!(&sent[0], DriveMsg::ConfigRefused(m) if m.contains("refused")));
    }

    #[test]
    fn drain_honours_the_repo_resolved_enabled_flag() {
        let (_state, repo) = refused_acme();
        let mut cfg = Config::default();
        cfg.merge_queue.enabled = true;
        let mut ws = thegn_core::config::WorkspaceConfig {
            repo_path: Some(repo.to_string_lossy().into_owned()),
            ..Default::default()
        };
        ws.merge_queue.enabled = Some(false);
        cfg.workspace.insert("acme".into(), ws);
        let sent = std::cell::RefCell::new(Vec::new());
        drive_blocking(&cfg, &repo, |m| sent.borrow_mut().push(m));
        let sent = sent.into_inner();
        assert_eq!(sent.len(), 1);
        assert!(matches!(&sent[0], DriveMsg::Failed(m) if m.contains("disabled")));
    }

    /// The panel/sidebar land, add, add-all and integrate are armed on the
    /// GLOBAL flag; each must still refuse a repo whose own
    /// `[workspace.<slug>] merge_queue.enabled = false` turned the queue off,
    /// as the CLI verbs and the drain do, before any gate or ref write.
    #[test]
    fn panel_land_add_and_integrate_honour_the_repo_resolved_enabled_flag() {
        let (_state, repo) = refused_acme();
        let mut cfg = Config::default();
        cfg.merge_queue.enabled = true;
        let mut ws = thegn_core::config::WorkspaceConfig {
            repo_path: Some(repo.to_string_lossy().into_owned()),
            ..Default::default()
        };
        ws.merge_queue.enabled = Some(false);
        cfg.workspace.insert("acme".into(), ws);
        assert!(!cfg.repo_merge_queue(&repo).enabled);

        let wt = repo.to_string_lossy().into_owned();
        assert!(
            matches!(land_ready(&cfg, &wt), DriveMsg::Failed(m) if m.contains("disabled")),
            "land must refuse a repo-disabled queue"
        );
        let added = add_worktree(&cfg, &repo);
        assert!(
            added.starts_with("Add refused") && added.contains("disabled"),
            "{added}"
        );
        let added_all = add_all(&cfg, &repo);
        assert!(
            added_all.starts_with("Add refused") && added_all.contains("disabled"),
            "{added_all}"
        );
        let folded = fold_blocking(&cfg, &repo).expect_err("integrate must refuse");
        assert!(folded.to_string().contains("disabled"), "{folded:#}");
        let shared_fold = integrate::fold_active_repo(&cfg, &repo)
            .expect_err("the shared fold entry must refuse without the handler lookup");
        assert!(
            shared_fold.to_string().contains("disabled"),
            "{shared_fold:#}"
        );
        let shared_land = match crate::cmd::land::land_branch_pinned_pulled(&cfg, &repo, None) {
            Ok(_) => panic!("the queue-aware land entry must refuse without the handler lookup"),
            Err(error) => error,
        };
        assert!(
            shared_land.to_string().contains("disabled"),
            "{shared_land:#}"
        );
    }

    #[test]
    fn failed_fold_summary_never_claims_integration_completed() {
        assert_eq!(
            fold_summary(0, 0, false),
            "Integration incomplete: 0 landed"
        );
        assert_eq!(
            fold_summary(1, 2, false),
            "Integration incomplete: 1 landed, 2 deferred"
        );
        assert_eq!(fold_summary(1, 0, true), "Integrated: 1 landed");
    }

    fn row(worktree: &str, status: &str) -> thegn_core::db::MergeQueueRow {
        thegn_core::db::MergeQueueRow {
            worktree: worktree.into(),
            branch: format!("b-{status}"),
            target_branch: "main".into(),
            status: status.into(),
            queued_at: 1,
            updated_at: 1,
            result_oid: None,
            conflict_paths: None,
            error_detail: None,
            location: String::new(),
            agent_attempts: 0,
            isolated: false,
        }
    }

    /// `l` at visible cursor 0 under a pipeline lane acts on the lane's row
    /// (queued, refused), not the unfiltered first row (ready, would land).
    #[test]
    fn section_key_uses_the_lane_scoped_row() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let mut model = crate::chrome::FrameModel::default();
        model.panel.merge_queue = vec![row("/wt/a", "ready"), row("/wt/b", "queued")];
        model.dispatches.rows = vec![thegn_core::issue::AgentDispatch {
            id: 1,
            issue_id: "THE-ISO-1".to_string(),
            worktree_path: "/wt/b".to_string(),
            agent_name: "worker".to_string(),
            dispatched_at_ms: 1_000,
            status: thegn_core::issue::AgentDispatchStatus::Running,
            stage: Some("code".to_string()),
            parent_id: None,
            session_id: None,
            artifact_path: None,
            note: None,
            chunk_path: None,
            report: None,
            exit_code: None,
            exited_at_ms: None,
        }];
        model.dispatches.lanes = crate::sidebar_pipeline::lanes(&model.dispatches.rows);
        let keys: Vec<String> = model
            .dispatches
            .lanes
            .iter()
            .map(|l| l.key.clone())
            .collect();
        assert!(crate::panel::scope::set_pipeline_lane(
            Some("THE-ISO-1"),
            &keys
        ));

        let mut cfg = Config::default();
        cfg.merge_queue.enabled = true;
        let (refresh_tx, _refresh_rx) = tokio_mpsc::unbounded_channel();
        let (drive_tx, _drive_rx) = tokio_mpsc::unbounded_channel();
        let mut fold_inflight = true;
        let mut toasts = Toasts::default();
        let mut guard = crate::panel::confirm::TwoPress::default();
        let handled = section_key(
            'l',
            0,
            MqKeyCtx {
                model: &mut model,
                cfg: &cfg,
                active_wt: PathBuf::from("/wt/b"),
                refresh_tx: &refresh_tx,
                waker: &waker,
                drive_tx: &drive_tx,
                fold_inflight: &mut fold_inflight,
                toasts: &mut toasts,
                guard: &mut guard,
                now: Instant::now(),
            },
        );
        crate::panel::scope::set_pipeline_lane(None, &[]);
        assert!(handled);
        assert_eq!(
            model.status,
            "Merge queue: only a ready (gated green) branch can be landed"
        );
    }

    /// On a remote connection the paths are the server's. There is no tokio
    /// runtime here, so any entry point that still spawned local work panics.
    #[test]
    fn remote_connection_refuses_every_queue_mutation_before_local_work() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let _state = crate::testenv::IsolatedState::with_env(&[
            ("THEGN_CONTROL_ADDR", "127.0.0.1:4242"),
            ("THEGN_CONTROL_TOKEN", "fixture-scoped-token"),
        ]);
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let mut cfg = Config::default();
        cfg.merge_queue.enabled = true;
        let (refresh_tx, _refresh_rx) = tokio_mpsc::unbounded_channel();
        let (drive_tx, _drive_rx) = tokio_mpsc::unbounded_channel();
        let (fold_tx, _fold_rx) = tokio_mpsc::unbounded_channel();
        let path = PathBuf::from("/wt/a");
        let mut fold_inflight = false;

        let mut toasts = Toasts::default();
        dispatch_sweep_merged(
            true,
            &mut toasts,
            cfg.clone(),
            path.clone(),
            crate::merge_sweep::SweepNotify {
                refresh_tx: refresh_tx.clone(),
                waker: waker.clone(),
                report_empty: true,
            },
        );
        dispatch_integrate(
            true,
            &mut fold_inflight,
            &mut toasts,
            &fold_tx,
            &waker,
            cfg.clone(),
            path.clone(),
        );
        dispatch_drain(
            true,
            &mut fold_inflight,
            &mut toasts,
            &drive_tx,
            &waker,
            cfg.clone(),
            path.clone(),
        );
        assert!(!fold_inflight);
        let lines = toasts.lines();
        assert_eq!(lines.len(), 3);
        for (line, action) in lines.iter().zip([
            "Sweeping merged worktrees",
            "Integrating",
            "Draining merge queue",
        ]) {
            let shown = format!("{line:?}");
            let refusal = format!("{action} is not available on a remote connection");
            assert!(shown.contains(&refusal), "{shown}");
        }

        let refusal = "Changing the merge queue is not available on a remote connection";
        let mut model = crate::chrome::FrameModel::default();
        model.panel.merge_queue = vec![row("/wt/a", "ready"), row("/wt/b", "gate_failed")];
        let mut toasts = Toasts::default();
        let mut guard = crate::panel::confirm::TwoPress::default();
        for (key, cursor) in [
            ('a', 0),
            ('A', 0),
            ('x', 0),
            ('l', 0),
            ('r', 1),
            ('c', 0),
            ('D', 0),
        ] {
            model.status.clear();
            assert!(section_key(
                key,
                cursor,
                MqKeyCtx {
                    model: &mut model,
                    cfg: &cfg,
                    active_wt: path.clone(),
                    refresh_tx: &refresh_tx,
                    waker: &waker,
                    drive_tx: &drive_tx,
                    fold_inflight: &mut fold_inflight,
                    toasts: &mut toasts,
                    guard: &mut guard,
                    now: Instant::now(),
                },
            ));
            assert_eq!(model.status, refusal, "panel key {key}");
        }
        for action in [
            SidebarMq::Add,
            SidebarMq::Remove,
            SidebarMq::Land,
            SidebarMq::Retry,
            SidebarMq::AddAll,
            SidebarMq::Clear,
            SidebarMq::Drain,
        ] {
            model.status.clear();
            sidebar_action(
                action,
                MqKeyCtx {
                    model: &mut model,
                    cfg: &cfg,
                    active_wt: path.clone(),
                    refresh_tx: &refresh_tx,
                    waker: &waker,
                    drive_tx: &drive_tx,
                    fold_inflight: &mut fold_inflight,
                    toasts: &mut toasts,
                    guard: &mut guard,
                    now: Instant::now(),
                },
            );
            assert_eq!(model.status, refusal, "sidebar {action:?}");
        }
        assert!(!fold_inflight);
        assert!(toasts.is_empty());
        let statuses: Vec<&str> = model
            .panel
            .merge_queue
            .iter()
            .map(|r| r.status.as_str())
            .collect();
        assert_eq!(statuses, ["ready", "gate_failed"]);
    }

    #[test]
    fn add_all_reports_non_refusal_enqueue_failures() {
        let candidates: std::collections::BTreeMap<String, String> = [
            ("ok".to_string(), "/wt/ok".to_string()),
            ("gated".to_string(), "/wt/gated".to_string()),
            ("broken".to_string(), "/wt/broken".to_string()),
        ]
        .into_iter()
        .collect();
        let tally = enqueue_candidates(&candidates, |branch, wt| match branch {
            "ok" => Ok(()),
            "gated" => Err(anyhow::Error::new(
                thegn_core::pipeline_merge_admission::PipelineMergeRefused {
                    worktree: wt.to_string(),
                    row: 7,
                    reason: "dispatch still running".into(),
                    gate_hint: false,
                },
            )),
            _ => Err(anyhow::anyhow!("database is locked")),
        });
        assert_eq!(tally.queued, 1);
        assert_eq!(tally.pipeline_refusals.len(), 1);
        assert_eq!(
            tally.failures,
            vec!["broken: database is locked".to_string()]
        );

        let message = add_all_message(&tally, 0);
        assert!(
            message.starts_with("Queued 1; 1 refused; 1 failed; 0 dirty skipped"),
            "{message}"
        );
        assert!(message.contains("dispatch still running"), "{message}");
        assert!(message.contains("broken: database is locked"), "{message}");
        assert!(
            message.len() <= 768,
            "message is unbounded: {} bytes",
            message.len()
        );

        let fitted = crate::statusbar_fit::fit(
            vec![(
                crate::chrome::BarItemId::Widget("status".into()),
                vec![crate::seg::seg(
                    crate::seg::Tok::Slot(crate::chrome::S::Dim),
                    message.clone(),
                )],
            )],
            80,
        );
        let fitted_status = fitted[0]
            .1
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<String>();
        assert!(fitted_status.starts_with("Queued 1; 1 refused; 1 failed"));
    }

    #[test]
    fn retry_rearms_only_the_matching_saved_row_and_preserves_its_target() {
        let db = Db::open_memory().unwrap();
        db.enqueue_merge("/wt/feature", "feature", "main").unwrap();
        db.update_merge_status("/wt/feature", "deferred", None, None, Some("gate failed"))
            .unwrap();
        let saved = db.list_merge_queue().unwrap().remove(0);

        assert_eq!(
            db.retry_held_merge_entry_if_matches(&saved).unwrap(),
            thegn_core::store::MergeRetryOutcome::Rearmed
        );
        let rearmed = db.list_merge_queue().unwrap().remove(0);
        assert_eq!(rearmed.target_branch, "main");
        assert_eq!(rearmed.branch, "feature");
        assert_eq!(rearmed.status, "queued");

        db.update_merge_status("/wt/feature", "deferred", None, None, None)
            .unwrap();
        let removed_snapshot = db.list_merge_queue().unwrap().remove(0);
        db.remove_merge_entry("/wt/feature").unwrap();
        assert_eq!(
            db.retry_held_merge_entry_if_matches(&removed_snapshot)
                .unwrap(),
            thegn_core::store::MergeRetryOutcome::NotQueued
        );
        assert!(db.list_merge_queue().unwrap().is_empty());

        db.enqueue_merge("/wt/feature", "replacement", "other-target")
            .unwrap();
        db.update_merge_status("/wt/feature", "deferred", None, None, None)
            .unwrap();
        let stale_snapshot = removed_snapshot;
        assert_eq!(
            db.retry_held_merge_entry_if_matches(&stale_snapshot)
                .unwrap(),
            thegn_core::store::MergeRetryOutcome::Stale
        );
        let replacement = db.list_merge_queue().unwrap().remove(0);
        assert_eq!(replacement.branch, "replacement");
        assert_eq!(replacement.target_branch, "other-target");
        assert_eq!(replacement.status, "deferred");
    }

    #[test]
    fn retry_distinguishes_projected_rows_from_saved_rows_missing_a_target() {
        let db = Db::open_memory().unwrap();
        let projected = row("/wt/projected", "deferred");
        assert_eq!(
            db.retry_held_merge_entry_if_matches(&projected).unwrap(),
            thegn_core::store::MergeRetryOutcome::NotQueued
        );

        db.enqueue_merge("/wt/saved", "saved", "").unwrap();
        db.update_merge_status("/wt/saved", "deferred", None, None, None)
            .unwrap();
        let saved = db.list_merge_queue().unwrap().remove(0);
        assert!(saved.target_branch.is_empty());
        assert_eq!(
            db.retry_held_merge_entry_if_matches(&saved).unwrap(),
            thegn_core::store::MergeRetryOutcome::MissingTarget
        );
    }

    #[test]
    fn clear_landed_needs_two_presses() {
        let rows = vec![row("/wt/a", "landed"), row("/wt/b", "landed")];
        let t0 = Instant::now();
        let mut guard = crate::panel::confirm::TwoPress::default();
        let prompt = clear_gate(&rows, &mut guard, "repo", t0).unwrap_err();
        assert!(prompt.contains("2 landed row(s)"));
        assert!(prompt.contains("repo policy controls worktree sweeping"));
        assert!(
            clear_gate(
                &rows,
                &mut guard,
                "repo",
                t0 + std::time::Duration::from_secs(1)
            )
            .is_ok()
        );
    }

    #[test]
    fn drive_terminal_guard_reports_unexpected_worker_unwind() {
        let mut messages = Vec::new();
        let result = {
            let mut send = |message: DriveMsg| messages.push(message);
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _terminal = DriveTerminalGuard::new(&mut send);
                panic!("worker panic");
            }))
        };

        assert!(result.is_err());
        assert!(matches!(
            messages.as_slice(),
            [DriveMsg::Failed(message)] if message == "worker ended unexpectedly"
        ));
    }

    #[test]
    fn drive_terminal_guard_does_not_report_failure_after_terminal_message() {
        let mut messages = Vec::new();
        {
            let mut send = |message: DriveMsg| messages.push(message);
            let mut terminal = DriveTerminalGuard::new(&mut send);
            terminal.send(DriveMsg::Failed("expected failure".into()));
        }

        assert!(matches!(
            messages.as_slice(),
            [DriveMsg::Failed(message)] if message == "expected failure"
        ));
    }

    #[test]
    fn drive_worker_panic_clears_inflight_through_channel_drain() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let cfg = Config::default();
        let notify = crate::notify::NotifyState::new(
            cfg.notifications.clone(),
            String::new(),
            waker.clone(),
        );
        let event_bus = thegn_core::event_bus::EventBus::new();
        let session = crate::session::Session::default();
        let mut model = crate::chrome::FrameModel::default();
        let mut toasts = Toasts::default();
        let mut fold_inflight = true;
        let mut want_model_refresh = false;
        let mut dirty = false;
        let mut loop_perf = crate::perf::LoopPerf::new();
        let (tx, mut rx) = tokio_mpsc::unbounded_channel();
        let result = {
            let mut send = |message| {
                tx.send(message).unwrap();
            };
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                with_drive_terminal(&mut send, |_| panic!("worker panic"));
            }))
        };

        assert!(result.is_err());
        assert!(!drain_drive_msgs(
            &mut rx,
            &mut DrainCtx {
                model: &mut model,
                toasts: &mut toasts,
                notify_state: &notify,
                event_bus: &event_bus,
                fold_inflight: &mut fold_inflight,
                want_model_refresh: &mut want_model_refresh,
                dirty: &mut dirty,
                loop_perf: &mut loop_perf,
                session: &session,
                waker: &waker,
            },
            &mut fresh_budget(),
            &mut 0usize,
        ));
        assert!(!fold_inflight);
        assert_eq!(model.status, "Merge queue: worker ended unexpectedly");
    }

    #[test]
    fn note_resolves_the_status() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let cfg = Config::default();
        let notify = crate::notify::NotifyState::new(
            cfg.notifications.clone(),
            String::new(),
            waker.clone(),
        );
        let event_bus = thegn_core::event_bus::EventBus::new();
        let session = crate::session::Session::default();
        let mut model = crate::chrome::FrameModel::default();
        let mut toasts = Toasts::default();
        let mut fold_inflight = false;
        let mut want_model_refresh = false;
        let mut dirty = false;
        let mut loop_perf = crate::perf::LoopPerf::new();
        let (tx, mut rx) = tokio_mpsc::unbounded_channel();
        let note = "Skipped main — that's the target branch".to_string();
        tx.send(DriveMsg::Note(note.clone())).unwrap();
        assert!(!drain_drive_msgs(
            &mut rx,
            &mut DrainCtx {
                model: &mut model,
                toasts: &mut toasts,
                notify_state: &notify,
                event_bus: &event_bus,
                fold_inflight: &mut fold_inflight,
                want_model_refresh: &mut want_model_refresh,
                dirty: &mut dirty,
                loop_perf: &mut loop_perf,
                session: &session,
                waker: &waker,
            },
            &mut fresh_budget(),
            &mut 0usize,
        ));
        assert_eq!(model.status, note);
    }

    #[test]
    fn drive_failed_and_done_resolve_status() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let cfg = Config::default();
        let notify = crate::notify::NotifyState::new(
            cfg.notifications.clone(),
            String::new(),
            waker.clone(),
        );
        let event_bus = thegn_core::event_bus::EventBus::new();
        let session = crate::session::Session::default();

        let status_after = |message| {
            let mut model = crate::chrome::FrameModel::default();
            let mut toasts = Toasts::default();
            let mut fold_inflight = false;
            let mut want_model_refresh = false;
            let mut dirty = false;
            let mut loop_perf = crate::perf::LoopPerf::new();
            let (tx, mut rx) = tokio_mpsc::unbounded_channel();
            tx.send(message).unwrap();
            assert!(!drain_drive_msgs(
                &mut rx,
                &mut DrainCtx {
                    model: &mut model,
                    toasts: &mut toasts,
                    notify_state: &notify,
                    event_bus: &event_bus,
                    fold_inflight: &mut fold_inflight,
                    want_model_refresh: &mut want_model_refresh,
                    dirty: &mut dirty,
                    loop_perf: &mut loop_perf,
                    session: &session,
                    waker: &waker,
                },
                &mut fresh_budget(),
                &mut 0usize,
            ));
            model.status
        };

        assert_eq!(status_after(DriveMsg::Failed("x".into())), "Merge queue: x");
        let outcome = DriveOutcome::default();
        assert_eq!(
            status_after(DriveMsg::Done(outcome.clone())),
            drive_summary(&outcome).0
        );
    }

    /// A real-clock budget with the loop's deadline, as `run.rs` builds one.
    fn fresh_budget() -> crate::ingress_budget::IterationBudget {
        crate::ingress_budget::IterationBudget::new(
            Instant::now(),
            crate::ingress_budget::LOOP_DEADLINE,
            false,
        )
    }

    /// A budget whose deadline cannot expire mid-test, so the message cap is
    /// the only bound being measured.
    fn roomy_budget() -> crate::ingress_budget::IterationBudget {
        crate::ingress_budget::IterationBudget::new(
            Instant::now(),
            std::time::Duration::from_secs(3600),
            false,
        )
    }

    /// Run `f` against a throwaway drain context (the waker needs a pty, so
    /// this is a no-op where the test support has none).
    fn with_drive_ctx(f: impl FnOnce(&mut DrainCtx<'_>)) {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let cfg = Config::default();
        let notify = crate::notify::NotifyState::new(
            cfg.notifications.clone(),
            String::new(),
            waker.clone(),
        );
        let event_bus = thegn_core::event_bus::EventBus::new();
        let session = crate::session::Session::default();
        let mut model = crate::chrome::FrameModel::default();
        let mut toasts = Toasts::default();
        let mut fold_inflight = false;
        let mut want_model_refresh = false;
        let mut dirty = false;
        let mut loop_perf = crate::perf::LoopPerf::new();
        f(&mut DrainCtx {
            model: &mut model,
            toasts: &mut toasts,
            notify_state: &notify,
            event_bus: &event_bus,
            fold_inflight: &mut fold_inflight,
            want_model_refresh: &mut want_model_refresh,
            dirty: &mut dirty,
            loop_perf: &mut loop_perf,
            session: &session,
            waker: &waker,
        });
    }

    #[test]
    fn drive_drain_is_bounded_per_call_and_lossless_in_order() {
        with_drive_ctx(|ctx| {
            let cap = crate::ingress_budget::MERGE_DRIVE_SOURCE.limits.max_msgs;
            assert_eq!(cap, 64);
            let total = 200usize;
            let (tx, mut rx) = tokio_mpsc::unbounded_channel();
            for i in 0..total {
                assert!(tx.send(DriveMsg::Note(format!("note {i}"))).is_ok());
            }
            let mut rotation = 0usize;

            // One call applies exactly the cap and reports more pending.
            assert!(drain_drive_msgs(
                &mut rx,
                ctx,
                &mut roomy_budget(),
                &mut rotation
            ));
            assert_eq!(rx.len(), total - cap);
            assert_eq!(ctx.model.status, format!("note {}", cap - 1));
            assert!(*ctx.dirty);

            // Later calls drain the rest in order, nothing dropped.
            let mut applied = cap;
            loop {
                let before = rx.len();
                let more = drain_drive_msgs(&mut rx, ctx, &mut roomy_budget(), &mut rotation);
                let taken = before - rx.len();
                assert_eq!(taken, cap.min(before));
                applied += taken;
                assert_eq!(ctx.model.status, format!("note {}", applied - 1));
                assert_eq!(more, !rx.is_empty());
                if !more {
                    break;
                }
            }
            assert_eq!(applied, total);
            assert!(rx.is_empty());
        });
    }

    #[test]
    fn drive_drain_of_empty_receiver_reports_nothing_and_does_not_tick() {
        with_drive_ctx(|ctx| {
            let was_on = crate::perf::enabled();
            crate::perf::set_enabled(true);
            let (tx, mut rx) = tokio_mpsc::unbounded_channel::<DriveMsg>();
            let mut rotation = 0usize;
            assert!(!drain_drive_msgs(
                &mut rx,
                ctx,
                &mut fresh_budget(),
                &mut rotation
            ));
            assert_eq!(ctx.loop_perf.items(crate::perf::WakeSource::Fold), 0);
            assert!(!*ctx.dirty);
            assert!(ctx.model.status.is_empty());

            // One message ticks exactly once (the per-message tick stays).
            assert!(tx.send(DriveMsg::Note("one".into())).is_ok());
            assert!(!drain_drive_msgs(
                &mut rx,
                ctx,
                &mut fresh_budget(),
                &mut rotation
            ));
            assert_eq!(ctx.loop_perf.items(crate::perf::WakeSource::Fold), 1);
            crate::perf::set_enabled(was_on);
        });
    }

    #[test]
    fn drive_drain_with_spent_clock_still_takes_one_message() {
        with_drive_ctx(|ctx| {
            use crate::ingress_budget::{IterationBudget, LOOP_DEADLINE};
            let start = Instant::now();
            let mut spent = IterationBudget::new(start - LOOP_DEADLINE * 2, LOOP_DEADLINE, false);
            let (tx, mut rx) = tokio_mpsc::unbounded_channel();
            for i in 0..3 {
                assert!(tx.send(DriveMsg::Note(format!("note {i}"))).is_ok());
            }
            let mut rotation = 0usize;
            assert!(drain_drive_msgs(&mut rx, ctx, &mut spent, &mut rotation));
            assert_eq!(rx.len(), 2);
            assert_eq!(ctx.model.status, "note 0");
        });
    }

    #[test]
    fn key_matrix_resolves_by_row_status() {
        use MqAction::{AddAll, AddCurrent, ClearLanded, Drain, Land, Remove, Retry};
        // Row-independent keys.
        for (k, want) in [
            ('a', AddCurrent),
            ('A', AddAll),
            ('D', Drain),
            ('c', ClearLanded),
        ] {
            assert_eq!(row_action_for(k, None), Ok(want), "{k}");
            assert_eq!(row_action_for(k, Some("queued")), Ok(want), "{k}");
        }
        // Land: ready only.
        assert_eq!(row_action_for('l', Some("ready")), Ok(Land));
        assert!(row_action_for('l', Some("queued")).is_err());
        assert!(row_action_for('l', None).is_err());
        // Retry: every typed held status and no runnable/settled status.
        for status in MqStatus::ALL {
            assert_eq!(
                row_action_for('r', Some(status.as_str())),
                if status.is_held() {
                    Ok(Retry)
                } else {
                    Err(
                        "Merge queue: retry applies to held rows (deferred, gate-failed, gate error, agent-blocked, needs-human)",
                    )
                },
                "{}",
                status.as_str()
            );
        }
        assert!(row_action_for('r', Some("landed")).is_err());
        assert!(row_action_for('r', Some("unknown-status")).is_err());
        // Remove: any row, but a row is required.
        assert_eq!(row_action_for('x', Some("landed")), Ok(Remove));
        assert!(row_action_for('x', None).is_err());
        // Unknown keys are unconsumed (empty hint).
        assert_eq!(row_action_for('z', None), Err(""));
    }

    #[test]
    fn apply_step_patches_row_in_place() {
        let mut panel = crate::panel::PanelData::default();
        panel.merge_queue.push(row("/wt/a", "queued"));

        apply_step(
            &mut panel,
            "/wt/a",
            "b-queued",
            "folding",
            &MergeStatusFields::default(),
        );
        assert_eq!(panel.merge_queue[0].status, "folding");

        apply_step(
            &mut panel,
            "/wt/a",
            "b-queued",
            "deferred",
            &MergeStatusFields {
                conflict_paths: Some("src/a.rs\nsrc/b.rs".into()),
                ..Default::default()
            },
        );
        assert_eq!(panel.merge_queue[0].status, "deferred");
        assert_eq!(
            panel.merge_queue[0].conflict_paths.as_deref(),
            Some("src/a.rs\nsrc/b.rs")
        );

        apply_step(
            &mut panel,
            "/wt/a",
            "b-queued",
            "landed",
            &MergeStatusFields {
                result_oid: Some("abc123".into()),
                ..Default::default()
            },
        );
        assert_eq!(panel.merge_queue[0].status, "landed");
        assert_eq!(panel.merge_queue[0].result_oid.as_deref(), Some("abc123"));
        // Landing clears the failure details.
        assert!(panel.merge_queue[0].conflict_paths.is_none());
        assert!(panel.merge_queue[0].error_detail.is_none());
    }

    #[test]
    fn held_steps_replace_stale_result_conflict_and_error_independently() {
        let mut panel = crate::panel::PanelData::default();
        panel.merge_queue.push(row("/wt/a", "deferred"));
        for status in ["gate_error", "agent_blocked", "deferred", "needs_human"] {
            panel.merge_queue[0].result_oid = Some("stale-result".into());
            panel.merge_queue[0].conflict_paths = Some("stale-conflict".into());
            panel.merge_queue[0].error_detail = Some("stale-error".into());
            let fields = MergeStatusFields {
                error_detail: Some("current infrastructure reason".into()),
                ..Default::default()
            };
            apply_step(&mut panel, "/wt/a", "feature", status, &fields);
            let row = &panel.merge_queue[0];
            assert_eq!(row.status, status);
            assert!(row.result_oid.is_none() && row.conflict_paths.is_none());
            assert_eq!(row.error_detail, fields.error_detail);
        }
    }

    #[test]
    fn gate_error_only_and_mixed_drains_are_not_successful_or_empty() {
        let mut out = DriveOutcome {
            gate_error: vec!["held".into()],
            ..Default::default()
        };
        for _ in 0..2 {
            let (message, success) = drive_summary(&out);
            assert!(!success);
            assert!(message.contains("1 gate errors"));
            assert!(!message.contains("nothing to drain"));
            out.landed.push("landed".into());
        }
        assert_eq!(
            drive_summary(&DriveOutcome::default()),
            ("Merge queue: nothing to drain".into(), true)
        );
        assert!(
            drive_summary(&DriveOutcome {
                landed: vec!["ok".into()],
                ..Default::default()
            })
            .1
        );
        assert!(
            !drive_summary(&DriveOutcome {
                deferred: vec!["agent-blocked".into()],
                ..Default::default()
            })
            .1
        );
    }

    #[test]
    fn apply_step_materializes_a_missing_row() {
        let mut panel = crate::panel::PanelData::default();
        apply_step(
            &mut panel,
            "/wt/new",
            "feat",
            "agent_running",
            &MergeStatusFields {
                error_detail: Some("agent fixing (1/2)".into()),
                ..Default::default()
            },
        );
        assert_eq!(panel.merge_queue.len(), 1);
        let r = &panel.merge_queue[0];
        assert_eq!(
            (r.worktree.as_str(), r.branch.as_str()),
            ("/wt/new", "feat")
        );
        assert_eq!(r.status, "agent_running");
        assert_eq!(r.error_detail.as_deref(), Some("agent fixing (1/2)"));
    }

    #[test]
    fn refused_conflict_rows_need_a_human() {
        assert_eq!(conflict_row_status(Some("x")), MqStatus::NeedsHuman);
        assert_eq!(conflict_row_status(None), MqStatus::Deferred);
    }

    fn in_app_git(repo: &Path, args: &[&str]) -> String {
        #[expect(clippy::disallowed_methods, reason = "the test fixture invokes git")]
        let output = thegn_core::util::git_cmd(repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn in_app_queue() -> (crate::testenv::IsolatedState, PathBuf, PathBuf) {
        let state = crate::testenv::IsolatedState::new();
        let repo = state.root().join("repo");
        let feature = state.root().join("feature");
        std::fs::create_dir_all(&repo).unwrap();
        in_app_git(&repo, &["init", "-q", "-b", "main"]);
        in_app_git(&repo, &["config", "user.name", "Merge Queue Test"]);
        in_app_git(
            &repo,
            &["config", "user.email", "merge-queue@example.invalid"],
        );
        in_app_git(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("base.txt"), "base\n").unwrap();
        in_app_git(&repo, &["add", "base.txt"]);
        in_app_git(
            &repo,
            &["-c", "commit.gpgsign=false", "commit", "-qm", "base"],
        );
        let feature_arg = feature.to_str().unwrap().to_owned();
        in_app_git(
            &repo,
            &["worktree", "add", "-q", "-b", "feat", &feature_arg, "main"],
        );
        std::fs::write(feature.join("feat.txt"), "feature\n").unwrap();
        in_app_git(&feature, &["add", "feat.txt"]);
        in_app_git(
            &feature,
            &["-c", "commit.gpgsign=false", "commit", "-qm", "feature"],
        );

        let root = repo.canonicalize().unwrap();
        let feature = feature.canonicalize().unwrap();
        let db = Db::open().unwrap();
        db.put_worktree(
            "feat",
            root.to_str().unwrap(),
            feature.to_str().unwrap(),
            "feat",
            None,
            None,
        )
        .unwrap();
        db.enqueue_merge(feature.to_str().unwrap(), "feat", "main")
            .unwrap();
        (state, root, feature)
    }

    fn hold_in_app_row(root: &Path, feature: &Path) -> (Db, thegn_core::store::MergeClaim) {
        let holder = Db::open().unwrap();
        holder
            .set_merge_agent_attempts(feature.to_str().unwrap(), 1)
            .unwrap();
        let claim = holder
            .admit_merge_claim(&thegn_core::store::MergeClaimRequest {
                worktree: feature.to_str().unwrap().to_owned(),
                branch: "feat".into(),
                repo_root: root.to_str().unwrap().to_owned(),
                target_branch: "main".into(),
                location: String::new(),
                expected_status: "queued".into(),
                lease_until_ms: thegn_core::util::now_ms() + 60_000,
                owner_hint: Some("cli-drain".into()),
            })
            .unwrap()
            .expect("holder acquires the queue row");
        (holder, claim)
    }

    fn in_app_drain_config() -> Config {
        Config {
            merge_queue: thegn_core::config::MergeQueueConfig {
                enabled: true,
                gate_on: false,
                organize_folders: false,
                target_branch: "main".into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn drain_messages(cfg: &Config, root: &Path) -> Vec<DriveMsg> {
        let sent = std::cell::RefCell::new(Vec::new());
        drive_blocking(cfg, root, |message| sent.borrow_mut().push(message));
        sent.into_inner()
    }

    fn done_outcome(messages: &[DriveMsg]) -> &DriveOutcome {
        assert_eq!(
            messages
                .iter()
                .filter(|message| matches!(message, DriveMsg::Done(_)))
                .count(),
            1,
            "in-app drain sends exactly one Done message"
        );
        assert!(matches!(messages.last(), Some(DriveMsg::Done(_))));
        match messages.last().unwrap() {
            DriveMsg::Done(outcome) => outcome,
            _ => unreachable!("last message was checked to be Done"),
        }
    }

    #[test]
    fn in_app_drain_skips_a_row_claimed_by_another_drain() {
        let (_state, root, feature) = in_app_queue();
        let (holder, _claim) = hold_in_app_row(&root, &feature);
        let before_row = holder.list_merge_queue().unwrap().remove(0);
        let before_claim = holder
            .observe_merge_claim(feature.to_str().unwrap())
            .unwrap()
            .unwrap();
        let before_main = in_app_git(&root, &["rev-parse", "refs/heads/main"]);

        let messages = drain_messages(&in_app_drain_config(), &root);
        let outcome = done_outcome(&messages);
        assert!(
            !messages.iter().any(|message| matches!(
                message,
                DriveMsg::Step { worktree, .. } if worktree == feature.to_str().unwrap()
            )),
            "held row must not produce a progress step"
        );
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("claimed by another drain"))
        );
        assert!(outcome.landed.is_empty());
        assert!(outcome.ready.is_empty());
        let after_row = holder.list_merge_queue().unwrap().remove(0);
        assert_eq!(after_row.status, "queued");
        assert_eq!(after_row.agent_attempts, before_row.agent_attempts);
        assert_eq!(
            in_app_git(&root, &["rev-parse", "refs/heads/main"]),
            before_main
        );
        let after_claim = holder
            .observe_merge_claim(feature.to_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(after_claim.generation, before_claim.generation);
        assert_ne!(after_claim.phase, "unclaimed");
        assert_eq!(after_claim.owner_hint, before_claim.owner_hint);
    }

    #[test]
    fn in_app_drain_leaves_the_claim_owner_able_to_settle() {
        let (_state, root, feature) = in_app_queue();
        let (holder, claim) = hold_in_app_row(&root, &feature);
        let admitted = holder
            .observe_merge_claim(feature.to_str().unwrap())
            .unwrap()
            .unwrap();

        let messages = drain_messages(&in_app_drain_config(), &root);
        let outcome = done_outcome(&messages);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("claimed by another drain"))
        );
        assert!(!messages.iter().any(|message| matches!(
            message,
            DriveMsg::Step { worktree, .. } if worktree == feature.to_str().unwrap()
        )));
        let held = holder
            .observe_merge_claim(feature.to_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(held.generation, admitted.generation);
        assert_ne!(held.phase, "unclaimed");
        let settled = holder.settle_merge_claim_no_child(&claim).unwrap();
        holder.release_merge_claim(&settled).unwrap();

        let released = holder
            .observe_merge_claim(feature.to_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(released.phase, "unclaimed");
        assert_eq!(released.generation, admitted.generation);
    }

    #[test]
    fn in_app_drain_admits_the_row_after_the_owner_releases() {
        let (_state, root, feature) = in_app_queue();
        let (holder, claim) = hold_in_app_row(&root, &feature);
        let admitted = holder
            .observe_merge_claim(feature.to_str().unwrap())
            .unwrap()
            .unwrap();

        let first_messages = drain_messages(&in_app_drain_config(), &root);
        let first_outcome = done_outcome(&first_messages);
        assert!(
            first_outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("claimed by another drain"))
        );
        let held = holder
            .observe_merge_claim(feature.to_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(held.generation, admitted.generation);
        assert_ne!(held.phase, "unclaimed");
        let settled = holder.settle_merge_claim_no_child(&claim).unwrap();
        holder.release_merge_claim(&settled).unwrap();

        let feature_tip = in_app_git(&feature, &["rev-parse", "HEAD"]);
        let second_messages = drain_messages(&in_app_drain_config(), &root);
        assert!(second_messages.iter().any(|message| matches!(
            message,
            DriveMsg::Step { worktree, .. } if worktree == feature.to_str().unwrap()
        )));
        let second_outcome = done_outcome(&second_messages);
        assert!(
            !second_outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("claimed by another drain"))
        );
        let after = holder
            .observe_merge_claim(feature.to_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(after.phase, "unclaimed");
        assert_eq!(after.generation, admitted.generation + 1);
        // The fold may land or stop at another reported status; only assert the
        // ref movement when the drain reports a successful land: the fold
        // commit sits on top, so the feature tip must be an ancestor of main.
        if second_outcome.landed.iter().any(|branch| branch == "feat") {
            assert_eq!(
                in_app_git(&root, &["merge-base", "refs/heads/main", &feature_tip]),
                feature_tip
            );
        }
    }
}
