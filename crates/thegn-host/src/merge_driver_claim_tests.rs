use super::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use thegn_core::store::{MergeClaimRequest, MergeClaimView};

fn injected_heartbeat_open_failure(_: &Path) -> anyhow::Result<Db> {
    Err(anyhow::anyhow!("injected database open failure"))
}

fn injected_heartbeat_spawn_failure(
    _: &'static str,
    _: claim::HeartbeatTask,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    Err(std::io::Error::other("thread limit"))
}

fn registered_row(db: &Db, root: &Path, worktree: &str, branch: &str) -> QueueItem {
    let root = root.to_string_lossy().into_owned();
    db.put_worktree(branch, &root, worktree, branch, None, None)
        .unwrap();
    db.enqueue_merge(worktree, branch, "main").unwrap();
    QueueItem {
        worktree: worktree.to_owned(),
        branch: branch.to_owned(),
        location: String::new(),
    }
}

fn ready_actions<A, F, R>(attempt: A, floor: F, runner: R) -> DriveActions<A, F, R>
where
    A: FnMut(&str, &thegn_core::remote::GitLoc, bool) -> anyhow::Result<AttemptOutcome>,
    F: FnMut(&str) -> crate::agent_run::AgentDispatch,
    R: FnMut(
        &str,
        &str,
        &str,
        &str,
        &Failure,
        Option<thegn_core::sandbox::SandboxSpec>,
    ) -> crate::agent_run::AgentRunVerdict,
{
    DriveActions {
        attempt,
        floor,
        runner,
    }
}

fn unexpected_agent_handoff(_: &str) -> crate::agent_run::AgentDispatch {
    panic!("unexpected agent handoff")
}

fn unused_agent_runner(
    _: &str,
    _: &str,
    _: &str,
    _: &str,
    _: &Failure,
    _: Option<thegn_core::sandbox::SandboxSpec>,
) -> crate::agent_run::AgentRunVerdict {
    crate::agent_run::AgentRunVerdict::Exited(Some(1))
}

fn registered_config() -> MergeQueueConfig {
    MergeQueueConfig {
        target_branch: "main".into(),
        organize_folders: false,
        conflict_handoff: ConflictHandoff::Notify,
        ..Default::default()
    }
}

#[test]
fn racing_drains_on_two_connections_have_one_owner() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("queue.sqlite");
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let db_a = Db::open_at(&db_path).unwrap();
    let item = registered_row(&db_a, &root, "/worktrees/feature", "feature");
    db_a.set_merge_agent_attempts(&item.worktree, 1).unwrap();
    let worktree = item.worktree.clone();
    let db_b = Db::open_at(&db_path).unwrap();
    let root_a = root.clone();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let winner = std::thread::spawn(move || {
        drive_queue_with(
            &registered_config(),
            &Config::default(),
            &root_a,
            &db_a,
            vec![item],
            |_| {},
            ready_actions(
                move |_, _, _| {
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(AttemptOutcome::Ready { tip: "tip".into() })
                },
                unexpected_agent_handoff,
                unused_agent_runner,
            ),
        )
    });
    started_rx.recv().unwrap();
    let loser_attempts = Arc::new(AtomicUsize::new(0));
    let loser_count = Arc::clone(&loser_attempts);
    let loser = drive_queue_with(
        &registered_config(),
        &Config::default(),
        &root,
        &db_b,
        vec![QueueItem {
            worktree: "/worktrees/feature".into(),
            branch: "feature".into(),
            location: String::new(),
        }],
        |_| {},
        ready_actions(
            move |_, _, _| {
                loser_count.fetch_add(1, Ordering::Relaxed);
                Ok(AttemptOutcome::Ready {
                    tip: "wrong".into(),
                })
            },
            unexpected_agent_handoff,
            unused_agent_runner,
        ),
    );
    let attempts_after_loser = loser_attempts.load(Ordering::Relaxed);
    let persisted_attempts = db_b
        .list_merge_queue()
        .unwrap()
        .into_iter()
        .find(|row| row.worktree == worktree)
        .unwrap()
        .agent_attempts;
    release_tx.send(()).unwrap();
    let winner = winner.join().unwrap();
    assert_eq!(attempts_after_loser, 0);
    assert_eq!(persisted_attempts, 1);
    assert_eq!(loser.warnings.len(), 1);
    assert!(loser.warnings[0].contains("claimed by another drain"));
    assert_eq!(winner.ready, ["feature"]);
}

