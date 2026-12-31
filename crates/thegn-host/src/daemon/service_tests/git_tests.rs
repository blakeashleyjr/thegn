use super::*;

/// `merge.list` resolves its repo root from the registry alone: a remote
/// row's registered root is used as-is, an unregistered path is `None`.
#[test]
fn registered_merge_root_matching_rules() {
    use std::path::PathBuf;
    let workspaces = [ws("/r")];
    let rows = [
        wt_row("/r-wt", "/r", "local"),
        wt_row("/prov/wt", "/r", r#"{"kind":"provider"}"#),
    ];
    let canon = |p: &str| PathBuf::from(p);
    let root = |p: &str| registered_merge_root(&workspaces, &rows, p, canon);
    assert_eq!(root("/r"), Some(PathBuf::from("/r")));
    assert_eq!(root("/r-wt"), Some(PathBuf::from("/r")));
    assert_eq!(root("/prov/wt"), Some(PathBuf::from("/r")));
    assert_eq!(root("/r/sub"), None, "a subpath is not registered");
    assert_eq!(root("/elsewhere"), None);
}

/// `merge.list` never runs git on an unregistered caller path (THE-3426):
/// a real git repo with queued rows that thegn's registry does not know
/// reads as an empty queue, while the same repo once registered lists them.
#[tokio::test]
async fn merge_list_reads_only_registered_repos() {
    let _state = crate::daemon::support::IsolatedState::new();
    let (_dir, root) = claimed_queue_repo(false);
    let root_s = root.to_string_lossy().to_string();
    let nested = root.join("unregistered-queue-row");
    std::fs::create_dir(&nested).unwrap();
    let nested_s = nested.to_string_lossy().into_owned();
    use thegn_core::store::WorktreeAuxStore;
    thegn_core::db::Db::open()
        .unwrap()
        .enqueue_merge(&nested_s, "orphan", "main")
        .unwrap();

    let (unregistered, _rx) = service(0);
    assert!(
        unregistered.merge_list(&root_s).await.unwrap().is_empty(),
        "an unregistered repo is never resolved through git"
    );

    let registered = service_with_registered(&root, &root).await;
    let rows = registered.merge_list(&root_s).await.unwrap();
    assert_eq!(
        rows.len(),
        1,
        "unregistered queue paths are ignored: {rows:?}"
    );
    assert_eq!(rows[0].worktree, root_s);
}

#[tokio::test]
async fn merge_add_refuses_unregistered_targets_before_any_mutation() {
    use thegn_core::store::WorktreeAuxStore;

    let registered = tempfile::tempdir().unwrap();
    let svc = service_with_registered(registered.path(), registered.path()).await;
    // A real directory that is not registered, a path that does not exist, and a sibling-name alias of the registered path.
    let unregistered = tempfile::tempdir().unwrap();
    let targets = [
        unregistered.path().display().to_string(),
        unregistered
            .path()
            .join("does-not-exist")
            .display()
            .to_string(),
        format!("{}-sibling", registered.path().display()),
    ];
    for target in &targets {
        let error = svc.merge_add(target).await.unwrap_err();
        assert_uniform_miss(&error, target);
    }
    // The same refusals hold when the calls race (no ambient/focus state is consulted).
    let (a, b, c) = tokio::join!(
        svc.merge_add(&targets[0]),
        svc.merge_add(&targets[1]),
        svc.merge_add(&targets[2])
    );
    for (result, target) in [a, b, c].into_iter().zip(&targets) {
        assert_uniform_miss(&result.unwrap_err(), target);
    }
    assert!(
        svc.db
            .lock()
            .unwrap()
            .list_merge_queue()
            .unwrap()
            .is_empty()
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "deterministic real-Git fixture, test only"
)]
fn claimed_queue_repo(claim: bool) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let git_steps: [&[&str]; 3] = [
        &["init", "-q", "-b", "main"],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
        &["checkout", "-q", "-b", "feature"],
    ];
    for args in git_steps {
        let output = thegn_core::util::git_cmd(&root)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    use thegn_core::store::{MergeClaimRequest, WorkspaceStore, WorktreeAuxStore};
    let db = thegn_core::db::Db::open().unwrap();
    let root_s = root.to_string_lossy().to_string();
    db.put_worktree("feature", &root_s, &root_s, "feature", None, None)
        .unwrap();
    db.enqueue_merge(&root_s, "feature", "main").unwrap();
    if claim {
        db.admit_merge_claim(&MergeClaimRequest {
            worktree: root_s.clone(),
            branch: "feature".into(),
            repo_root: root_s.clone(),
            target_branch: "main".into(),
            location: String::new(),
            expected_status: "queued".into(),
            lease_until_ms: thegn_core::util::now_ms() + 60_000,
            owner_hint: Some("worker-a".into()),
        })
        .unwrap()
        .unwrap();
    }
    (dir, root)
}

#[tokio::test]
async fn merge_control_door_clear_answers_conflict_for_a_live_claim() {
    use thegn_core::store::WorktreeAuxStore;
    use thegn_svc::control::ControlErrorCode;

    let _state = crate::daemon::support::IsolatedState::new();
    let (_dir, root) = claimed_queue_repo(true);
    let svc = service_with_registered(&root, &root).await;
    let root_s = root.to_string_lossy().to_string();
    let error = svc.merge_clear(&root_s).await.unwrap_err();
    assert!(matches!(&error, ControlError::Conflict(_)));
    assert_eq!(error.code(), ControlErrorCode::Conflict);
    assert!(error.to_string().contains("claimed by an active drain"));
    assert!(error.to_string().contains(&root_s));

    let db = thegn_core::db::Db::open().unwrap();
    let rows = db.list_merge_queue().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].worktree, root_s);
    assert_eq!(rows[0].status, "queued");
    assert_ne!(
        db.observe_merge_claim(&root_s).unwrap().unwrap().phase,
        "unclaimed"
    );
}

