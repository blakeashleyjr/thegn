use super::*;

#[test]
fn taken_or_refuse_errors_on_non_repo() {
    let dir = tempfile::tempdir().unwrap();
    assert!(taken_or_refuse(dir.path()).is_err());
}

#[test]
fn concurrent_creates_of_one_name_get_distinct_branches_and_release_on_drop() {
    let root = std::path::Path::new("/repo/reservation-test");
    let taken = thegn_core::worktree::BranchSet::from_names(["main".to_string()]);
    let (a, ra) = CreateReservation::claim(root, "feat", &taken);
    let (b, rb) = CreateReservation::claim(root, "feat", &taken);
    assert_eq!((a.as_str(), b.as_str()), ("feat", "feat-1"));
    // Another repo is independent.
    let other = std::path::Path::new("/repo/reservation-other");
    let (c, rc) = CreateReservation::claim(other, "feat", &taken);
    assert_eq!(c, "feat");
    drop(ra);
    let (d, rd) = CreateReservation::claim(root, "feat", &taken);
    assert_eq!(d, "feat", "a finished or failed create frees its claim");
    drop((rb, rc, rd));
    assert!(
        !CREATES_IN_FLIGHT
            .lock()
            .unwrap()
            .iter()
            .any(|(r, _)| r.starts_with("/repo/reservation"))
    );
}

#[test]
fn tombstoned_workspace_maps_to_failed_precondition_and_untyped_stays_internal() {
    let typed = anyhow::Error::new(thegn_core::store::WorkspaceTombstonedError {
        repo_path: "/gone".into(),
    });
    match map_folder_assign_error(typed) {
        ControlError::FailedPrecondition(m) => {
            assert!(m.contains("/gone") && m.contains("was removed"), "{m}");
        }
        other => panic!("expected FailedPrecondition, got {other:?}"),
    }
    // A look-alike message without the typed error is NOT classified by text.
    let lookalike = anyhow::anyhow!("workspace /x was removed");
    assert!(matches!(
        map_folder_assign_error(lookalike),
        ControlError::Internal(_)
    ));
}

#[tokio::test]
async fn worktree_create_rejects_option_like_branch_before_repository_work() {
    let (svc, _rx) = service(0);
    let result = svc
        .worktree_create(thegn_svc::control::WorktreeCreateReq {
            branch: Some("--help".into()),
            ..Default::default()
        })
        .await;
    assert!(
        matches!(&result, Err(ControlError::InvalidArgument(message)) if message.contains("branch name")),
        "option-like branch reached repository lookup: {result:?}"
    );
}

#[tokio::test]
async fn worktree_create_rejects_raw_malformed_branch_and_configured_unsafe_env() {
    let mut config = thegn_core::config::Config::default();
    config.env.insert("../build".into(), Default::default());
    let (svc, _rx) = service_with_config(0, config);
    for req in [
        thegn_svc::control::WorktreeCreateReq {
            branch: Some("\n".into()),
            issue: Some("linear:THE-1".into()),
            ..Default::default()
        },
        thegn_svc::control::WorktreeCreateReq {
            env_name: Some("../build".into()),
            ..Default::default()
        },
    ] {
        assert!(matches!(
            svc.worktree_create(req).await,
            Err(ControlError::InvalidArgument(_))
        ));
    }
}

#[tokio::test]
async fn worktree_open_rejects_option_like_branch_before_writing_intent() {
    let (svc, _rx) = service(0);
    let result = svc.open_worktree("/repo", Some("-branch")).await;
    assert!(
        matches!(result, Err(ControlError::InvalidArgument(message)) if message.contains("branch name"))
    );
}

#[tokio::test]
#[expect(clippy::disallowed_methods, reason = "test fixture git command")]
async fn worktree_create_persists_the_selected_execution_env() {
    use thegn_core::store::WorkspaceStore;

    let _state = crate::daemon::support::IsolatedState::new();
    let repo = tempfile::tempdir().unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ][..],
    ] {
        let output = thegn_core::util::git_cmd(repo.path())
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

    let mut config = thegn_core::config::Config::default();
    config.env.insert("build".into(), Default::default());
    let (svc, _rx) = service_with_config(0, config);
    let info = svc
        .worktree_create(thegn_svc::control::WorktreeCreateReq {
            repo: Some(repo.path().to_string_lossy().into_owned()),
            branch: Some("env-selection-test".into()),
            env_name: Some("build".into()),
            ..Default::default()
        })
        .await
        .expect("create worktree");

    assert_eq!(
        svc.db
            .lock()
            .unwrap()
            .worktree_env(&info.worktree.path)
            .unwrap(),
        Some("build".into())
    );
}