#[test]
fn row_held_by_another_connection_is_skipped_and_the_next_row_lands() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("queue.sqlite");
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let db = Db::open_at(&db_path).unwrap();
    let first = registered_row(&db, &root, "/worktrees/first", "first");
    let second = registered_row(&db, &root, "/worktrees/second", "second");
    let holder = Db::open_at(&db_path).unwrap();
    let root_s = root.to_string_lossy().into_owned();
    holder
        .admit_merge_claim(&MergeClaimRequest {
            worktree: first.worktree.clone(),
            branch: first.branch.clone(),
            repo_root: root_s,
            target_branch: "main".into(),
            location: String::new(),
            expected_status: "queued".into(),
            lease_until_ms: util::now_ms() + 60_000,
            owner_hint: Some("holder".into()),
        })
        .unwrap()
        .unwrap();
    let attempted = Arc::new(AtomicUsize::new(0));
    let called = Arc::clone(&attempted);
    let mut progressed = Vec::new();
    let outcome = drive_queue_with(
        &registered_config(),
        &Config::default(),
        &root,
        &db,
        vec![first.clone(), second],
        |step| progressed.push(step.worktree.to_owned()),
        ready_actions(
            move |_, _, _| {
                called.fetch_add(1, Ordering::Relaxed);
                Ok(AttemptOutcome::Ready { tip: "tip".into() })
            },
            unexpected_agent_handoff,
            unused_agent_runner,
        ),
    );
    assert_eq!(attempted.load(Ordering::Relaxed), 1);
    assert!(
        !progressed
            .iter()
            .any(|worktree| worktree == &first.worktree)
    );
    assert!(
        progressed
            .iter()
            .any(|worktree| worktree == "/worktrees/second")
    );
    assert_eq!(
        db.list_merge_queue()
            .unwrap()
            .into_iter()
            .find(|row| row.worktree == first.worktree)
            .unwrap()
            .status,
        "queued"
    );
    assert_eq!(outcome.ready, ["second"]);
    assert!(outcome.warnings[0].contains("claimed by another drain"));
}

#[test]
fn claimed_row_is_released_after_the_drain() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("queue.sqlite");
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let db = Db::open_at(&db_path).unwrap();
    let worktree = root.join("worktree").to_string_lossy().into_owned();
    let item = registered_row(&db, &root, &worktree, "feature");
    let before = db.observe_merge_claim(&item.worktree).unwrap().unwrap();
    drive_queue_with(
        &registered_config(),
        &Config::default(),
        &root,
        &db,
        vec![item.clone()],
        |_| {},
        ready_actions(
            |_, _, _| Ok(AttemptOutcome::Ready { tip: "tip".into() }),
            unexpected_agent_handoff,
            unused_agent_runner,
        ),
    );
    let after = db.observe_merge_claim(&item.worktree).unwrap().unwrap();
    assert_eq!(after.phase, "unclaimed");
    assert_eq!(after.generation, before.generation + 1);
    assert!(claim::heartbeat_joined(&item.worktree));
}

#[test]
fn finish_settles_and_releases_even_when_heartbeat_marked_claim_lost() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("queue.sqlite");
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let db = Db::open_at(&db_path).unwrap();
    let item = registered_row(&db, &root, "/worktrees/heartbeat-lost", "heartbeat-lost");
    let claim = match claim::RowClaim::admit(&db, &item, &root.to_string_lossy(), "queued", "main")
        .unwrap()
    {
        claim::Admission::Claimed(claim) => claim,
        _ => panic!("fresh queue row must be admitted"),
    };

    claim.lost.store(true, Ordering::Release);
    let finish = claim.finish(&db);
    assert!(finish.cleanup.is_ok());
    assert!(finish.heartbeat_error.is_none());

    assert_eq!(
        db.observe_merge_claim(&item.worktree)
            .unwrap()
            .unwrap()
            .phase,
        "unclaimed"
    );
}

#[test]
fn heartbeat_database_open_error_is_reported_after_the_claim_is_released() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("queue.sqlite");
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let db = Db::open_at(&db_path).unwrap();
    let item = registered_row(&db, &root, "/worktrees/heartbeat-open", "heartbeat-open");
    let runtime = claim::HeartbeatRuntime {
        open: injected_heartbeat_open_failure,
        spawn: claim::PRODUCTION_HEARTBEAT_RUNTIME.spawn,
    };
    let row = match claim::RowClaim::admit_with_runtime(
        &db,
        &item,
        &root.to_string_lossy(),
        "queued",
        "main",
        false,
        &runtime,
    )
    .unwrap()
    {
        claim::Admission::Claimed(row) => row,
        _ => panic!("fresh queue row must be admitted"),
    };
    assert!(!row.lost());
    let result = row.finish(&db);
    assert!(result.cleanup.is_ok());
    assert_eq!(
        result.heartbeat_error.as_deref(),
        Some("injected database open failure")
    );
    assert_eq!(
        db.observe_merge_claim(&item.worktree)
            .unwrap()
            .unwrap()
            .phase,
        "unclaimed"
    );
}