#[tokio::test]
async fn merge_control_door_add_answers_conflict_for_a_live_claim() {
    use thegn_core::store::WorktreeAuxStore;
    use thegn_svc::control::ControlErrorCode;

    let _state = crate::daemon::support::IsolatedState::new();
    let (_dir, root) = claimed_queue_repo(true);
    let svc = service_with_registered(&root, &root).await;
    let root_s = root.to_string_lossy().to_string();
    let error = svc.merge_add(&root_s).await.unwrap_err();
    assert!(matches!(&error, ControlError::Conflict(_)));
    assert_eq!(error.code(), ControlErrorCode::Conflict);

    let db = thegn_core::db::Db::open().unwrap();
    let rows = db.list_merge_queue().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].worktree, root_s);
    assert_eq!(rows[0].branch, "feature");
    assert_eq!(rows[0].status, "queued");
    assert_ne!(
        db.observe_merge_claim(&root_s).unwrap().unwrap().phase,
        "unclaimed"
    );
}

#[tokio::test]
async fn merge_control_door_clear_removes_an_unclaimed_row() {
    use thegn_core::store::WorktreeAuxStore;

    let _state = crate::daemon::support::IsolatedState::new();
    let (_dir, root) = claimed_queue_repo(false);
    let svc = service_with_registered(&root, &root).await;

    assert_eq!(svc.merge_clear(&root.to_string_lossy()).await.unwrap(), 1);
    let db = thegn_core::db::Db::open().unwrap();
    assert!(db.list_merge_queue().unwrap().is_empty());
}

#[tokio::test]
async fn merge_clear_refuses_remote_id_that_collides_with_local_checkout() {
    use thegn_core::store::{WorkspaceStore, WorktreeAuxStore};

    let _state = crate::daemon::support::IsolatedState::new();
    let (_dir, root) = claimed_queue_repo(false);
    let root_s = root.to_string_lossy().to_string();
    let (svc, _rx) = service(0);
    svc.with_db({
        let root_s = root_s.clone();
        move |db| {
            db.put_worktree(
                "remote/feature",
                "/remote/repo",
                &root_s,
                "feature",
                Some(r#"{"kind":"ssh","host":"build-host-1"}"#),
                None,
            )?;
            Ok(())
        }
    })
    .await
    .unwrap();

    let error = svc.merge_clear(&root_s).await.unwrap_err();
    assert_uniform_miss(&error, &root_s);
    let db = thegn_core::db::Db::open().unwrap();
    let rows = db.list_merge_queue().unwrap();
    assert_eq!(rows.len(), 1, "remote id cleared the colliding local queue");
    assert_eq!(rows[0].worktree, root_s);
}

/// Regression: `merge.clear` ran `git worktree list --porcelain -z` against,
/// and deleted the queue rows of, any caller-supplied path. It must be
/// confined to the worktree registry like `merge.add`, before any git or
/// queue access.
#[tokio::test]
async fn merge_control_door_clear_refuses_an_unregistered_worktree() {
    use thegn_core::store::WorktreeAuxStore;

    let _state = crate::daemon::support::IsolatedState::new();
    let (_dir, root) = claimed_queue_repo(false);
    // The queue row exists, but this service's registry does not know it.
    let (svc, _rx) = service(0);
    let root_s = root.to_string_lossy().to_string();
    let error = svc.merge_clear(&root_s).await.unwrap_err();
    assert_uniform_miss(&error, &root_s);

    let db = thegn_core::db::Db::open().unwrap();
    let rows = db.list_merge_queue().unwrap();
    assert_eq!(rows.len(), 1, "an unconfined clear removed the queue row");
    assert_eq!(rows[0].worktree, root_s);
}

/// `pr.status` is an honest projection of `pr_cache`: valid rows come
/// back with their facts + `fetched_at`, and a row whose cached JSON no
/// longer parses is skipped, never an error.
#[tokio::test]
async fn pr_status_projects_the_cache_and_skips_garbage_rows() {
    let (svc, _rx) = service(0);
    {
        use thegn_core::store::CacheStore;
        let db = svc.db.lock().unwrap();
        db.put_pr_cache(
            "/w/a",
            "feat-a",
            r#"{"number":42,"title":"a change","state":"OPEN",
                    "url":"https://forge/pr/42","isDraft":true,"headRefName":"feat-a"}"#,
        )
        .unwrap();
        db.put_pr_cache("/w/b", "feat-b", "not json").unwrap();
    }
    let reply = svc.pr_status().await.unwrap();
    assert_eq!(reply.skipped, Some(1));
    let rows = reply.prs;
    assert_eq!(rows.len(), 1, "the unparseable row is skipped");
    let r = &rows[0];
    assert_eq!(r.worktree, "/w/a");
    assert_eq!(r.branch, "feat-a");
    assert_eq!(r.number, 42);
    assert_eq!(r.state, "OPEN");
    assert_eq!(r.url, "https://forge/pr/42");
    assert!(r.is_draft);
    assert!(r.fetched_at > 0, "cache stamp survives the projection");
}