/// A created worktree is always registered (THE-3426): when the registry
/// write fails, `worktrees.create` rolls the worktree back and reports the
/// failure, rather than answering success for an unregistered worktree.
#[tokio::test]
#[expect(clippy::disallowed_methods, reason = "test fixture git command")]
async fn worktree_create_rolls_back_when_registration_fails() {
    let _state = crate::daemon::support::IsolatedState::new();
    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = thegn_core::util::git_cmd(repo.path())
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
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "commit",
        "--allow-empty",
        "-m",
        "init",
    ]);

    let state = tempfile::tempdir().unwrap();
    let db_path = state.path().join("daemon.db");
    let (mut svc, _rx) = service(0);
    svc.db = Arc::new(Mutex::new(Db::open_at(&db_path).unwrap()));
    let expected_path = thegn_core::worktree::allocate_worktree_path(
        repo.path(),
        "registration-fails",
        &thegn_core::config::Config::default(),
    )
    .unwrap()
    .display()
    .to_string();
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_worktree_rows BEFORE INSERT ON worktrees
                 BEGIN SELECT RAISE(ABORT, 'registry write refused'); END;",
        )
        .unwrap();

    let result = svc
        .worktree_create(thegn_svc::control::WorktreeCreateReq {
            repo: Some(repo.path().to_string_lossy().into_owned()),
            branch: Some("registration-fails".into()),
            ..Default::default()
        })
        .await;
    match &result {
        Err(ControlError::FailedPrecondition(message)) => {
            assert!(message.contains("could not register"), "{message}");
            assert!(message.contains("rollback completed"), "{message}");
            assert!(
                message.contains(&expected_path),
                "the caller can locate the checkout: {message}"
            );
            assert!(
                !message.contains("registry write refused"),
                "database details stay private: {message}"
            );
        }
        other => panic!("an unregistered worktree must not be reported created: {other:?}"),
    }
    let listed = git(&["worktree", "list", "--porcelain"]);
    assert_eq!(
        listed.matches("worktree ").count(),
        1,
        "the created worktree is rolled back: {listed}"
    );

    let rollback_failure =
        worktree_create_control_error(anyhow::Error::new(WorktreeCreateRegistrationFailure {
            path: "/safe/recovery/path".into(),
            rollback_failed: true,
        }));
    match rollback_failure {
        ControlError::FailedPrecondition(message) => {
            assert!(message.contains("rollback failed"), "{message}");
            assert!(message.contains("/safe/recovery/path"), "{message}");
            assert!(message.contains("may remain"), "{message}");
        }
        other => panic!("rollback failure must reach the caller safely: {other:?}"),
    }
}

/// A repository with one commit holding `files`.
fn committed_repo(files: &[(&str, &str)]) -> (tempfile::TempDir, std::path::PathBuf) {
    let (dir, path) = git_worktree();
    for (name, text) in files {
        std::fs::write(path.join(name), text).unwrap();
    }
    for args in [
        &["add", "-A"][..],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ][..],
    ] {
        assert!(thegn_core::util::git_ok(&path, args), "git {args:?}");
    }
    (dir, path)
}

/// Run `sql` against a daemon database file that `svc` then serves.
fn use_db_with(svc: &mut DaemonService, sql: &str) -> tempfile::TempDir {
    let state = tempfile::tempdir().unwrap();
    let db_path = state.path().join("daemon.db");
    svc.db = Arc::new(Mutex::new(Db::open_at(&db_path).unwrap()));
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute_batch(sql)
        .unwrap();
    state
}

fn create_req(repo: &std::path::Path, branch: &str) -> thegn_svc::control::WorktreeCreateReq {
    thegn_svc::control::WorktreeCreateReq {
        repo: Some(repo.to_string_lossy().into_owned()),
        branch: Some(branch.into()),
        ..Default::default()
    }
}