#[test]
fn heartbeat_open_warning_does_not_skip_landed_post_release_action() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("queue.sqlite");
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let worktree = root.join("worktree");
    std::fs::create_dir(&worktree).unwrap();
    let db = Db::open_at(&db_path).unwrap();
    let root_s = root.to_string_lossy().into_owned();
    db.put_workspace(&root_s, "repo", "git").unwrap();
    let item = registered_row(&db, &root, worktree.to_str().unwrap(), "feature");
    let runtime = claim::HeartbeatRuntime {
        open: injected_heartbeat_open_failure,
        spawn: claim::PRODUCTION_HEARTBEAT_RUNTIME.spawn,
    };
    let commit = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let cfg = MergeQueueConfig {
        organize_folders: true,
        on_landed: thegn_core::config::OnLanded::Move,
        ..registered_config()
    };

    let full = Config::default();
    let context = DriveContext {
        cfg: &cfg,
        full: &full,
        heartbeat_runtime: &runtime,
    };
    let outcome = drive_queue_with_runtime(
        &context,
        &root,
        &db,
        vec![item.clone()],
        |_| {},
        ready_actions(
            move |_, _, _| {
                Ok(AttemptOutcome::Landed {
                    commit: commit.into(),
                    old_oid: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
                    resyncs: Vec::new(),
                })
            },
            unexpected_agent_handoff,
            unused_agent_runner,
        ),
    );

    assert_eq!(outcome.landed, ["feature"]);
    assert!(
        outcome.warnings.iter().any(|warning| {
            warning.contains("merge claim heartbeat could not open its database")
        })
    );
    assert!(
        db.worktree_record(&item.worktree)
            .unwrap()
            .unwrap()
            .folder_id
            .is_some()
    );
}

#[test]
fn heartbeat_spawn_failure_settles_and_releases_the_fresh_claim() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("queue.sqlite");
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let db = Db::open_at(&db_path).unwrap();
    let item = registered_row(&db, &root, "/worktrees/heartbeat-spawn", "heartbeat-spawn");
    let runtime = claim::HeartbeatRuntime {
        open: claim::PRODUCTION_HEARTBEAT_RUNTIME.open,
        spawn: injected_heartbeat_spawn_failure,
    };
    let error = match claim::RowClaim::admit_with_runtime(
        &db,
        &item,
        &root.to_string_lossy(),
        "queued",
        "main",
        false,
        &runtime,
    ) {
        Ok(_) => panic!("injected spawn failure must refuse admission"),
        Err(error) => error,
    };

    assert!(error.to_string().contains("thread limit"));
    assert_eq!(
        db.observe_merge_claim(&item.worktree)
            .unwrap()
            .unwrap()
            .phase,
        "unclaimed"
    );
    let reusable =
        claim::RowClaim::admit(&db, &item, &root.to_string_lossy(), "queued", "main").unwrap();
    if let claim::Admission::Claimed(reusable) = reusable {
        let finish = reusable.finish(&db);
        assert!(finish.cleanup.is_ok());
    } else {
        panic!("released queue row must be reusable");
    }
}

#[test]
fn heartbeat_spawn_failure_reports_a_settle_persistence_error() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("queue.sqlite");
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let db = Db::open_at(&db_path).unwrap();
    let item = registered_row(
        &db,
        &root,
        "/worktrees/heartbeat-spawn-persist",
        "spawn-persist",
    );
    let sql = rusqlite::Connection::open(&db_path).unwrap();
    sql.execute_batch(
        "CREATE TRIGGER fail_claim_settle BEFORE UPDATE OF claim_phase ON merge_queue \
         WHEN NEW.claim_phase='settled' BEGIN SELECT RAISE(ABORT, 'injected settle failure'); END;",
    )
    .unwrap();

    let runtime = claim::HeartbeatRuntime {
        open: claim::PRODUCTION_HEARTBEAT_RUNTIME.open,
        spawn: injected_heartbeat_spawn_failure,
    };
    let error = match claim::RowClaim::admit_with_runtime(
        &db,
        &item,
        &root.to_string_lossy(),
        "queued",
        "main",
        false,
        &runtime,
    ) {
        Ok(_) => panic!("injected spawn failure must refuse admission"),
        Err(error) => error,
    };

    assert!(error.to_string().contains("thread limit"));
    assert!(error.to_string().contains("injected settle failure"));
    let view = db.observe_merge_claim(&item.worktree).unwrap().unwrap();
    assert_eq!(view.phase, "claimed_no_child");
}

