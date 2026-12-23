//! The daemon's headless exit observer and transport-error retry policy
//! (THE-86/THE-121). `pty_drain` sees adopted panes only; every daemon session
//! emits `SessionExit`, so this task stamps the matching roster row for both
//! successful and failed headless workers. On a nonzero exit, terminal screen
//! text is ignored; retries require trusted typed evidence bound to the run.
//!
//! # Scope rules (who the observer may act on)
//!
//! - **Nonzero exits only.** Exit 0 is the artifact gate's verdict to make and
//!   never enters this failure path.
//! - **No attached clients at exit.** An adopted/grafted pane or a human
//!   attach means someone was watching, and the pane path or the human owns
//!   the verdict. The count is read from the tombstone (recorded by the actor
//!   at burial) — one lock-scope read, no polling, no race with the actor's
//!   teardown.
//! - **Pipeline rows in flight only.** A row the pane path or the Lead already
//!   closed is terminal and never touched.
//! - **Still parked at relaunch time.** The backoff sleeps up to a minute
//!   between the park and the relaunch; a verdict the Lead writes on the row
//!   in that window is newer than the retry plan, so the row is re-read after
//!   the sleep and only a row still `waiting_human` is relaunched.
//!
//! # This observer can park a row but never finish one
//!
//! An untrusted or unavailable exit category parks the SAME roster row in
//! `waiting_human` with a note — never `done`, never `failed`. The current
//! `SessionExit` has no typed category, so every nonzero exit takes that path.
//! If a future trusted transport category enables retry, it re-stamps the row's
//! session and artifact and moves it back to `running` in one expected-state
//! update: one row cycling through attempts, not a chain of rows. This task
//! never uses terminal text to make that decision or turn a guess into a verdict.
//!
//! The daemon as a whole now has exactly one narrow exception, in
//! `pipeline_reaper`: it may close a row on `CloseDone`, which fires
//! only when the artifact is committed, git-tracked, AND a report is filed —
//! the same gate `dispatch set-status done` enforces. That is arithmetic on
//! recorded facts rather than inference, which is precisely what separates it
//! from this module. Everything else there is still parked, never failed.
//!
//! # Retry semantics: exact resume, cold restart, never continue-latest
//!
//! - **Exact resume**: the row's CURRENT-generation `native_session_id`
//!   (v72, recorded by a CAS on row + session + `run_gen`, cleared on every
//!   run publication) names the harness conversation that belonged to this
//!   run. If the harness can resume by id, the retry resumes exactly it.
//!   Today only claude can be told its id at launch (`--session-id`).
//! - **Cold restart**: no recorded id (other harnesses, pre-v72 rows, a
//!   replaced run, a refused id shape): the stage prompt is re-rendered plus a
//!   fixed recovery note.
//! - **Continue-latest is unsafe and never used.** The id-free `continue` form
//!   picks the newest history in the worktree, which may be another run's
//!   (THE-265).
//!
//! # Event-driven, zero timers while idle
//!
//! The task blocks on the event broadcast feed; no polling, no tickers. A
//! future trusted transport retry sleeps only for its configured backoff.
//! Retry work runs in bounded per-session tasks, never inline in the receive
//! loop (THE-266). Attempt counters are durable and fenced by dispatch run
//! generation, so restart and duplicate exit observations cannot reset or
//! double-spend a row's budget.

use anyhow::Context as _;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use thegn_core::control_wire::EventFrame;
use thegn_core::issue::AgentDispatch;
use thegn_core::issue::AgentDispatchStatus;
use thegn_core::pipeline_exit;
use thegn_core::pipeline_run;
use thegn_core::store::{NotificationStore, WorkspaceStore};
use thegn_svc::control::{AgentLaunch, ControlApi, OpenSpec, SessionInfo};

use super::service::DaemonService;

/// Hard cap on retry cycles (backoff sleep + relaunch) in flight at once. A
/// provider outage hitting many rows backs them all off concurrently, but never
/// fans out past this (THE-266).
const MAX_CONCURRENT_RETRIES: usize = 8;
/// Hard cap on exits queued or running in the retry stage. An exit past it is
/// dropped with a warning and the `overflowed` flag, which triggers a durable
/// reconcile once the stage drains — nothing is silently lost.
const MAX_PENDING_EXITS: usize = 64;
/// Bound the durable roster work on a lagged/overflowed exit reconcile.
const RECONCILE_ROW_LIMIT: usize = 512;

/// What the observer shares between its constant-time receive path and the
/// per-exit retry tasks.
struct Observer {
    svc: Arc<DaemonService>,
    /// Sessions whose exit is queued or being handled: a duplicate frame for
    /// one of them coalesces instead of launching a second retry.
    pending: Mutex<HashSet<String>>,
    permits: tokio::sync::Semaphore,
    overflowed: AtomicBool,
    /// Coalesces concurrent reconcile triggers without dropping any.
    reconcile: ReconcileGate,
}

/// Single-runner gate for the durable exit reconcile. A trigger that arrives
/// while a pass runs cannot simply return: the running pass may already have
/// read its candidate list, so exits lost in the new lag/overflow would wait
/// for some later trigger. Instead every trigger sets `rerun`, and the runner
/// keeps passing until no trigger arrived during its last pass.
#[derive(Default)]
struct ReconcileGate {
    running: AtomicBool,
    rerun: AtomicBool,
}

impl ReconcileGate {
    async fn run<F, Fut>(&self, mut pass: F)
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = ()>,
    {
        self.rerun.store(true, Ordering::SeqCst);
        loop {
            if self.running.swap(true, Ordering::SeqCst) {
                return; // the runner will see `rerun` and pass again
            }
            while self.rerun.swap(false, Ordering::SeqCst) {
                pass().await;
            }
            self.running.store(false, Ordering::SeqCst);
            // A trigger may have set `rerun` after the last swap but before
            // `running` cleared, and returned seeing a runner: take it over.
            if !self.rerun.load(Ordering::SeqCst) {
                return;
            }
        }
    }
}

type BoxFut = Pin<Box<dyn Future<Output = ()> + Send>>;

/// The receive loop stays constant-time (THE-266): each exit is handed to a
/// bounded per-session task, then the loop returns to `recv` immediately. A
/// 60 s backoff on one row can no longer delay another row's stamp or
/// classification, and a lagged receiver reconciles from durable state instead
/// of only logging.
pub(crate) fn spawn(
    svc: Arc<DaemonService>,
    mut rx: tokio::sync::broadcast::Receiver<Arc<EventFrame>>,
) {
    let obs = Arc::new(Observer {
        svc,
        pending: Mutex::new(HashSet::new()),
        permits: tokio::sync::Semaphore::new(MAX_CONCURRENT_RETRIES),
        overflowed: AtomicBool::new(false),
        reconcile: ReconcileGate::default(),
    });
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(frame) => {
                    if let EventFrame::SessionExit { session, code } = &*frame {
                        observe_exit(&obs, session.clone(), *code);
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(
                        target: "thegn::daemon",
                        skipped = n,
                        "transport retry observer lagged; reconciling from durable state"
                    );
                    tokio::spawn(reconcile_missed_exits(obs.clone()));
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    });
}

/// Constant-time handling of one exit: enqueue bounded per-session work.
/// Association, durable stamping, and classification share that work item.
fn observe_exit(obs: &Arc<Observer>, session: String, code: Option<i32>) {
    if code == Some(0) {
        // A clean exit is never retried: drop its assigned native id.
        obs.svc
            .native_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&session);
        let svc = obs.svc.clone();
        let stamp_session = session.clone();
        tokio::spawn(async move {
            if let Err(e) = stamp_dispatch_exit(&svc, stamp_session.clone(), code).await {
                tracing::warn!(target: "thegn::daemon", session = %stamp_session, "dispatch exit stamp: {e:#}");
            }
            // b155: the row is stamped; the stage executor re-plans its lane.
            super::stage_executor::kick_session(&stamp_session);
        });
        return;
    }
    {
        let mut pending = obs.pending.lock().unwrap_or_else(|p| p.into_inner());
        if pending.contains(&session) {
            return; // duplicate frame: already queued or running
        }
        if pending.len() >= MAX_PENDING_EXITS {
            obs.overflowed.store(true, Ordering::SeqCst);
            tracing::warn!(
                target: "thegn::daemon",
                session = %session,
                cap = MAX_PENDING_EXITS,
                "transport retry queue full; exit deferred to durable reconcile"
            );
            // Queue capacity must not decide whether the durable exit stamp
            // is written. Reconciliation can recover classification later.
            let svc = obs.svc.clone();
            let stamp_session = session.clone();
            tokio::spawn(async move {
                if let Err(e) = stamp_dispatch_exit(&svc, stamp_session.clone(), code).await {
                    tracing::warn!(
                        target: "thegn::daemon",
                        session = %stamp_session,
                        "dispatch exit stamp: {e:#}"
                    );
                }
                super::stage_executor::kick_session(&stamp_session);
            });
            return;
        }
        pending.insert(session.clone());
    }
    let obs = obs.clone();
    tokio::spawn(async move {
        // The permit is taken inside `handle_exit`, only around backoff and
        // relaunch: classification, parking and persisting the native id never
        // wait behind other rows' retries.
        if let Err(e) = handle_exit(&obs.svc, &session, code, Some(&obs.permits)).await {
            // best-effort: a failed retry cycle must not kill the observer —
            // the note column records what it could.
            tracing::warn!(
                target: "thegn::daemon",
                session = %session,
                code,
                "transport retry: {e:#}"
            );
        }
        // b155: stamped (and retried or parked); the executor re-plans.
        super::stage_executor::kick_session(&session);
        obs.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&session);
        if obs.overflowed.swap(false, Ordering::SeqCst) {
            tokio::spawn(reconcile_missed_exits(obs.clone()));
        }
    });
}