fn warning_kinds(
    reply: &thegn_svc::control::WorktreeCreateReply,
) -> Vec<thegn_svc::control::WorktreeCreateWarningKind> {
    for warning in &reply.warnings {
        assert_eq!(warning.message, warning.kind.message());
    }
    reply.warnings.iter().map(|w| w.kind).collect()
}

#[tokio::test]
async fn worktree_create_without_problems_has_no_warnings() {
    let _state = crate::daemon::support::IsolatedState::new();
    let (_dir, repo) = committed_repo(&[]);
    let (svc, _rx) = service(0);
    let reply = svc
        .worktree_create(create_req(&repo, "clean"))
        .await
        .unwrap();
    assert_eq!(warning_kinds(&reply), []);
    let wire = serde_json::to_value(&reply).unwrap();
    assert!(wire.get("warnings").is_none(), "{wire}");
    assert_eq!(wire["path"], reply.worktree.path);
}

#[tokio::test]
async fn worktree_create_reports_uninitialized_submodules() {
    let _state = crate::daemon::support::IsolatedState::new();
    // Never approved, so initialization is refused before any fetch.
    let (_dir, repo) = committed_repo(&[(
        ".gitmodules",
        "[submodule \"lib\"]\n\tpath = lib\n\turl = https://example.invalid/lib.git\n",
    )]);
    let (svc, _rx) = service(0);
    let reply = svc
        .worktree_create(create_req(&repo, "subs"))
        .await
        .unwrap();
    assert_eq!(
        warning_kinds(&reply),
        [thegn_svc::control::WorktreeCreateWarningKind::Submodules]
    );
    assert!(std::path::Path::new(&reply.worktree.path).is_dir());
}

#[tokio::test]
async fn worktree_create_reports_a_failed_issue_link() {
    let _state = crate::daemon::support::IsolatedState::new();
    let (_dir, repo) = committed_repo(&[]);
    let (mut svc, _rx) = service(0);
    let _db = use_db_with(
        &mut svc,
        "CREATE TRIGGER refuse_links BEFORE INSERT ON issue_links
             BEGIN SELECT RAISE(ABORT, 'link write refused'); END;",
    );
    let reply = svc
        .worktree_create(thegn_svc::control::WorktreeCreateReq {
            issue: Some("linear:THE-1".into()),
            ..create_req(&repo, "linked")
        })
        .await
        .unwrap();
    assert_eq!(
        warning_kinds(&reply),
        [thegn_svc::control::WorktreeCreateWarningKind::IssueLink]
    );
    assert!(!format!("{reply:?}").contains("link write refused"));
}

#[tokio::test]
async fn worktree_create_reports_an_unapplied_default_folder() {
    let _state = crate::daemon::support::IsolatedState::new();
    let (_dir, repo) = committed_repo(&[]);
    let config = thegn_core::config::Config {
        default_folder: Some("x".repeat(65)),
        ..Default::default()
    };
    let (svc, _rx) = service_with_config(0, config);
    let reply = svc
        .worktree_create(create_req(&repo, "filed"))
        .await
        .unwrap();
    assert_eq!(
        warning_kinds(&reply),
        [thegn_svc::control::WorktreeCreateWarningKind::Folder]
    );
}

/// The env pin is part of the registration: when it cannot be written, neither
/// a checkout nor a registry row is left for a retry to duplicate.
#[tokio::test]
async fn worktree_create_rolls_back_when_the_env_pin_fails() {
    use thegn_core::store::WorkspaceStore;

    let _state = crate::daemon::support::IsolatedState::new();
    let (_dir, repo) = committed_repo(&[]);
    let mut config = thegn_core::config::Config::default();
    config.env.insert("build".into(), Default::default());
    let expected =
        thegn_core::worktree::allocate_worktree_path(&repo, "pin-fails", &config).unwrap();
    let (mut svc, _rx) = service_with_config(0, config);
    let _db = use_db_with(
        &mut svc,
        "CREATE TRIGGER refuse_env BEFORE UPDATE OF env_name ON worktrees
             BEGIN SELECT RAISE(ABORT, 'env write refused'); END;",
    );
    let result = svc
        .worktree_create(thegn_svc::control::WorktreeCreateReq {
            env_name: Some("build".into()),
            ..create_req(&repo, "pin-fails")
        })
        .await;
    match &result {
        Err(ControlError::FailedPrecondition(message)) => {
            assert!(message.contains("rollback completed"), "{message}");
            assert!(
                message.contains(&expected.display().to_string()),
                "{message}"
            );
        }
        other => panic!("a failed env pin must fail the create: {other:?}"),
    }
    assert!(!expected.exists(), "the checkout is rolled back");
    assert!(
        svc.db.lock().unwrap().worktrees().unwrap().is_empty(),
        "no registry row outlives the rollback"
    );
}