#[test]
fn drain_transitions_are_recorded_in_the_audit_trail() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("queue.sqlite");
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let db = Db::open_at(&db_path).unwrap();
    let worktree = root.join("worktree").to_string_lossy().into_owned();
    let item = registered_row(&db, &root, &worktree, "feature");

    drive_queue_with(
        &registered_config(),
        &Config::default(),
        &root,
        &db,
        vec![item.clone()],
        |_| {},
        ready_actions(
            |_, _, _| Ok(AttemptOutcome::Ready { tip: "tip".into() }),
            unexpected_agent_handoff,
            unused_agent_runner,
        ),
    );

    let events = db.merge_queue_events(&item.worktree, 20).unwrap();
    assert!(events.iter().any(|event| {
        event.old_status == "queued" && event.new_status.as_deref() == Some("folding")
    }));
    assert!(events.iter().any(|event| {
        event.old_status == "folding" && event.new_status.as_deref() == Some("ready")
    }));
    assert!(events.iter().all(|event| event.operation == "drive"));
    assert_eq!(events[0].new_status.as_deref(), Some("ready"));
}

#[test]
fn landed_drain_records_the_target_base() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("queue.sqlite");
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let db = Db::open_at(&db_path).unwrap();
    let worktree = root.join("worktree").to_string_lossy().into_owned();
    let item = registered_row(&db, &root, &worktree, "feature");
    let commit = "1234567890123456789012345678901234567890";
    let target_base_oid = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";
    let config = MergeQueueConfig {
        on_landed: thegn_core::config::OnLanded::Off,
        ..registered_config()
    };

    drive_queue_with(
        &config,
        &Config::default(),
        &root,
        &db,
        vec![item.clone()],
        |_| {},
        ready_actions(
            move |_, _, _| {
                Ok(AttemptOutcome::Landed {
                    commit: commit.into(),
                    old_oid: target_base_oid.into(),
                    resyncs: Vec::new(),
                })
            },
            unexpected_agent_handoff,
            unused_agent_runner,
        ),
    );

    let events = db.merge_queue_events(&item.worktree, 20).unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].old_status, "folding");
    assert_eq!(events[0].new_status.as_deref(), Some("landed"));
    assert_eq!(events[0].result_oid.as_deref(), Some(commit));
    assert_eq!(events[0].target_base_oid.as_deref(), Some(target_base_oid));
    assert!(
        events
            .iter()
            .skip(1)
            .all(|event| event.target_base_oid.is_none())
    );
}

#[test]
fn budget_is_consumed_through_the_claim() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("queue.sqlite");
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let db = Db::open_at(&db_path).unwrap();
    let item = registered_row(&db, &root, "/worktrees/feature", "feature");
    let cfg = MergeQueueConfig {
        conflict_handoff: ConflictHandoff::Agent,
        agent_command: "agent".into(),
        agent_max_attempts: 2,
        ..registered_config()
    };
    let runs = Arc::new(AtomicUsize::new(0));
    let runner_runs = Arc::clone(&runs);
    let attempt_db_path = db_path.clone();
    let attempt_worktree = item.worktree.clone();
    let outcome = drive_queue_with(
        &cfg,
        &Config::default(),
        &root,
        &db,
        vec![item],
        |_| {},
        DriveActions {
            attempt: move |_: &str, _: &thegn_core::remote::GitLoc, _: bool| {
                let connection = rusqlite::Connection::open(&attempt_db_path)?;
                connection.execute(
                    "UPDATE merge_queue SET agent_attempts = 2 WHERE worktree = ?1",
                    [&attempt_worktree],
                )?;
                Ok(AttemptOutcome::GateFailed {
                    base: "target-base".into(),
                    log: "red".into(),
                })
            },
            floor: |_: &str| crate::agent_run::AgentDispatch::Run(None),
            runner: move |_: &str,
                          _: &str,
                          _: &str,
                          _: &str,
                          _: &Failure,
                          _: Option<thegn_core::sandbox::SandboxSpec>| {
                runner_runs.fetch_add(1, Ordering::Relaxed);
                crate::agent_run::AgentRunVerdict::Exited(Some(0))
            },
        },
    );
    assert_eq!(runs.load(Ordering::Relaxed), 0);
    assert_eq!(outcome.needs_human, ["feature"]);
    let row = db.list_merge_queue().unwrap().remove(0);
    assert_eq!(row.agent_attempts, 2);
    assert_eq!(row.status, "needs_human");
}