/// Recover exits the broadcast dropped (receiver lag, or overflow of the
/// retry queue) from durable state: any in-flight roster row whose session is
/// dead (a tombstone exists) but whose exit was never stamped is re-fed through
/// the normal exit path. The stamp and the park/relaunch CAS make a row that
/// was in fact already handled a harmless no-op.
fn reconcile_missed_exits(obs: Arc<Observer>) -> BoxFut {
    Box::pin(async move {
        obs.reconcile.run(|| reconcile_pass(&obs)).await;
    })
}

async fn reconcile_pass(obs: &Arc<Observer>) {
    {
        let (candidates, truncated) = match obs
            .svc
            .with_db(|db| reconcile_candidates(db, RECONCILE_ROW_LIMIT))
            .await
        {
            Ok(result) => result,
            Err(e) => {
                tracing::warn!(target: "thegn::daemon", "exit reconcile: {e:#}");
                return;
            }
        };
        if truncated {
            tracing::warn!(
                target: "thegn::daemon",
                limit = RECONCILE_ROW_LIMIT,
                "exit reconcile truncated; only the oldest running rows were checked"
            );
        }
        for (id, session, stamped) in candidates {
            if let Some(tomb) = obs.svc.tombstone(&session).await {
                // An attached exit that is already stamped was handled by the
                // pane path. Do not feed it back through retry classification.
                // Unstamped attached exits still need the normal stamp path.
                if stamped && tomb.attached > 0 {
                    continue;
                }
                tracing::debug!(target: "thegn::daemon", dispatch_id = id, "reconciling missed exit");
                observe_exit(obs, session, tomb.exit_code);
            }
        }
    }
}

/// `(session rows as (id, session, unstamped), truncated)`.
type ReconcileCandidates = (Vec<(i64, String, bool)>, bool);

fn reconcile_candidates(
    db: &thegn_core::db::Db,
    limit: usize,
) -> anyhow::Result<ReconcileCandidates> {
    let (rows, truncated) =
        db.list_roster_dispatches_with_status(&[AgentDispatchStatus::Running], limit)?;
    // Unstamped rows lost their exit entirely. A row still `running` with a
    // NONZERO (or signal) stamp lost only its classification: the overflow
    // path stamps before deferring here, and a handled nonzero exit never
    // leaves its row `running` (it is parked or relaunched). A clean stamp is
    // the artifact gate's to judge and is left alone.
    let candidates = rows
        .into_iter()
        .filter(|row| row.exited_at_ms.is_none() || row.exit_code != Some(0))
        .filter_map(|row| {
            row.session_id
                .filter(|session| !session.is_empty())
                .map(|session| (row.id, session, row.exited_at_ms.is_some()))
        })
        .collect();
    Ok((candidates, truncated))
}

/// Detects the race where a dispatch row exists before its session id is published.
fn publication_pending(rows: &[AgentDispatch], truncated: bool) -> bool {
    truncated
        || rows.iter().any(|row| {
            row.exited_at_ms.is_none() && row.session_id.as_deref().is_none_or(str::is_empty)
        })
}

/// Associate and persist a daemon session exit on its dispatch row. The
/// returned run reference is the fence used by classification, so the stamp
/// and retry decision cannot resolve different rows or generations. The
/// bounded async lookup closes the server-id publication race without blocking
/// the event receiver or unrelated exits.
pub(crate) async fn stamp_dispatch_exit(
    svc: &DaemonService,
    session: String,
    code: Option<i32>,
) -> anyhow::Result<Option<thegn_core::issue::DispatchRunRef>> {
    const LOOKUP_ATTEMPTS: usize = 20;
    const LOOKUP_RETRY: Duration = Duration::from_millis(25);
    const LOOKUP_DEADLINE: Duration = Duration::from_millis(500);
    enum Association {
        Miss,
        NoCandidate,
        Terminal,
        Stamped(
            thegn_core::issue::DispatchRunRef,
            thegn_core::issue::ExitStamp,
        ),
    }
    let deadline = tokio::time::Instant::now() + LOOKUP_DEADLINE;

    for attempt in 0..LOOKUP_ATTEMPTS {
        let sid = session.clone();
        // Resolve, check the verdict, and stamp under the same DB lock. A
        // terminal verdict that races session publication must win before the
        // exit can persist its stamp.
        let association = match tokio::time::timeout_at(
            deadline,
            svc.with_db(move |db| {
                use thegn_core::issue::ExitAttribution;

                let attribution = db.dispatch_for_exit("", Some(&sid))?;
                let ExitAttribution::Exact(run) = attribution else {
                    let (rows, truncated) = db.list_roster_dispatches_with_status(
                        &[
                            AgentDispatchStatus::Queued,
                            AgentDispatchStatus::Spawning,
                            AgentDispatchStatus::Running,
                        ],
                        64,
                    )?;
                    return Ok(if publication_pending(&rows, truncated) {
                        Association::Miss
                    } else {
                        Association::NoCandidate
                    });
                };
                let row = db.get_dispatch(run.id)?;
                if row.as_ref().is_some_and(|row| row.status.is_terminal()) {
                    return Ok(Association::Terminal);
                }
                let outcome = db.stamp_dispatch_exit(&run, code.map(i64::from))?;
                Ok(Association::Stamped(run, outcome))
            }),
        )
        .await
        {
            Ok(result) => result?,
            Err(_) => break,
        };
        match association {
            Association::Stamped(run, outcome) => {
                if matches!(
                    outcome,
                    thegn_core::issue::ExitStamp::Stamped
                        | thegn_core::issue::ExitStamp::AlreadyStamped
                ) {
                    return Ok(Some(run));
                }
                tracing::warn!(
                    target: "thegn::daemon",
                    session = %session,
                    ?outcome,
                    "session exit did not stamp its run"
                );
                return Ok(None);
            }
            Association::Terminal => return Ok(None),
            Association::NoCandidate => {
                tracing::debug!(
                    target: "thegn::daemon",
                    session = %session,
                    "session exit has no dispatch row (non-dispatch session); nothing to stamp"
                );
                return Ok(None);
            }
            Association::Miss if attempt + 1 < LOOKUP_ATTEMPTS => {
                tokio::time::sleep_until(
                    (tokio::time::Instant::now() + LOOKUP_RETRY).min(deadline),
                )
                .await;
            }
            Association::Miss => {}
        }
    }
    tracing::warn!(
        target: "thegn::daemon",
        session = %session,
        attempts = LOOKUP_ATTEMPTS,
        "session exit was not associated before lookup deadline"
    );
    Ok(None)
}

/// Handle one failed or unreapable headless exit. Split from [`spawn`] so a stub test can
/// drive a synthetic exit through the same path with no PTY and no harness.
pub(crate) async fn handle_exit(
    svc: &DaemonService,
    session: &str,
    code: Option<i32>,
    permits: Option<&tokio::sync::Semaphore>,
) -> anyhow::Result<()> {
    let outcome = handle_exit_rows(svc, session, code, permits).await;
    // Stamping, parking, settling and relaunching all rewrite roster rows on
    // every path out of the handler; one poke covers them.
    svc.views.poke(&thegn_core::view::TopicId::Pipeline);
    outcome
}