fn folder_req(
    worktree: &std::path::Path,
    folder: Option<&str>,
    clear: bool,
) -> thegn_svc::control::FolderAssignReq {
    thegn_svc::control::FolderAssignReq {
        worktree: worktree.to_string_lossy().into_owned(),
        folder: folder.map(str::to_string),
        clear,
    }
}

#[tokio::test]
async fn folder_assign_clear_on_unregistered_worktree_is_not_found() {
    let (service, _) = service(0);
    let (_dir, path) = git_worktree();
    let error = service
        .folder_assign(folder_req(&path, None, true))
        .await
        .unwrap_err();
    assert!(matches!(error, ControlError::NotFound(_)), "{error:?}");
}

#[tokio::test]
async fn folder_assign_blank_name_is_invalid_and_registers_nothing() {
    use thegn_core::store::WorkspaceStore;
    let (service, _) = service(0);
    let (_dir, path) = git_worktree();
    for bad in ["   ", "a\nb", &"x".repeat(65)] {
        let error = service
            .folder_assign(folder_req(&path, Some(bad), false))
            .await
            .unwrap_err();
        assert!(
            matches!(error, ControlError::InvalidArgument(_)),
            "{error:?}"
        );
    }
    assert!(service.db.lock().unwrap().worktrees().unwrap().is_empty());
}