#[test]
fn unregistered_row_without_git_attribution_is_skipped() {
    let db = Db::open_memory().unwrap();
    db.enqueue_merge("/ad-hoc", "feature", "main").unwrap();
    let outcome = drive_queue_with(
        &registered_config(),
        &Config::default(),
        Path::new("/repo"),
        &db,
        vec![QueueItem {
            worktree: "/ad-hoc".into(),
            branch: "feature".into(),
            location: String::new(),
        }],
        |_| {},
        ready_actions(
            |_, _, _| Ok(AttemptOutcome::Ready { tip: "tip".into() }),
            unexpected_agent_handoff,
            unused_agent_runner,
        ),
    );
    assert!(outcome.ready.is_empty());
    assert_eq!(outcome.warnings.len(), 1);
    assert!(outcome.warnings[0].contains("not attributable"));
    assert_eq!(db.list_merge_queue().unwrap()[0].status, "queued");
    assert_eq!(
        db.observe_merge_claim("/ad-hoc").unwrap().unwrap().phase,
        "unclaimed"
    );
}

#[test]
fn stale_folding_row_is_skipped_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("queue.sqlite");
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let db = Db::open_at(&db_path).unwrap();
    let item = registered_row(&db, &root, "/worktrees/feature", "feature");
    db.replace_merge_status(&item.worktree, "folding", &MergeStatusFields::default())
        .unwrap();
    let outcome = drive_queue_with(
        &registered_config(),
        &Config::default(),
        &root,
        &db,
        vec![item],
        |_| {},
        ready_actions(
            |_, _, _| panic!("stale row must not be attempted"),
            unexpected_agent_handoff,
            unused_agent_runner,
        ),
    );
    assert_eq!(db.list_merge_queue().unwrap()[0].status, "folding");
    assert!(outcome.warnings[0].contains("not claimable"));
}

#[test]
fn attempt_runs_inside_the_claim_generation_scope() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let db = Db::open_memory().unwrap();
    let item = registered_row(&db, &root, "/worktrees/feature", "feature");
    let seen = std::cell::Cell::new(None::<i64>);

    drive_queue_with(
        &registered_config(),
        &Config::default(),
        &root,
        &db,
        vec![item.clone()],
        |_| {},
        ready_actions(
            |_, _, _| {
                seen.set(crate::merge_remote::current_ingest_claim_generation());
                Ok(AttemptOutcome::Ready { tip: "tip".into() })
            },
            unexpected_agent_handoff,
            unused_agent_runner,
        ),
    );

    let generation = db
        .observe_merge_claim(&item.worktree)
        .unwrap()
        .unwrap()
        .generation;
    assert!(generation >= 1);
    assert_eq!(seen.get(), Some(generation));
    assert_eq!(crate::merge_remote::current_ingest_claim_generation(), None);
}

#[test]
fn expired_claim_target_filter_keeps_item_for_claim_recovery() {
    let expired = MergeClaimView {
        worktree: "/worktrees/feature".into(),
        generation: 2,
        phase: "claimed_no_child".into(),
        lease_until_ms: Some(99),
        owner_hint: Some("stale drain".into()),
    };
    assert_eq!(
        target_stamp_action(true, Some(&expired), 100),
        TargetStampAction::RetryWithoutStamp
    );
}

#[test]
fn live_claim_target_filter_skips_item() {
    let live = MergeClaimView {
        worktree: "/worktrees/feature".into(),
        generation: 2,
        phase: "claimed_no_child".into(),
        lease_until_ms: Some(101),
        owner_hint: Some("active drain".into()),
    };
    assert_eq!(
        target_stamp_action(true, Some(&live), 100),
        TargetStampAction::SkipHeld
    );
}

#[test]
fn expired_claim_on_in_progress_row_is_recovered_by_the_next_drain() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("queue.sqlite");
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let db = Db::open_at(&db_path).unwrap();
    let worktree = root.join("feature").to_string_lossy().into_owned();
    let item = registered_row(&db, &root, &worktree, "feature");
    let holder = Db::open_at(&db_path).unwrap();
    let claim = holder
        .admit_merge_claim(&MergeClaimRequest {
            worktree: item.worktree.clone(),
            branch: item.branch.clone(),
            repo_root: root.to_string_lossy().into_owned(),
            target_branch: "main".into(),
            location: String::new(),
            expected_status: "queued".into(),
            lease_until_ms: util::now_ms() + 60_000,
            owner_hint: Some("former owner".into()),
        })
        .unwrap()
        .unwrap();
    holder
        .replace_merge_status_claimed(&claim, "folding", &MergeStatusFields::default())
        .unwrap();
    let before = db.observe_merge_claim(&item.worktree).unwrap().unwrap();
    let sql = rusqlite::Connection::open(&db_path).unwrap();
    sql.execute(
        "UPDATE merge_queue SET claim_lease_until_ms=?2 WHERE worktree=?1",
        rusqlite::params![item.worktree, util::now_ms() - 1],
    )
    .unwrap();
    drop(sql);
    let attempts = Arc::new(AtomicUsize::new(0));
    let called = Arc::clone(&attempts);
    let outcome = drive_queue_with(
        &registered_config(),
        &Config::default(),
        &root,
        &db,
        vec![item.clone()],
        |_| {},
        ready_actions(
            move |_, _, _| {
                called.fetch_add(1, Ordering::Relaxed);
                Ok(AttemptOutcome::Ready { tip: "tip".into() })
            },
            unexpected_agent_handoff,
            unused_agent_runner,
        ),
    );
    let after = db.observe_merge_claim(&item.worktree).unwrap().unwrap();
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    assert_eq!(outcome.ready, ["feature"]);
    assert!(
        outcome
            .warnings
            .iter()
            .all(|warning| !warning.contains("not claimable"))
    );
    assert_eq!(db.list_merge_queue().unwrap()[0].status, "ready");
    assert_eq!(after.phase, "unclaimed");
    // Recovery admission advances the generation; release preserves it.
    assert_eq!(after.generation, before.generation + 1);
}

