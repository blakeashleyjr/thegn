//! Periodic roster self-heal — the daemon half of `dispatch reap`.
//!
//! The failure this exists to end: a stage worker does its work, commits its
//! artifact, and dies before calling `dispatch report`. `pipeline_reap`
//! classifies that correctly, but until now its only caller was the CLI verb
//! (`cmd::dispatch::reap`), so a row stayed `running` — indistinguishable from
//! a live worker — until a human happened to type the command. Across the
//! 469-row pipeline run that produced 40 rows recording no reason at all, and
//! it is the mechanism behind the 121-unclosable-row incident.
//!
//! # What this task may and may not write
//!
//! `pipeline_retry`'s header states the rule the daemon has always followed:
//! *the daemon can park a row but never finish one*. This task **extends that
//! rule in exactly one direction**, and it is worth being precise about why.
//!
//! - **`CloseDone` → `done`.** Allowed. This verdict fires only when the
//!   artifact exists, is committed and unchanged in `HEAD`, and a report with
//!   valid PASS gate evidence is filed and the latest trusted gate attestation
//!   satisfies the row's current HEAD — the same gate `dispatch set-status
//!   done` enforces on the supervisor's behalf. Applying it is arithmetic on
//!   recorded facts, not a judgement about whether the work was any good, so
//!   there is nothing here for a human to decide differently. Refusing to
//!   apply it would not protect anything; it would only mean the row keeps
//!   lying about being live. A plain run (`agent run --track`, no stage and no
//!   artifact) gets the same verdict from exit code 0 alone, because it promised
//!   no handoff: that is how `--wait` closes the same row.
//! - **`MarkFailed` → `waiting_human` + a note.** Parked, never failed. The
//!   CLI writes `failed` here because a supervisor is present and owns the
//!   verdict; the daemon has no such standing, and "the worker vanished leaving
//!   nothing" is exactly the case a human should look at.
//! - **`NeedsDecision` → untouched.** Explicitly a human's call
//!   (`thegn_core::pipeline_reap`'s module doc).
//! - **`Live` / `Closed` → untouched.**
//!
//! # Runs a previous daemon hosted
//!
//! A daemon's sessions die with it, and only that daemon could stamp their
//! exits. Each run therefore carries its host's epoch, and `reconcile_epochs`
//! stamps the exit of a run whose daemon is gone: once at start, before the
//! stage executor reconciles, and again at the head of every pass here. It
//! writes evidence only. The classification above still decides the row.
//!
//! # Cadence
//!
//! A slow timer, deliberately unlike `super::HEARTBEAT_SECS`: each pass
//! verifies every active artifact-bearing row whose worker has exited and may
//! run four `git` commands per such row (index, root, artifact diff, and
//! status), so it runs on its own long interval and does that work inside
//! `spawn_blocking` — never on the runtime, and never on the compositor's loop
//! (this is the daemon process; the 0%-idle contract still applies to the
//! host).

use std::sync::Arc;
use std::time::Duration;

use super::service::DaemonService;
use thegn_core::issue::AgentDispatchStatus;
use thegn_core::pipeline_reap::ReapVerdict;

/// How often to reconcile. Long on purpose: the work is per-row git I/O, and
/// nothing here is latency-sensitive — a stale row costs a supervisor's
/// attention, not a user's frame.
const REAP_INTERVAL_SECS: u64 = 300;

/// Stage concurrency bounds live rows, and this cap bounds each read. If the
/// oldest page stays Running without a transition, newer rows may be starved.
const REAP_ROW_LIMIT: usize = 512;

/// Wait this long after daemon start before the first pass, so a restart that
/// is about to re-adopt live sessions does not read them as absent and park
/// rows that are seconds away from checking back in.
const REAP_FIRST_DELAY_SECS: u64 = 60;

pub(crate) fn spawn(svc: Arc<DaemonService>) {
    tokio::spawn(reap_loop(svc));
}