#[tokio::test]
async fn folder_assign_accepts_an_existing_overlong_folder_but_not_a_new_one() {
    use thegn_core::store::WorkspaceStore;
    let (service, _) = service(0);
    let (_dir, path) = git_worktree();
    let key = path.to_string_lossy().into_owned();
    let long = "L".repeat(80);
    {
        let db = service.db.lock().unwrap();
        db.put_workspace(&key, "repo", "repo").unwrap();
        db.ensure_folder(&key, &long, "repo", "repo").unwrap();
    }
    service
        .folder_assign(folder_req(&path, Some(&long), false))
        .await
        .unwrap();
    let error = service
        .folder_assign(folder_req(&path, Some(&"N".repeat(80)), false))
        .await
        .unwrap_err();
    assert!(
        matches!(error, ControlError::InvalidArgument(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn folder_assign_requires_exactly_one_of_folder_or_clear() {
    let (service, _) = service(0);
    let (_dir, path) = git_worktree();
    for (folder, clear) in [(None, false), (Some("A"), true)] {
        let error = service
            .folder_assign(folder_req(&path, folder, clear))
            .await
            .unwrap_err();
        assert!(
            matches!(error, ControlError::InvalidArgument(_)),
            "{error:?}"
        );
    }
}

#[tokio::test]
async fn folder_assign_then_clear_keeps_the_folder() {
    use thegn_core::store::WorkspaceStore;
    let (service, _) = service(0);
    let (_dir, path) = git_worktree();
    service
        .folder_assign(folder_req(&path, Some("  Agents "), false))
        .await
        .unwrap();
    let key = path.to_string_lossy().into_owned();
    {
        let db = service.db.lock().unwrap();
        assert!(
            db.worktree_record(&key)
                .unwrap()
                .unwrap()
                .folder_id
                .is_some()
        );
    }
    service
        .folder_assign(folder_req(&path, None, true))
        .await
        .unwrap();
    let db = service.db.lock().unwrap();
    assert_eq!(db.worktree_record(&key).unwrap().unwrap().folder_id, None);
    assert_eq!(db.folders_for_workspace(&key).unwrap().len(), 1);
}

#[tokio::test]
async fn folder_assign_repo_mismatch_is_a_failed_precondition_and_writes_nothing() {
    use thegn_core::store::WorkspaceStore;
    let (service, _) = service(0);
    let (_dir, path) = git_worktree();
    let key = path.to_string_lossy().into_owned();
    // A row for this worktree already exists under a FOREIGN repo: the
    // assignment is refused before any write.
    service
        .db
        .lock()
        .unwrap()
        .put_worktree("other/main", "/some/other/repo", &key, "main", None, None)
        .unwrap();
    let error = service
        .folder_assign(folder_req(&path, Some("Agents"), false))
        .await
        .unwrap_err();
    assert!(
        matches!(error, ControlError::FailedPrecondition(_)),
        "{error:?}"
    );
    let db = service.db.lock().unwrap();
    assert_eq!(db.worktrees().unwrap().len(), 1, "no new worktree row");
    assert!(db.folders_for_workspace(&key).unwrap().is_empty());
    assert!(db.workspaces().unwrap().is_empty(), "no workspace row");
}

#[tokio::test]
async fn folder_assign_non_worktree_is_invalid() {
    let (service, _) = service(0);
    let dir = tempfile::tempdir().unwrap();
    let error = service
        .folder_assign(folder_req(
            &dir.path().canonicalize().unwrap(),
            Some("A"),
            false,
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(error, ControlError::InvalidArgument(_)),
        "{error:?}"
    );
}

#[test]
fn exact_remote_registry_id_is_accepted_without_host_path_resolution() {
    use thegn_core::store::WorkspaceStore;

    let db = Db::open_memory().unwrap();
    let remote_id = "/provider-only/worktree-that-is-absent-on-host";
    db.put_worktree(
        "repo/feature",
        "/host/repo",
        remote_id,
        "feature",
        Some(r#"{"kind":"provider","control":["provider-exec"],"path":"/workspace"}"#),
        None,
    )
    .unwrap();
    let rows = db.worktrees().unwrap();
    assert!(registered_worktree_matches(&rows, remote_id, |_| {
        panic!("exact remote ids must bypass host canonicalization")
    }));
}

#[test]
fn explicit_local_registry_rows_accept_canonical_aliases() {
    use thegn_core::store::WorkspaceStore;

    let db = Db::open_memory().unwrap();
    db.put_worktree(
        "repo/feature",
        "/host/repo",
        "/host/repo-feature",
        "feature",
        Some("local"),
        None,
    )
    .unwrap();
    let rows = db.worktrees().unwrap();
    assert!(registered_worktree_matches(
        &rows,
        "/host/repo-feature/",
        |path| std::path::PathBuf::from(path.trim_end_matches('/')),
    ));
}

/// A real route-to-host request crosses the TCP HTTP client, router, and
/// daemon-service boundary used by a provisioned environment.
/// The caller's checkout and DB remain distinct: only the host DB owns the
/// queue row. Automatic drain holds the unverified provider source before
/// executing it; successful transport is not canonical-history admission.
#[test]
fn route_to_host_client_enqueues_but_holds_unverified_provider_source() {
    use thegn_core::remote::GitLoc;
    use thegn_core::store::{WorkspaceStore, WorktreeAuxStore};
    use thegn_svc::control::client::{ControlAddr, ControlClient};

    #[expect(clippy::disallowed_methods)] // deterministic real-Git fixture, test only
    fn git(dir: &std::path::Path, args: &[&str]) -> Vec<u8> {
        let output = thegn_core::util::git_cmd(dir).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    #[derive(Debug, PartialEq, Eq)]
    struct RepoSnapshot {
        refs: Vec<u8>,
        index: Vec<u8>,
        config: Vec<u8>,
        base: Vec<u8>,
        remote: Option<Vec<u8>>,
    }

    fn snapshot(path: &std::path::Path) -> RepoSnapshot {
        let remote = match std::fs::read(path.join("remote.txt")) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("private tracked file snapshot failed: {error}"),
        };
        RepoSnapshot {
            refs: git(path, &["show-ref"]),
            index: std::fs::read(path.join(".git/index")).unwrap(),
            config: std::fs::read(path.join(".git/config")).unwrap(),
            base: std::fs::read(path.join("base.txt")).unwrap(),
            remote,
        }
    }

    fn init_repo(path: &std::path::Path) {
        std::fs::create_dir_all(path).unwrap();
        git(path, &["init", "-q", "-b", "main"]);
        git(path, &["config", "user.name", "Thegn Test"]);
        git(path, &["config", "user.email", "thegn@example.invalid"]);
        git(path, &["config", "commit.gpgsign", "false"]);
        std::fs::write(path.join("base.txt"), "base\n").unwrap();
        git(path, &["add", "-A"]);
        git(path, &["commit", "-q", "-m", "base"]);
    }

    let temp = tempfile::Builder::new()
        .prefix("thegn-provider-history-")
        .tempdir_in(std::fs::canonicalize(std::env::temp_dir()).unwrap())
        .unwrap();
    let global = temp.path().join("gitconfig");
    let template = temp.path().join("template");
    std::fs::write(&global, "").unwrap();
    std::fs::create_dir(&template).unwrap();
    // Set and retain isolation before constructing any runtime or Git
    // worker. The implicit canonical-history Db::open is private too.
    let _env = crate::daemon::support::IsolatedState::with_env(&[
        ("THEGN_PROFILE", ""),
        ("GIT_CONFIG_GLOBAL", global.to_str().unwrap()),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_COUNT", "0"),
        ("GIT_CONFIG_PARAMETERS", ""),
        ("GIT_TEMPLATE_DIR", template.to_str().unwrap()),
    ]);
    let _private_registry = Db::open().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let host_repo = temp.path().join("host-repo");
        let remote_repo = temp.path().join("remote-repo");
        init_repo(&host_repo);
        git(
            temp.path(),
            &[
                "clone",
                "-q",
                &host_repo.to_string_lossy(),
                &remote_repo.to_string_lossy(),
            ],
        );
        git(&remote_repo, &["config", "user.name", "Thegn Test"]);
        git(
            &remote_repo,
            &["config", "user.email", "thegn@example.invalid"],
        );
        git(&remote_repo, &["config", "commit.gpgsign", "false"]);
        git(&remote_repo, &["checkout", "-q", "-b", "feat/transport"]);
        std::fs::write(remote_repo.join("remote.txt"), "through transport\n").unwrap();
        git(&remote_repo, &["add", "-A"]);
        git(&remote_repo, &["commit", "-q", "-m", "remote"]);

        let remote_id = temp
            .path()
            .join("opaque-host-id")
            .to_string_lossy()
            .into_owned();
        assert!(!std::path::Path::new(&remote_id).exists());
        let remote_db = Db::open_at(&temp.path().join("remote.db")).unwrap();
        let provider_marker = temp.path().join("provider-must-not-run");
        let provider_armed = temp.path().join("provider-armed");
        let provider_audit = temp.path().join("provider-lookups");
        assert_eq!(
            String::from_utf8(git(&remote_repo, &["rev-parse", "--abbrev-ref", "HEAD"]))
                .unwrap()
                .trim(),
            "feat/transport"
        );
        let expected_query = thegn_core::util::sh_join(&[
            "env".into(),
            "git".into(),
            "-C".into(),
            remote_repo.to_str().unwrap().into(),
            "rev-parse".into(),
            "--symbolic-full-name".into(),
            "HEAD".into(),
        ]);
        // Fixture provider: acknowledge only this exact branch lookup,
        // without evaluating the appended script or starting a login shell.
        // The HTTP/auth/registry flow is real; provider lookup is stubbed.
        let location = GitLoc::provider_db_string(
            &[
                "sh".into(),
                "-c".into(),
                concat!(
                    "if [ -e \"$1\" ]; then printf invoked > \"$2\"; exit 97; fi; ",
                    "if [ \"$#\" -ne 7 ] || [ \"$5\" != /bin/sh ] || ",
                    "[ \"$6\" != -lc ] || [ \"$7\" != \"$4\" ]; then ",
                    "printf unexpected > \"$2\"; exit 96; fi; ",
                    "printf 'lookup\\n' >> \"$3\"; printf 'feat/transport\\n'"
                )
                .into(),
                "private-provider-canary".into(),
                provider_armed.to_str().unwrap().into(),
                provider_marker.to_str().unwrap().into(),
                provider_audit.to_str().unwrap().into(),
                expected_query,
            ],
            &remote_repo.to_string_lossy(),
        );
        let mut config = thegn_core::config::Config::default();
        config.merge_queue.organize_folders = false;
        config.merge_queue.gate_command.clear();
        let (svc, _events) = service_with_config(0, config.clone());
        svc.db
            .lock()
            .unwrap()
            .put_worktree(
                "repo/feat-transport",
                &host_repo.to_string_lossy(),
                &remote_id,
                "feat/transport",
                Some(&location),
                None,
            )
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let control_addr = listener.local_addr().unwrap();
        let svc = Arc::new(svc);
        let now = thegn_core::util::now().saturating_mul(1_000);
        let minted = thegn_svc::control::auth::mint(
            thegn_core::control::TokenKind::Control,
            thegn_core::control::ScopeSet::of(&[thegn_core::control::Scope::MergeAdd]),
            &thegn_core::control::RouteToHostTokenBinding {
                owner: "integration-test".into(),
                worktree: remote_id.clone(),
            }
            .label(),
            None,
            Some(now + 60_000),
            now,
        );
        svc.db.lock().unwrap().put_pairing(&minted.row).unwrap();
        let state = thegn_svc::control::http::ControlState {
            api: svc.clone(),
            store: svc.db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
            shutdown: svc.shutdown.clone(),
            local_admin: false,
            daemon_euid: None,
            require_approval: false,
            server_label: "test thegn".into(),
            cors_origins: Vec::new(),
            event_streams: Default::default(),
            input_idempotency: Default::default(),
            lead_listener: false,
            lead_token_ttl_secs: 0,
            device_token_idle_secs: 0,
            device_token_max_secs: 0,
        };
        let app = thegn_svc::control::http::router(state);
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let reply = ControlClient::new(ControlAddr::HttpOrigin {
            origin: format!("http://{control_addr}"),
            token: minted.token,
        })
        .merge_add(&remote_id)
        .await
        .expect("remote client enqueue through the real handler");
        assert_eq!(reply["queued"], true);
        assert_eq!(reply["message"], "queued feat/transport");
        let rows = svc.db.lock().unwrap().list_merge_queue().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].worktree, remote_id);
        assert_eq!(rows[0].location, location);
        assert_eq!(rows[0].status, "queued");
        assert_eq!(rows[0].agent_attempts, 0);
        assert!(remote_db.list_merge_queue().unwrap().is_empty());
        assert_eq!(std::fs::read(&provider_audit).unwrap(), b"lookup\n");
        assert!(!provider_marker.exists());
        std::fs::write(&provider_armed, "drain must not invoke provider").unwrap();
        let host_before = snapshot(&host_repo);
        let source_before = snapshot(&remote_repo);
        let mut progress = Vec::new();

        let item = crate::merge_driver::QueueItem {
            worktree: rows[0].worktree.clone(),
            branch: rows[0].branch.clone(),
            location: rows[0].location.clone(),
        };
        let outcome = crate::merge_driver::drive_queue(
            &config.merge_queue,
            &config,
            &host_repo,
            &svc.db.lock().unwrap(),
            vec![item],
            |step| progress.push(step.status.to_owned()),
        );
        assert_eq!(outcome.gate_error, ["feat/transport"]);
        assert!(outcome.landed.is_empty());
        assert!(outcome.ready.is_empty());
        assert!(outcome.deferred.is_empty());
        assert!(outcome.needs_human.is_empty());
        assert!(outcome.resyncs.is_empty());
        assert!(outcome.warnings.is_empty());
        assert_eq!(progress, ["folding", "gate_error"]);
        let after_rows = svc.db.lock().unwrap().list_merge_queue().unwrap();
        assert_eq!(after_rows.len(), 1);
        let held = &after_rows[0];
        assert_eq!(held.status, "gate_error");
        assert_eq!(held.worktree, rows[0].worktree);
        assert_eq!(held.branch, rows[0].branch);
        assert_eq!(held.target_branch, rows[0].target_branch);
        assert_eq!(held.location, rows[0].location);
        assert_eq!(held.queued_at, rows[0].queued_at);
        assert_eq!(held.agent_attempts, rows[0].agent_attempts);
        assert!(held.result_oid.is_none());
        assert!(held.conflict_paths.is_none());
        let detail = held.error_detail.as_deref().unwrap();
        if thegn_core::sandbox_backend::host_os() == thegn_core::sandbox_backend::HostOs::Windows {
            assert!(detail.contains("verified local gate state is unsupported on this platform"));
            assert!(!detail.contains("unsupported for remote/provider"));
        } else {
            assert!(
                detail.contains(
                    "canonical history is unsupported for remote/provider merge operations"
                )
            );
        }
        assert!(!provider_marker.exists());
        assert_eq!(std::fs::read(&provider_audit).unwrap(), b"lookup\n");
        assert_eq!(snapshot(&host_repo), host_before);
        assert_eq!(snapshot(&remote_repo), source_before);
        assert!(remote_db.list_merge_queue().unwrap().is_empty());

        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    });
}

#[tokio::test]
async fn sandbox_profile_set_refuses_an_unregistered_worktree_without_writing() {
    let (svc, _rx) = service(0);
    let result = svc
        .set_worktree_sandbox_profile(thegn_svc::control::SandboxProfileSetReq {
            worktree: "/nowhere/unregistered".into(),
            profile: Some("sealed".into()),
            clear: false,
        })
        .await;
    assert!(
        matches!(result, Err(ControlError::NotFound(_))),
        "{result:?}"
    );
    use thegn_core::store::WorkspaceStore;
    assert!(svc.db.lock().unwrap().worktrees().unwrap().is_empty());

    let read = svc
        .worktree_sandbox_profile(thegn_svc::control::SandboxProfileQuery {
            worktree: "/nowhere/unregistered".into(),
        })
        .await;
    assert!(matches!(read, Err(ControlError::NotFound(_))), "{read:?}");

    let invalid = svc
        .set_worktree_sandbox_profile(thegn_svc::control::SandboxProfileSetReq {
            worktree: "/nowhere/unregistered".into(),
            profile: Some("open".into()),
            clear: false,
        })
        .await;
    assert!(
        matches!(invalid, Err(ControlError::InvalidArgument(_))),
        "{invalid:?}"
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture runs git init in a private temp repository"
)]
async fn zone_assign_matches_tui_state_and_requires_widening_confirmation() {
    use thegn_core::store::ZoneStore;

    let (svc, _rx) = service(0);
    let repo = tempfile::tempdir().unwrap();
    let init = thegn_core::util::git_cmd(repo.path())
        .arg("init")
        .arg("--quiet")
        .status()
        .unwrap();
    assert!(init.success());
    let repo_path = repo.path().display().to_string();
    {
        let db = svc.db.lock().unwrap();
        db.create_zone("zone-a", 1).unwrap();
        db.create_zone("zone-b", 2).unwrap();
    }

    let choices = svc
        .zone_list(thegn_svc::control::ZoneListReq {
            repo: Some(repo_path.clone()),
        })
        .await
        .unwrap();
    assert_eq!(choices.zones, ["zone-a", "zone-b"]);
    assert_eq!(choices.current, None);

    let assigned = svc
        .zone_assign(thegn_svc::control::ZoneAssignReq {
            repo: repo_path.clone(),
            zone: Some("zone-a".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(assigned.zone.as_deref(), Some("zone-a"));
    let widening = svc
        .zone_assign(thegn_svc::control::ZoneAssignReq {
            repo: repo_path.clone(),
            zone: Some("zone-b".into()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(matches!(widening, ControlError::FailedPrecondition(_)));
    assert_eq!(
        svc.zone_list(thegn_svc::control::ZoneListReq {
            repo: Some(repo_path.clone()),
        })
        .await
        .unwrap()
        .current
        .as_deref(),
        Some("zone-a"),
        "a refused widening request leaves the shared membership unchanged"
    );

    let moved = svc
        .zone_assign(thegn_svc::control::ZoneAssignReq {
            repo: repo_path.clone(),
            zone: Some("zone-b".into()),
            confirm_widen: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(moved.zone.as_deref(), Some("zone-b"));
    assert_eq!(
        svc.zone_list(thegn_svc::control::ZoneListReq {
            repo: Some(repo_path.clone()),
        })
        .await
        .unwrap()
        .current
        .as_deref(),
        Some("zone-b"),
        "the control API and TUI read the same persisted membership"
    );

    let cleared = svc
        .zone_assign(thegn_svc::control::ZoneAssignReq {
            repo: repo_path.clone(),
            clear: true,
            confirm_widen: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(cleared.zone, None);
    assert_eq!(
        svc.zone_list(thegn_svc::control::ZoneListReq {
            repo: Some(repo_path),
        })
        .await
        .unwrap()
        .current,
        None
    );
}