#[test]
fn expired_recovery_fences_the_former_owner() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("queue.sqlite");
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let db = Db::open_at(&db_path).unwrap();
    let worktree = root.join("feature").to_string_lossy().into_owned();
    let item = registered_row(&db, &root, &worktree, "feature");
    let holder = Db::open_at(&db_path).unwrap();
    let claim = holder
        .admit_merge_claim(&MergeClaimRequest {
            worktree: item.worktree.clone(),
            branch: item.branch.clone(),
            repo_root: root.to_string_lossy().into_owned(),
            target_branch: "main".into(),
            location: String::new(),
            expected_status: "queued".into(),
            lease_until_ms: util::now_ms() + 60_000,
            owner_hint: Some("former owner".into()),
        })
        .unwrap()
        .unwrap();
    holder
        .replace_merge_status_claimed(&claim, "folding", &MergeStatusFields::default())
        .unwrap();
    let sql = rusqlite::Connection::open(&db_path).unwrap();
    sql.execute(
        "UPDATE merge_queue SET claim_lease_until_ms=?2 WHERE worktree=?1",
        rusqlite::params![item.worktree, util::now_ms() - 1],
    )
    .unwrap();
    drop(sql);
    let outcome = drive_queue_with(
        &registered_config(),
        &Config::default(),
        &root,
        &db,
        vec![item.clone()],
        |_| {},
        ready_actions(
            |_, _, _| Ok(AttemptOutcome::Ready { tip: "tip".into() }),
            unexpected_agent_handoff,
            unused_agent_runner,
        ),
    );
    let stale_write =
        holder.replace_merge_status_claimed(&claim, "gate_failed", &MergeStatusFields::default());
    assert!(
        matches!(stale_write, Err(error) if error.to_string().contains(thegn_core::store::MERGE_CLAIM_LOST))
    );
    assert_eq!(db.list_merge_queue().unwrap()[0].status, "ready");
    assert_eq!(outcome.ready, ["feature"]);
}

#[test]
fn live_claim_on_in_progress_row_is_still_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("queue.sqlite");
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let db = Db::open_at(&db_path).unwrap();
    let worktree = root.join("feature").to_string_lossy().into_owned();
    let item = registered_row(&db, &root, &worktree, "feature");
    let holder = Db::open_at(&db_path).unwrap();
    let claim = holder
        .admit_merge_claim(&MergeClaimRequest {
            worktree: item.worktree.clone(),
            branch: item.branch.clone(),
            repo_root: root.to_string_lossy().into_owned(),
            target_branch: "main".into(),
            location: String::new(),
            expected_status: "queued".into(),
            lease_until_ms: util::now_ms() + 60_000,
            owner_hint: Some("live owner".into()),
        })
        .unwrap()
        .unwrap();
    holder
        .replace_merge_status_claimed(&claim, "folding", &MergeStatusFields::default())
        .unwrap();
    let outcome = drive_queue_with(
        &registered_config(),
        &Config::default(),
        &root,
        &db,
        vec![item],
        |_| {},
        ready_actions(
            |_, _, _| panic!("live in-progress claim must not be attempted"),
            unexpected_agent_handoff,
            unused_agent_runner,
        ),
    );
    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.contains("claimed by another drain"))
    );
    assert_eq!(db.list_merge_queue().unwrap()[0].status, "folding");
}