async fn reap_loop(svc: Arc<DaemonService>) {
    tokio::time::sleep(Duration::from_secs(REAP_FIRST_DELAY_SECS)).await;
    let mut tick = tokio::time::interval(Duration::from_secs(REAP_INTERVAL_SECS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        // The daemon's own session map is the liveness source: it holds live
        // entries only (an exited session becomes a `Lookup::Dead` tombstone),
        // so this needs no control round-trip to ourselves.
        let live_ids: Vec<String> = { svc.sessions.lock().await.keys().cloned().collect() };
        let db = svc.db.clone();
        let epoch = svc.dispatch_epoch().map(str::to_owned);
        let spawning_relaunches = svc.spawning_relaunches.clone();
        let fresh = svc.clone();
        // best-effort: a failed pass is retried on the next tick; a reap that
        // cannot read git must never take the daemon down.
        let _ = tokio::task::spawn_blocking(move || {
            // THE-267: re-read liveness immediately before each mutation. The
            // plan's slow git/fs probes widen the window in which a worker can
            // open; `blocking_lock` is legal here (blocking pool, not async).
            let fresh_live = move || -> Option<Vec<String>> {
                Some(fresh.sessions.blocking_lock().keys().cloned().collect())
            };
            // Snapshot the relaunch guard only when the stale-spawning step
            // runs, after the slow running-row pass: a relaunch registered
            // during that pass must still be seen as in flight.
            let in_flight = move || in_flight_relaunches(&spawning_relaunches);
            reap_pass(&db, epoch.as_deref(), &live_ids, &in_flight, &fresh_live)
        })
        .await;
        // A pass can close or park rows; the pipeline topic follows them.
        svc.views.poke(&thegn_core::view::TopicId::Pipeline);
    }
}

/// Epochs of other daemons whose registered process is still alive. A stale
/// heartbeat can mean suspension or a database stall; startup retains expired
/// rows while their PID is alive, so this check does not confuse that with
/// proof that the daemon's workers have disappeared. A different daemon under
/// our own pid is gone, however (THE-4631).
fn other_live_epochs(
    rows: &[thegn_core::store::DaemonRow],
    own_epoch: &str,
    own_pid: u32,
    pid_alive: impl Fn(i64) -> bool,
) -> std::collections::HashSet<String> {
    rows.iter()
        .filter(|row| {
            row.daemon_id != own_epoch
                && thegn_core::store::DaemonRow::other_process_alive(row.pid, own_pid, &pid_alive)
        })
        .map(|row| row.daemon_id.clone())
        .collect()
}

/// Stamp the exit of every run whose daemon is gone, and claim the runs this
/// daemon hosts that another process published (THE-4042). Database work and
/// pid probes only.
pub(super) fn reconcile_epochs(db: &thegn_core::db::Db, own_epoch: &str, live_sessions: &[String]) {
    reconcile_epochs_as(db, own_epoch, std::process::id(), live_sessions);
}

/// [`reconcile_epochs`] for the daemon process `own_pid`.
fn reconcile_epochs_as(
    db: &thegn_core::db::Db,
    own_epoch: &str,
    own_pid: u32,
    live_sessions: &[String],
) {
    use thegn_core::store::ControlStore as _;
    // Without the registry another daemon's live runs look orphaned, so a
    // failed read skips the step until the next pass.
    let outcome = db.daemons().and_then(|rows| {
        let others = other_live_epochs(&rows, own_epoch, own_pid, crate::platform::pid_alive);
        db.reconcile_dispatch_epochs(own_epoch, &others, &live_sessions.iter().cloned().collect())
    });
    match outcome {
        Ok(outcome) if !outcome.orphaned.is_empty() => {
            tracing::warn!(
                target: "thegn::pipeline", rows = ?outcome.orphaned,
                "stamped runs whose daemon is gone as exited"
            );
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(target: "thegn::pipeline", %error, "daemon epoch reconcile failed");
        }
    }
}

/// One periodic pass: record exits only a dead daemon could have seen, then
/// classify. An in-process host has no `epoch` and skips the first step.
fn reap_pass(
    db: &super::service::SharedDb,
    epoch: Option<&str>,
    live_ids: &[String],
    in_flight: &dyn Fn() -> std::collections::HashSet<i64>,
    fresh_live: &dyn Fn() -> Option<Vec<String>>,
) {
    if let Some(epoch) = epoch
        && let Ok(db) = db.lock()
    {
        reconcile_epochs(&db, epoch, live_ids);
    }
    reap_pass_with_in_flight(db, live_ids, in_flight, fresh_live);
}

/// One real pass over the on-disk roster, for tests of code that must survive
/// a reaper tick.
#[cfg(test)]
pub(crate) fn reap_pass_for_test(live_ids: &[String]) {
    let db = Arc::new(std::sync::Mutex::new(
        thegn_core::db::Db::open().expect("isolated state database"),
    ));
    reap_pass_with_in_flight(&db, live_ids, &std::collections::HashSet::new, &|| {
        Some(live_ids.to_vec())
    });
}

/// Snapshot the in-process relaunch guard set. A poisoned mutex still holds
/// the ids of relaunches in progress (a panicking holder does not clear them),
/// so recover the data like the other daemon locks: reading it as empty would
/// leave a slow relaunch protected only by the status-age check.
fn in_flight_relaunches(
    ids: &std::sync::Mutex<std::collections::HashMap<i64, usize>>,
) -> std::collections::HashSet<i64> {
    ids.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .keys()
        .copied()
        .collect()
}

pub(super) fn reap_pass_with_in_flight(
    db: &super::service::SharedDb,
    live_ids: &[String],
    in_flight: &dyn Fn() -> std::collections::HashSet<i64>,
    fresh_live: &dyn Fn() -> Option<Vec<String>>,
) {
    reap_pass_with_stale_ms(
        db,
        live_ids,
        in_flight,
        fresh_live,
        thegn_core::pipeline_reap::SPAWNING_STALE_MS,
    );
}

/// One pass. `in_flight` is read after the running-row pass, which can take
/// minutes of git I/O, so a relaunch registered meanwhile is still guarded.
fn reap_pass_with_stale_ms(
    db: &super::service::SharedDb,
    live_ids: &[String],
    in_flight: &dyn Fn() -> std::collections::HashSet<i64>,
    fresh_live: &dyn Fn() -> Option<Vec<String>>,
    stale_ms: i64,
) {
    reap_running(db, live_ids, REAP_ROW_LIMIT, fresh_live);
    reap_stale_spawning(
        db,
        thegn_core::util::now_ms(),
        stale_ms,
        &in_flight(),
        fresh_live,
    );
}

/// The note for a row this daemon parks because of `why`. It becomes the row's
/// newest dispatch note, ahead of any restart note in the `note` column, so it
/// carries the run's resume command too (THE-4640). Other code matches on the
/// `reaped (daemon): ` prefix.
fn park_note(
    db: &thegn_core::db::Db,
    run: &thegn_core::issue::DispatchRunRef,
    why: &str,
) -> String {
    let resume = db.dispatch_resume_command(run).unwrap_or_else(|error| {
        tracing::warn!(
            target: "thegn::pipeline", row = run.id, %error,
            "resume command unavailable for the park note"
        );
        None
    });
    thegn_core::db_dispatch_epoch::note_with_resume(
        &format!("reaped (daemon): {why}"),
        resume.as_deref(),
    )
}

/// THE-739: surface a `spawning` row abandoned by a daemon crash to a
/// supervisor. `waiting_human` does not release its capacity slot. An
/// in-process guard protects a slow relaunch in this daemon; after a crash the
/// set is empty, and the status age is a secondary check. Parking still uses a
/// run-fenced CAS, so publication of a replacement run defeats an old plan. A
/// row whose session is live (or whose liveness is unreadable) is never touched.
fn reap_stale_spawning(
    db: &super::service::SharedDb,
    now_ms: i64,
    stale_ms: i64,
    in_flight: &std::collections::HashSet<i64>,
    fresh_live: &dyn Fn() -> Option<Vec<String>>,
) {
    let candidates = match db.lock() {
        Ok(db) => match db.spawning_run_refs(now_ms.saturating_sub(stale_ms)) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(target: "thegn::pipeline", error = %e, "stale-spawning read failed");
                return;
            }
        },
        Err(_) => return,
    };
    if candidates.is_empty() {
        return;
    }
    let Some(live) = fresh_live() else {
        return;
    };
    for (run, changed_at_ms) in &candidates {
        if in_flight.contains(&run.id)
            || !thegn_core::pipeline_reap::spawning_is_stale(*changed_at_ms, now_ms, stale_ms)
        {
            continue;
        }
        if !run.session_id.is_empty() && live.contains(&run.session_id) {
            continue;
        }
        let db = match db.lock() {
            Ok(db) => db,
            Err(_) => return,
        };
        let note = park_note(
            &db,
            run,
            "relaunch abandoned in spawning (no live session); parked for a supervisor",
        );
        if matches!(
            db.compare_and_set_dispatch_status_run(
                run,
                AgentDispatchStatus::Spawning,
                AgentDispatchStatus::WaitingHuman,
                Some(&note),
            ),
            Ok(true)
        ) {
            tracing::info!(
                target: "thegn::pipeline", row = run.id,
                "reaped: stale spawning row parked for a supervisor"
            );
        }
    }
}