async fn handle_exit_rows(
    svc: &DaemonService,
    session: &str,
    code: Option<i32>,
    permits: Option<&tokio::sync::Semaphore>,
) -> anyhow::Result<()> {
    // Associate and stamp first. Classification below uses this exact row/run
    // identity, never a second session lookup with a different timing window.
    let Some(run) = stamp_dispatch_exit(svc, session.to_string(), code).await? else {
        svc.native_ids
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(session);
        return Ok(());
    };
    // Consume the launch-assigned native id up front, so no later return leaves
    // an entry behind.
    let assigned = svc
        .native_ids
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(session);

    // 1. The corpse: final screen + who was attached at death. One lock-scope
    //    read; the actor buries the tombstone BEFORE the exit reaches the feed,
    //    so an observer woken by the event always finds it.
    let Some(tomb) = svc.tombstone(session).await else {
        return Ok(());
    };
    if tomb.attached > 0 {
        // Someone is watching — an adopted pane or a human attach. The pane
        // path or the human owns the verdict; the two stampers never race.
        return Ok(());
    }

    // 2. Read the row by the identity that was stamped. Recheck the current
    //    run reference in the same DB closure so a concurrent redrive cannot
    //    make this old exit act on its replacement.
    let run_id = run.id;
    let exact_run = run.clone();
    let assigned_native = assigned.clone();
    let (row, native) = svc
        .with_db(move |db| {
            let Some(current) = db.dispatch_run_ref(run_id)? else {
                return Ok((None, None));
            };
            if current != exact_run {
                return Ok((None, None));
            }
            let row = db.get_dispatch(run_id)?;
            if row.as_ref().is_some_and(|r| r.status.is_terminal()) {
                return Ok((None, None));
            }
            if let Some(native) = &assigned_native {
                db.set_dispatch_native_session(&current, native)?;
            }
            let native = db.dispatch_native_session(&current)?;
            Ok((row, native))
        })
        .await?;
    let Some(row) = row else {
        return Ok(());
    };

    // A duplicate exit may arrive after this run was already parked. Preserve
    // that decision (and its existing note) instead of trying to settle
    // `waiting_human` a second time; the retry CAS only accepts live rows.
    if row.status == AgentDispatchStatus::WaitingHuman {
        return Ok(());
    }

    // 3. SessionExit currently carries only the process code. Final screen
    //    text is attacker-controlled worker output, so it is not consulted as
    //    retry evidence or even as a classifier. With no typed reason bound to
    //    this run, park for human review without spending retry budget.
    let tr = &svc.config.pipeline.transport_retry;
    let Some(class) = trusted_exit_class(&run) else {
        settle(
            svc,
            &run,
            row.status,
            "unknown worker exit category; final screen is untrusted; human review required",
        )
        .await?;
        return Ok(());
    };
    if !tr.enabled {
        settle(
            svc,
            &run,
            row.status,
            "trusted worker exit category recorded; automatic retries disabled",
        )
        .await?;
        return Ok(());
    }

    // 4. Count once for this run generation. A duplicate event or moved row
    //    loses the SQL fence and has no retry side effects.
    let class_sig = signature_of(&class).to_string();
    let counted_run = run.clone();
    let Some(attempt) = svc
        .with_db(move |db| db.count_dispatch_retry_attempt_run(&counted_run, &class_sig))
        .await?
    else {
        tracing::debug!(
            target: "thegn::daemon",
            row = row.id,
            run_gen = run.run_gen,
            "transport retry exit was already counted or its run moved"
        );
        return Ok(());
    };
    // `run` (read in step 2b) fences the backoff below: a re-drive in that
    // window publishes a newer run and this retry must not touch it.
    let decision = pipeline_exit::decide(&class, attempt, tr.max_attempts, tr.backoff_ms);

    match decision {
        pipeline_exit::RetryDecision::Park { note } => {
            settle(svc, &run, row.status, &note).await?;
        }
        pipeline_exit::RetryDecision::Exhausted { note } => {
            settle(svc, &run, row.status, &note).await?;
        }
        pipeline_exit::RetryDecision::Retry { attempt, delay_ms } => {
            let note = pipeline_exit::retry_note(signature_of(&class), attempt, tr.max_attempts);
            if !park(svc, &run, row.status, &note).await? {
                // The row moved (verdict or a newer run): leave its budget be.
                return Ok(());
            }
            tracing::info!(
                target: "thegn::daemon",
                row = row.id,
                attempt,
                delay_ms,
                "transport failure on a headless dispatch; relaunching"
            );
            // Bound concurrent backoff + relaunch work (held to function end).
            // `Result::ok(..)`: the permit is used, not ignored.
            let _permit = match permits {
                Some(p) => Result::ok(p.acquire().await),
                None => None,
            };
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            // An automation lane is never relaunched while automations are
            // paused (b155 6f): a lane the kill switch stopped must stay
            // stopped. The row stays parked `waiting_human` with its retry
            // note. A read error refuses the relaunch too.
            let row_id = row.id;
            let (paused, automation_rule) = svc
                .with_db(move |db| {
                    let rule = db.dispatch_automation(row_id)?.1;
                    Ok((thegn_core::automation_control::paused_fail_closed(db), rule))
                })
                .await?;
            if relaunch_held_by_pause(paused, automation_rule.as_deref()) {
                tracing::info!(
                    target: "thegn::daemon",
                    row = row.id,
                    "transport retry: automations are paused; the automation lane stays parked"
                );
                return Ok(());
            }
            // Reserve the row before opening the replacement, fenced on the
            // exact run that was parked: a re-drive during the backoff replaced
            // the session and bumped `run_gen`, so this matches nothing and the
            // newer run is never relaunched over.
            // Register before the DB CAS so the reaper cannot observe the
            // newly-spawning row in the gap before this daemon marks it live.
            let _spawning_guard = svc.track_spawning_relaunch(row.id);
            let reserved = {
                let run = run.clone();
                svc.with_db(move |db| {
                    db.compare_and_set_dispatch_status_run(
                        &run,
                        AgentDispatchStatus::WaitingHuman,
                        AgentDispatchStatus::Spawning,
                        None,
                    )
                })
                .await?
            };
            if !reserved {
                tracing::info!(
                    target: "thegn::daemon",
                    row = row.id,
                    "transport retry: the row was re-driven during backoff; relaunch skipped"
                );
                return Ok(());
            }
            match relaunch(svc, &row, native.as_deref(), automation_rule.as_deref()).await {
                Ok(info) => {
                    let artifact = row.artifact_path.clone().unwrap_or_default();
                    let id = row.id;
                    let session_id = info.id.clone();
                    let epoch = svc.dispatch_epoch().map(str::to_owned);
                    let published = svc
                        .with_db(move |db| {
                            db.compare_and_set_dispatch_retry_run_in_epoch(
                                id,
                                AgentDispatchStatus::Spawning,
                                &session_id,
                                &artifact,
                                epoch.as_deref(),
                            )
                        })
                        .await;
                    if !matches!(published, Ok(true)) {
                        let publish_error = published.err();
                        // best-effort: either the supervisor won after `open`
                        // or the publish itself failed. In both cases this
                        // session has no roster ownership and must be killed.
                        if let Err(error) = svc.kill(&info.id).await {
                            tracing::warn!(target: "thegn::daemon", session = %info.id, %error, "could not kill stale retry launch");
                        }
                        if let Some(error) = publish_error {
                            return Err(error.into());
                        }
                        return Ok(());
                    }
                    tracing::info!(target: "thegn::daemon", row = row.id, session = %info.id, "relaunched");
                }
                Err(e) => {
                    // Provider errors may include arbitrarily long stderr.
                    // The roster ledger is bounded; the artifact/log is where
                    // full diagnostics belong.
                    let failed_note: String = format!("{note}; relaunch failed: {e:#}")
                        .chars()
                        .take(thegn_core::pipeline_report::NOTE_MAX_CHARS)
                        .collect();
                    settle(svc, &run, AgentDispatchStatus::Spawning, &failed_note).await?;
                }
            }
        }
    }
    Ok(())
}

/// Resolve trusted exit evidence bound to this exact run. The session wire
/// does not yet carry this field; until its typed extension lands, fail closed.
fn trusted_exit_class(
    _run: &thegn_core::issue::DispatchRunRef,
) -> Option<pipeline_exit::TrustedExitCategory> {
    None
}

/// Stamp a row `waiting_human` with the given note — the observer's ONLY
/// status write. The daemon can park a row but never finish one.
async fn park(
    svc: &DaemonService,
    run: &thegn_core::issue::DispatchRunRef,
    expected: AgentDispatchStatus,
    note: &str,
) -> anyhow::Result<bool> {
    let note = note.to_string();
    let run = run.clone();
    svc.with_db(move |db| db.compare_and_set_dispatch_retry_park_run(&run, expected, &note))
        .await
        .map_err(Into::into)
}

/// Park a terminal retry outcome while keeping its durable decision history.
async fn settle(
    svc: &DaemonService,
    run: &thegn_core::issue::DispatchRunRef,
    expected: AgentDispatchStatus,
    note: &str,
) -> anyhow::Result<bool> {
    let note = note.to_string();
    let run = run.clone();
    svc.with_db(move |db| db.compare_and_set_dispatch_retry_settle_run(&run, expected, &note))
        .await
        .map_err(Into::into)
}

fn signature_of(class: &pipeline_exit::TrustedExitCategory) -> &str {
    class.as_str()
}

/// Recovery context appended to the cold stage prompt of a retried row. Fixed
/// text, so the context a retry carries is bounded by construction.
const RECOVERY_CONTEXT: &str = "\n\nNOTE: an earlier attempt at this task was interrupted by a \
transport error. Its conversation is not available to you. Inspect the worktree (git status, \
git log) and the artifact path before redoing any work, and continue from what is already there.";

/// The launch spec of a transport retry (THE-265): an EXACT resume of
/// `resume` (a native session id proven to belong to this run), else a COLD
/// start. `continue_last` is never set: "latest session in the worktree" can be
/// another run's history.
fn retry_open_spec(row: &AgentDispatch, prompt: String, resume: Option<String>) -> OpenSpec {
    OpenSpec {
        automation_origin: None,
        program: None,
        parent_session: None,
        argv: Vec::new(),
        cwd: None,
        // The row exists before a retry is opened. Carry its identity so the
        // daemon can verify and rebind the new session at the same boundary.
        env: vec![(
            thegn_core::issue::DISPATCH_ROW_ENV.into(),
            row.id.to_string(),
        )],
        rows: 24,
        cols: 80,
        worktree: Some(row.worktree_path.clone()),
        agent: Some(AgentLaunch {
            agent: row.agent_name.clone(),
            backend: None,
            prompt,
            // A retry is always headless — same as the dispatch it retries.
            headless: Some(true),
            bind_worktree: false,
            resume,
            continue_last: false,
            stage: row.stage.clone(),
            permissions: Vec::new(),
            widen_permissions: false,
            fork: false,
            native_session_id: None,
        }),
        adopt: false,
        already_capped: false,
        pane_request_id: None,
        secret_env_file_path: None,
    }
}

fn retry_spec_for(
    cfg: &thegn_core::config::Config,
    row: &AgentDispatch,
    prompt: String,
    resume: Option<String>,
) -> anyhow::Result<OpenSpec> {
    let mut spec = retry_open_spec(row, prompt, resume);
    if let Some(stage) = row
        .stage
        .as_deref()
        .filter(|stage| !stage.trim().is_empty())
    {
        // Today digest inputs are registry fields, matching agent_open's overlay; keep sources aligned if that changes.
        let digest =
            thegn_core::pipeline_launch_digest::stage_launch_digest(cfg, &row.agent_name, stage)
                .map_err(anyhow::Error::msg)?;
        spec.env.push((
            thegn_core::pipeline_launch_digest::STAGE_CONFIG_DIGEST_ENV.into(),
            digest,
        ));
    }
    Ok(spec)
}

/// The native session id a retry may resume exactly: present, shape-valid, and
/// resumable by id on this agent's harness. Anything else is `None` (cold).
fn exact_resume_id(
    cfg: &thegn_core::config::Config,
    agent: &str,
    stage: Option<&str>,
    native: Option<&str>,
) -> Option<String> {
    let id = native.filter(|id| thegn_core::harness::session_id_ok(id))?;
    let harness = crate::daemon::agent_open::harness_for_agent_stage(cfg, agent, stage)?;
    harness.resume_command(id)?;
    Some(id.to_string())
}