#[test]
fn claim_recoverable_decision_table() {
    let now_ms = 100;
    let cases = [
        ("unclaimed", None, false),
        ("unclaimed", Some(now_ms), false),
        ("unclaimed", Some(now_ms - 1), false),
        ("unclaimed", Some(now_ms + 1), false),
        ("claimed_no_child", None, false),
        ("claimed_no_child", Some(now_ms), true),
        ("claimed_no_child", Some(now_ms - 1), true),
        ("claimed_no_child", Some(now_ms + 1), false),
        ("settled", None, false),
        ("settled", Some(now_ms), true),
        ("settled", Some(now_ms - 1), true),
        ("settled", Some(now_ms + 1), false),
        ("future-phase", None, false),
        ("future-phase", Some(now_ms), false),
        ("future-phase", Some(now_ms - 1), false),
        ("future-phase", Some(now_ms + 1), false),
    ];
    for (phase, lease_until_ms, expected) in cases {
        let view = MergeClaimView {
            worktree: "/worktrees/feature".into(),
            generation: 2,
            phase: phase.into(),
            lease_until_ms,
            owner_hint: None,
        };
        assert_eq!(
            claim_recoverable(&view, "queued", now_ms),
            expected,
            "{phase} {lease_until_ms:?}"
        );
    }
    for status in ["folding", "verifying"] {
        let view = MergeClaimView {
            worktree: "/worktrees/feature".into(),
            generation: 2,
            phase: "unclaimed".into(),
            lease_until_ms: None,
            owner_hint: None,
        };
        assert!(claim_recoverable(&view, status, now_ms), "{status}");
    }
}

#[test]
fn cancelled_fixer_returns_row_to_queue_and_releases_its_claim() {
    use std::cell::Cell;
    use std::rc::Rc;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let db = Db::open_memory().unwrap();
    let worktree = root.join("feature").to_string_lossy().into_owned();
    let item = registered_row(&db, &root, &worktree, "feature");
    let cancelled = Rc::new(Cell::new(false));
    let probe = Rc::clone(&cancelled);
    let _scope = crate::fold_cancel::scope(move || probe.get());
    let cfg = MergeQueueConfig {
        conflict_handoff: ConflictHandoff::Agent,
        agent_command: "true".into(),
        agent_max_attempts: 1,
        organize_folders: false,
        ..registered_config()
    };

    let outcome = drive_queue_with(
        &cfg,
        &Config::default(),
        &root,
        &db,
        vec![item.clone()],
        |_| {},
        ready_actions(
            |_, _, _| {
                Ok(AttemptOutcome::GateFailed {
                    base: "base".into(),
                    log: "fixture failure".into(),
                })
            },
            |_| crate::agent_run::AgentDispatch::Run(None),
            |_, _, _, _, _, _| {
                cancelled.set(true);
                crate::agent_run::AgentRunVerdict::Interrupted("cancelled".into())
            },
        ),
    );

    assert_eq!(db.list_merge_queue().unwrap()[0].status, "queued");
    assert_eq!(
        db.observe_merge_claim(&item.worktree).unwrap().unwrap().phase,
        "unclaimed"
    );
    assert!(outcome.warnings.iter().any(|warning| warning.contains("cancelled")));
}