fn reap_running(
    db: &super::service::SharedDb,
    live_ids: &[String],
    limit: usize,
    fresh_live: &dyn Fn() -> Option<Vec<String>>,
) {
    reap_running_observed(db, live_ids, limit, fresh_live, &|| {});
}

/// `reap_running`, calling `after_rows` between the row snapshot and the
/// done-gate evidence reads: the window another connection can write in.
fn reap_running_observed(
    db: &super::service::SharedDb,
    live_ids: &[String],
    limit: usize,
    fresh_live: &dyn Fn() -> Option<Vec<String>>,
    after_rows: &dyn Fn(),
) {
    // Snapshot under the shared mutex, then release it before any filesystem
    // or git work. A large stale roster must not stop unrelated daemon DB
    // operations for the duration of hundreds of subprocesses.
    let (rows, runs, evidence) = match db.lock() {
        Ok(db) => {
            // Never include `Spawning`: a retry reserves the row that way
            // mid-relaunch without bumping `run_gen`, so its old session and
            // exit stamp are not evidence about the worker being opened.
            match db.reap_dispatch_snapshots_with_status(&[AgentDispatchStatus::Running], limit) {
                Ok((snapshots, truncated)) => {
                    if truncated {
                        tracing::warn!(
                            target: "thegn::pipeline",
                            limit,
                            "reap pass truncated; older non-transitionable running rows may starve newer rows"
                        );
                    }
                    // One statement yields each row's exit stamp and the run
                    // each plan entry is fenced on, so a replacement published
                    // by another connection cannot inherit the old run's exit.
                    let (rows, runs): (Vec<_>, Vec<_>) = snapshots
                        .into_iter()
                        .map(|(row, run, _)| (row, run))
                        .unzip();
                    after_rows();
                    let mut evidence = crate::cmd::dispatch::reap_row_evidence(&db, &rows);
                    crate::cmd::dispatch::drop_foreign_fences(&mut evidence, &runs);
                    (rows, runs, evidence)
                }
                Err(e) => {
                    tracing::debug!(target: "thegn::pipeline", error = %e, "reap pass could not snapshot");
                    return;
                }
            }
        }
        Err(_) => return,
    };
    let plan = crate::cmd::dispatch::reap_plan_rows(&rows, Some(live_ids), &evidence);
    // One fresh liveness read for the whole apply phase.
    let fresh: Option<std::collections::HashSet<String>> =
        fresh_live().map(|v| v.into_iter().collect());
    for r in &plan {
        if !matches!(
            r.verdict,
            ReapVerdict::CloseDone | ReapVerdict::MarkFailed { .. } | ReapVerdict::Park { .. }
        ) {
            continue;
        }
        let Some(run) = runs.iter().find(|x| x.id == r.id) else {
            continue;
        };
        // Exact-session liveness, fresh: a session that is live now (opened
        // after the snapshot) or an unreadable daemon is a no-op.
        match &fresh {
            Some(now) if !now.contains(&run.session_id) => {}
            _ => {
                tracing::debug!(
                    target: "thegn::pipeline", row = r.id,
                    "reap skipped: session live or liveness unavailable at apply"
                );
                continue;
            }
        }
        let db = match db.lock() {
            Ok(db) => db,
            Err(_) => return,
        };
        match &r.verdict {
            ReapVerdict::CloseDone => {
                let Some(fence) = evidence.get(&r.id).and_then(|row| row.done_fence.as_ref())
                else {
                    tracing::debug!(
                        target: "thegn::pipeline", row = r.id,
                        "reap skipped: done-gate evidence unavailable at apply"
                    );
                    continue;
                };
                if matches!(
                    crate::cmd::dispatch::apply_close_done(
                        &db,
                        run,
                        r.observed_status,
                        fence,
                        "reaped (daemon)",
                    ),
                    Ok(true)
                ) {
                    tracing::info!(
                        target: "thegn::pipeline",
                        row = r.id,
                        "reaped: closing done (gated handoff, or a plain run that exited 0)"
                    );
                    // b155: the stage executor re-plans the lane.
                    super::stage_executor::kick_row(r.id);
                }
            }
            ReapVerdict::MarkFailed { why } | ReapVerdict::Park { why } => {
                // Park, do not fail. Status and reason are one atomic,
                // compare-and-set transition: a concurrent human decision wins.
                let note = park_note(&db, run, why);
                if matches!(
                    db.compare_and_set_dispatch_status_run(
                        run,
                        r.observed_status,
                        AgentDispatchStatus::WaitingHuman,
                        Some(&note),
                    ),
                    Ok(true)
                ) {
                    tracing::info!(
                        target: "thegn::pipeline",
                        row = r.id, why = %why,
                        "reaped: parked for a supervisor"
                    );
                }
            }
            // A human's call, or nothing to do.
            // `Unknown` belongs with the do-nothing arms, not the reaping
            // ones: it means liveness could not be established, and this
            // reaper's doctrine is that it may park a row but never finish one.
            // Acting on an unknown row is the guess the fail-closed change
            // exists to prevent.
            ReapVerdict::NeedsDecision { .. }
            | ReapVerdict::Unknown { .. }
            | ReapVerdict::Live
            | ReapVerdict::Closed => {}
        }
    }
}