/// Relaunch a failed or halted row (exact resume or cold), through [`DaemonService::open`], so the
/// relaunch takes the same sandbox/credential/cap/seeder path every launch
/// takes. The stage prompt is re-rendered through the shared helpers — the CLI
/// dispatch path and this path render identically by construction — plus a
/// bounded recovery note.
async fn relaunch(
    svc: &DaemonService,
    row: &AgentDispatch,
    native: Option<&str>,
    automation_rule: Option<&str>,
) -> anyhow::Result<SessionInfo> {
    let boot = (*svc.config).clone();
    let cfg = tokio::task::spawn_blocking(move || {
        crate::config_source::fresh(&boot).map(|fresh| fresh.unwrap_or(boot))
    })
    .await
    .context("config reload task")?
    .map_err(|error| anyhow::anyhow!("configuration refused: {error}"))?;
    crate::daemon::agent_open::harness_for_agent_stage(&cfg, &row.agent_name, row.stage.as_deref())
        .with_context(|| format!("unknown agent `{}` — cannot relaunch", row.agent_name))?;
    let mut spec = match exact_resume_id(&cfg, &row.agent_name, row.stage.as_deref(), native) {
        Some(id) => retry_spec_for(&cfg, row, pipeline_exit::RETRY_NUDGE.to_string(), Some(id))?,
        None => {
            let prompt = format!(
                "{}{RECOVERY_CONTEXT}",
                cold_stage_prompt(svc, &cfg, row).await?
            );
            retry_spec_for(&cfg, row, prompt, None)?
        }
    };
    spec.automation_origin = roster_origin(row.id, automation_rule, "retry");
    svc.open(spec)
        .await
        .map_err(|e| anyhow::anyhow!("open: {e}"))
}

/// How one halted row fared under `thegn lead resume --relaunch`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HaltRelaunch {
    Relaunched,
    /// Not relaunched, and why. The row stays halted unless a newer verdict
    /// or run owns it.
    Skipped(String),
}

impl HaltRelaunch {
    fn skipped(why: &str) -> Self {
        Self::Skipped(why.into())
    }
}

/// The automations were paused (again) while a halted row was being relaunched.
const PAUSED_AGAIN: &str = "automations are paused";
const ROW_CHANGED: &str = "row changed or issue has another active row";

/// Revive one row `automations.halt` abandoned and relaunch it through the
/// transport retry's launch path: an exact resume of the run's recorded
/// native session, else a cold start. The pause flag is read in the same
/// database closure as the revival and as the publication, so a halt that
/// lands meanwhile is never outrun. A relaunch that fails puts the row back
/// as halted: parking it would block its issue and spend the marker.
pub(crate) async fn relaunch_halted(
    svc: &DaemonService,
    row: AgentDispatch,
) -> anyhow::Result<HaltRelaunch> {
    // The launch path renders and digests the row's stage; a plain row has none.
    if row.stage.as_deref().is_none_or(|s| s.trim().is_empty()) {
        return Ok(HaltRelaunch::skipped("no stage"));
    }
    // Registered before the revival so the reaper never sees an unowned
    // `spawning` row.
    let _spawning_guard = svc.track_spawning_relaunch(row.id);
    let id = row.id;
    let revived = svc
        .with_db(move |db| {
            if thegn_core::automation_control::paused_fail_closed(db) {
                return Ok(Err(PAUSED_AGAIN));
            }
            let Some(run) = db.dispatch_run_ref(id)? else {
                return Ok(Err(ROW_CHANGED));
            };
            let native = db.dispatch_native_session(&run)?;
            let rule = db.dispatch_automation(id)?.1;
            if !db.revive_halted_run(&run)? {
                return Ok(Err(ROW_CHANGED));
            }
            Ok(Ok((run, native, rule)))
        })
        .await?;
    let (run, native, rule) = match revived {
        Ok(revived) => revived,
        Err(why) => return Ok(HaltRelaunch::skipped(why)),
    };
    let info = match relaunch(svc, &row, native.as_deref(), rule.as_deref()).await {
        Ok(info) => info,
        Err(error) => {
            // Provider errors may carry arbitrarily long stderr.
            let why: String = format!("relaunch failed: {error:#}")
                .chars()
                .take(thegn_core::pipeline_report::NOTE_MAX_CHARS)
                .collect();
            rehalt(svc, &run, Some(why.clone())).await?;
            return Ok(HaltRelaunch::Skipped(why));
        }
    };
    let artifact = row.artifact_path.clone().unwrap_or_default();
    let session_id = info.id.clone();
    let epoch = svc.dispatch_epoch().map(str::to_owned);
    let published = svc
        .with_db(move |db| {
            if thegn_core::automation_control::paused_fail_closed(db) {
                return Ok(Err(PAUSED_AGAIN));
            }
            let won = db.compare_and_set_dispatch_retry_run_in_epoch(
                id,
                AgentDispatchStatus::Spawning,
                &session_id,
                &artifact,
                epoch.as_deref(),
            )?;
            Ok(if won { Ok(()) } else { Err(ROW_CHANGED) })
        })
        .await;
    if let Ok(Ok(())) = published {
        tracing::info!(target: "thegn::daemon", row = id, session = %info.id, "relaunched a halted lane");
        return Ok(HaltRelaunch::Relaunched);
    }
    // No row owns this session: a halt or another writer won, or the publish
    // itself failed. A lost row is terminal or moved on, so `rehalt` (fenced
    // on `spawning`) then changes nothing.
    if let Err(error) = svc.kill(&info.id).await {
        tracing::warn!(target: "thegn::daemon", session = %info.id, %error, "could not kill an unowned relaunch");
    }
    rehalt(svc, &run, None).await?;
    match published? {
        Ok(()) => Ok(HaltRelaunch::Relaunched),
        Err(why) => Ok(HaltRelaunch::skipped(why)),
    }
}

/// Put a revived row whose relaunch did not happen back as halted, with an
/// optional note about why under the marker.
async fn rehalt(
    svc: &DaemonService,
    run: &thegn_core::issue::DispatchRunRef,
    why: Option<String>,
) -> anyhow::Result<bool> {
    let run = run.clone();
    svc.with_db(move |db| {
        if let Some(why) = why
            && let Err(error) = db.append_dispatch_note(run.id, &why)
        {
            tracing::warn!(target: "thegn::daemon", row = run.id, %error, "could not note a failed relaunch");
        }
        db.halt_abandon_run(&run, AgentDispatchStatus::Spawning)
    })
    .await
    .map_err(Into::into)
}

/// Whether the kill switch holds a transport retry: only an automation lane
/// (its row carries an `automation_rule`) and only while paused.
fn relaunch_held_by_pause(paused: bool, automation_rule: Option<&str>) -> bool {
    paused && automation_rule.is_some()
}

/// The automation origin a session opened for roster row `row_id` carries
/// when no live origin is at hand (a transport-retry relaunch, a stage
/// advance after the parent exited): the row's rule, so the next
/// `automations.halt` finds the session through the in-memory origin map as
/// well as through the roster, and a `lead:` rule's session is confined like
/// its first launch. `tag` names the path (`retry`, `advance`). Manual rows
/// carry none.
pub(crate) fn roster_origin(
    row_id: i64,
    automation_rule: Option<&str>,
    tag: &str,
) -> Option<thegn_svc::control::AutomationOrigin> {
    let rule_id = automation_rule.filter(|rule| !rule.trim().is_empty())?;
    Some(thegn_svc::control::AutomationOrigin {
        root_event_id: format!("dispatch:{row_id}"),
        rule_id: rule_id.to_string(),
        run_id: format!("{tag}:{row_id}"),
    })
}