#[test]
fn expired_claim_on_landed_or_agent_running_row_is_not_recovered() {
    for (status, result_oid) in [
        ("landed", Some("0123456789abcdef0123456789abcdef01234567")),
        ("agent_running", None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("queue.sqlite");
        let root = dir.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let db = Db::open_at(&db_path).unwrap();
        let worktree = root.join("feature").to_string_lossy().into_owned();
        let item = registered_row(&db, &root, &worktree, "feature");
        let holder = Db::open_at(&db_path).unwrap();
        let claim = holder
            .admit_merge_claim(&MergeClaimRequest {
                worktree: item.worktree.clone(),
                branch: item.branch.clone(),
                repo_root: root.to_string_lossy().into_owned(),
                target_branch: "main".into(),
                location: String::new(),
                expected_status: "queued".into(),
                lease_until_ms: util::now_ms() + 60_000,
                owner_hint: Some("former owner".into()),
            })
            .unwrap()
            .unwrap();
        holder
            .replace_merge_status_claimed(
                &claim,
                status,
                &MergeStatusFields {
                    result_oid: result_oid.map(str::to_owned),
                    ..Default::default()
                },
            )
            .unwrap();
        let sql = rusqlite::Connection::open(&db_path).unwrap();
        sql.execute(
            "UPDATE merge_queue SET claim_lease_until_ms=?2 WHERE worktree=?1",
            rusqlite::params![item.worktree, util::now_ms() - 1],
        )
        .unwrap();
        drop(sql);

        let outcome = drive_queue_with(
            &registered_config(),
            &Config::default(),
            &root,
            &db,
            vec![item.clone()],
            |_| {},
            ready_actions(
                |_, _, _| panic!("terminal or agent-running rows must not be recovered"),
                unexpected_agent_handoff,
                unused_agent_runner,
            ),
        );

        assert!(outcome.persistence_errors.is_empty(), "{status}");
        assert_eq!(outcome.warnings.len(), 1, "{status}");
        assert!(outcome.warnings[0].contains("not claimable"), "{status}");
        let row = db.list_merge_queue().unwrap().remove(0);
        assert_eq!(row.status, status);
        assert_eq!(row.result_oid.as_deref(), result_oid, "{status}");
        let view = db.observe_merge_claim(&item.worktree).unwrap().unwrap();
        assert_eq!(view.phase, "claimed_no_child", "{status}");
    }
}

#[test]
fn recoverable_in_progress_status_table() {
    let cases = [
        ("queued", false),
        ("folding", true),
        ("verifying", true),
        ("landed", false),
        ("ready", false),
        ("deferred", false),
        ("gate_failed", false),
        ("gate_error", false),
        ("agent_running", false),
        ("needs_human", false),
        ("agent_blocked", false),
        ("future-status", false),
        ("", false),
    ];
    for (status, expected) in cases {
        assert_eq!(
            recoverable_in_progress_status(status),
            expected,
            "{status:?}"
        );
    }
    assert_eq!(
        EXPIRED_RECOVERY_EXPECTED_STATUS,
        thegn_core::attention::MqStatus::Queued.as_str()
    );
}

#[test]
fn drain_status_sets_follow_mq_status() {
    use thegn_core::attention::MqStatus;

    for status in MqStatus::ALL {
        assert_eq!(
            drain_attempt_is_held(status.as_str()),
            status.is_held(),
            "held status: {}",
            status.as_str()
        );
        assert_eq!(
            drain_admits_directly(status.as_str()),
            status.is_held() || matches!(status, MqStatus::Queued | MqStatus::Ready),
            "direct admission: {}",
            status.as_str()
        );
    }

    let cases = [
        ("queued", true, false),
        ("ready", true, false),
        ("folding", false, false),
        ("verifying", false, false),
        ("landed", false, false),
        ("agent_running", false, false),
        ("deferred", true, true),
        ("gate_failed", true, true),
        ("gate_error", true, true),
        ("needs_human", true, true),
        ("agent_blocked", true, true),
        ("future-status", false, false),
        ("", false, false),
    ];
    for (status, admits, held) in cases {
        assert_eq!(
            drain_admits_directly(status),
            admits,
            "admission: {status:?}"
        );
        assert_eq!(drain_attempt_is_held(status), held, "held: {status:?}");
    }
}

#[test]
fn persisted_agent_blocked_row_is_retried_after_reopen_without_spending_an_attempt() {
    // Positive control on the current drain: agent_blocked is already admitted by its raw status list.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("queue.sqlite");
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let db = Db::open_at(&db_path).unwrap();
    let item = registered_row(&db, &root, "/worktrees/feature", "feature");
    db.set_merge_agent_attempts(&item.worktree, 1).unwrap();
    db.update_merge_status(
        &item.worktree,
        "agent_blocked",
        None,
        None,
        Some("isolation floor unmet"),
    )
    .unwrap();
    drop(db);

    let db = Db::open_at(&db_path).unwrap();
    assert_eq!(db.list_merge_queue().unwrap()[0].status, "agent_blocked");
    let seen_held = Arc::new(AtomicBool::new(false));
    let seen_held_capture = Arc::clone(&seen_held);
    let attempt_count = Arc::new(AtomicUsize::new(0));
    let attempt_count_capture = Arc::clone(&attempt_count);
    let outcome = drive_queue_with(
        &registered_config(),
        &Config::default(),
        &root,
        &db,
        vec![QueueItem {
            worktree: "/worktrees/feature".into(),
            branch: "feature".into(),
            location: String::new(),
        }],
        |_| {},
        ready_actions(
            move |_, _, held| {
                seen_held_capture.store(held, Ordering::Relaxed);
                attempt_count_capture.fetch_add(1, Ordering::Relaxed);
                Ok(AttemptOutcome::Ready { tip: "tip".into() })
            },
            unexpected_agent_handoff,
            unused_agent_runner,
        ),
    );

    assert_eq!(attempt_count.load(Ordering::Relaxed), 1);
    assert!(seen_held.load(Ordering::Relaxed));
    assert_eq!(outcome.ready, vec!["feature".to_owned()]);
    let row = db.list_merge_queue().unwrap().remove(0);
    assert_eq!(row.status, "ready");
    assert_eq!(row.agent_attempts, 1);
}