// Cadence invariants, pinned at COMPILE time rather than in a `#[test]`: both
// operands are constants, so a runtime `assert!` on them is tautological — it
// can never observe a violation a compile could not (clippy's
// `assertions_on_constants` says exactly this). As `const` assertions they
// genuinely cannot be violated: lowering either value stops the build.
//
// A restart re-adopts its sessions asynchronously, so an immediate first pass
// would read live workers as absent and park rows that are seconds from
// checking back in. And each pass walks every active row's worktree and shells
// out to `git`, which is not something to do on a short timer.
const _: () = assert!(
    REAP_FIRST_DELAY_SECS >= 30,
    "first pass must not race a restart's session re-adoption"
);
const _: () = assert!(
    REAP_INTERVAL_SECS >= 60,
    "this pass does per-row git I/O; it must stay a slow timer"
);

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::Mutex;
    use thegn_core::db::Db;
    use thegn_core::issue::NewDispatch;
    use thegn_core::pipeline_gate_attest::{GateAttestation, GateOutcome, GateRunner};
    use thegn_core::store::NotificationStore;

    #[test]
    fn in_flight_relaunches_survive_a_poisoned_guard_mutex() {
        let ids = std::sync::Arc::new(Mutex::new(std::collections::HashMap::from([(
            7_i64, 1_usize,
        )])));
        let poisoner = ids.clone();
        let _ = std::thread::spawn(move || {
            let _held = poisoner.lock().unwrap();
            panic!("poison the relaunch guard set");
        })
        .join();
        assert!(ids.is_poisoned());
        // The relaunch of row 7 is still in progress: the stale-spawning pass
        // must keep skipping it rather than read the set as empty.
        assert!(in_flight_relaunches(&ids).contains(&7));
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture setup is synchronous and runs no production or event-loop code"
    )]
    fn git(dir: &std::path::Path, args: &[&str]) {
        let status = thegn_core::util::git_cmd(dir)
            // Test repositories must not inherit interactive signing from the
            // developer's global config. A signed commit would launch pinentry
            // in this headless test and make the suite depend on workstation
            // credentials rather than the fixture itself.
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    /// A committed repository, so an absent artifact is an observed negative
    /// rather than an unobservable Git probe (which the reaper leaves alone).
    fn observed_worktree(wt: &std::path::Path) {
        std::fs::create_dir(wt).unwrap();
        git(wt, &["init", "-q"]);
        git(wt, &["config", "user.email", "test@example.com"]);
        git(wt, &["config", "user.name", "Test"]);
        git(wt, &["commit", "-q", "--allow-empty", "-m", "base"]);
    }

    fn row(db: &Db, wt: &std::path::Path, artifact: &str) -> i64 {
        let id = db
            .put_agent_dispatch(NewDispatch {
                issue_id: "linear:THE-1",
                worktree_path: wt.to_str().unwrap(),
                agent_name: "worker",
                stage: Some("code"),
                parent_id: None,
                session_id: Some("dead-session"),
                artifact_path: Some(artifact),
                chunk_path: None,
            })
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        let run = db.dispatch_run_ref(id).unwrap().unwrap();
        db.stamp_dispatch_exit(&run, Some(0)).unwrap();
        id
    }

    #[test]
    fn a_pass_leaves_a_row_reserved_for_a_quota_retry_alone() {
        let state = crate::testenv::IsolatedState::new();
        let wt = state.root().join("wt");
        observed_worktree(&wt);
        let db = Db::open().unwrap();
        let reserved = row(&db, &wt, "reserved.md");
        let abandoned = row(&db, &wt, "abandoned.md");
        let run = db.dispatch_run_ref(reserved).unwrap().unwrap();
        assert!(
            db.reserve_dispatch_retry(&run, Some(1), "retrying")
                .unwrap()
                .is_some()
        );
        reap_pass_for_test(&[]);
        let status = |id| db.get_dispatch(id).unwrap().unwrap().status;
        assert_eq!(status(reserved), AgentDispatchStatus::Spawning);
        assert_eq!(status(abandoned), AgentDispatchStatus::WaitingHuman);
    }

    #[test]
    fn bounded_pass_defers_newer_running_rows_to_the_next_pass() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Db::open_at(&dir.path().join("thegn.db")).unwrap();
        let wt = dir.path().join("wt");
        observed_worktree(&wt);
        let older = row(&db, &wt, "older.md");
        let newer = row(&db, &wt, "newer.md");
        let shared = Arc::new(Mutex::new(db));

        reap_running(&shared, &[], 1, &|| Some(Vec::new()));
        assert_eq!(status_of(&shared, older), AgentDispatchStatus::WaitingHuman);
        assert_eq!(status_of(&shared, newer), AgentDispatchStatus::Running);

        reap_running(&shared, &[], 1, &|| Some(Vec::new()));
        assert_eq!(status_of(&shared, newer), AgentDispatchStatus::WaitingHuman);
    }

    /// Record a passing trusted gate for the worktree's current HEAD.
    fn attest(db: &Db, id: i64, wt: &std::path::Path, log_path: &std::path::Path) {
        let repo = std::fs::canonicalize(wt).unwrap();
        let repo_common = thegn_core::util::git_out_allow_empty(
            wt,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .unwrap();
        let repo_common = std::fs::canonicalize(repo_common.trim()).unwrap();
        let branch_ref =
            thegn_core::util::git_out_allow_empty(wt, &["symbolic-ref", "-q", "HEAD"]).unwrap();
        let commit_oid =
            thegn_core::util::git_out_allow_empty(wt, &["rev-parse", "--verify", "HEAD^{commit}"])
                .unwrap();
        let tree_oid =
            thegn_core::util::git_out_allow_empty(wt, &["rev-parse", "--verify", "HEAD^{tree}"])
                .unwrap();
        std::fs::write(log_path, "passed\n").unwrap();
        let attestation = GateAttestation {
            dispatch_row: id,
            repo: repo_common.display().to_string(),
            worktree: repo.display().to_string(),
            branch_ref: branch_ref.trim().to_string(),
            commit_oid: commit_oid.trim().to_string(),
            tree_oid: tree_oid.trim().to_string(),
            command: "just test".to_string(),
            started_ms: 1,
            ended_ms: 2,
            exit: Some(0),
            log_path: log_path.display().to_string(),
            runner: GateRunner::LeadRunner,
        };
        db.record_gate_attestation(&attestation, GateOutcome::Passed, "")
            .unwrap();
    }

    fn registry_row(id: &str, pid: i64, heartbeat_at: i64) -> thegn_core::store::DaemonRow {
        thegn_core::store::DaemonRow {
            daemon_id: id.into(),
            pid,
            scope: "/state".into(),
            endpoint: format!("/run/{id}.sock"),
            tcp_addr: None,
            control_origin: None,
            hostname: "build-host-1".into(),
            version: "1".into(),
            started_at: heartbeat_at,
            heartbeat_at,
        }
    }

    #[test]
    fn live_process_protects_its_epoch_even_after_heartbeat_expiry() {
        let now = 10_000_000;
        // `own_pid` 3 belongs to no row here.
        let rows = [
            registry_row("own", 1, now),
            registry_row("sibling", 1, now),
            registry_row("dead", 2, now),
            registry_row("reused-pid", 1, 0),
        ];
        assert_eq!(
            other_live_epochs(&rows, "own", 3, |pid| pid == 1),
            HashSet::from(["sibling".to_string(), "reused-pid".to_string()])
        );
        // Under our own pid, another daemon's row proves nothing.
        assert!(other_live_epochs(&rows, "own", 1, |pid| pid == 1).is_empty());
    }

    #[test]
    fn a_predecessor_with_our_reused_pid_has_its_run_stamped_exited() {
        use thegn_core::store::ControlStore as _;
        let db = Db::open_memory().unwrap();
        let id = db
            .put_agent_dispatch(NewDispatch::new("linear:THE-1", "/wt/a", "worker"))
            .unwrap();
        db.bind_dispatch_session_in_epoch(id, "s1", Some("predecessor"))
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        // A fresh heartbeat: the restart was quicker than the registry TTL.
        db.put_daemon(&registry_row(
            "predecessor",
            i64::from(std::process::id()),
            thegn_core::util::now_ms(),
        ))
        .unwrap();
        reconcile_epochs(&db, "own", &[]);
        assert!(db.get_dispatch(id).unwrap().unwrap().exited_at_ms.is_some());
    }

    /// Two workers were running when their daemon died: one had committed its
    /// handoff and filed a gated PASS, the other had written nothing.
    fn two_runs_of_a_dead_daemon(dir: &std::path::Path) -> (Db, i64, i64) {
        let db = Db::open_at(&dir.join("thegn.db")).unwrap();
        let wt = dir.join("wt");
        observed_worktree(&wt);
        let mut ids = Vec::new();
        for (issue, session) in [("linear:THE-1", "s-done"), ("linear:THE-2", "s-lost")] {
            let id = db
                .put_agent_dispatch(NewDispatch {
                    issue_id: issue,
                    worktree_path: wt.to_str().unwrap(),
                    agent_name: "worker",
                    stage: Some("code"),
                    parent_id: None,
                    session_id: None,
                    artifact_path: None,
                    chunk_path: None,
                })
                .unwrap();
            assert!(
                db.bind_dispatch_session_in_epoch(id, session, Some("old-daemon"))
                    .unwrap()
            );
            db.update_dispatch_status(id, AgentDispatchStatus::Running)
                .unwrap();
            ids.push(id);
        }
        let (done, lost) = (ids[0], ids[1]);
        let artifact = db
            .get_dispatch(done)
            .unwrap()
            .unwrap()
            .artifact_path
            .unwrap();
        std::fs::create_dir_all(wt.join(&artifact).parent().unwrap()).unwrap();
        std::fs::write(wt.join(&artifact), "handoff").unwrap();
        git(&wt, &["add", &artifact]);
        git(&wt, &["commit", "-qm", "handoff"]);
        db.set_dispatch_report(done, "PASS\ngate: just test — exit 0")
            .unwrap();
        attest(&db, done, &wt, &dir.join("gate.log"));
        (db, done, lost)
    }

    #[test]
    fn runs_of_a_dead_daemon_are_reconciled_within_one_pass_after_restart() {
        let dir = tempfile::TempDir::new().unwrap();
        let (db, done, lost) = two_runs_of_a_dead_daemon(dir.path());
        // Before the restart is noticed both rows read as unknown.
        let unknown = |db: &Db| {
            let (plan, _, _) = crate::cmd::dispatch::reap_plan(db, Some(&[])).unwrap();
            plan.iter()
                .filter(|r| matches!(r.verdict, ReapVerdict::Unknown { .. }))
                .count()
        };
        assert_eq!(unknown(&db), 2);

        // What the dead daemon recorded when it launched the lost worker.
        let run = db.dispatch_run_ref(lost).unwrap().unwrap();
        assert!(db.set_dispatch_native_session(&run, "native-1").unwrap());

        // One pass alone is enough: the boot step may have failed.
        let shared = Arc::new(Mutex::new(db));
        reap_pass(
            &shared,
            Some("new-daemon"),
            &[],
            &HashSet::<i64>::new,
            &|| Some(Vec::new()),
        );
        assert_eq!(status_of(&shared, done), AgentDispatchStatus::Done);
        assert_eq!(status_of(&shared, lost), AgentDispatchStatus::WaitingHuman);
        let notes = shared.lock().unwrap().dispatch_notes(lost, None, 0);
        let note = notes.unwrap().pop().expect("a park note").text;
        assert!(note.starts_with("reaped (daemon): "), "{note}");
        assert!(
            note.contains("thegn session open --agent worker --stage code --worktree "),
            "{note}"
        );
        assert!(note.contains(" --resume native-1 "), "{note}");
    }

    #[test]
    fn the_boot_step_gives_the_classifier_definite_verdicts() {
        let dir = tempfile::TempDir::new().unwrap();
        let (db, done, lost) = two_runs_of_a_dead_daemon(dir.path());
        reconcile_epochs(&db, "new-daemon", &[]);
        let (plan, _, _) = crate::cmd::dispatch::reap_plan(&db, Some(&[])).unwrap();
        let verdict = |id: i64| &plan.iter().find(|r| r.id == id).unwrap().verdict;
        assert_eq!(verdict(done), &ReapVerdict::CloseDone);
        assert!(matches!(verdict(lost), ReapVerdict::MarkFailed { .. }));
    }

    #[test]
    fn a_live_daemon_with_an_expired_heartbeat_keeps_its_runs() {
        use thegn_core::store::ControlStore as _;
        let db = Db::open_memory().unwrap();
        let id = db
            .put_agent_dispatch(NewDispatch::new("linear:THE-1", "/wt/a", "worker"))
            .unwrap();
        db.bind_dispatch_session_in_epoch(id, "s1", Some("sibling"))
            .unwrap();
        db.put_daemon(&registry_row("sibling", i64::from(std::process::id()), 0))
            .unwrap();
        // The sibling's pid is this test process, so reconcile as another one.
        let own_pid = std::process::id() + 1;
        reconcile_epochs_as(&db, "own", own_pid, &[]);
        assert_eq!(db.get_dispatch(id).unwrap().unwrap().exited_at_ms, None);
        // It stops: the next pass stamps the run it left behind.
        db.del_daemon("sibling").unwrap();
        reconcile_epochs_as(&db, "own", own_pid, &[]);
        assert!(db.get_dispatch(id).unwrap().unwrap().exited_at_ms.is_some());
    }

    #[test]
    fn production_pass_parks_once_and_does_not_grow_notes() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Db::open_at(&dir.path().join("thegn.db")).unwrap();
        let wt = dir.path().join("wt");
        observed_worktree(&wt);
        let id = row(&db, &wt, ".thegn/pipeline/THE-1/code/1.md");
        let shared = Arc::new(Mutex::new(db));

        reap_pass_with_in_flight(&shared, &[], &HashSet::<i64>::new, &|| Some(Vec::new()));
        {
            let db = shared.lock().unwrap();
            assert_eq!(
                db.get_dispatch(id).unwrap().unwrap().status,
                AgentDispatchStatus::WaitingHuman
            );
            assert_eq!(db.dispatch_notes(id, None, 0).unwrap().len(), 1);
        }
        reap_pass_with_in_flight(&shared, &[], &HashSet::<i64>::new, &|| Some(Vec::new()));
        assert_eq!(
            shared
                .lock()
                .unwrap()
                .dispatch_notes(id, None, 0)
                .unwrap()
                .len(),
            1,
            "a parked row is not reaped again"
        );
    }

    #[test]
    fn cli_reaps_the_real_daemon_park_and_releases_the_issue_for_tracking() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Db::open_at(&dir.path().join("thegn.db")).unwrap();
        let wt = dir.path().join("wt");
        observed_worktree(&wt);
        let id = db
            .put_agent_dispatch(NewDispatch {
                issue_id: "linear:THE-3688",
                worktree_path: wt.to_str().unwrap(),
                agent_name: "worker",
                stage: Some("code"),
                parent_id: None,
                session_id: Some("gone-session"),
                artifact_path: Some("missing-handoff.md"),
                chunk_path: None,
            })
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        let run = db.dispatch_run_ref(id).unwrap().unwrap();
        db.stamp_dispatch_exit(&run, Some(1)).unwrap();
        let shared = Arc::new(Mutex::new(db));

        reap_running(&shared, &[], 10, &|| Some(Vec::new()));
        let (plan, run_refs, evidence) = {
            let db = shared.lock().unwrap();
            let note = db.dispatch_notes(id, None, 0).unwrap();
            assert!(
                note.last()
                    .is_some_and(|note| note.text.starts_with("reaped (daemon): "))
            );
            crate::cmd::dispatch::reap_plan(&db, Some(&[])).unwrap()
        };
        assert!(matches!(
            &plan[0].verdict,
            thegn_core::pipeline_reap::ReapVerdict::MarkFailed { .. }
        ));
        {
            let db = shared.lock().unwrap();
            crate::cmd::dispatch::apply_reap_plan(&db, &plan, &run_refs, &evidence).unwrap();
            let notes = db.dispatch_notes(id, None, 0).unwrap();
            assert_eq!(
                notes.last().unwrap().text,
                "reaped: daemon-parked worker session no longer exists; close the interrupted run"
            );
            assert_eq!(
                db.get_dispatch(id).unwrap().unwrap().status,
                AgentDispatchStatus::Failed
            );
            crate::cmd::session_track::refuse_duplicate_track(
                &db,
                "linear:THE-3688",
                wt.to_str().unwrap(),
            )
            .expect("the failed row no longer blocks tracking the same issue");
        }
    }

    #[test]
    fn production_pass_closes_only_a_clean_head_artifact_with_gated_pass() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Db::open_at(&dir.path().join("thegn.db")).unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        git(&wt, &["init", "-q"]);
        git(&wt, &["config", "user.email", "test@example.com"]);
        git(&wt, &["config", "user.name", "Test"]);
        let artifact = ".thegn/pipeline/THE-1/code/1.md";
        std::fs::create_dir_all(wt.join(".thegn/pipeline/THE-1/code")).unwrap();
        std::fs::write(wt.join(artifact), "handoff").unwrap();
        git(&wt, &["add", artifact]);
        git(&wt, &["commit", "-qm", "handoff"]);
        let id = row(&db, &wt, artifact);
        db.set_dispatch_report(id, "PASS\ngate: just test — exit 0")
            .unwrap();
        attest(&db, id, &wt, &dir.path().join("gate.log"));
        let shared = Arc::new(Mutex::new(db));

        reap_pass_with_in_flight(&shared, &[], &HashSet::<i64>::new, &|| Some(Vec::new()));
        assert_eq!(
            shared
                .lock()
                .unwrap()
                .get_dispatch(id)
                .unwrap()
                .unwrap()
                .status,
            AgentDispatchStatus::Done
        );
    }

    /// THE-4638: nothing but the reaper closes a tracked run started without
    /// `--wait`, and it used to park every one for a missing artifact.
    #[test]
    fn tracked_runs_without_wait_are_closed_by_their_exit_code() {
        for (exit_code, want, note) in [
            (Some(0), AgentDispatchStatus::Done, "exited 0"),
            (Some(1), AgentDispatchStatus::WaitingHuman, "non-zero"),
            (None, AgentDispatchStatus::WaitingHuman, "restarted"),
        ] {
            let dir = tempfile::TempDir::new().unwrap();
            let db = Db::open_at(&dir.path().join("thegn.db")).unwrap();
            let wt = dir.path().join("wt");
            observed_worktree(&wt);
            // The roster writes `agent run --track` makes around its open.
            let id = crate::cmd::session_track::reserve_track(
                &db,
                "linear:THE-4638",
                wt.to_str().unwrap(),
                "worker",
                false,
            )
            .unwrap()
            .id;
            crate::cmd::session_track::publish_reserved(&db, id, "tracked-session").unwrap();
            let run = db.dispatch_run_ref(id).unwrap().unwrap();
            db.stamp_dispatch_exit(&run, exit_code).unwrap();
            let shared = Arc::new(Mutex::new(db));

            reap_pass_with_in_flight(&shared, &[], &HashSet::<i64>::new, &|| Some(Vec::new()));
            assert_eq!(status_of(&shared, id), want, "{exit_code:?}");
            let notes = shared.lock().unwrap().dispatch_notes(id, None, 0).unwrap();
            let last = &notes.last().unwrap().text;
            assert!(last.starts_with("reaped (daemon): "), "{last}");
            assert!(last.contains(note), "{exit_code:?}: {last}");
        }
    }

    /// A replacement published by another connection after the row snapshot
    /// must not be closed on the previous run's exit 0.
    #[test]
    fn a_replacement_published_between_reads_is_not_closed_on_the_old_exit() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("thegn.db");
        let db = Db::open_at(&path).unwrap();
        let other = Db::open_at(&path).unwrap();
        let id = db
            .put_agent_dispatch(NewDispatch {
                session_id: Some("old-session"),
                ..NewDispatch::new("linear:THE-4638", "/unused", "worker")
            })
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        let run = db.dispatch_run_ref(id).unwrap().unwrap();
        db.stamp_dispatch_exit(&run, Some(0)).unwrap();
        let shared = Arc::new(Mutex::new(db));

        let published = std::cell::Cell::new(false);
        reap_running_observed(&shared, &[], 10, &|| Some(Vec::new()), &|| {
            // A relaunch reserves the row, then publishes its new run.
            other
                .update_dispatch_status(id, AgentDispatchStatus::Spawning)
                .unwrap();
            published.set(
                other
                    .compare_and_set_dispatch_retry_run_in_epoch(
                        id,
                        AgentDispatchStatus::Spawning,
                        "new-session",
                        "",
                        None,
                    )
                    .unwrap(),
            );
        });

        assert!(published.get(), "the replacement was published mid-pass");
        assert_eq!(status_of(&shared, id), AgentDispatchStatus::Running);
    }

    #[test]
    fn production_pass_leaves_an_unattested_pass_running() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Db::open_at(&dir.path().join("thegn.db")).unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        git(&wt, &["init", "-q"]);
        git(&wt, &["config", "user.email", "test@example.com"]);
        git(&wt, &["config", "user.name", "Test"]);
        let artifact = ".thegn/pipeline/THE-1/code/1.md";
        std::fs::create_dir_all(wt.join(".thegn/pipeline/THE-1/code")).unwrap();
        std::fs::write(wt.join(artifact), "handoff").unwrap();
        git(&wt, &["add", artifact]);
        git(&wt, &["commit", "-qm", "handoff"]);
        let id = row(&db, &wt, artifact);
        db.set_dispatch_report(id, "PASS\ngate: just test — exit 0")
            .unwrap();
        let shared = Arc::new(Mutex::new(db));
        reap_pass_with_in_flight(&shared, &[], &HashSet::<i64>::new, &|| Some(Vec::new()));
        assert_eq!(
            shared
                .lock()
                .unwrap()
                .get_dispatch(id)
                .unwrap()
                .unwrap()
                .status,
            AgentDispatchStatus::Running
        );
    }

    #[test]
    fn daemon_restart_without_exit_stamp_leaves_row_active_and_slot_occupying() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Db::open_at(&dir.path().join("thegn.db")).unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        let id = db
            .put_agent_dispatch(NewDispatch {
                issue_id: "linear:THE-209",
                worktree_path: wt.to_str().unwrap(),
                agent_name: "worker",
                stage: Some("code"),
                parent_id: None,
                session_id: Some("unobserved-session"),
                artifact_path: Some("handoff.md"),
                chunk_path: None,
            })
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        let shared = Arc::new(Mutex::new(db));

        // After restart, the session map can be empty while this row has no
        // durable exit stamp. The daemon and CLI both leave that ambiguous row.
        reap_pass_with_in_flight(&shared, &[], &HashSet::<i64>::new, &|| Some(Vec::new()));
        let db = shared.lock().unwrap();
        let row = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!(row.status, AgentDispatchStatus::Running);
        assert!(row.exit_code.is_none() && row.exited_at_ms.is_none());
    }

    #[test]
    fn production_pass_still_recognizes_a_live_session_as_live() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Db::open_at(&dir.path().join("thegn.db")).unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        let id = db
            .put_agent_dispatch(NewDispatch {
                issue_id: "linear:THE-209",
                worktree_path: wt.to_str().unwrap(),
                agent_name: "worker",
                stage: Some("code"),
                parent_id: None,
                session_id: Some("live-session"),
                artifact_path: Some("handoff.md"),
                chunk_path: None,
            })
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        let shared = Arc::new(Mutex::new(db));

        reap_pass_with_in_flight(
            &shared,
            &["live-session".to_string()],
            &HashSet::<i64>::new,
            &|| Some(vec!["live-session".to_string()]),
        );
        assert_eq!(
            shared
                .lock()
                .unwrap()
                .get_dispatch(id)
                .unwrap()
                .unwrap()
                .status,
            AgentDispatchStatus::Running
        );
    }

    #[test]
    fn session_opened_after_the_live_snapshot_is_not_parked() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Db::open_at(&dir.path().join("thegn.db")).unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        let id = row(&db, &wt, ".thegn/pipeline/THE-1/code/1.md");
        let shared = Arc::new(Mutex::new(db));
        // Stale snapshot lacks the session; the apply-time re-read has it.
        reap_pass_with_in_flight(&shared, &[], &HashSet::<i64>::new, &|| {
            Some(vec!["dead-session".to_string()])
        });
        assert_eq!(status_of(&shared, id), AgentDispatchStatus::Running);
    }

    #[test]
    fn unavailable_liveness_at_apply_is_a_noop() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Db::open_at(&dir.path().join("thegn.db")).unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        let id = row(&db, &wt, ".thegn/pipeline/THE-1/code/1.md");
        let shared = Arc::new(Mutex::new(db));
        reap_pass_with_in_flight(&shared, &[], &HashSet::<i64>::new, &|| None);
        assert_eq!(status_of(&shared, id), AgentDispatchStatus::Running);
    }

    #[test]
    fn relaunch_between_plan_and_apply_is_not_parked() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Db::open_at(&dir.path().join("thegn.db")).unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        let id = row(&db, &wt, ".thegn/pipeline/THE-1/code/1.md");
        let shared = Arc::new(Mutex::new(db));
        // The retry publishes the SAME session id (bumping run_gen) after the
        // plan was built and after the fresh liveness read said "absent".
        let relaunch = || {
            shared
                .lock()
                .unwrap()
                .stamp_dispatch_run(id, "dead-session", ".thegn/pipeline/THE-1/code/1.md")
                .unwrap();
            Some(Vec::new())
        };
        reap_pass_with_in_flight(&shared, &[], &HashSet::<i64>::new, &relaunch);
        assert_eq!(status_of(&shared, id), AgentDispatchStatus::Running);
    }

    #[test]
    fn spawning_row_with_old_exit_stamp_and_dead_session_is_not_parked() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Db::open_at(&dir.path().join("thegn.db")).unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        let id = row(&db, &wt, ".thegn/pipeline/THE-1/code/1.md");
        // A retry reserving the row mid-relaunch: Spawning, old exit stamp kept.
        db.update_dispatch_status(id, AgentDispatchStatus::Spawning)
            .unwrap();
        let shared = Arc::new(Mutex::new(db));
        reap_pass_with_in_flight(&shared, &[], &HashSet::<i64>::new, &|| Some(Vec::new()));
        assert_eq!(status_of(&shared, id), AgentDispatchStatus::Spawning);
    }

    #[test]
    fn fresh_spawning_row_is_not_parked_by_the_stale_pass() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Db::open_at(&dir.path().join("thegn.db")).unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        let id = row(&db, &wt, "a.md");
        db.update_dispatch_status(id, AgentDispatchStatus::Spawning)
            .unwrap();
        let shared = Arc::new(Mutex::new(db));
        let now = thegn_core::util::now_ms();
        reap_stale_spawning(
            &shared,
            now,
            600_000,
            &std::collections::HashSet::new(),
            &|| Some(Vec::new()),
        );
        assert_eq!(status_of(&shared, id), AgentDispatchStatus::Spawning);
    }

    #[test]
    fn stale_spawning_row_with_dead_session_is_parked_but_live_one_is_not() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Db::open_at(&dir.path().join("thegn.db")).unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        let id = row(&db, &wt, "a.md");
        db.update_dispatch_status(id, AgentDispatchStatus::Spawning)
            .unwrap();
        // The dead daemon bound the session, but the CLI never published it.
        let run = db.dispatch_run_ref(id).unwrap().unwrap();
        assert!(db.set_dispatch_native_session(&run, "native-1").unwrap());
        let shared = Arc::new(Mutex::new(db));
        // "Now" is past the stale window of the row's status stamp.
        let later = thegn_core::util::now_ms() + 700_000;
        reap_stale_spawning(
            &shared,
            later,
            600_000,
            &std::collections::HashSet::new(),
            &|| Some(vec!["dead-session".to_string()]),
        );
        assert_eq!(status_of(&shared, id), AgentDispatchStatus::Spawning);
        reap_stale_spawning(
            &shared,
            later,
            600_000,
            &std::collections::HashSet::new(),
            &|| None,
        );
        assert_eq!(status_of(&shared, id), AgentDispatchStatus::Spawning);
        reap_stale_spawning(
            &shared,
            later,
            600_000,
            &std::collections::HashSet::new(),
            &|| Some(Vec::new()),
        );
        assert_eq!(status_of(&shared, id), AgentDispatchStatus::WaitingHuman);
        let notes = shared.lock().unwrap().dispatch_notes(id, None, 0);
        let note = notes.unwrap().pop().expect("a park note").text;
        assert!(
            note.starts_with("reaped (daemon): relaunch abandoned in spawning "),
            "{note}"
        );
        assert!(
            note.contains("thegn session open --agent worker --stage code --worktree "),
            "{note}"
        );
        assert!(note.contains(" --resume native-1 "), "{note}");
    }

    #[test]
    fn an_undecodable_spawning_row_does_not_block_parking_the_others() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Db::open_at(&dir.path().join("thegn.db")).unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        let ids = ["before.md", "bad.md", "after.md"].map(|artifact| {
            let id = row(&db, &wt, artifact);
            db.update_dispatch_status(id, AgentDispatchStatus::Spawning)
                .unwrap();
            id
        });
        let raw = rusqlite::Connection::open(dir.path().join("thegn.db")).unwrap();
        raw.execute(
            "UPDATE agent_dispatches SET issue_id=X'FF00' WHERE id=?1",
            [ids[1]],
        )
        .unwrap();
        let shared = Arc::new(Mutex::new(db));
        reap_stale_spawning(
            &shared,
            thegn_core::util::now_ms() + 700_000,
            600_000,
            &std::collections::HashSet::new(),
            &|| Some(Vec::new()),
        );
        assert_eq!(
            status_of(&shared, ids[0]),
            AgentDispatchStatus::WaitingHuman
        );
        assert_eq!(
            status_of(&shared, ids[2]),
            AgentDispatchStatus::WaitingHuman
        );
        let bad: String = raw
            .query_row(
                "SELECT status FROM agent_dispatches WHERE id=?1",
                [ids[1]],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bad, "spawning");
    }

    #[test]
    fn in_flight_relaunch_is_not_parked_even_when_old_and_session_is_dead() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Db::open_at(&dir.path().join("thegn.db")).unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        let id = row(&db, &wt, "a.md");
        db.update_dispatch_status(id, AgentDispatchStatus::Spawning)
            .unwrap();
        let shared = Arc::new(Mutex::new(db));
        let in_flight = std::collections::HashSet::from([id]);
        let later = thegn_core::util::now_ms() + 700_000;

        reap_stale_spawning(&shared, later, 600_000, &in_flight, &|| {
            Some(vec!["unrelated-live-session".to_string()])
        });
        assert_eq!(status_of(&shared, id), AgentDispatchStatus::Spawning);
    }

    #[test]
    fn relaunch_publishing_after_the_stale_check_wins() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Db::open_at(&dir.path().join("thegn.db")).unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        let id = row(&db, &wt, "a.md");
        db.update_dispatch_status(id, AgentDispatchStatus::Spawning)
            .unwrap();
        let shared = Arc::new(Mutex::new(db));
        let later = thegn_core::util::now_ms() + 700_000;
        // The relaunch publishes and reserves the same row again before the
        // stale park CAS applies. A status-only CAS would incorrectly park it.
        let publish = || {
            assert!(
                shared
                    .lock()
                    .unwrap()
                    .compare_and_set_dispatch_retry_run(
                        id,
                        AgentDispatchStatus::Spawning,
                        "dead-session",
                        "a.md",
                    )
                    .unwrap()
            );
            shared
                .lock()
                .unwrap()
                .update_dispatch_status(id, AgentDispatchStatus::Spawning)
                .unwrap();
            Some(Vec::new())
        };
        reap_stale_spawning(
            &shared,
            later,
            600_000,
            &std::collections::HashSet::new(),
            &publish,
        );
        assert_eq!(status_of(&shared, id), AgentDispatchStatus::Spawning);
    }

    /// A relaunch can register its in-process guard while the running-row
    /// pass is still doing git I/O. The stale-spawning step must read the
    /// guard set after that pass, not reuse a snapshot from the pass start.
    #[test]
    fn relaunch_registered_during_the_running_pass_is_not_parked() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Db::open_at(&dir.path().join("thegn.db")).unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        let id = row(&db, &wt, "a.md");
        db.update_dispatch_status(id, AgentDispatchStatus::Spawning)
            .unwrap();
        let shared = Arc::new(Mutex::new(db));
        let relaunches = Mutex::new(std::collections::HashMap::<i64, usize>::new());
        // Model a pass long enough that the row's spawning stamp is stale.
        std::thread::sleep(Duration::from_millis(5));
        // The running-row pass reads liveness; the relaunch registers then.
        let fresh_live = || {
            relaunches
                .lock()
                .unwrap()
                .entry(id)
                .and_modify(|n| *n += 1)
                .or_insert(1);
            Some(Vec::new())
        };
        let in_flight = || in_flight_relaunches(&relaunches);
        reap_pass_with_stale_ms(&shared, &[], &in_flight, &fresh_live, 1);
        assert_eq!(status_of(&shared, id), AgentDispatchStatus::Spawning);
    }

    fn status_of(shared: &Arc<Mutex<Db>>, id: i64) -> AgentDispatchStatus {
        shared
            .lock()
            .unwrap()
            .get_dispatch(id)
            .unwrap()
            .unwrap()
            .status
    }
}