/// Re-render the row's stage prompt cold — the no-continue-form relaunch.
/// Issue facts come from the daemon's tracker door, the branch from the DB
/// worktree registry (the same two-tier lookup the CLI dispatch uses, minus
/// the `git rev-parse` fallback: the registry row is already there).
async fn cold_stage_prompt(
    svc: &DaemonService,
    cfg: &thegn_core::config::Config,
    row: &AgentDispatch,
) -> anyhow::Result<String> {
    let stage_name = row
        .stage
        .clone()
        .filter(|s| !s.trim().is_empty())
        .context("row has no stage — cannot re-render the prompt")?;
    let stage = cfg
        .pipeline
        .stage(&stage_name)
        .with_context(|| format!("stage '{stage_name}' is no longer configured"))?
        .clone();

    let facts = if crate::stage_prompt::needs_tracker(&stage.prompt) {
        let detail = svc
            .issues_get(&row.issue_id, Some(row.worktree_path.as_str()), None)
            .await
            .map_err(|e| anyhow::anyhow!("tracker lookup for {}: {e}", row.issue_id))?;
        crate::stage_prompt::IssueFacts {
            number: pipeline_run::issue_key(&row.issue_id),
            title: detail.issue.title,
            body: detail.issue.body.unwrap_or_default(),
            url: detail.issue.url,
        }
    } else {
        crate::stage_prompt::IssueFacts::number_only(pipeline_run::issue_key(&row.issue_id))
    };

    // Branch: the registered worktree row. A worktree the registry has lost
    // still relaunches, just without `{branch}` in its prompt. (The tracker
    // lookup above is different: it is scoped to the worktree's repo overlay
    // and fails closed for an unregistered worktree — no global fallback.)
    let wt = row.worktree_path.clone();
    let branch = svc
        .with_db(move |db| {
            Ok(db
                .worktrees()
                .ok()
                .and_then(|rows| {
                    rows.into_iter()
                        .find(|r| r.worktree == wt)
                        .map(|r| r.branch)
                })
                .filter(|b| !b.is_empty()))
        })
        .await?
        .unwrap_or_default();

    let artifact = row
        .artifact_path
        .clone()
        .unwrap_or_else(|| pipeline_run::artifact_path(&row.issue_id, &stage_name, row.id));
    let parent_artifact = match row.parent_id {
        Some(pid) => svc
            .with_db(move |db| Ok(db.get_dispatch(pid)?.and_then(|p| p.artifact_path)))
            .await?
            .unwrap_or_default(),
        None => String::new(),
    };

    let vars = crate::stage_prompt::stage_task_vars(
        &facts,
        &branch,
        &row.worktree_path,
        &stage_name,
        &artifact,
        &parent_artifact,
        row.id,
    );
    crate::stage_prompt::render_stage(&stage_name, &stage.prompt, &vars)
        .map_err(anyhow::Error::new)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::daemon::service::DaemonService;
    use crate::daemon::session::{IdleTransition, SessionMeta};
    use crate::daemon::tombstone::{MAX_TOMBSTONES, TOMBSTONE_TTL_MS, Tombstone};
    use std::collections::HashMap;
    use tempfile::TempDir;
    use thegn_core::control_wire::EventFrame;
    use thegn_core::issue::NewDispatch;
    use thegn_core::store::NotificationStore;
    use thegn_core::{db::Db, graveyard::Graveyard, issue::AgentDispatchStatus as St};
    use tokio::sync::{broadcast, mpsc};

    pub(crate) fn test_service(
        config: thegn_core::config::Config,
    ) -> (Arc<DaemonService>, TempDir) {
        let profile = tempfile::Builder::new()
            .prefix("pipeline-retry-")
            .tempdir()
            .expect("private profile tempdir");
        thegn_core::fsperm::ensure_private_dir(profile.path())
            .expect("private profile permissions");
        let (events, _rx) = broadcast::channel(16);
        let (idle_tx, _idle_rx) = mpsc::unbounded_channel::<IdleTransition>();
        let svc = Arc::new(DaemonService {
            daemon_id: "test".into(),
            sessions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            shared_layouts: Arc::new(Mutex::new(HashMap::new())),
            layout_owners: Arc::new(Mutex::new(HashMap::new())),
            layout_admissions: Arc::new(Mutex::new(HashMap::new())),
            actor_tasks: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            shutdown_serial: tokio::sync::Mutex::new(()),
            launch_admission: tokio::sync::Mutex::new(()),
            launch_preparations: crate::daemon::service::LaunchPreparationLocks::new(),
            accepting: AtomicBool::new(true),
            session_opens: std::sync::atomic::AtomicU64::new(0),
            tombs: Arc::new(tokio::sync::Mutex::new(Graveyard::new(
                MAX_TOMBSTONES,
                TOMBSTONE_TTL_MS,
            ))),
            native_ids: Mutex::new(HashMap::new()),
            spawning_relaunches: Arc::new(Mutex::new(HashMap::new())),
            launches: Mutex::new(crate::daemon::stage_launch::LaunchRegistry::default()),
            views: crate::daemon::views::ViewHub::new(events.clone()),
            events,
            db: Arc::new(Mutex::new(Db::open_memory().expect("db"))),
            grace_ms: 0,
            idle_tx,
            shutdown: tokio_util::sync::CancellationToken::new(),
            seatbelt_log: crate::daemon::seatbelt_log::SeatbeltLogSupervisor::inactive(),
            config: Arc::new(config),
            profile_root: profile.path().to_path_buf(),
            endpoint: std::sync::RwLock::new("/tmp/test.sock".into()),
            workers: Default::default(),
            shares: Default::default(),
        });
        (svc, profile)
    }

    pub(crate) async fn bury(svc: &DaemonService, session: &str, screen: &[u8], code: Option<i32>) {
        let tomb = Tombstone {
            meta: SessionMeta {
                id: session.into(),
                worktree: None,
                program: "aider".into(),
                agent_launch: false,
                cwd: None,
                created_at_ms: 0,
                pid: None,
                forked_from: None,
                parent_session: None,
            },
            exit_code: code,
            exited_at_ms: 1,
            final_screen: EventFrame::PaneSnapshot {
                session: session.into(),
                seq: 0,
                cols: 80,
                rows: 24,
                bytes: screen.to_vec(),
            },
            history_tail: Vec::new(),
            last_state: thegn_core::attention::PaneAgentState::Idle,
            last_output_unix_secs: None,
            attached: 0,
            rows: 24,
            cols: 80,
            recording: None,
        };
        let buried_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock is after the Unix epoch")
            .as_millis() as i64;
        svc.tombs
            .lock()
            .await
            .insert(session.into(), tomb, buried_at_ms);
    }

    pub(crate) fn running_row(svc: &DaemonService, issue: &str, agent: &str) -> i64 {
        let db = svc.db.lock().unwrap();
        let id = db
            .put_agent_dispatch(NewDispatch {
                stage: Some("code"),
                ..NewDispatch::new(issue, "/wt/257", agent)
            })
            .expect("row");
        db.update_dispatch_status(id, St::Running)
            .expect("running status");
        id
    }

    #[test]
    fn reconcile_candidates_are_oldest_first_limited_running_rows_with_sessions() {
        let (svc, _profile) = test_service(thegn_core::config::Config::default());
        let db = svc.db.lock().unwrap();
        let done = db
            .put_agent_dispatch(NewDispatch {
                session_id: Some("done-session"),
                ..NewDispatch::new("linear:THE-259-done", "/wt/259", "aider")
            })
            .unwrap();
        db.update_dispatch_status(done, St::Done).unwrap();
        let oldest = db
            .put_agent_dispatch(NewDispatch {
                session_id: Some("old-session"),
                ..NewDispatch::new("linear:THE-259-old", "/wt/259", "aider")
            })
            .unwrap();
        db.update_dispatch_status(oldest, St::Running).unwrap();
        let newer = db
            .put_agent_dispatch(NewDispatch {
                session_id: Some("new-session"),
                ..NewDispatch::new("linear:THE-259-new", "/wt/259", "aider")
            })
            .unwrap();
        db.update_dispatch_status(newer, St::Running).unwrap();

        let (candidates, truncated) = reconcile_candidates(&db, 1).unwrap();
        assert_eq!(candidates, vec![(oldest, "old-session".to_string(), false)]);
        assert!(truncated, "the second running row must set truncation");
    }

    /// The overflow path stamps the exit before deferring classification to
    /// the reconcile. A stamped-but-unclassified nonzero exit must still be a
    /// candidate, or the deferred exit is never parked.
    #[test]
    fn reconcile_candidates_include_stamped_nonzero_exits_left_running() {
        let (svc, _profile) = test_service(thegn_core::config::Config::default());
        let db = svc.db.lock().unwrap();
        let stamped = |issue: &str, session: &'static str, code: Option<i64>| {
            let id = db
                .put_agent_dispatch(NewDispatch {
                    session_id: Some(session),
                    ..NewDispatch::new(issue, "/wt/overflow", "aider")
                })
                .unwrap();
            db.update_dispatch_status(id, St::Running).unwrap();
            let run = db.dispatch_run_ref(id).unwrap().unwrap();
            db.stamp_dispatch_exit(&run, code).unwrap();
            id
        };
        let failed = stamped("linear:THE-1-failed", "failed-session", Some(1));
        let signalled = stamped("linear:THE-1-signal", "signal-session", None);
        let _clean = stamped("linear:THE-1-clean", "clean-session", Some(0));
        let (candidates, _) = reconcile_candidates(&db, 64).unwrap();
        assert_eq!(
            candidates,
            vec![
                (failed, "failed-session".to_string(), true),
                (signalled, "signal-session".to_string(), true),
            ]
        );
    }

    #[tokio::test]
    async fn reconcile_parks_stamped_headless_exit_and_skips_stamped_attached_exit() {
        let (svc, _profile) = test_service(thegn_core::config::Config::default());
        let headless = running_row(&svc, "linear:THE-1-headless", "aider");
        let attached = running_row(&svc, "linear:THE-1-attached", "aider");
        let unstamped_attached = running_row(&svc, "linear:THE-1-unstamped-attached", "aider");
        {
            let db = svc.db.lock().unwrap();
            for (id, session) in [
                (headless, "headless-session"),
                (attached, "attached-session"),
                (unstamped_attached, "unstamped-attached-session"),
            ] {
                db.bind_dispatch_session(id, session).unwrap();
            }
            for id in [headless, attached] {
                let run = db.dispatch_run_ref(id).unwrap().unwrap();
                db.stamp_dispatch_exit(&run, Some(1)).unwrap();
            }
        }
        bury(&svc, "headless-session", b"", Some(1)).await;
        bury(&svc, "attached-session", b"", Some(1)).await;
        bury(&svc, "unstamped-attached-session", b"", Some(1)).await;
        for session in ["attached-session", "unstamped-attached-session"] {
            let mut tomb = svc.tombs.lock().await.get(session, 0).unwrap().clone();
            tomb.attached = 1;
            svc.tombs.lock().await.insert(
                session.into(),
                tomb,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64,
            );
        }

        let obs = Arc::new(Observer {
            svc: svc.clone(),
            pending: Mutex::new(HashSet::new()),
            permits: tokio::sync::Semaphore::new(MAX_CONCURRENT_RETRIES),
            overflowed: AtomicBool::new(false),
            reconcile: ReconcileGate::default(),
        });
        reconcile_pass(&obs).await;
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if obs.pending.lock().unwrap().is_empty() {
                    let db = svc.db.lock().unwrap();
                    let headless_row = db.get_dispatch(headless).unwrap().unwrap();
                    let unstamped_attached_row =
                        db.get_dispatch(unstamped_attached).unwrap().unwrap();
                    if headless_row.status == AgentDispatchStatus::WaitingHuman
                        && unstamped_attached_row.exit_code == Some(1)
                    {
                        break;
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("reconciled headless exit should park");
        assert!(obs.pending.lock().unwrap().is_empty());
        let db = svc.db.lock().unwrap();
        assert_eq!(
            db.get_dispatch(attached).unwrap().unwrap().status,
            AgentDispatchStatus::Running,
            "the pane path retains ownership of an already-stamped attached exit"
        );
        assert_eq!(
            db.get_dispatch(unstamped_attached).unwrap().unwrap().status,
            AgentDispatchStatus::Running,
            "an unstamped attached exit is stamped but not classified"
        );
    }

    async fn publish_late(svc: &Arc<DaemonService>, row_id: i64, session: &'static str) {
        let task_svc = svc.clone();
        let task =
            tokio::spawn(async move { handle_exit(&task_svc, session, Some(1), None).await });
        {
            let db = svc.db.lock().unwrap();
            let row = db.get_dispatch(row_id).expect("get row").expect("row");
            assert_eq!(row.session_id, None, "exit starts before publication");
            assert_eq!(row.exit_code, None, "exit has not been stamped yet");
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
        {
            let db = svc.db.lock().unwrap();
            assert!(
                db.bind_dispatch_session(row_id, session)
                    .expect("publish session")
            );
        }
        task.await.expect("exit task").expect("handle exit");
    }

    fn claude_row() -> AgentDispatch {
        let db = thegn_core::db::Db::open_memory().expect("db");
        let id = db
            .put_agent_dispatch(NewDispatch::new("linear:THE-265", "/wt/265", "claude"))
            .expect("row");
        db.get_dispatch(id).expect("get").expect("row")
    }

    #[test]
    fn publication_pending_detects_unpublished_in_flight_rows() {
        assert!(!publication_pending(&[], false));

        let unpublished = claude_row();
        assert!(publication_pending(&[unpublished], false));

        let db = thegn_core::db::Db::open_memory().expect("db");
        let id = db
            .put_agent_dispatch(NewDispatch {
                session_id: Some("published-session"),
                ..NewDispatch::new("linear:THE-1876", "/wt/1876", "claude")
            })
            .expect("row");
        let published = db.get_dispatch(id).expect("get row").expect("row");
        assert!(!publication_pending(&[published], false));

        assert!(publication_pending(&[], true));
    }

    /// THE-265: with no proven native id the retry is a cold start; it never
    /// selects "latest" native history.
    #[test]
    fn a_paused_kill_switch_holds_only_automation_relaunches() {
        assert!(relaunch_held_by_pause(true, Some("nightly")));
        assert!(!relaunch_held_by_pause(true, None));
        assert!(!relaunch_held_by_pause(false, Some("nightly")));
    }

    #[test]
    fn a_relaunch_keeps_the_rows_automation_origin() {
        assert!(roster_origin(7, None, "retry").is_none());
        assert!(roster_origin(7, Some("  "), "retry").is_none());
        let origin = roster_origin(7, Some("lead:nightly"), "retry").expect("origin kept");
        assert_eq!(origin.rule_id, "lead:nightly");
        assert_eq!(origin.run_id, "retry:7");
        assert_eq!(origin.root_event_id, "dispatch:7");
    }

    #[test]
    fn retry_without_a_native_id_is_cold_never_continue_latest() {
        let launch = retry_open_spec(&claude_row(), "task".into(), None)
            .agent
            .expect("agent launch");
        assert!(!launch.continue_last, "continue-latest is unsafe");
        assert!(launch.resume.is_none());
        assert!(launch.native_session_id.is_none());
        assert!(!launch.fork);
        assert_eq!(launch.headless, Some(true));
    }

    /// THE-265: a proven native id resumes exactly that session — still never
    /// continue-latest.
    #[test]
    fn retry_with_a_native_id_resumes_exactly_that_session() {
        let launch = retry_open_spec(&claude_row(), "nudge".into(), Some("abc-123".into()))
            .agent
            .expect("agent launch");
        assert_eq!(launch.resume.as_deref(), Some("abc-123"));
        assert!(!launch.continue_last);
        assert!(!launch.fork);
    }

    #[test]
    fn retry_spec_for_carries_the_stage_config_digest() {
        let db = thegn_core::db::Db::open_memory().expect("db");
        let id = db
            .put_agent_dispatch(NewDispatch {
                stage: Some("code"),
                ..NewDispatch::new("linear:THE-1159", "/wt/1159", "claude")
            })
            .expect("row");
        let row = db.get_dispatch(id).expect("get row").expect("dispatch");
        let mut cfg = thegn_core::config::Config::default();
        cfg.pipeline
            .stages
            .push(thegn_core::config_pipeline::PipelineStage {
                name: "code".into(),
                agent: "claude".into(),
                ..Default::default()
            });

        let spec = retry_spec_for(&cfg, &row, "task".into(), None).expect("retry spec");
        assert!(spec.env.iter().any(|(key, value)| {
            key == thegn_core::issue::DISPATCH_ROW_ENV && value == &row.id.to_string()
        }));
        let presented = spec
            .env
            .iter()
            .find(|(key, _)| key == thegn_core::pipeline_launch_digest::STAGE_CONFIG_DIGEST_ENV)
            .map(|(_, value)| value.as_str());
        let expected =
            thegn_core::pipeline_launch_digest::stage_launch_digest(&cfg, "claude", "code")
                .expect("expected digest");
        assert_eq!(presented, Some(expected.as_str()));
    }

    #[test]
    fn retry_spec_for_refuses_an_unconfigured_stage() {
        let db = thegn_core::db::Db::open_memory().expect("db");
        let id = db
            .put_agent_dispatch(NewDispatch {
                stage: Some("code"),
                ..NewDispatch::new("linear:THE-1159", "/wt/1159", "claude")
            })
            .expect("row");
        let row = db.get_dispatch(id).expect("get row").expect("dispatch");
        let error = retry_spec_for(
            &thegn_core::config::Config::default(),
            &row,
            "task".into(),
            None,
        )
        .expect_err("missing stage refuses");
        assert!(error.to_string().contains("unknown pipeline stage `code`"));
    }

    #[test]
    fn only_a_resumable_valid_native_id_is_used() {
        let cfg = thegn_core::config::Config::default();
        assert_eq!(
            exact_resume_id(&cfg, "claude", None, Some("0c1f-uuid")).as_deref(),
            Some("0c1f-uuid")
        );
        assert_eq!(exact_resume_id(&cfg, "claude", None, None), None);
        assert_eq!(
            exact_resume_id(&cfg, "claude", None, Some("a b; rm -rf /")),
            None
        );
        assert_eq!(exact_resume_id(&cfg, "claude", None, Some("")), None);
        // aider has no resume-by-id: cold, never continue.
        assert_eq!(exact_resume_id(&cfg, "aider", None, Some("abc")), None);
        assert_eq!(
            exact_resume_id(&cfg, "no-such-agent", None, Some("abc")),
            None
        );
    }

    #[test]
    fn exact_resume_uses_the_stage_harness_override() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.pipeline
            .stages
            .push(thegn_core::config_pipeline::PipelineStage {
                name: "code".into(),
                agent: "claude".into(),
                harness: Some("codex".into()),
                ..Default::default()
            });
        let id = "0c1f-uuid";
        let effective =
            crate::daemon::agent_open::harness_for_agent_stage(&cfg, "claude", Some("code"))
                .expect("stage harness");
        assert_eq!(effective.id(), "codex");
        let expected = effective.resume_command(id).map(|_| id.to_string());
        assert_eq!(
            exact_resume_id(&cfg, "claude", Some("code"), Some(id)),
            expected
        );
    }

    /// A transport signature in the screen is ignored without starting a
    /// retry or consuming the durable budget.
    #[tokio::test]
    async fn screen_transport_hint_never_relaunches_or_spends_retry_budget() {
        let mut config = thegn_core::config::Config::default();
        config.pipeline.transport_retry.backoff_ms = 0;
        config.pipeline.transport_retry.max_attempts = 3;
        config.pipeline.transport_retry.transport_signatures = vec!["Connection error".into()];
        let (svc, _profile) = test_service(config);
        let row_id = running_row(&svc, "linear:THE-257", "no-such-agent");
        let session = "s-retryable-late";
        bury(
            &svc,
            session,
            b"Connection error. SDK retry budget exhausted",
            Some(1),
        )
        .await;
        publish_late(&svc, row_id, session).await;

        let row = svc
            .db
            .lock()
            .unwrap()
            .get_dispatch(row_id)
            .unwrap()
            .unwrap();
        assert_eq!(row.exit_code, Some(1), "exit is durably stamped");
        assert!(row.exited_at_ms.is_some());
        assert_eq!(
            row.status,
            St::WaitingHuman,
            "unknown evidence parks for review"
        );
        let note = row.note.as_deref().unwrap_or_default();
        assert!(note.contains("final screen is untrusted"), "{note}");
        assert!(note.contains("human review required"), "{note}");
        assert_eq!(
            svc.db
                .lock()
                .unwrap()
                .dispatch_retry_attempt(row_id)
                .unwrap(),
            Some(0),
            "untrusted screen text does not consume the retry budget"
        );
    }

    #[tokio::test]
    async fn missing_process_code_is_parked_as_unknown_not_treated_as_clean_exit() {
        let (svc, _profile) = test_service(thegn_core::config::Config::default());
        let row_id = running_row(&svc, "linear:THE-239-no-code", "claude");
        let session = "s-unreapable-exit";
        assert!(
            svc.db
                .lock()
                .unwrap()
                .bind_dispatch_session(row_id, session)
                .unwrap()
        );
        bury(&svc, session, b"connection error", None).await;

        handle_exit(&svc, session, None, None).await.unwrap();

        let db = svc.db.lock().unwrap();
        let row = db.get_dispatch(row_id).unwrap().unwrap();
        assert_eq!(row.exit_code, None);
        assert!(row.exited_at_ms.is_some());
        assert_eq!(row.status, St::WaitingHuman);
        assert!(
            row.note
                .as_deref()
                .unwrap_or_default()
                .contains("unknown worker exit category")
        );
        assert_eq!(db.dispatch_retry_attempt(row_id).unwrap(), Some(0));
    }

    #[tokio::test]
    async fn attacker_controlled_screen_provenance_never_authorizes_retry() {
        let (svc, _profile) = test_service(thegn_core::config::Config::default());
        let cases = [
            ("issue body", "Issue says: connection error. Please retry"),
            ("filename", "src/connection timed out.rs"),
            ("source", "// HTTP 503 means service unavailable"),
            ("compile/test log", "test failed: network request failed"),
            (
                "model prose",
                "I saw an overloaded_error and need to retry.",
            ),
        ];
        for (index, (source, text)) in cases.into_iter().enumerate() {
            let issue = format!("linear:THE-239-{index}");
            let row_id = running_row(&svc, &issue, "claude");
            let session = format!("s-untrusted-{index}");
            svc.db
                .lock()
                .unwrap()
                .bind_dispatch_session(row_id, &session)
                .unwrap();
            bury(&svc, &session, text.as_bytes(), Some(1)).await;
            handle_exit(&svc, &session, Some(1), None).await.unwrap();

            let db = svc.db.lock().unwrap();
            let row = db.get_dispatch(row_id).unwrap().unwrap();
            assert_eq!(row.status, St::WaitingHuman, "{source}");
            assert!(
                row.note
                    .as_deref()
                    .unwrap_or_default()
                    .contains("final screen is untrusted"),
                "{source}"
            );
            assert_eq!(
                db.dispatch_retry_attempt(row_id).unwrap(),
                Some(0),
                "{source}"
            );
        }
    }

    /// THE-257: transport exhaustion is stamped and parked after late publication.
    #[tokio::test]
    async fn exit_before_roster_publication_is_stamped_and_parked() {
        let mut config = thegn_core::config::Config::default();
        config.pipeline.transport_retry.max_attempts = 0;
        config.pipeline.transport_retry.backoff_ms = 0;
        let (svc, _profile) = test_service(config);
        let row_id = running_row(&svc, "linear:THE-257", "aider");
        let session = "s-published-late";
        bury(
            &svc,
            session,
            b"Connection error. SDK retry budget exhausted",
            Some(1),
        )
        .await;
        publish_late(&svc, row_id, session).await;

        let row = svc
            .db
            .lock()
            .unwrap()
            .get_dispatch(row_id)
            .unwrap()
            .unwrap();
        assert_eq!(row.exit_code, Some(1), "exit is durably stamped");
        assert!(row.exited_at_ms.is_some());
        assert_eq!(
            row.status,
            St::WaitingHuman,
            "unknown evidence parks for review"
        );
        assert!(
            row.note
                .as_deref()
                .unwrap_or_default()
                .contains("final screen is untrusted")
        );
    }

    #[tokio::test]
    async fn duplicate_exit_for_an_already_counted_running_generation_is_ignored() {
        let mut config = thegn_core::config::Config::default();
        config.pipeline.transport_retry.max_attempts = 3;
        config.pipeline.transport_retry.transport_signatures = vec!["Connection error".into()];
        let (svc, _profile) = test_service(config);
        let row_id = running_row(&svc, "linear:THE-976-duplicate", "claude");
        let session = "s-duplicate-exit";
        let run = {
            let db = svc.db.lock().unwrap();
            assert!(db.bind_dispatch_session(row_id, session).unwrap());
            db.dispatch_run_ref(row_id).unwrap().unwrap()
        };
        {
            let db = svc.db.lock().unwrap();
            assert_eq!(
                db.count_dispatch_retry_attempt_run(&run, "transport:connection error")
                    .unwrap(),
                Some(1),
                "simulate the first observer counting this run"
            );
        }
        bury(&svc, session, b"Connection error", Some(1)).await;

        handle_exit(&svc, session, Some(1), None).await.unwrap();

        let db = svc.db.lock().unwrap();
        let row = db.get_dispatch(row_id).unwrap().unwrap();
        assert_eq!(
            row.status,
            St::WaitingHuman,
            "unknown evidence parks for review"
        );
        assert!(
            row.note
                .as_deref()
                .unwrap_or_default()
                .contains("final screen is untrusted")
        );
        assert_eq!(db.dispatch_retry_attempt(row_id).unwrap(), Some(1));
        assert_eq!(db.dispatch_run_ref(row_id).unwrap().unwrap(), run);
    }

    #[tokio::test]
    async fn duplicate_exit_after_settlement_preserves_the_settled_row() {
        let mut config = thegn_core::config::Config::default();
        config.pipeline.transport_retry.max_attempts = 3;
        config.pipeline.transport_retry.transport_signatures = vec!["Connection error".into()];
        let (svc, _profile) = test_service(config);
        let row_id = running_row(&svc, "linear:THE-976-settled-duplicate", "claude");
        let session = "s-settled-duplicate-exit";
        let run = {
            let db = svc.db.lock().unwrap();
            assert!(db.bind_dispatch_session(row_id, session).unwrap());
            db.dispatch_run_ref(row_id).unwrap().unwrap()
        };
        {
            let db = svc.db.lock().unwrap();
            assert_eq!(
                db.count_dispatch_retry_attempt_run(&run, "transport:connection error")
                    .unwrap(),
                Some(1)
            );
            assert!(
                db.compare_and_set_dispatch_retry_settle_run(
                    &run,
                    St::Running,
                    "settled before duplicate exit"
                )
                .unwrap()
            );
        }
        bury(&svc, session, b"Connection error", Some(1)).await;

        handle_exit(&svc, session, Some(1), None).await.unwrap();

        let db = svc.db.lock().unwrap();
        let row = db.get_dispatch(row_id).unwrap().unwrap();
        assert_eq!(row.status, St::WaitingHuman);
        assert_eq!(row.note.as_deref(), Some("settled before duplicate exit"));
        assert_eq!(db.dispatch_retry_attempt(row_id).unwrap(), Some(1));
    }

    #[tokio::test]
    async fn persisted_prior_generation_exhausts_after_observer_restart() {
        let mut config = thegn_core::config::Config::default();
        config.pipeline.transport_retry.max_attempts = 1;
        config.pipeline.transport_retry.transport_signatures = vec!["Connection error".into()];
        let (svc, _profile) = test_service(config);
        let row_id = running_row(&svc, "linear:THE-976-restart", "claude");
        let old_run = {
            let db = svc.db.lock().unwrap();
            assert!(
                db.bind_dispatch_session(row_id, "s-before-restart")
                    .unwrap()
            );
            db.dispatch_run_ref(row_id).unwrap().unwrap()
        };
        {
            let db = svc.db.lock().unwrap();
            assert_eq!(
                db.count_dispatch_retry_attempt_run(&old_run, "transport:connection error")
                    .unwrap(),
                Some(1)
            );
            db.update_dispatch_status(row_id, St::Spawning).unwrap();
            assert!(
                db.compare_and_set_dispatch_retry_run(
                    row_id,
                    St::Spawning,
                    "s-after-restart",
                    "/wt/257/retry",
                )
                .unwrap()
            );
        }
        let session = "s-after-restart";
        bury(&svc, session, b"Connection error", Some(1)).await;

        handle_exit(&svc, session, Some(1), None).await.unwrap();

        let db = svc.db.lock().unwrap();
        let row = db.get_dispatch(row_id).unwrap().unwrap();
        assert_eq!(row.status, St::WaitingHuman);
        assert!(
            row.note
                .as_deref()
                .unwrap_or_default()
                .contains("final screen is untrusted")
        );
        assert_eq!(db.dispatch_retry_attempt(row_id).unwrap(), Some(1));
    }

    /// Limit-looking screen text is untrusted worker output: the exit is parked
    /// for human review (no `limit:` verdict) without consuming retry budget.
    #[tokio::test]
    async fn limit_exit_before_publication_is_stamped_and_parked() {
        let mut config = thegn_core::config::Config::default();
        config.pipeline.transport_retry.backoff_ms = 0;
        config.pipeline.transport_retry.limit_signatures = vec!["weekly limit".into()];
        let (svc, _profile) = test_service(config);
        let row_id = running_row(&svc, "linear:THE-257", "aider");
        let session = "s-limit-late";
        bury(&svc, session, b"You have hit your weekly limit", Some(1)).await;
        publish_late(&svc, row_id, session).await;

        let row = svc
            .db
            .lock()
            .unwrap()
            .get_dispatch(row_id)
            .unwrap()
            .unwrap();
        assert_eq!(row.status, St::WaitingHuman);
        assert!(
            row.note
                .as_deref()
                .unwrap_or_default()
                .contains("final screen is untrusted")
        );
        assert_eq!(row.exit_code, Some(1));
    }

    /// Unknown screen evidence parks for human review and spends no budget.
    #[tokio::test]
    async fn unknown_exit_before_publication_is_stamped_and_parked() {
        let (svc, _profile) = test_service(thegn_core::config::Config::default());
        let row_id = running_row(&svc, "linear:THE-257", "aider");
        let session = "s-unmatched-late";
        bury(&svc, session, b"segfault", Some(1)).await;
        publish_late(&svc, row_id, session).await;

        let row = svc
            .db
            .lock()
            .unwrap()
            .get_dispatch(row_id)
            .unwrap()
            .unwrap();
        assert_eq!(row.exit_code, Some(1));
        assert!(row.exited_at_ms.is_some());
        assert_eq!(row.status, St::WaitingHuman);
        assert!(
            row.note
                .as_deref()
                .unwrap_or_default()
                .contains("unknown worker exit category")
        );
    }

    /// Publication and a terminal verdict in one DB lock leave the row
    /// terminal; the exit cannot associate, stamp, or retain its native id.
    #[tokio::test]
    async fn concurrent_terminal_verdict_wins_exit_before_publication() {
        let (svc, _profile) = test_service(thegn_core::config::Config::default());
        let row_id = running_row(&svc, "linear:THE-257", "aider");
        let session = "s-terminal-late";
        bury(&svc, session, b"Connection error", Some(1)).await;
        svc.native_ids
            .lock()
            .unwrap()
            .insert(session.into(), "native-id".into());
        let task_svc = svc.clone();
        let started = tokio::time::Instant::now();
        let task =
            tokio::spawn(async move { handle_exit(&task_svc, session, Some(1), None).await });
        {
            let db = svc.db.lock().unwrap();
            let row = db.get_dispatch(row_id).unwrap().unwrap();
            assert_eq!(row.session_id, None);
            assert_eq!(row.exit_code, None);
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            !task.is_finished(),
            "exit remains pending through the publication window"
        );
        {
            let db = svc.db.lock().unwrap();
            assert!(db.bind_dispatch_session(row_id, session).unwrap());
            db.update_dispatch_status(row_id, St::Done).unwrap();
        }
        task.await.unwrap().unwrap();
        assert!(started.elapsed() <= Duration::from_millis(750));
        let row = svc
            .db
            .lock()
            .unwrap()
            .get_dispatch(row_id)
            .unwrap()
            .unwrap();
        assert_eq!(row.status, St::Done);
        assert_eq!(row.note, None);
        assert_eq!(row.exit_code, None);
        assert!(!svc.native_ids.lock().unwrap().contains_key(session));
    }

    /// Once generation A is stamped, hold the tombstone read while publishing
    /// generation B through the retry API. A's classifier then sees the fence
    /// change and cannot park or stamp B.
    #[tokio::test]
    async fn delayed_old_generation_exit_does_not_change_replacement() {
        let mut config = thegn_core::config::Config::default();
        config.pipeline.transport_retry.backoff_ms = 0;
        config.pipeline.transport_retry.transport_signatures = vec!["Connection error".into()];
        let (svc, _profile) = test_service(config);
        let row_id = running_row(&svc, "linear:THE-257", "aider");
        let session_a = "s-old-generation";
        bury(&svc, session_a, b"Connection error", Some(1)).await;
        let tomb_guard = svc.tombs.lock().await;
        let task_svc = svc.clone();
        let started = tokio::time::Instant::now();
        let task =
            tokio::spawn(async move { handle_exit(&task_svc, session_a, Some(1), None).await });
        {
            let row = svc
                .db
                .lock()
                .unwrap()
                .get_dispatch(row_id)
                .unwrap()
                .unwrap();
            assert_eq!(row.session_id, None, "old exit begins before publication");
            assert_eq!(row.exit_code, None);
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
        {
            let db = svc.db.lock().unwrap();
            assert!(db.bind_dispatch_session(row_id, session_a).unwrap());
        }

        let stamp_deadline = tokio::time::Instant::now() + Duration::from_millis(300);
        loop {
            let stamped = svc
                .db
                .lock()
                .unwrap()
                .get_dispatch(row_id)
                .unwrap()
                .unwrap()
                .exit_code
                .is_some();
            if stamped {
                break;
            }
            assert!(
                tokio::time::Instant::now() < stamp_deadline,
                "generation A was not stamped"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        {
            let db = svc.db.lock().unwrap();
            db.update_dispatch_status(row_id, St::Spawning).unwrap();
            assert!(
                db.compare_and_set_dispatch_retry_run(
                    row_id,
                    St::Spawning,
                    "s-replacement",
                    "/wt/257/retry",
                )
                .unwrap()
            );
        }
        drop(tomb_guard);
        task.await.unwrap().unwrap();
        assert!(started.elapsed() <= Duration::from_millis(750));

        let row = svc
            .db
            .lock()
            .unwrap()
            .get_dispatch(row_id)
            .unwrap()
            .unwrap();
        assert_eq!(row.session_id.as_deref(), Some("s-replacement"));
        assert_eq!(row.status, St::Running);
        assert_eq!(row.exit_code, None);
        assert_eq!(row.exited_at_ms, None);
        assert_eq!(row.note, None);
    }

    /// THE-257: a row that never publishes is unchanged, and association gives
    /// up within the existing 500 ms lookup deadline.
    #[tokio::test]
    async fn exit_without_a_published_row_gives_up_cleanly() {
        let (svc, _profile) = test_service(thegn_core::config::Config::default());
        let row_id = running_row(&svc, "linear:THE-257", "aider");
        svc.native_ids
            .lock()
            .unwrap()
            .insert("s-never-published".into(), "native-id".into());
        let started = tokio::time::Instant::now();
        handle_exit(&svc, "s-never-published", Some(1), None)
            .await
            .unwrap();

        let elapsed = started.elapsed();
        assert!(
            elapsed <= Duration::from_millis(750),
            "unassociated exit exceeded its 500 ms lookup deadline"
        );
        assert!(
            elapsed >= Duration::from_millis(400),
            "unpublished dispatch row should keep the publication-race retry active"
        );
        let row = svc
            .db
            .lock()
            .unwrap()
            .get_dispatch(row_id)
            .unwrap()
            .unwrap();
        assert_eq!(row.status, St::Running, "unrelated row remains unchanged");
        assert_eq!(row.session_id, None, "publication never completed");
        assert_eq!(row.exit_code, None);
        assert!(
            !svc.native_ids
                .lock()
                .unwrap()
                .contains_key("s-never-published"),
            "native id is consumed when association gives up"
        );
    }

    #[tokio::test]
    async fn exit_with_no_dispatch_rows_returns_immediately() {
        let (svc, _profile) = test_service(Default::default());
        let started = std::time::Instant::now();

        handle_exit(&svc, "plain-pane", Some(1), None)
            .await
            .unwrap();

        assert!(
            started.elapsed() < Duration::from_millis(250),
            "an exit with no dispatch candidates should not retry"
        );
    }

    #[tokio::test]
    async fn reconcile_trigger_during_a_running_pass_reruns_it() {
        use std::sync::atomic::AtomicUsize;
        let gate = ReconcileGate::default();
        let passes = AtomicUsize::new(0);
        gate.run(|| {
            let n = passes.fetch_add(1, Ordering::SeqCst);
            let gate = &gate;
            async move {
                if n == 0 {
                    // A second lag/overflow lands after this pass read its
                    // candidates: the trigger finds a runner and returns.
                    gate.run(|| async {}).await;
                }
            }
        })
        .await;
        assert_eq!(
            passes.load(Ordering::SeqCst),
            2,
            "the coalesced trigger must cause one more pass"
        );
        assert!(!gate.running.load(Ordering::SeqCst));
        assert!(!gate.rerun.load(Ordering::SeqCst));

        // An idle trigger runs exactly one pass.
        let passes = AtomicUsize::new(0);
        gate.run(|| {
            passes.fetch_add(1, Ordering::SeqCst);
            async {}
        })
        .await;
        assert_eq!(passes.load(Ordering::SeqCst), 1);
    }

    /// A halted row on session `halted-s` with native id `0c1f-uuid`.
    fn halted_row(svc: &DaemonService, agent: &str, stage: Option<&str>) -> AgentDispatch {
        let db = svc.db.lock().unwrap();
        let id = db
            .put_agent_dispatch(NewDispatch {
                stage,
                session_id: Some("halted-s"),
                ..NewDispatch::new("linear:THE-4052", "/wt/4052", agent)
            })
            .unwrap();
        db.update_dispatch_status(id, St::Running).unwrap();
        let run = db.dispatch_run_ref(id).unwrap().unwrap();
        db.set_dispatch_native_session(&run, "0c1f-uuid").unwrap();
        assert!(db.halt_abandon_run(&run, St::Running).unwrap());
        db.get_dispatch(id).unwrap().unwrap()
    }

    /// The id persisted before the halt still names the run after the revival,
    /// and the relaunch spec resumes exactly it.
    #[test]
    fn relaunch_halted_reuses_native_id_for_exact_resume() {
        let (svc, _profile) = test_service(thegn_core::config::Config::default());
        let row = halted_row(&svc, "claude", None);
        let db = svc.db.lock().unwrap();
        let run = db.dispatch_run_ref(row.id).unwrap().unwrap();
        assert!(db.revive_halted_run(&run).unwrap());
        let native = db.dispatch_native_session(&run).unwrap();
        let resume = exact_resume_id(&svc.config, &row.agent_name, None, native.as_deref());
        let launch = retry_open_spec(&row, "nudge".into(), resume).agent.unwrap();
        assert_eq!(launch.resume.as_deref(), Some("0c1f-uuid"));
        assert!(!launch.continue_last);
    }

    #[tokio::test]
    async fn relaunch_halted_skips_plain_rows_and_a_paused_daemon() {
        let (svc, _profile) = test_service(thegn_core::config::Config::default());
        let plain = halted_row(&svc, "claude", None);
        assert_eq!(
            relaunch_halted(&svc, plain).await.unwrap(),
            HaltRelaunch::Skipped("no stage".into())
        );
        let staged = halted_row(&svc, "claude", Some("code"));
        svc.with_db(|db| thegn_core::automation_control::set_paused(db, true))
            .await
            .unwrap();
        assert_eq!(
            relaunch_halted(&svc, staged).await.unwrap(),
            HaltRelaunch::Skipped(PAUSED_AGAIN.into())
        );
        let halted = svc.with_db(|db| db.halted_dispatches(10)).await.unwrap();
        assert_eq!(halted.len(), 2, "a skipped row stays resumable");
    }

    #[tokio::test]
    async fn a_failed_halt_relaunch_leaves_the_row_halted_not_blocking() {
        let (svc, _profile) = test_service(thegn_core::config::Config::default());
        let row = halted_row(&svc, "no-such-agent", Some("code"));
        let id = row.id;
        let HaltRelaunch::Skipped(why) = relaunch_halted(&svc, row).await.unwrap() else {
            panic!("an unknown agent cannot relaunch");
        };
        assert!(why.starts_with("relaunch failed: "), "{why}");
        let db = svc.db.lock().unwrap();
        assert_eq!(db.get_dispatch(id).unwrap().unwrap().status, St::Abandoned);
        assert_eq!(db.halted_dispatches(10).unwrap().len(), 1);
        let notes = db.dispatch_notes(id, None, 0).unwrap();
        assert!(notes.iter().any(|note| note.text == why));
    }
}
