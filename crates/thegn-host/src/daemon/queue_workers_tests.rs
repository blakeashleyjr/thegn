//! The service's queue workers progress with no client attached (THE-3713).

use super::*;
use thegn_core::store::NotificationStore;

fn git(repo: &Path, args: &[&str]) -> String {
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

/// A repository with `main`, plus a linked worktree on `feat` one commit
/// ahead, registered and enqueued for `main`.
fn queued_repo() -> (crate::daemon::support::IsolatedState, PathBuf, PathBuf) {
    let state = crate::daemon::support::IsolatedState::new();
    let repo = state.root().join("repo");
    let feature = state.root().join("feature");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "Queue Worker Test"]);
    git(&repo, &["config", "user.email", "queue@example.invalid"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    std::fs::write(repo.join("base.txt"), "base\n").unwrap();
    git(&repo, &["add", "base.txt"]);
    git(&repo, &["commit", "-qm", "base"]);
    let feature_arg = feature.to_str().unwrap().to_owned();
    git(
        &repo,
        &["worktree", "add", "-q", "-b", "feat", &feature_arg, "main"],
    );
    std::fs::write(feature.join("feat.txt"), "feature\n").unwrap();
    git(&feature, &["add", "feat.txt"]);
    git(&feature, &["commit", "-qm", "feature"]);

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
    // The production enqueue: it pins the candidate tip and the checkout
    // identity the driver verifies before it lands anything.
    crate::merge_ops::enqueue_bound_local(&db, feature.to_str().unwrap(), "feat", "main").unwrap();
    (state, root, feature)
}

fn queue_config() -> Config {
    Config {
        merge_queue: thegn_core::config::MergeQueueConfig {
            enabled: true,
            // A real gate that passes: a disabled gate holds every entry for a
            // trusted attestation instead of landing it.
            gate_on: true,
            gate_sandbox: thegn_core::config::GateSandbox::Off,
            gate_command: "true".into(),
            organize_folders: false,
            target_branch: "main".into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// A worker context whose event feed has no subscriber at all.
fn unobserved(cfg: Config) -> WorkerCtx {
    let (events, receiver) = tokio::sync::broadcast::channel(8);
    drop(receiver);
    let ctx = WorkerCtx {
        cfg: Arc::new(cfg),
        events,
        shutdown: CancellationToken::new(),
    };
    assert_eq!(ctx.events.receiver_count(), 0, "zero subscribers");
    ctx
}

fn queue_row(feature: &Path) -> MergeQueueRow {
    Db::open()
        .unwrap()
        .list_merge_queue()
        .unwrap()
        .into_iter()
        .find(|row| row.worktree == feature.to_str().unwrap())
        .expect("the queue row")
}

fn notifications() -> Vec<thegn_core::notification::Notification> {
    Db::open().unwrap().get_all_notifications(50).unwrap()
}

/// The acceptance: the merge-queue driver takes a queued branch all the way
/// to the target with nobody subscribed to the daemon's feed, and leaves the
/// outcome in the queue row and the inbox for a client that attaches later.
#[test]
fn the_merge_queue_driver_progresses_with_zero_subscribers() {
    let (_state, root, feature) = queued_repo();
    let before = git(&root, &["rev-parse", "refs/heads/main"]);
    let ctx = unobserved(queue_config());

    // Enter through the production blocking-pool service entry, detach the
    // requester immediately, and wait only by observing durable queue state.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let in_runtime = runtime.enter();
    drop(start(ctx.clone(), Job::Drive, feature.clone()));
    drop(in_runtime);
    let deadline = Instant::now() + Duration::from_secs(60);
    while queue_row(&feature).status != "landed" {
        assert!(
            Instant::now() < deadline,
            "the detached service job stalled"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(queue_row(&feature).status, "landed");
    let after = git(&root, &["rev-parse", "refs/heads/main"]);
    assert_ne!(after, before, "the target ref advanced");
    assert_eq!(
        git(&root, &["merge-base", "refs/heads/feat", "refs/heads/main"]),
        git(&root, &["rev-parse", "refs/heads/feat"]),
        "feat is on main"
    );
    assert!(
        notifications().iter().any(|n| {
            n.kind == NotificationKind::QueueLanded && n.worktree_path == feature.to_str().unwrap()
        }),
        "the landing is in the inbox for a client that attaches later"
    );
    assert!(wait_idle(Duration::from_secs(5)), "the worker left no slot");
}

#[test]
fn the_fold_actor_progresses_with_zero_subscribers() {
    let (_state, root, feature) = queued_repo();
    let before = git(&root, &["rev-parse", "refs/heads/main"]);
    let ctx = unobserved(queue_config());

    let finished = run(&ctx, Job::Fold, &root);

    assert_eq!(
        finished,
        Finished::Fold {
            landed: 1,
            deferred: 0,
            complete: true
        }
    );
    assert_ne!(git(&root, &["rev-parse", "refs/heads/main"]), before);
    assert_eq!(queue_row(&feature).status, "landed");
    let source = format!("integrate:{}", root.display());
    assert!(
        notifications().iter().any(|n| {
            n.kind == NotificationKind::QueueLanded
                && n.source_ref == source
                && n.message == "Integrated: 1 landed"
        }),
        "a headless fold has no toast, so its summary is recorded: {:?}",
        notifications()
    );
}

#[test]
fn the_sweep_runs_with_zero_subscribers_and_the_cadence_waits_for_the_grace_period() {
    let (_state, root, feature) = queued_repo();
    let mut cfg = queue_config();
    // No container runtime in the fixture: collect a plain local worktree.
    cfg.sandbox.enabled = false;
    cfg.merge_queue.organize_folders = true;
    cfg.merge_queue.on_landed = OnLanded::Expire;
    cfg.merge_queue.merged_ttl_secs = 3600;
    let ctx = unobserved(cfg);
    assert!(matches!(
        run(&ctx, Job::Fold, &root),
        Finished::Fold { landed: 1, .. }
    ));
    assert_eq!(queue_row(&feature).status, "landed");
    assert!(feature.exists(), "expire keeps the worktree for its grace");

    // Inside the grace period the cadence touches nothing.
    assert_eq!(sweep_due(&ctx), 0);
    assert!(feature.exists());
    // Age the durable landed row, then exercise the periodic non-forced path
    // itself. It must honor the real clock and perform cleanup without a UI.
    let aged_at = thegn_core::util::now() - 3601;
    Db::open()
        .unwrap()
        .conn_for_test()
        .execute(
            "UPDATE merge_queue SET updated_at = ?1 WHERE worktree = ?2",
            rusqlite::params![aged_at, feature.to_str().unwrap()],
        )
        .unwrap();
    assert_eq!(sweep_due(&ctx), 1);
    assert!(!feature.exists(), "the merged worktree was collected");
    // The sweep keeps the branch, so the row stays as a branch-retained hold
    // and the next pass has nothing left to collect.
    let held = queue_row(&feature);
    assert_eq!(held.status, "landed");
    assert_eq!(
        thegn_core::merge_sweep::CleanupHold::from_detail(held.error_detail.as_deref()),
        Some(thegn_core::merge_sweep::CleanupHold::BranchRetained)
    );
    assert_eq!(sweep_due(&ctx), 0);
    assert!(wait_idle(Duration::from_secs(5)));
    assert!(
        notifications()
            .iter()
            .any(|n| n.kind == NotificationKind::QueueLanded)
    );
}

#[test]
fn the_driver_and_the_fold_actor_share_one_target_ref_slot_per_repository() {
    let (_state, root, feature) = queued_repo();
    let before = git(&root, &["rev-parse", "refs/heads/main"]);
    let ctx = unobserved(queue_config());
    // What `merge.drain` holds for its child, and a running worker for itself.
    let held = merge_drain::claim_repo(&root).expect("free slot");

    for job in [Job::Drive, Job::Fold] {
        match run(&ctx, job, &root) {
            Finished::Refused(reason) => {
                assert!(reason.contains("already running"), "{job:?}: {reason}");
            }
            other => panic!("{job:?} ran beside another target-ref worker: {other:?}"),
        }
    }
    assert_eq!(queue_row(&feature).status, "queued");
    assert_eq!(git(&root, &["rev-parse", "refs/heads/main"]), before);

    // A sweep never moves the target ref, so it is not held by that slot.
    assert!(matches!(
        run(&ctx, Job::Sweep { force: false }, &root),
        Finished::Sweep { .. }
    ));
    drop(held);
    assert!(matches!(
        run(&ctx, Job::Drive, &root),
        Finished::Drive { landed: 1, .. }
    ));
}

#[test]
fn a_worker_refuses_the_entry_gates_and_a_shutting_down_daemon() {
    let (_state, root, feature) = queued_repo();
    let mut off = queue_config();
    off.merge_queue.enabled = false;
    let ctx = unobserved(off);
    for job in [Job::Drive, Job::Fold] {
        assert!(
            matches!(run(&ctx, job, &root), Finished::Refused(reason) if reason.contains("disabled")),
            "{job:?}"
        );
    }
    let outside = tempfile::tempdir().unwrap();
    for job in [Job::Drive, Job::Fold, Job::Sweep { force: false }] {
        assert_eq!(
            run(&ctx, job, outside.path()),
            Finished::Refused("not inside a git repository".into()),
            "{job:?}"
        );
    }

    let ctx = unobserved(queue_config());
    ctx.shutdown.cancel();
    for job in [Job::Drive, Job::Fold, Job::Sweep { force: true }] {
        assert!(
            matches!(run(&ctx, job, &root), Finished::Refused(reason) if reason.contains("shutting down")),
            "{job:?}"
        );
    }
    assert_eq!(queue_row(&feature).status, "queued");
}

/// `start` hands the job to the blocking pool; dropping the handle (nobody
/// waiting) does not stop the worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_started_worker_finishes_with_nobody_awaiting_it() {
    let (_state, root, feature) = queued_repo();
    let ctx = unobserved(queue_config());
    drop(start(ctx, Job::Drive, root));
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let probe = feature.clone();
        let status = tokio::task::spawn_blocking(move || queue_row(&probe).status)
            .await
            .unwrap();
        if status == "landed" {
            break;
        }
        assert!(Instant::now() < deadline, "still {status} after 60s");
        tokio::task::yield_now().await;
    }
}

fn landed(worktree: &str, location: &str, detail: Option<&str>) -> MergeQueueRow {
    MergeQueueRow {
        worktree: worktree.into(),
        branch: format!("b{worktree}"),
        target_branch: "main".into(),
        status: "landed".into(),
        queued_at: 1,
        updated_at: 100,
        result_oid: None,
        conflict_paths: None,
        error_detail: detail.map(str::to_owned),
        location: location.into(),
        agent_attempts: 0,
        isolated: false,
    }
}

#[test]
fn sweep_candidates_are_local_registered_landed_rows_with_no_hold_or_pending_retry() {
    let now = 1_000;
    let retry_pending = CleanupRetry {
        attempts: 1,
        next_at: now + 60,
        class_id: None,
    }
    .marker();
    let retry_due = CleanupRetry {
        attempts: 2,
        next_at: now,
        class_id: None,
    }
    .marker();
    let hold = CleanupHold::BranchRetained.marker();
    let mut queued = landed("/r1/queued", "", None);
    queued.status = "queued".into();
    let rows = vec![
        landed("/r1/a", "", None),
        landed("/r1/b", "local", Some(&retry_due)),
        landed("/r1/pending", "", Some(&retry_pending)),
        landed("/r1/held", "", Some(hold)),
        landed("/r1/remote", "{\"ssh\":\"build-host-1\"}", None),
        landed("/unregistered", "", None),
        landed("/r2/c", "", None),
        landed("/r3/no-root", "", None),
        queued,
    ];
    let registry = |worktree: &str| match worktree {
        "/unregistered" => None,
        "/r2/c" => Some("/r2"),
        "/r3/no-root" => Some("  "),
        _ => Some("/r1"),
    };

    let picked = sweep_candidates(&rows, registry, now);

    let worktrees = |root: &str| -> Vec<&str> {
        picked[Path::new(root)]
            .iter()
            .map(|entry| entry.worktree.as_str())
            .collect()
    };
    assert_eq!(
        picked.keys().collect::<Vec<_>>(),
        [Path::new("/r1"), Path::new("/r2")]
    );
    assert_eq!(worktrees("/r1"), ["/r1/a", "/r1/b"]);
    assert_eq!(worktrees("/r2"), ["/r2/c"]);
    assert_eq!(picked[Path::new("/r1")][0].landed_at, 100);
    assert!(sweep_candidates(&[], registry, now).is_empty());
}

/// THE-4109: a reload that stops `on_landed` expiring keeps the daemon's sweep
/// from collecting a landed worktree, and switching back resumes it.
#[test]
fn a_reload_to_off_stops_the_sweep_collecting_a_landed_worktree() {
    let (state, root, feature) = queued_repo();
    let mut expire = queue_config();
    // No container runtime in the fixture: collect a plain local worktree.
    expire.sandbox.enabled = false;
    expire.merge_queue.organize_folders = true;
    expire.merge_queue.on_landed = OnLanded::Expire;
    expire.merge_queue.merged_ttl_secs = 3600;
    let mut keep = expire.clone();
    keep.merge_queue.on_landed = OnLanded::Off;
    let svc = DaemonService::new_in_process(crate::daemon::in_process::InProcessSeed {
        config: Arc::new(expire.clone()),
        db: Arc::new(Mutex::new(Db::open_memory().unwrap())),
        socket: state.root().join("ctl").join("c.sock"),
        profile_root: state.root().join("profile"),
    });
    assert!(matches!(
        run(&WorkerCtx::of(&svc), Job::Fold, &root),
        Finished::Fold { landed: 1, .. }
    ));
    let aged_at = thegn_core::util::now() - 3601;
    Db::open()
        .unwrap()
        .conn_for_test()
        .execute(
            "UPDATE merge_queue SET updated_at = ?1 WHERE worktree = ?2",
            rusqlite::params![aged_at, feature.to_str().unwrap()],
        )
        .unwrap();

    crate::daemon::view_config::apply(&svc, Arc::new(keep));
    assert_eq!(sweep_due(&WorkerCtx::of(&svc)), 0);
    assert!(feature.exists(), "the worktree survives after a reload");

    crate::daemon::view_config::apply(&svc, Arc::new(expire));
    assert_eq!(sweep_due(&WorkerCtx::of(&svc)), 1);
    assert!(!feature.exists(), "expire collects it again");
}
