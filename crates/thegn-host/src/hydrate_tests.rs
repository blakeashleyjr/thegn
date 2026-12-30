use super::*;
use crate::hydrate_tuning::DEFAULT_MODEL_REFRESH_MS;
use crate::session::{GroupKind, Session, WorktreeGroup};
use std::fmt::Write as _;

#[test]
fn git_observed_branches_exclude_detached_and_unavailable_rows() {
    let observations = std::collections::HashMap::from([
        (
            "/wt/branch".to_string(),
            crate::worktree_snapshot::BranchObservation::Branch("feat/a".to_string()),
        ),
        (
            "/wt/detached".to_string(),
            crate::worktree_snapshot::BranchObservation::Detached,
        ),
        (
            "/wt/unavailable".to_string(),
            crate::worktree_snapshot::BranchObservation::Unavailable,
        ),
    ]);

    assert_eq!(
        super::git_observed_branches(&observations),
        std::collections::BTreeMap::from([("/wt/branch".to_string(), "feat/a".to_string())])
    );
}

#[test]
fn only_sizes_of_worktrees_on_another_host_are_marked_remote() {
    use thegn_core::remote::{GitLoc, SshTarget, WorktreeLocations};
    let ssh = SshTarget::plain("build-host-1".into(), 22, false);
    let far = GitLoc::remote_db_string_for(&ssh, "/home/u/thegn-worktrees/repo/far-1");
    let locations = WorktreeLocations::from_pairs([
        ("/wt/near", ""),
        ("/wt/far", far.as_str()),
        ("/wt/far-unsized", far.as_str()),
    ]);
    let sizes = std::collections::HashMap::from([
        ("/wt/near".to_string(), (5, 3)),
        ("/wt/far".to_string(), (40, 30)),
        ("/wt/unregistered".to_string(), (1, 1)),
    ]);
    assert_eq!(
        super::remote_sized_worktrees(&sizes, &locations),
        std::collections::BTreeSet::from(["/wt/far".to_string()])
    );
}

/// Real Git fixture at the size that exposed per-registry-row subprocesses.
/// Creating 2,000 linked worktrees is intentionally reserved for Mac perf runs.
#[test]
fn git_spawn_budget_at_two_thousand_worktrees() {
    if !cfg!(target_os = "macos")
        || std::env::var_os("THEGN_RUN_GIT_BUDGET_PERF").as_deref()
            != Some(std::ffi::OsStr::new("1"))
    {
        return;
    }
    std::thread::Builder::new()
        .name("git-budget".into())
        .spawn(|| {
            crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
            git_spawn_budget_probe();
        })
        .expect("spawn git budget probe")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

/// Serializes tests in this crate that read the process-wide spawn window.
static SPAWN_STATS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test measures a raw Command launch through git_cmd"
)]
fn raw_git_cmd_launch_is_counted_once_with_its_source_site() {
    std::thread::Builder::new()
        .name("rawgitprobe".into())
        .spawn(|| {
            crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
            let repo = tempfile::tempdir().expect("temporary raw Git repository");
            let _guard = SPAWN_STATS_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            drop(thegn_core::git_spawn_stats::take_window());
            let before = thegn_core::util::core_git_spawn_count();
            let output = thegn_core::util::git_cmd(repo.path())
                .arg("--version")
                .output()
                .expect("launch raw Git command");
            assert!(output.status.success());
            assert_eq!(thegn_core::util::core_git_spawn_count() - before, 1);
            let entries = thegn_core::git_spawn_stats::take_window();
            let matching: Vec<_> = entries
                .iter()
                .filter(|(site, thread, _, _)| {
                    site.starts_with("hydrate_tests.rs:") && thread == "rawgitprobe"
                })
                .collect();
            assert_eq!(
                matching.len(),
                1,
                "expected exactly one raw Git source site"
            );
            assert_eq!(matching[0].2, "?");
            assert_eq!(matching[0].3, 1);
        })
        .expect("spawn raw Git probe")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

#[expect(
    clippy::disallowed_methods,
    reason = "this Mac-only perf gate creates its real Git fixture"
)]
fn git_spawn_budget_probe() {
    use thegn_core::store::WorkspaceStore;

    fn init_repo(path: &std::path::Path) {
        std::fs::create_dir_all(path).expect("create fixture repository");
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "fixture@example.test"],
            &["config", "user.name", "fixture"],
            &["config", "commit.gpgsign", "false"],
            &["commit", "--allow-empty", "-q", "-m", "init"],
        ] {
            let status = thegn_core::util::git_cmd(path)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "core.hooksPath")
                .env("GIT_CONFIG_VALUE_0", "/dev/null")
                .status()
                .expect("run fixture git command");
            assert!(status.success(), "fixture git {args:?} failed");
        }
    }

    fn take_probe_stats() -> Vec<thegn_core::git_spawn_stats::SpawnEntry> {
        thegn_core::git_spawn_stats::take_window()
    }

    let temp = tempfile::tempdir().expect("temporary fixture directory");
    let repo = temp.path().join("busy-repo");
    let dormant = temp.path().join("dormant-repo");
    init_repo(&repo);
    init_repo(&dormant);

    let db = thegn_core::db::Db::open_memory().expect("temporary database");
    let cfg = thegn_core::config::Config::default();
    let repo_s = repo.to_string_lossy().into_owned();
    let dormant_s = dormant.to_string_lossy().into_owned();
    db.put_workspace(&repo_s, "busy-repo", "repo")
        .expect("register busy workspace");
    db.put_workspace(&dormant_s, "dormant-repo", "repo")
        .expect("register dormant workspace");
    let repo_slug = thegn_core::repo::repo_slug_with(&db, &repo);
    for index in 0..2_000 {
        let branch = format!("feature-{index}");
        let worktree = temp.path().join(&branch);
        let status = thegn_core::util::git_cmd(&repo)
            .args(["worktree", "add", "-q", "--detach"])
            .arg(&worktree)
            .arg("HEAD")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "core.hooksPath")
            .env("GIT_CONFIG_VALUE_0", "/dev/null")
            .status()
            .expect("create linked fixture worktree");
        assert!(status.success(), "could not create {branch}");
        db.put_worktree(
            &format!("{repo_slug}/{branch}"),
            &repo_s,
            &worktree.to_string_lossy(),
            &branch,
            None,
            None,
        )
        .expect("register fixture worktree");
    }
    assert_eq!(db.worktrees().expect("read fixture registry").len(), 2_000);

    drop(thegn_core::git_spawn_stats::take_window());
    let before_session_load = thegn_core::util::core_git_spawn_count();
    let session =
        Session::resurrect_with_cfg(&db, &repo_s, &cfg).expect("load session from registry");
    let session_load_spawns =
        thegn_core::util::core_git_spawn_count().saturating_sub(before_session_load);
    let session_load_stats = take_probe_stats();
    assert_eq!(session.worktrees.len(), 2_000);
    assert!(
        session_load_spawns <= 4,
        "busy session load used {session_load_spawns} git spawns; budget is four per repo; \
         stats: {}",
        thegn_core::git_spawn_stats::top_text(&session_load_stats, 16)
    );
    drop(thegn_core::git_spawn_stats::take_window());
    let before_dormant_load = thegn_core::util::core_git_spawn_count();
    let dormant_session = Session::resurrect_with_cfg(&db, &dormant_s, &cfg)
        .expect("load dormant session from registry");
    let dormant_load_spawns =
        thegn_core::util::core_git_spawn_count().saturating_sub(before_dormant_load);
    let dormant_load_stats = take_probe_stats();
    assert!(
        dormant_load_spawns <= 4,
        "dormant session load used {dormant_load_spawns} git spawns; budget is four per repo; \
         stats: {}",
        thegn_core::git_spawn_stats::top_text(&dormant_load_stats, 16)
    );
    drop(dormant_session);

    // Run the production model refresh twice with both workspaces registered.
    // This includes workspace discovery, glyph collection, and status scans.
    let _ = super::build_model(&session, &db, super::HydrateHints::default());
    drop(thegn_core::git_spawn_stats::take_window());
    let before_sidebar_refresh = thegn_core::util::core_git_spawn_count();
    let sidebar_model = super::build_model(&session, &db, super::HydrateHints::default());
    let sidebar_refresh_spawns =
        thegn_core::util::core_git_spawn_count().saturating_sub(before_sidebar_refresh);
    let sidebar_refresh_stats = take_probe_stats();
    assert!(sidebar_model.sidebar_rows.len() >= 2_000);
    assert!(
        sidebar_refresh_spawns <= 10,
        "second sidebar refresh used {sidebar_refresh_spawns} git spawns for 2,000 rows; stats: {}",
        thegn_core::git_spawn_stats::top_text(&sidebar_refresh_stats, 16)
    );

    let worktree = temp.path().join("busy-feature");
    let status = thegn_core::util::git_cmd(&repo)
        .args(["worktree", "add", "-q", "--detach"])
        .arg(&worktree)
        .arg("HEAD")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "core.hooksPath")
        .env("GIT_CONFIG_VALUE_0", "/dev/null")
        .status()
        .expect("create adopted worktree");
    assert!(status.success(), "could not create busy worktree");
    db.put_worktree(
        &format!("{repo_slug}/busy-feature"),
        &repo_s,
        &worktree.to_string_lossy(),
        "busy-feature",
        None,
        None,
    )
    .expect("register adopted worktree");

    drop(thegn_core::git_spawn_stats::take_window());
    let before_adoption = thegn_core::util::core_git_spawn_count();
    let adopted = Session::prepare_registered_adoption(&repo_s, &session.worktrees, &db, &cfg);
    let adoption_spawns = thegn_core::util::core_git_spawn_count().saturating_sub(before_adoption);
    let adoption_stats = take_probe_stats();
    assert_eq!(adopted.len(), 1);
    assert!(
        adoption_spawns <= 4,
        "adopting one group used {adoption_spawns} git spawns; stats: {}",
        thegn_core::git_spawn_stats::top_text(&adoption_stats, 16)
    );
}

#[test]
fn active_or_live_agent_worktrees_are_the_fresh_git_scope() {
    let live_agents = std::collections::HashSet::from(["/repo/agent".to_string()]);

    assert!(is_active_or_live_agent(
        "/repo/active",
        Some("/repo/active"),
        &live_agents
    ));
    assert!(is_active_or_live_agent(
        "/repo/agent",
        Some("/repo/active"),
        &live_agents
    ));
    assert!(!is_active_or_live_agent(
        "/repo/dormant",
        Some("/repo/active"),
        &live_agents
    ));
}

#[expect(
    clippy::disallowed_methods,
    reason = "test fixture: isolated git worktree mutation, never on the event loop"
)]
#[test]
fn dormant_missing_checkout_membership_is_cached_until_prune_probe_refresh() {
    use thegn_core::store::WorkspaceStore;

    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let linked = temp.path().join("linked");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |dir: &std::path::Path, args: &[&str]| {
        let output = thegn_core::util::git_cmd(dir).args(args).output().unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "user.email", "test@example.invalid"]);
    git(
        &repo,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "dormant",
            linked.to_str().unwrap(),
        ],
    );
    std::fs::remove_dir_all(&linked).unwrap();

    let db = thegn_core::db::Db::open_memory().unwrap();
    let repo_s = repo.to_string_lossy().into_owned();
    let linked_s = linked.to_string_lossy().into_owned();
    db.put_worktree("app/dormant", &repo_s, &linked_s, "dormant", None, None)
        .unwrap();
    let cfg = thegn_core::config::Config::default();

    // The first dormant refresh observes Git's stale registration and caches it.
    let (_initial_rows, _) = super::db_worktree_list_with_snapshot_scoped(
        &db,
        &cfg,
        None,
        &std::collections::HashSet::new(),
        false,
    );
    git(&repo, &["worktree", "prune"]);

    // A reconciliation refresh sees the external prune and retains the row as
    // an explicitly forgettable missing checkout.
    let (rows, observations) = super::db_worktree_list_with_snapshot_scoped(
        &db,
        &cfg,
        None,
        &std::collections::HashSet::new(),
        true,
    );
    assert!(
        rows.iter()
            .find(|row| row.path == linked_s)
            .unwrap()
            .folder_gone
    );

    let before = thegn_core::util::core_git_spawn_count();
    for _ in 0..3 {
        let (rows, _) = super::db_worktree_list_with_snapshot_scoped(
            &db,
            &cfg,
            None,
            &std::collections::HashSet::new(),
            false,
        );
        assert!(
            rows.iter()
                .find(|row| row.path == linked_s)
                .unwrap()
                .folder_gone
        );
    }
    assert_eq!(
        thegn_core::util::core_git_spawn_count() - before,
        0,
        "steady-state dormant refresh must preserve the cached missing-checkout status without Git"
    );

    let mut main_env_cfg = cfg.clone();
    main_env_cfg.sandbox.main_env = "main-host".into();
    let session = Session::default();
    let lifecycle = thegn_core::config::LifecycleConfig::default();
    let before_status = thegn_core::util::core_git_spawn_count();
    for _ in 0..3 {
        let _status = super::collect_sidebar_status(
            &session,
            &db,
            &main_env_cfg,
            &[],
            &[],
            &lifecycle,
            &observations,
        );
    }
    assert_eq!(
        thegn_core::util::core_git_spawn_count() - before_status,
        0,
        "main_env must not probe Git for a dormant row during sidebar status refresh"
    );

    db.del_worktree(&linked_s).unwrap();
    let (_empty_rows, _) = super::db_worktree_list_with_snapshot_scoped(
        &db,
        &cfg,
        None,
        &std::collections::HashSet::new(),
        false,
    );
    assert!(
        !super::stale_row_git_listing_cache()
            .lock()
            .unwrap()
            .contains_key(&(repo_s, linked_s))
    );
}

/// THE-3806: one hydration reads the activity snapshot once (after the FSM
/// poll) and hands the same entries to the lifecycle and attention consumers.
#[test]
fn hydration_reads_activity_snapshot_once() {
    let dir = tempfile::tempdir().unwrap();
    let _env = thegn_core::testenv::EnvGuard::set(&[("THEGN_DIR", dir.path().to_str().unwrap())]);
    let db = thegn_core::db::Db::open_memory().unwrap();
    db.put_worktree("app/home", "/tmp/repo", "/tmp/app", "main", None, None)
        .unwrap();
    let session = one_tab_session();
    let cfg = thegn_core::config::Config::default();
    let lifecycle = thegn_core::config::LifecycleConfig::default();
    assert!(lifecycle.enabled);

    let before = thegn_core::activity::snapshot_load_count();
    let _status = super::collect_sidebar_status(
        &session,
        &db,
        &cfg,
        &[],
        &[],
        &lifecycle,
        &std::collections::HashMap::new(),
    );
    assert_eq!(
        thegn_core::activity::snapshot_load_count() - before,
        0,
        "the poll returns the entries it saved; lifecycle and attention must share them, not re-read activity.json"
    );
}

#[test]
fn review_issue_identity_retains_host_and_marks_legacy_rows_ambiguous() {
    assert_eq!(
        parse_review_issue_id("pr:ghe@example-host|acme/widget#22"),
        Some(("ghe", Some("example-host"), "acme/widget", 22))
    );
    assert_eq!(
        parse_review_issue_id("pr:ghe:acme/widget#22"),
        Some(("ghe", None, "acme/widget", 22))
    );
}

#[test]
fn local_repo_presence_recognizes_nested_worktrees_and_plain_directories() {
    let ancestor_repo = tempfile::tempdir().unwrap();
    std::fs::create_dir(ancestor_repo.path().join(".git")).unwrap();
    let root = ancestor_repo.path().join("plain-root");
    std::fs::create_dir(&root).unwrap();
    let nested = root.join("pane");
    std::fs::create_dir(&nested).unwrap();
    assert!(!local_repo_presence_from(&nested, Some(&root)));

    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir(repo.path().join(".git")).unwrap();
    let repo_nested = repo.path().join("pane");
    std::fs::create_dir(&repo_nested).unwrap();
    assert!(local_repo_presence_from(&repo_nested, Some(repo.path())));

    let linked = tempfile::tempdir().unwrap();
    std::fs::write(linked.path().join(".git"), "gitdir: /some/worktree").unwrap();
    assert!(local_repo_presence_from(linked.path(), Some(linked.path())));
}

#[test]
fn local_repo_presence_cache_prunes_expired_working_directories_on_insert() {
    let now = Instant::now();
    let mut cache = std::collections::HashMap::from([
        (
            std::path::PathBuf::from("/tmp/expired"),
            (now - LOCAL_REPO_PRESENCE_CACHE_TTL, true),
        ),
        (std::path::PathBuf::from("/tmp/current"), (now, false)),
    ]);

    let inserted = std::path::PathBuf::from("/tmp/inserted");
    assert!(local_repo_presence_cached(
        &inserted,
        now,
        &mut cache,
        || true
    ));

    assert!(!cache.contains_key(std::path::Path::new("/tmp/expired")));
    assert_eq!(
        cache.get(std::path::Path::new("/tmp/current")),
        Some(&(now, false))
    );
    assert_eq!(cache.get(&inserted), Some(&(now, true)));
}

#[test]
fn hydration_reports_quarantine_reconcile_failure_and_keeps_uncontested_rows() {
    // Regression: hydration used to discard the reconcile error with `let _ =`.
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex};
    use thegn_core::store::WorkspaceStore;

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

    let temp = tempfile::tempdir().unwrap();
    let db_path = temp.path().join("state.db");
    let db = thegn_core::db::Db::open_at(&db_path).unwrap();
    db.put_worktree(
        "app/feat-a",
        "/repo/app",
        "/repo/.worktrees/feat-a",
        "feat/a",
        None,
        None,
    )
    .unwrap();
    db.put_worktree(
        "app/feat-a",
        "/repo/app",
        "/repo/.worktrees/feat-a-2",
        "feat-a",
        None,
        None,
    )
    .unwrap();
    db.put_worktree(
        "app/solo",
        "/repo/app",
        "/repo/.worktrees/solo",
        "solo",
        None,
        None,
    )
    .unwrap();
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_quarantine_stamp BEFORE UPDATE OF identity_state ON worktrees
             BEGIN SELECT RAISE(ABORT, 'quarantine stamp rejected'); END;",
        )
        .unwrap();
    let capture = Capture(Arc::new(Mutex::new(Vec::new())));
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .without_time()
        .with_ansi(false)
        .with_writer(capture.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        let (listed, _) =
            super::db_worktree_list_with_snapshot(&db, &thegn_core::config::Config::default());
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].path, "/repo/.worktrees/solo");
    });
    let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("WARN thegn::db:"), "log: {log}");
    assert!(
        log.contains("legacy tab quarantine reconcile failed"),
        "log: {log}"
    );
}

#[test]
fn config_source_path_is_none_until_set() {
    assert!(super::config_source_path().is_none());
}

/// The CLI loader and hydration must build the same clamped config from the
/// same file and `--set` layers. `CONFIG_SOURCE` is first-set-wins, so each
/// case runs in a re-executed child process with its own cell.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test-only: waits on a short-lived test child, never on the event loop"
)]
fn cli_and_hydration_load_the_same_clamped_config() {
    for case in ["bare", "preview", "set"] {
        let output =
            std::process::Command::new(std::env::current_exe().expect("test executable path"))
                .args([
                    "--exact",
                    "hydrate::tests::cli_and_hydration_load_the_same_clamped_config_child",
                    "--test-threads=1",
                    "--nocapture",
                ])
                .env("THEGN_CONFIG_LOADERS_CASE", case)
                .env("THEGN_CHANNEL", "stable")
                .env_remove("THEGN_PROFILE")
                .output()
                .expect("start config loader child");
        let stdout = String::from_utf8_lossy(&output.stdout);
        // "1 passed" also catches a renamed child that matches no test.
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "case {case} failed\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn cli_and_hydration_load_the_same_clamped_config_child() {
    use thegn_core::config::{Config, ProcessEnv};

    let Ok(case) = std::env::var("THEGN_CONFIG_LOADERS_CASE") else {
        return;
    };
    let (preview, overrides, kept) = match case.as_str() {
        "bare" => ("", vec![], false),
        "preview" => ("preview = true\n", vec![], true),
        "set" => ("", vec!["lead.preview=true".to_string()], true),
        other => panic!("unknown case {other}"),
    };
    let state = crate::testenv::IsolatedState::new();
    let path = state.root().join("loaders.toml");
    let body = format!(
        "[[agents]]\nname = \"loader-agent\"\ncommand = \"claude\"\n\
         [lead]\nagent = \"loader-agent\"\n{preview}"
    );
    std::fs::write(&path, body).expect("write config file");
    let channel = crate::channel_state::resolve_and_install();
    assert_eq!(channel, thegn_core::channel::Channel::Stable);

    let mut cli = Config::load_layered(&ProcessEnv, &overrides, Some(path.clone()));
    thegn_core::host_config::merge_db_hosts(&mut cli);
    crate::channel_state::clamp_and_record(&mut cli, channel);

    super::set_config_source(overrides, Some(path));
    let hydration = super::load_hydration_config();

    assert_eq!(cli.lead.is_some(), kept, "case {case}");
    // Proves the file was read: a failed load falls back to the defaults.
    assert!(cli.agents.iter().any(|agent| agent.name == "loader-agent"));
    assert_eq!(
        serde_json::to_value(&cli).expect("serialize CLI config"),
        serde_json::to_value(&hydration).expect("serialize hydration config")
    );
}

#[test]
fn diff_read_failure_marks_change_rows_unavailable() {
    let status = [thegn_svc::git::FileStatus {
        path: "src/a.rs".into(),
        staged: ' ',
        unstaged: 'M',
    }];
    let incoming = std::collections::HashSet::new();

    let unavailable = change_rows(&status, None, &incoming);
    assert_eq!(unavailable.len(), 1);
    assert_eq!(unavailable[0].count, thegn_svc::git::DiffCount::Unavailable);
    assert_eq!((unavailable[0].added, unavailable[0].deleted), (0, 0));

    let available = change_rows(
        &status,
        Some(&[thegn_svc::git::DiffEntry {
            path: "src/a.rs".into(),
            added: 3,
            deleted: 1,
            binary: false,
        }]),
        &incoming,
    );
    assert_eq!(available[0].count, thegn_svc::git::DiffCount::Exact(4));
}

#[test]
fn panel_diff_files_take_status_from_porcelain_not_the_path() {
    let entries = [
        thegn_svc::git::DiffEntry {
            path: "src/staged.rs".into(),
            added: 1,
            deleted: 0,
            binary: false,
        },
        thegn_svc::git::DiffEntry {
            path: "src/unstaged.rs".into(),
            added: 0,
            deleted: 1,
            binary: false,
        },
        thegn_svc::git::DiffEntry {
            path: "assets/image.png".into(),
            added: 0,
            deleted: 0,
            binary: true,
        },
        thegn_svc::git::DiffEntry {
            path: "src/unknown.rs".into(),
            added: 2,
            deleted: 0,
            binary: false,
        },
    ];
    let status = [
        thegn_svc::git::FileStatus {
            path: "src/staged.rs".into(),
            staged: 'A',
            unstaged: ' ',
        },
        thegn_svc::git::FileStatus {
            path: "src/unstaged.rs".into(),
            staged: ' ',
            unstaged: 'D',
        },
    ];

    let files = panel_diff_files(&entries, &status);
    assert_eq!(
        files.iter().map(|file| file.status).collect::<Vec<_>>(),
        vec!['A', 'D', 'B', 'M']
    );
}

#[test]
fn panel_diff_files_index_status_once_for_a_wide_diff() {
    // A wide change set (a mass rename or format) used to rescan the whole
    // porcelain list for every diff entry: entries × status row visits.
    const N: usize = 2_000;
    let entries: Vec<thegn_svc::git::DiffEntry> = (0..N)
        .map(|i| thegn_svc::git::DiffEntry {
            path: format!("src/file_{i:05}.rs"),
            added: 1,
            deleted: 0,
            binary: false,
        })
        .collect();
    // Reverse order so a linear search walks most of the list per entry, plus
    // a duplicate path whose FIRST row must keep winning.
    let mut status: Vec<thegn_svc::git::FileStatus> = (0..N)
        .rev()
        .map(|i| thegn_svc::git::FileStatus {
            path: format!("src/file_{i:05}.rs"),
            staged: if i % 2 == 0 { 'A' } else { ' ' },
            unstaged: if i % 2 == 0 { ' ' } else { 'M' },
        })
        .collect();
    status.push(thegn_svc::git::FileStatus {
        path: "src/file_00000.rs".into(),
        staged: 'D',
        unstaged: ' ',
    });

    super::PANEL_DIFF_STATUS_ROWS_VISITED.with(|visited| visited.set(0));
    let files = panel_diff_files(&entries, &status);
    let visited = super::PANEL_DIFF_STATUS_ROWS_VISITED.with(std::cell::Cell::get);

    assert_eq!(files.len(), N);
    assert_eq!(files[0].status, 'A', "first status row for a path wins");
    assert_eq!(files[1].status, 'M');
    assert_eq!(files[N - 1].status, 'M');
    assert_eq!(
        visited,
        status.len(),
        "each status row is visited once, not once per diff entry"
    );
}

#[test]
fn panel_diff_files_skips_status_index_for_empty_and_binary_diffs() {
    let status = [
        thegn_svc::git::FileStatus {
            path: "untracked_0.txt".into(),
            staged: '?',
            unstaged: '?',
        },
        thegn_svc::git::FileStatus {
            path: "untracked_1.txt".into(),
            staged: '?',
            unstaged: '?',
        },
    ];

    super::PANEL_DIFF_STATUS_ROWS_VISITED.with(|visited| visited.set(0));
    let empty = panel_diff_files(&[], &status);
    assert!(empty.is_empty());
    assert_eq!(
        super::PANEL_DIFF_STATUS_ROWS_VISITED.with(std::cell::Cell::get),
        0,
        "an empty diff must not index the status list"
    );

    let entries = [
        thegn_svc::git::DiffEntry {
            path: "assets/a.png".into(),
            added: 0,
            deleted: 0,
            binary: true,
        },
        thegn_svc::git::DiffEntry {
            path: "assets/b.png".into(),
            added: 0,
            deleted: 0,
            binary: true,
        },
    ];
    super::PANEL_DIFF_STATUS_ROWS_VISITED.with(|visited| visited.set(0));
    let files = panel_diff_files(&entries, &status);
    assert_eq!(
        files.iter().map(|file| file.status).collect::<Vec<_>>(),
        vec!['B', 'B']
    );
    assert_eq!(
        super::PANEL_DIFF_STATUS_ROWS_VISITED.with(std::cell::Cell::get),
        0,
        "a binary-only diff must not index the status list"
    );
}

#[test]
fn active_container_views_read_the_event_table_once() {
    let db = thegn_core::db::Db::open_memory().unwrap();
    for ts in 0..25 {
        db.insert_container_event("/wt/feat", 1_000 + ts / 2, "exec", Some("step"), None)
            .unwrap();
    }
    db.insert_container_event("/wt/other", 9_999, "die", None, Some(1))
        .unwrap();

    let mut reads = 0;
    let (events, timeline) = super::active_container_views(|limit| {
        reads += 1;
        db.container_events("/wt/feat", limit).unwrap()
    });

    assert_eq!(reads, 1, "one container_events query per model build");
    // Same rows the two separate queries used to return.
    assert_eq!(events, db.container_events("/wt/feat", 10).unwrap());
    assert_eq!(
        timeline,
        thegn_core::models::merge_timeline(&db.container_events("/wt/feat", 20).unwrap(), 20)
    );
}

#[test]
fn stash_error_still_caches_watched_status_and_diff_snapshot() {
    let cwd = tempfile::tempdir().unwrap();
    let key = (crate::diff_watch::WatchPrint::for_test(41, 9), 3);
    let stash_count = cache_panel_git_snapshot(
        cwd.path(),
        Some(key),
        false,
        true,
        crate::panel_git_cache::GitReads::default(),
        Err(anyhow::anyhow!("broken refs/stash")),
    );

    assert_eq!(
        stash_count, 0,
        "unknown stash count keeps the panel fallback"
    );
    let cached = crate::panel_git_cache::get(cwd.path(), key);
    assert_eq!(
        cached.map(|reads| reads.stash_count),
        Some(None),
        "status and diff snapshot is cached while stash count stays unknown"
    );
}

#[test]
fn failed_diff_and_stash_reads_are_marked_unknown() {
    let diff: anyhow::Result<Vec<thegn_svc::git::DiffEntry>> = Err(anyhow::anyhow!("diff failed"));
    let stash_count: anyhow::Result<usize> = Err(anyhow::anyhow!("stash count failed"));

    assert!(diff_read_unavailable(&diff));
    assert!(stash_read_unknown(&stash_count));
}

#[test]
fn reused_snapshot_without_stash_count_stays_unknown() {
    let result = reused_stash_count(None);

    assert!(result.is_err());
    assert_eq!(
        result.unwrap_err().to_string(),
        "stash count unavailable in reused panel snapshot"
    );
}

#[test]
fn dropped_panel_prefetch_completion_sends_failed_generation_and_rearms_latch() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let path = std::path::PathBuf::from("/repo/wt");
    let mut inflight = crate::handlers::prefetch_policy::PrefetchInflight::new();
    assert!(inflight.try_begin(&path));
    let generation = inflight.generation(&path).unwrap();
    let completion = PanelPrefetchCompletion {
        tx,
        path: path.clone(),
        generation,
        waker: None,
        sent: false,
    };
    drop(completion);

    let result = rx.try_recv().unwrap();
    assert_eq!(result.path, path);
    assert_eq!(result.generation, Some(generation));
    assert!(!result.successful);

    assert!(inflight.finish(&result.path, result.generation.unwrap()));
    assert!(
        inflight.try_begin(&result.path),
        "failed result re-arms latch"
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "test fixture mirrors the flat GlyphRow fields so call sites remain readable"
)]
fn glyph_row(
    dirty: bool,
    ahead: usize,
    behind: usize,
    branch: Option<&str>,
    repo_root: &str,
    add: u32,
    del: u32,
    branch_diff: Option<(u32, u32)>,
) -> GlyphRow {
    GlyphRow {
        dirty,
        ahead,
        behind,
        branch: branch.map(str::to_string),
        repo_root: repo_root.into(),
        add: thegn_svc::git::DiffCount::Exact(add),
        del: thegn_svc::git::DiffCount::Exact(del),
        branch_diff: branch_diff.map(|(added, deleted)| {
            (
                thegn_svc::git::DiffCount::Exact(added),
                thegn_svc::git::DiffCount::Exact(deleted),
            )
        }),
        submodule_dirty: false,
        meta: thegn_svc::git::BranchMeta::default(),
    }
}

#[test]
fn glyph_partition_keeps_suspended_cache_skips_uncached_and_scans_active() {
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    let now = Instant::now();
    let suspended = "/repo/suspended".to_string();
    let absent = "/repo/absent".to_string();
    let active = "/repo/active".to_string();
    let cached_row = glyph_row(true, 2, 1, Some("feature"), "/repo", 3, 1, Some((8, 2)));
    let mut cache = HashMap::new();
    cache.insert(suspended.clone(), (cached_row.clone(), now));
    cache.insert(
        active.clone(),
        (
            cached_row.clone(),
            now.checked_sub(Duration::from_secs(5)).unwrap(),
        ),
    );
    let mut may_scan = HashMap::new();
    may_scan.insert(suspended.clone(), false);
    may_scan.insert(absent.clone(), false);
    may_scan.insert(active.clone(), true);

    let (to_scan, reused, prior) = partition_glyph_paths(
        &[suspended.clone(), absent, active.clone()],
        &cache,
        &may_scan,
        GlyphPartitionConfig {
            active_path: Some(&active),
            busy_paths: &std::collections::HashSet::new(),
            active_print_unchanged: false,
            gate_remote_scans: true,
            now,
            ttls: &crate::hydrate_tuning::glyph_ttls_from(
                Some(60_000),
                Some(120_000),
                Duration::from_secs(1),
                Duration::from_secs(5),
            ),
            since_active: &HashMap::new(),
            fingerprint_changed: &std::collections::HashSet::new(),
            since_ref_move: None,
        },
    );
    assert_eq!(to_scan, vec![active.clone()], "active path live-scans");
    assert_eq!(reused, vec![(suspended, cached_row.clone())]);
    assert_eq!(prior.get(&active), Some(&cached_row));
}

#[test]
fn glyph_scan_scope_limits_each_tick_to_in_scope_worktrees() {
    use std::collections::{HashMap, HashSet};
    use std::time::{Duration, Instant};

    let candidates: Vec<String> = (0..12).map(|index| format!("/repo/wt-{index}")).collect();
    let in_scope: HashSet<String> = candidates.iter().take(3).cloned().collect();
    let paths = scoped_glyph_paths(&candidates, &in_scope);
    let (to_scan, _, _) = partition_glyph_paths(
        &paths,
        &HashMap::new(),
        &HashMap::new(),
        GlyphPartitionConfig {
            active_path: None,
            busy_paths: &in_scope,
            active_print_unchanged: false,
            gate_remote_scans: false,
            now: Instant::now(),
            ttls: &crate::hydrate_tuning::glyph_ttls_from(
                Some(60_000),
                Some(120_000),
                Duration::from_secs(1),
                Duration::from_secs(5),
            ),
            since_active: &HashMap::new(),
            fingerprint_changed: &HashSet::new(),
            since_ref_move: None,
        },
    );

    assert_eq!(paths.len(), 3);
    assert_eq!(
        to_scan, paths,
        "only the K in-scope uncached worktrees scan"
    );
}

#[test]
fn glyph_location_lookup_failure_falls_back_to_local_scan_policy() {
    let path = "/repo/local";
    let on_lookup_error = may_live_scan_for_location(path, Err("database unavailable"), false);
    let on_local_miss = may_live_scan_for_location(path, Ok::<Option<String>, String>(None), false);
    assert!(
        on_lookup_error,
        "a DB error must retain local live scanning"
    );
    assert_eq!(on_lookup_error, on_local_miss);
}

#[test]
fn pr_clean_decision_only_acts_on_definitive_states() {
    // Both policies enabled: cleaning is still gated on a DEFINITIVE state.
    let cfg = thegn_core::config::DiskConfig {
        auto_clean_on_merge: true,
        clean_on_pr_closed: true,
        ..Default::default()
    };
    assert_eq!(pr_clean_decision(Some("MERGED"), &cfg), (true, true));
    assert_eq!(pr_clean_decision(Some("CLOSED"), &cfg), (false, true));
    // A still-open PR must never clean.
    assert_eq!(pr_clean_decision(Some("OPEN"), &cfg), (false, false));
    // An unresolvable state (gh/network error → None) must never clean — the
    // regression: this used to be treated as "closed" and delete artifacts.
    assert_eq!(pr_clean_decision(None, &cfg), (false, false));
    assert_eq!(pr_clean_decision(Some("weird"), &cfg), (false, false));

    // Policies are honored when disabled.
    let off = thegn_core::config::DiskConfig {
        auto_clean_on_merge: false,
        clean_on_pr_closed: false,
        ..Default::default()
    };
    assert_eq!(pr_clean_decision(Some("MERGED"), &off), (true, false));
    assert_eq!(pr_clean_decision(Some("CLOSED"), &off), (false, false));
}

fn one_tab_session() -> Session {
    Session {
        id: "s1".into(),
        worktrees: vec![WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app")],
        active: 0,
    }
}

fn five_worktree_session(active: usize) -> Session {
    Session {
        id: "s1".into(),
        worktrees: (0..5)
            .map(|i| {
                WorktreeGroup::new(
                    format!("app/wt{i}"),
                    if i == 0 {
                        GroupKind::Home
                    } else {
                        GroupKind::Branch
                    },
                    format!("/tmp/app-wt{i}"),
                )
            })
            .collect(),
        active,
    }
}

#[test]
fn neighbor_paths_follow_sidebar_display_order_not_session_order() {
    // Sidebar shows the groups shuffled (pins/sort): 3, 1, 4, 0, 2.
    // Active = 4 sits between 1 (above) and 0 (below) IN DISPLAY ORDER —
    // its session-index neighbors (3, 0) would warm the wrong worktree.
    let session = five_worktree_session(4);
    let order = [3usize, 1, 4, 0, 2];
    let got = neighbor_worktree_paths(&session, &order);
    assert_eq!(
        got,
        vec![
            std::path::PathBuf::from("/tmp/app-wt1"),
            std::path::PathBuf::from("/tmp/app-wt0"),
        ]
    );
}

#[test]
fn neighbor_paths_wrap_at_the_ends() {
    // Active first in display order: "previous" wraps to the last row.
    let session = five_worktree_session(3);
    let order = [3usize, 1, 4, 0, 2];
    let got = neighbor_worktree_paths(&session, &order);
    assert_eq!(
        got,
        vec![
            std::path::PathBuf::from("/tmp/app-wt2"),
            std::path::PathBuf::from("/tmp/app-wt1"),
        ]
    );
}

#[test]
fn neighbor_paths_fall_back_to_session_order_when_active_hidden() {
    // Active group filtered out of the sidebar → session ±1 fallback.
    let session = five_worktree_session(2);
    let order = [3usize, 0];
    let got = neighbor_worktree_paths(&session, &order);
    assert_eq!(
        got,
        vec![
            std::path::PathBuf::from("/tmp/app-wt1"),
            std::path::PathBuf::from("/tmp/app-wt3"),
        ]
    );
}

#[test]
fn neighbor_paths_single_visible_worktree_warms_nothing() {
    let session = five_worktree_session(2);
    let got = neighbor_worktree_paths(&session, &[2usize]);
    assert!(got.is_empty());
}

#[test]
fn glyph_rescan_tiering() {
    let floor = Duration::from_millis(300);
    let ttls = crate::hydrate_tuning::glyph_ttls_from(
        Some(10_000),
        Some(120_000),
        floor,
        Duration::from_secs(5),
    );
    // The active worktree scans on a FLOOR, not an exemption: a row younger than
    // the floor is served from cache. This is what stops a watcher storm from
    // spending a git fan-out (including a three-dot diff) per debounce window.
    let active_window = crate::hydrate_tuning::glyph_window(
        true,
        false,
        std::path::Path::new("/worktrees/active"),
        &ttls,
    );
    assert!(!should_rescan_glyphs(
        Some(Duration::from_millis(50)),
        active_window
    ));
    // Past the floor it rescans — well inside the TTL a background row would use.
    assert!(should_rescan_glyphs(
        Some(Duration::from_millis(400)),
        active_window
    ));
    // No cached row: scan, active or not.
    assert!(should_rescan_glyphs(None, active_window));
    assert!(should_rescan_glyphs(
        None,
        crate::hydrate_tuning::glyph_window(
            false,
            false,
            std::path::Path::new("/worktrees/quiet"),
            &ttls,
        )
    ));
    // Floor of 0 (`THEGN_ACTIVE_GLYPH_FLOOR_MS=0`) restores the old
    // always-rescan behavior for the active row.
    assert!(should_rescan_glyphs(
        Some(Duration::from_millis(1)),
        crate::hydrate_tuning::glyph_window(
            true,
            false,
            std::path::Path::new("/worktrees/active"),
            &crate::hydrate_tuning::glyph_ttls_from(
                Some(10_000),
                Some(120_000),
                Duration::ZERO,
                Duration::from_secs(5),
            ),
        )
    ));
    let no_background_ttl = crate::hydrate_tuning::glyph_ttls_from(
        Some(0),
        Some(120_000),
        floor,
        Duration::from_secs(5),
    );
    assert!(should_rescan_glyphs(
        Some(Duration::from_millis(1)),
        crate::hydrate_tuning::glyph_window(
            false,
            false,
            std::path::Path::new("/worktrees/quiet"),
            &no_background_ttl,
        )
    ));
}

#[test]
fn patching_cached_glyph_counts_preserves_the_scan_age() {
    let path = format!("/test/patch-glyph-{}", std::process::id());
    let scanned_at = Instant::now() - Duration::from_secs(1);
    glyph_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            path.clone(),
            (
                crate::glyph_types::GlyphRow {
                    dirty: true,
                    ahead: 0,
                    behind: 0,
                    branch: Some("main".into()),
                    repo_root: "/repo".into(),
                    add: thegn_svc::git::DiffCount::Exact(3),
                    del: thegn_svc::git::DiffCount::Exact(2),
                    branch_diff: None,
                    submodule_dirty: false,
                    meta: thegn_svc::git::BranchMeta::default(),
                },
                scanned_at,
            ),
        );

    assert_eq!(
        patch_glyph_ahead_behind(&path, "main", 2, 7, Instant::now()),
        GlyphPatch::Patched
    );
    {
        let cache = glyph_cache().lock().unwrap_or_else(|e| e.into_inner());
        let (row, timestamp) = cache.get(&path).unwrap();
        assert_eq!((row.ahead, row.behind), (2, 7));
        assert!(row.dirty);
        assert_eq!(row.add, thegn_svc::git::DiffCount::Exact(3));
        assert_eq!(*timestamp, scanned_at);
        assert!(!should_rescan_glyphs(
            Some(Instant::now().saturating_duration_since(*timestamp)),
            Duration::from_secs(120),
        ));
    }
    assert_eq!(
        patch_glyph_ahead_behind("/test/missing-glyph-row", "main", 0, 1, Instant::now()),
        GlyphPatch::Missing
    );
    glyph_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&path);
}

#[test]
fn patching_a_newer_glyph_scan_evicts_without_changing_its_counts() {
    let path = format!("/test/newer-patch-glyph-{}", std::process::id());
    let read_at = Instant::now();
    let scanned_at = read_at.checked_add(Duration::from_millis(1)).unwrap();
    glyph_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            path.clone(),
            (
                crate::glyph_types::GlyphRow {
                    dirty: true,
                    ahead: 4,
                    behind: 6,
                    branch: Some("main".into()),
                    repo_root: "/repo".into(),
                    add: thegn_svc::git::DiffCount::Exact(3),
                    del: thegn_svc::git::DiffCount::Exact(2),
                    branch_diff: None,
                    submodule_dirty: false,
                    meta: thegn_svc::git::BranchMeta::default(),
                },
                scanned_at,
            ),
        );

    assert_eq!(
        patch_glyph_ahead_behind(&path, "main", 2, 7, read_at),
        GlyphPatch::Newer
    );
    {
        let cache = glyph_cache().lock().unwrap_or_else(|e| e.into_inner());
        let (row, timestamp) = cache.get(&path).unwrap();
        assert_eq!((row.ahead, row.behind), (4, 6));
        assert_eq!(*timestamp, scanned_at);
    }
    invalidate_glyphs(std::slice::from_ref(&path));
    assert!(
        !glyph_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&path)
    );
}

#[test]
fn patching_a_different_branch_is_rejected_without_changing_counts() {
    let path = format!("/test/branch-patch-glyph-{}", std::process::id());
    let scanned_at = Instant::now();
    glyph_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            path.clone(),
            (
                crate::glyph_types::GlyphRow {
                    dirty: true,
                    ahead: 4,
                    behind: 6,
                    branch: Some("old-branch".into()),
                    repo_root: "/repo".into(),
                    add: thegn_svc::git::DiffCount::Exact(3),
                    del: thegn_svc::git::DiffCount::Exact(2),
                    branch_diff: None,
                    submodule_dirty: false,
                    meta: thegn_svc::git::BranchMeta::default(),
                },
                scanned_at,
            ),
        );

    assert_eq!(
        patch_glyph_ahead_behind(&path, "new-branch", 2, 7, Instant::now()),
        GlyphPatch::Missing
    );
    {
        let cache = glyph_cache().lock().unwrap_or_else(|e| e.into_inner());
        let (row, timestamp) = cache.get(&path).unwrap();
        assert_eq!((row.ahead, row.behind), (4, 6));
        assert_eq!(*timestamp, scanned_at);
    }
    invalidate_glyphs(std::slice::from_ref(&path));
    assert!(
        !glyph_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&path)
    );
}

#[test]
fn glyph_keep_set_unions_registry_and_repo_roots() {
    // Repo roots ride along with registered worktrees — a dormant workspace's
    // home row is keyed by its repo root, which has no registry row, and must
    // survive the cache retain across a workspace switch.
    let (set, keep_ok) = glyph_keep_set(
        Some(vec!["/wt/a".into(), String::new(), "/wt/b".into()]),
        Some(vec!["/repo/app".into(), String::new()]),
    );
    assert!(keep_ok);
    assert_eq!(set, vec!["/wt/a", "/wt/b", "/repo/app"]);
}

#[test]
fn glyph_keep_set_distrusts_failed_db_reads() {
    // A transient DB error must not read as "no worktrees" — evicting on it
    // would blank every dormant workspace's glyphs until restart. Either read
    // failing makes the set untrustworthy for eviction; whatever WAS read is
    // still returned (seeding from a partial set only ever adds).
    let (set, keep_ok) = glyph_keep_set(None, Some(vec!["/repo/app".into()]));
    assert!(!keep_ok);
    assert_eq!(set, vec!["/repo/app"]);

    let (set, keep_ok) = glyph_keep_set(Some(vec!["/wt/a".into()]), None);
    assert!(!keep_ok);
    assert_eq!(set, vec!["/wt/a"]);

    let (set, keep_ok) = glyph_keep_set(None, None);
    assert!(!keep_ok);
    assert!(set.is_empty());
}

#[test]
fn glyph_scan_clean_read_updates() {
    // A fully successful read produces the scanned values and is `clean` so
    // the caller updates the cache.
    let (row, clean) = merge_glyph_scan(
        None,
        Ok(true),
        Ok(Some((4, 1))),
        Ok(Some("feat".into())),
        "/repo".into(),
        Ok((
            thegn_svc::git::DiffCount::Exact(42),
            thegn_svc::git::DiffCount::Exact(7),
        )),
        Ok(Some((
            thegn_svc::git::DiffCount::Exact(310),
            thegn_svc::git::DiffCount::Exact(84),
        ))),
        Ok(false),
        Ok(thegn_svc::git::BranchMeta::default()),
    );
    assert_eq!(
        row,
        glyph_row(true, 4, 1, Some("feat"), "/repo", 42, 7, Some((310, 84)))
    );
    assert!(clean);
}

#[test]
fn glyph_scan_no_upstream_is_zero_not_error() {
    // `Ok(None)` from ahead_behind is the genuine "no upstream" state: zero
    // arrows, and still a clean read. `Ok(None)` from branch_diff is the genuine
    // "no base" state.
    let prior = glyph_row(true, 4, 1, Some("feat"), "/repo", 1, 1, Some((2, 2)));
    let (row, clean) = merge_glyph_scan(
        Some(&prior),
        Ok(false),
        Ok(None),
        Ok(Some("feat".into())),
        "/repo".into(),
        Ok((
            thegn_svc::git::DiffCount::Exact(0),
            thegn_svc::git::DiffCount::Exact(0),
        )),
        Ok(None),
        Ok(false),
        Ok(thegn_svc::git::BranchMeta::default()),
    );
    assert_eq!(
        row,
        glyph_row(false, 0, 0, Some("feat"), "/repo", 0, 0, None)
    );
    assert!(clean);
}

#[test]
fn glyph_scan_transient_error_reuses_prior() {
    // A transient gix error on every read must reuse the prior row, not
    // collapse to zero/clean, and the row is NOT clean (cache untouched).
    let prior = glyph_row(true, 4, 1, Some("feat"), "/repo", 42, 7, Some((310, 84)));
    let (row, clean) = merge_glyph_scan(
        Some(&prior),
        Err(()),
        Err(()),
        Err(()),
        "/repo".into(),
        Err(()),
        Err(()),
        Err(()),
        Err(()),
    );
    assert_eq!(row, prior);
    assert!(!clean);
}

#[test]
fn glyph_scan_partial_error_keeps_only_failed_field() {
    // ahead_behind errors (reuse prior counts) while dirty succeeds (fresh).
    let prior = glyph_row(true, 4, 1, Some("feat"), "/repo", 42, 7, Some((310, 84)));
    let (row, clean) = merge_glyph_scan(
        Some(&prior),
        Ok(false),
        Err(()),
        Ok(Some("feat".into())),
        "/repo".into(),
        Ok((
            thegn_svc::git::DiffCount::Exact(5),
            thegn_svc::git::DiffCount::Exact(2),
        )),
        Err(()),
        Err(()),
        Err(()),
    );
    assert_eq!(
        row,
        glyph_row(false, 4, 1, Some("feat"), "/repo", 5, 2, Some((310, 84)))
    );
    assert!(!clean);
}

#[test]
fn merge_glyph_scan_meta_error_reuses_prior_and_stays_clean() {
    let mut prior = glyph_row(true, 4, 1, Some("feat"), "/repo", 42, 7, Some((310, 84)));
    prior.meta.ahead_base = Some(3);
    let (row, clean) = merge_glyph_scan(
        Some(&prior),
        Ok(true),
        Ok(Some((4, 1))),
        Ok(Some("feat".into())),
        "/repo".into(),
        Ok((
            thegn_svc::git::DiffCount::Exact(42),
            thegn_svc::git::DiffCount::Exact(7),
        )),
        Ok(Some((
            thegn_svc::git::DiffCount::Exact(310),
            thegn_svc::git::DiffCount::Exact(84),
        ))),
        Ok(false),
        Err(()),
    );
    assert_eq!(row.meta, prior.meta);
    assert!(clean);
}

#[test]
fn reused_glyph_row_carries_meta_into_status() {
    let mut prior = glyph_row(true, 4, 1, Some("feat"), "/repo", 42, 7, Some((310, 84)));
    prior.meta = thegn_svc::git::BranchMeta {
        ahead_base: Some(3),
        behind_base: Some(1),
        dirty_files: Some(2),
        last_commit_unix: Some(42),
        last_subject: Some("subject".into()),
        last_author: None,
        stash: None,
    };
    let (row, _clean) = merge_glyph_scan(
        Some(&prior),
        Err(()),
        Err(()),
        Err(()),
        "/repo".into(),
        Err(()),
        Err(()),
        Err(()),
        Err(()),
    );
    assert_eq!(row.meta, prior.meta);
}

#[test]
fn glyph_scan_error_without_prior_marks_counts_unavailable() {
    // First-ever scan that errors has no prior to reuse, so its unknown counts
    // stay explicit and the row is not cached.
    let (row, clean) = merge_glyph_scan(
        None,
        Err(()),
        Err(()),
        Err(()),
        "/repo".into(),
        Err(()),
        Err(()),
        Err(()),
        Err(()),
    );
    assert_eq!(row.add, thegn_svc::git::DiffCount::Unavailable);
    assert_eq!(row.del, thegn_svc::git::DiffCount::Unavailable);
    assert_eq!(
        row.branch_diff,
        Some((
            thegn_svc::git::DiffCount::Unavailable,
            thegn_svc::git::DiffCount::Unavailable
        ))
    );
    assert!(!clean);
}

#[test]
fn initial_model_is_cheap_and_marks_hydration_pending() {
    let session = one_tab_session();
    let model = build_initial_model(&session, None);
    assert_eq!(model.worktree, "app/home");
    assert_eq!(model.tabs, vec!["1".to_string()]);
    assert_eq!(model.active_tab, 0);
    // The cheap initial model carries no derived rows yet (the event loop
    // builds them once view state is loaded).
    assert!(model.sidebar_rows.is_empty());
    assert!(model.panel.branch == "app/home");
    assert!(model.status.contains("Starting thegn"));
}

/// Workspace tuple: (slug, display, kind, repo_path).
fn ws(slug: &str, path: &str) -> (String, String, String, String) {
    (
        slug.to_string(),
        slug.to_uppercase(),
        "repo".to_string(),
        path.to_string(),
    )
}

#[test]
fn merge_keeps_db_order_and_appends_unknown_live_at_end() {
    let merged = merge_workspace_lists(
        vec![ws("alpha", "/r/alpha"), ws("beta", "/r/beta")],
        vec![ws("beta", ""), ws("gamma", "")],
    );
    let slugs: Vec<_> = merged.iter().map(|(s, _, _, _)| s.as_str()).collect();
    assert_eq!(slugs, vec!["alpha", "beta", "gamma"]);
    assert_eq!(merged[1].3, "/r/beta", "DB entry wins over live fallback");
}

#[test]
fn merge_drops_stale_live_fallback_entries() {
    // "old" is a live fallback (empty path) from a workspace we already
    // switched away from: it must not survive a refresh that no longer
    // lists it as live.
    let merged = merge_workspace_lists(
        vec![ws("alpha", "/r/alpha"), ws("old", "")],
        vec![ws("alpha", "")],
    );
    let slugs: Vec<_> = merged.iter().map(|(s, _, _, _)| s.as_str()).collect();
    assert_eq!(slugs, vec!["alpha"]);
}

#[test]
fn merge_is_idempotent_and_never_duplicates_by_slug() {
    let db_backed = vec![ws("alpha", "/r/alpha")];
    let live = vec![ws("alpha", ""), ws("new", "")];
    let once = merge_workspace_lists(db_backed, live.clone());
    let twice = merge_workspace_lists(once.clone(), live);
    assert_eq!(once, twice);
    assert_eq!(twice.len(), 2);
}

#[test]
fn workspace_list_with_db_lists_current_workspace_once() {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let p = std::env::temp_dir().join(format!(
        "tg-hydrate-test-{}-{}/db.sqlite",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(p.parent().unwrap()); // best-effort: test cleanup: scratch removal must never fail the test
    let db = thegn_core::db::Db::open_at(&p).unwrap();

    // A mixed-case repo registered in the DB, with its live home group
    // named by the canonical slug (as the host now creates it).
    db.put_workspace("/tmp/SCHOOL", "SCHOOL", "repo").unwrap();
    let slug = thegn_core::repo::repo_slug_with(&db, std::path::Path::new("/tmp/SCHOOL"));
    let session = Session {
        id: "/tmp/SCHOOL".into(),
        worktrees: vec![WorktreeGroup::new(
            thegn_core::repo::home_tab(&slug),
            GroupKind::Home,
            "/tmp/SCHOOL",
        )],
        active: 0,
    };

    let list = workspace_list(&session, Some(&db));
    assert_eq!(list.len(), 1, "live + DB entries collapse to one: {list:?}");
    assert_eq!(list[0].0, "school");
    assert_eq!(
        list[0].3, "/tmp/SCHOOL",
        "the DB-backed entry (with path) wins"
    );
}

#[test]
fn workspace_list_keeps_live_fallback_for_non_path_sessions() {
    let session = Session {
        id: "s1".into(),
        worktrees: vec![WorktreeGroup::new("app/home", GroupKind::Home, "/r/app")],
        active: 0,
    };

    let rows = workspace_list(&session, None);

    assert!(rows.iter().any(|row| row.0 == "app"));
}

#[test]
fn workspace_list_uses_home_prefix_when_db_slug_is_unavailable() {
    let session = Session {
        id: "/r/app".into(),
        worktrees: vec![WorktreeGroup::new("app-2/home", GroupKind::Home, "/r/app")],
        active: 0,
    };

    let rows = workspace_list(&session, None);

    assert!(rows.iter().any(|row| row.0 == "app-2"));
    assert!(
        rows.iter()
            .find(|row| row.0 == "app-2")
            .unwrap()
            .3
            .is_empty(),
        "without an identity store, the known tab prefix is presentation only"
    );
}

#[test]
fn workspace_list_does_not_fabricate_slug_when_db_lookup_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("slugs.sqlite");
    let db = thegn_core::db::Db::open_at(&path).unwrap();
    db.put_workspace("/r/app", "app", "repo").unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("DROP TABLE repo_slugs")
        .unwrap();
    let session = Session {
        id: "/r/app".into(),
        worktrees: vec![WorktreeGroup::new("app-2/home", GroupKind::Home, "/r/app")],
        active: 0,
    };

    let rows = workspace_list(&session, Some(&db));

    assert_eq!(rows.len(), 1, "only the known live tab remains: {rows:?}");
    assert_eq!(
        rows[0].0, "app-2",
        "do not invent the ambiguous basename slug"
    );
    assert!(
        rows[0].3.is_empty(),
        "an unresolved DB identity must not authorize operations on the repo path"
    );
}

#[test]
fn workspace_list_is_stable_across_active_workspaces_with_foreign_groups() {
    let db = thegn_core::db::Db::open_memory().unwrap();
    db.put_workspace("/r/app", "app", "repo").unwrap();
    db.put_workspace("/r/beta", "beta", "repo").unwrap();
    let app = Session {
        id: "/r/app".into(),
        worktrees: vec![
            WorktreeGroup::new("app/home", GroupKind::Home, "/r/app"),
            WorktreeGroup::new("ghost/feat", GroupKind::Branch, "/wt/ghost"),
        ],
        active: 0,
    };
    let beta = Session {
        id: "/r/beta".into(),
        worktrees: vec![WorktreeGroup::new("beta/home", GroupKind::Home, "/r/beta")],
        active: 0,
    };

    let app_slugs: Vec<_> = workspace_list(&app, Some(&db))
        .into_iter()
        .map(|row| row.0)
        .collect();
    let beta_slugs: Vec<_> = workspace_list(&beta, Some(&db))
        .into_iter()
        .map(|row| row.0)
        .collect();
    assert_eq!(app_slugs, beta_slugs);
    assert!(!app_slugs.iter().any(|slug| slug == "ghost"));
}

#[test]
fn ticker_pr_cadence_is_a_multiple_of_the_model_cadence() {
    // The ticker emits `RefreshKind::Pr` only from inside the `model_every`
    // block, so PR auto-refresh silently stops unless model_every divides
    // pr_every. Lock that for the shipped defaults.
    let base_ms = 500u64;
    assert_eq!(
        DEFAULT_MODEL_REFRESH_MS % base_ms,
        0,
        "must align to base tick"
    );
    let model_every = (DEFAULT_MODEL_REFRESH_MS / base_ms).max(1);
    let pr_every = PR_REFRESH_INTERVAL.as_millis() as u64 / base_ms;
    assert_eq!(
        pr_every % model_every,
        0,
        "pr_every={pr_every} not a multiple of model_every={model_every}"
    );
}

#[test]
fn load_or_seed_session_registers_bootstrap_workspace() {
    // The bootstrap workspace must land in the `workspaces` table: without
    // a row it exists only as a live fallback in `workspace_list` and
    // vanishes from the sidebar after the first switch away.
    let state_home =
        std::env::temp_dir().join(format!("tg-hydrate-bootstrap-{}-state", std::process::id()));
    let ws_dir =
        std::env::temp_dir().join(format!("tg-hydrate-bootstrap-{}-ws", std::process::id()));
    let _ = std::fs::remove_dir_all(&state_home); // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&ws_dir); // best-effort: test cleanup: scratch removal must never fail the test
    std::fs::create_dir_all(state_home.join("thegn")).unwrap();
    std::fs::create_dir_all(&ws_dir).unwrap();
    let ws_str = ws_dir.to_string_lossy().into_owned();

    // Pin THEGN_SESSION so resolution is deterministic even when the
    // test itself runs inside a live thegn.
    let _env = crate::testenv::EnvVarGuard::set(&[
        ("XDG_STATE_HOME", state_home.to_str().unwrap()),
        ("THEGN_SESSION", &ws_str),
    ]);
    let (session, seeded) = load_or_seed_session(&ws_dir, &Default::default());

    assert!(seeded);
    assert_eq!(session.id, ws_str);
    // The bootstrap row is written by the background DB writer now; wait for it.
    assert!(crate::db_task::flush(std::time::Duration::from_secs(10)));
    let db = thegn_core::db::Db::open_at(&state_home.join("thegn/thegn.db")).unwrap();
    let rows = db.workspaces().unwrap();
    let row = rows
        .iter()
        .find(|w| w.repo_path == ws_str)
        .expect("bootstrap workspace registered in the workspaces table");
    assert_eq!(row.kind, "dir", "a plain dir bootstraps as a dir workspace");

    drop(_env);
    let _ = std::fs::remove_dir_all(&state_home); // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&ws_dir); // best-effort: test cleanup: scratch removal must never fail the test
}

#[test]
fn load_or_seed_session_opens_instance_owned_state_dir_not_xdg() {
    // THE-4034: with XDG at the stable root and THEGN_STATE_DIR at the dev root,
    // startup must open (and migrate) only the dev DB.
    let root = tempfile::tempdir().unwrap();
    let stable = root.path().join("stable-state");
    let dev = root.path().join("dev-state");
    let ws_dir = root.path().join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let ws_str = ws_dir.to_string_lossy().into_owned();
    let _env = crate::testenv::EnvVarGuard::set(&[
        ("XDG_STATE_HOME", stable.to_str().unwrap()),
        (thegn_core::util::THEGN_STATE_DIR_ENV, dev.to_str().unwrap()),
        ("THEGN_SESSION", &ws_str),
    ]);
    let (_session, seeded) = load_or_seed_session(&ws_dir, &Default::default());

    assert!(seeded);
    assert!(crate::db_task::flush(std::time::Duration::from_secs(10)));
    assert!(dev.join("thegn/thegn.db").exists());
    assert!(
        !stable.join("thegn").exists(),
        "startup must not open the shell-selected XDG state root"
    );
}

#[test]
fn switched_profile_uses_its_own_active_workspace_after_source_selector_scrub() {
    use thegn_core::store::WorkspaceStore;

    let state_home = tempfile::tempdir().unwrap();
    let source_workspace = tempfile::tempdir().unwrap();
    let target_workspace = tempfile::tempdir().unwrap();
    let source_path = source_workspace.path().to_string_lossy().into_owned();
    let target_path = target_workspace.path().to_string_lossy().into_owned();
    let target_state = state_home.path().to_str().unwrap();

    // The profile-switch child uses this exact scrubber before it starts. A
    // source session selector must be treated like the other source-profile
    // selectors so target startup can consult its own DB pointer.
    let clear = thegn_core::profile::switch_env_vars_to_clear(["THEGN_SESSION".to_string()]);
    assert!(clear.iter().any(|name| name == "THEGN_SESSION"));
    let mut child = std::process::Command::new("thegn");
    child.env("THEGN_SESSION", &source_path);
    for name in clear {
        child.env_remove(name);
    }
    assert!(
        child.get_envs().any(|(name, value)| {
            name == std::ffi::OsStr::new("THEGN_SESSION") && value.is_none()
        })
    );

    std::fs::create_dir_all(state_home.path().join("thegn")).unwrap();
    let target_db = thegn_core::db::Db::open_at(&state_home.path().join("thegn/thegn.db")).unwrap();
    target_db.set_active_workspace(&target_path).unwrap();
    drop(target_db);

    // Model the child environment after run.rs removes the listed selector.
    let _env = crate::testenv::EnvVarGuard::set_and_unset(
        &[("XDG_STATE_HOME", target_state)],
        &["THEGN_SESSION"],
    );
    let (session, _seeded) = load_or_seed_session(source_workspace.path(), &Default::default());

    assert_eq!(session.id, target_path);
    assert!(crate::db_task::flush(std::time::Duration::from_secs(10)));
}

#[test]
fn load_or_seed_session_does_not_block_on_startup_cache_writes() {
    use std::time::{Duration, Instant};
    use thegn_core::store::WorkspaceStore;

    let state_home = tempfile::tempdir().unwrap();
    let ws_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(state_home.path().join("thegn")).unwrap();
    let ws_str = ws_dir.path().to_string_lossy().into_owned();
    let state_str = state_home.path().to_str().unwrap();
    let _env = crate::testenv::EnvVarGuard::set(&[
        ("XDG_STATE_HOME", state_str),
        ("THEGN_SESSION", &ws_str),
    ]);
    let db_path = state_home.path().join("thegn/thegn.db");

    // Give resurrection a real layout so this test exercises only the three
    // startup cache writes, not the separate empty-session seed persist.
    {
        let db = thegn_core::db::Db::open_at(&db_path).unwrap();
        let session = Session {
            id: ws_str.clone(),
            worktrees: vec![WorktreeGroup::new(
                thegn_core::repo::home_tab("workspace"),
                GroupKind::Home,
                ws_str.clone(),
            )],
            active: 0,
        };
        session.persist(&db, &ws_str, 1).unwrap();
    }

    let lock = rusqlite::Connection::open(&db_path).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let started = Instant::now();
    let (session, seeded) = load_or_seed_session(ws_dir.path(), &Default::default());
    assert!(!seeded);
    assert_eq!(session.id, ws_str);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "startup cache writes must not wait for the held DB write lock"
    );

    lock.execute_batch("ROLLBACK").unwrap();
    drop(lock);
    let (barrier_tx, barrier_rx) = std::sync::mpsc::channel();
    crate::db_task::persist_critical(move |_| {
        if barrier_tx.send(()).is_err() {
            tracing::debug!("startup DB writer barrier receiver closed");
        }
    });
    barrier_rx.recv_timeout(Duration::from_secs(10)).unwrap();

    let db = thegn_core::db::Db::open_at(&db_path).unwrap();
    assert!(
        db.workspaces()
            .unwrap()
            .iter()
            .any(|w| w.repo_path == ws_str)
    );
    assert!(db.known_repos().unwrap().contains(&ws_str));
    assert_eq!(
        db.active_workspace().unwrap().as_deref(),
        Some(ws_str.as_str())
    );
}

#[test]
fn load_or_seed_session_does_not_resurrect_tombstoned_workspace() {
    // Regression: removing a workspace keeps its home checkout on disk (git
    // is truth), so a cold start that resolves to that directory must NOT
    // re-register it — the removal tombstone makes "remove workspace" stick.
    let state_home =
        std::env::temp_dir().join(format!("tg-hydrate-tombstone-{}-state", std::process::id()));
    let ws_dir =
        std::env::temp_dir().join(format!("tg-hydrate-tombstone-{}-ws", std::process::id()));
    let _ = std::fs::remove_dir_all(&state_home); // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&ws_dir); // best-effort: test cleanup: scratch removal must never fail the test
    std::fs::create_dir_all(state_home.join("thegn")).unwrap();
    std::fs::create_dir_all(&ws_dir).unwrap();
    let ws_str = ws_dir.to_string_lossy().into_owned();

    // Pre-tombstone the directory in the very DB load_or_seed_session opens
    // (selected by XDG_STATE_HOME), simulating a prior "remove workspace".
    {
        let db = thegn_core::db::Db::open_at(&state_home.join("thegn/thegn.db")).unwrap();
        db.tombstone_workspace(&ws_str).unwrap();
    }

    // Pin THEGN_SESSION to the tombstoned dir so resolution is deterministic
    // (and exercises the guard) regardless of the test runner's cwd.
    let _env = crate::testenv::EnvVarGuard::set(&[
        ("XDG_STATE_HOME", state_home.to_str().unwrap()),
        ("THEGN_SESSION", &ws_str),
    ]);
    let (session, _seeded) = load_or_seed_session(&ws_dir, &Default::default());
    // It still runs transiently in the directory (a live fallback)…
    assert_eq!(session.id, ws_str);

    let db = thegn_core::db::Db::open_at(&state_home.join("thegn/thegn.db")).unwrap();
    // …but must not be re-registered in the sidebar or re-pinned active.
    assert!(
        !db.workspaces()
            .unwrap()
            .iter()
            .any(|w| w.repo_path == ws_str),
        "tombstoned workspace must not be re-registered"
    );
    assert_eq!(
        db.active_workspace().unwrap(),
        None,
        "tombstoned workspace must not re-pin itself active"
    );

    drop(_env);
    let _ = std::fs::remove_dir_all(&state_home); // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&ws_dir); // best-effort: test cleanup: scratch removal must never fail the test
}

#[test]
fn bootstrap_workspace_survives_switch_in_workspace_list() {
    // End-to-end regression for the disappearing-original-workspace bug:
    // bootstrap, switch to a second workspace, and the original must still
    // be listed (DB-backed, non-empty path) — not dropped as a stale live
    // fallback by merge_workspace_lists.
    let state_home =
        std::env::temp_dir().join(format!("tg-hydrate-survive-{}-state", std::process::id()));
    let ws_a = std::env::temp_dir().join(format!("tg-hydrate-survive-{}-a", std::process::id()));
    let ws_b = std::env::temp_dir().join(format!("tg-hydrate-survive-{}-b", std::process::id()));
    for d in [&state_home, &ws_a, &ws_b] {
        let _ = std::fs::remove_dir_all(d); // best-effort: test cleanup: scratch removal must never fail the test
    }
    std::fs::create_dir_all(state_home.join("thegn")).unwrap();
    std::fs::create_dir_all(&ws_a).unwrap();
    std::fs::create_dir_all(&ws_b).unwrap();
    let a_str = ws_a.to_string_lossy().into_owned();
    let b_str = ws_b.to_string_lossy().into_owned();

    let _env = crate::testenv::EnvVarGuard::set(&[
        ("XDG_STATE_HOME", state_home.to_str().unwrap()),
        ("THEGN_SESSION", &a_str),
    ]);
    let (mut session, _) = load_or_seed_session(&ws_a, &Default::default());
    let db = thegn_core::db::Db::open_at(&state_home.join("thegn/thegn.db")).unwrap();
    session.switch_to_workspace(&b_str, &db).unwrap();

    let list = workspace_list(&session, Some(&db));
    let a_slug = thegn_core::repo::repo_slug_with(&db, &ws_a);
    let entry = list
        .iter()
        .find(|(slug, _, _, _)| *slug == a_slug)
        .expect("original workspace still listed after switching away");
    assert_eq!(
        entry.3, a_str,
        "original workspace is DB-backed (non-empty path), not a live fallback"
    );

    drop(_env);
    for d in [&state_home, &ws_a, &ws_b] {
        let _ = std::fs::remove_dir_all(d); // best-effort: test cleanup: scratch removal must never fail the test
    }
}

// --- audit fixes -------------------------------------------------------

#[test]
fn glyph_persist_entry_serializes_only_the_row() {
    // The DB write moved out of the glyph_cache mutex; this helper is what the
    // loop-off write path serializes. It must round-trip the row verbatim.
    let row = glyph_row(true, 3, 1, Some("feature"), "/repo", 12, 3, Some((99, 4)));
    let (path, json) = glyph_persist_entry("/repo/wt", &row);
    assert_eq!(path, "/repo/wt");
    let back: GlyphRow = serde_json::from_str(&json).unwrap();
    assert_eq!(back, row);
}

#[test]
fn glyph_retain_keeps_only_registered_paths() {
    let now = Instant::now();
    let row = glyph_row(false, 0, 0, Some("main"), "/repo", 0, 0, None);
    let mut cache = std::collections::HashMap::from([
        ("/repo/a".to_string(), (row.clone(), now)),
        ("/repo/b".to_string(), (row.clone(), now)),
        ("/repo/gone".to_string(), (row, now)),
    ]);
    let keep = ["/repo/a", "/repo/b"]
        .iter()
        .map(|path| path.to_string())
        .collect::<std::collections::HashSet<String>>();

    retain_registered_glyphs(&mut cache, &keep);

    assert_eq!(
        cache
            .keys()
            .cloned()
            .collect::<std::collections::HashSet<_>>(),
        keep
    );
}

#[test]
fn glyph_retain_empty_keep_set_clears_the_cache() {
    let now = Instant::now();
    let row = glyph_row(false, 0, 0, Some("main"), "/repo", 0, 0, None);
    let mut cache = std::collections::HashMap::from([
        ("/repo/a".to_string(), (row.clone(), now)),
        ("/repo/b".to_string(), (row, now)),
    ]);

    retain_registered_glyphs(&mut cache, &std::collections::HashSet::new());

    assert!(cache.is_empty());
}

#[test]
fn glyph_retain_ignores_keep_entries_with_no_cache_row() {
    let now = Instant::now();
    let row = glyph_row(false, 0, 0, Some("main"), "/repo", 0, 0, None);
    let mut cache = std::collections::HashMap::from([
        ("/repo/kept-a".to_string(), (row.clone(), now)),
        ("/repo/kept-b".to_string(), (row, now)),
    ]);
    let keep = (0..98)
        .map(|index| format!("/repo/registered-{index}"))
        .chain(["/repo/kept-a".to_string(), "/repo/kept-b".to_string()])
        .collect::<std::collections::HashSet<String>>();

    retain_registered_glyphs(&mut cache, &keep);

    assert_eq!(cache.len(), 2);
    assert!(cache.contains_key("/repo/kept-a"));
    assert!(cache.contains_key("/repo/kept-b"));
}

#[test]
fn needs_fallback_send_only_on_non_normal_exit() {
    // Normal exit (body ran + sent a model) must NOT re-send a fallback...
    let normal: std::thread::Result<Option<()>> = Ok(Some(()));
    assert!(!needs_fallback_send(&normal));
    // ...but a handled early return (Db::open failed → Ok(None)) MUST, or the
    // loop's inflight_hydration_gen gate strands forever.
    let db_fail: std::thread::Result<Option<()>> = Ok(None);
    assert!(needs_fallback_send(&db_fail));
    // ...and a caught panic (Err) MUST likewise release the gate.
    let panicked: std::thread::Result<Option<()>> =
        Err(Box::new("boom") as Box<dyn std::any::Any + Send>);
    assert!(needs_fallback_send(&panicked));
}

#[test]
fn pr_state_definitive_gates_cache_writes() {
    use thegn_core::forge::model::PanelState;
    // Definitive answers are cacheable.
    assert!(pr_state_is_definitive(&PanelState::NoPr));
    assert!(pr_state_is_definitive(&PanelState::NoGh));
    assert!(pr_state_is_definitive(&PanelState::NotAuthenticated));
    // Transient failures must NOT overwrite a good cached PrPanel.
    assert!(!pr_state_is_definitive(&PanelState::Offline));
    assert!(!pr_state_is_definitive(&PanelState::RateLimited));
    assert!(!pr_state_is_definitive(&PanelState::Error {
        message: "dns failure".into()
    }));
}

#[test]
fn cached_pr_applies_only_to_the_same_worktree_branch_and_repo() {
    use thegn_core::forge::{
        checkout::ForgeCheckoutScope,
        model::{ForgeRepoIdentity, PrPanel, PrStatus},
    };
    let repo = |path: &str| ForgeRepoIdentity {
        host: "github.com".into(),
        path: path.into(),
    };
    let scope = ForgeCheckoutScope {
        origin: repo("user/fork"),
        base: repo("acme/sage"),
        head: repo("user/fork"),
        branch: "feat\u{202e}ure".into(),
    };
    let mut row = PrPanel::from_result(
        Ok(PrStatus {
            number: 12,
            url: "https://github.com/acme/sage/pull/12".into(),
            head_ref_name: "feat\u{202e}ure".into(),
            ..Default::default()
        }),
        "/wt/a".into(),
        "feat\u{202e}ure".into(),
    );
    row.source_scope = Some(scope.clone());
    let applies = |row: &PrPanel, scope: Option<&ForgeCheckoutScope>| {
        cached_pr_applies(row, "/wt/a", "/wt/a", "feat\u{202e}ure", scope)
    };
    assert!(
        applies(&row, Some(&scope)),
        "a fork PR is hosted in the base repository"
    );
    assert!(!applies(&row, None));
    for changed in [
        ForgeCheckoutScope {
            origin: repo("other/fork"),
            ..scope.clone()
        },
        ForgeCheckoutScope {
            base: repo("acme/other"),
            ..scope.clone()
        },
        ForgeCheckoutScope {
            head: repo("other/fork"),
            ..scope.clone()
        },
        ForgeCheckoutScope {
            branch: "main".into(),
            ..scope.clone()
        },
    ] {
        assert!(!applies(&row, Some(&changed)));
    }
    row.worktree = "/wt/b".into();
    assert!(!applies(&row, Some(&scope)));
    row.worktree = "/wt/a".into();
    row.source_scope = None;
    assert!(
        !applies(&row, Some(&scope)),
        "legacy rows carry no checkout scope"
    );
    row.source_scope = Some(scope.clone());
    row.state = thegn_core::forge::model::PanelState::NoPr;
    assert!(applies(&row, Some(&scope)));
    let changed = ForgeCheckoutScope {
        origin: repo("other/fork"),
        ..scope.clone()
    };
    assert!(
        !applies(&row, Some(&changed)),
        "negative cache entries also have scope"
    );
}

#[test]
fn plan_log_scan_covers_rotation_append_and_idle() {
    // First scan of the process (prev_len == 0): read everything.
    assert_eq!(plan_log_scan(0, 500, true), LogScanPlan::FromStart);
    // Unchanged length: nothing new — reuse the running total (no re-read).
    assert_eq!(plan_log_scan(500, 500, false), LogScanPlan::Unchanged);
    // Grew: scan ONLY the appended suffix, not the whole file (the fix).
    assert_eq!(
        plan_log_scan(500, 900, false),
        LogScanPlan::Append { offset: 500 }
    );
    // Shrank (log rotated/truncated): reset and re-scan from the start.
    assert_eq!(plan_log_scan(900, 100, false), LogScanPlan::FromStart);
    // A replacement can be larger than the old file before the next pass.
    assert_eq!(plan_log_scan(500, 900, true), LogScanPlan::FromStart);
}

#[test]
fn count_error_lines_counts_only_errors() {
    let chunk = "2026-06-05T12:00:00  INFO  thegn::db  ok\n\
             2026-06-05T12:00:01  ERROR thegn::host  boom\n\
             2026-06-05T12:00:02  WARN  thegn::x  slow\n\
             2026-06-05T12:00:03  ERROR thegn::y  bang\n";
    assert_eq!(count_error_lines(chunk.as_bytes()), 2);
    assert_eq!(count_error_lines(b""), 0);
}

#[test]
fn update_log_error_total_is_incremental_and_resets_on_rotation() {
    // A real file exercised through the incremental scanner: the running total
    // must fold in only the appended errors, and reset when the file shrinks.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("thegn.log");
    let state = std::sync::Mutex::new((0, 0, None));

    std::fs::write(&path, b"").unwrap();
    let base = update_log_error_total_in(&state, &path);

    // Append two ERRORs.
    let a = "2026-06-05T12:00:01  ERROR thegn::a  one\n\
                 2026-06-05T12:00:02  INFO  thegn::a  fine\n\
                 2026-06-05T12:00:03  ERROR thegn::a  two\n";
    std::fs::write(&path, a.as_bytes()).unwrap();
    let t1 = update_log_error_total_in(&state, &path);
    assert_eq!(t1, base + 2, "both appended errors counted");

    // Idle pass (no growth): total unchanged, and no re-scan of old bytes.
    let t_idle = update_log_error_total_in(&state, &path);
    assert_eq!(t_idle, t1);

    // Append one more ERROR — only the suffix should be scanned, adding 1.
    let mut full = a.to_string();
    full.push_str("2026-06-05T12:00:04  ERROR thegn::a  three\n");
    std::fs::write(&path, full.as_bytes()).unwrap();
    let t2 = update_log_error_total_in(&state, &path);
    assert_eq!(t2, t1 + 1, "only the appended error is added");

    // Rotation: file shrinks to a single ERROR → total resets to that count.
    let rotated = "2026-06-05T13:00:00  ERROR thegn::a  fresh\n";
    std::fs::write(&path, rotated.as_bytes()).unwrap();
    let t3 = update_log_error_total_in(&state, &path);
    assert_eq!(t3, 1, "rotation resets the running total");
}

#[test]
fn log_scan_resets_when_replacement_file_is_larger_than_previous_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("thegn.log");
    let state = std::sync::Mutex::new((0, 0, None));
    let shared = "2026-06-05T12:00:00  INFO  thegn::a  shared first record\n";
    let previous = format!(
        "{shared}2026-06-05T12:00:01  INFO  thegn::a  {}\n",
        "old record ".repeat(5)
    );
    let old_path = dir.path().join("thegn.log.old");
    std::fs::write(&path, previous.as_bytes()).unwrap();
    assert_eq!(update_log_error_total_in(&state, &path), 0);

    let replacement = format!(
        "{shared}2026-06-06T12:00:01  ERROR thegn::b  first\n\
         2026-06-06T12:00:02  ERROR thegn::b  second\n\
         2026-06-06T12:00:03  INFO  thegn::b  {}\n",
        "replacement is longer ".repeat(10)
    );
    assert!(replacement.len() > previous.len());
    std::fs::rename(&path, &old_path).unwrap();
    std::fs::write(&path, replacement).unwrap();
    assert_eq!(
        update_log_error_total_in(&state, &path),
        2,
        "the replacement is scanned from byte zero and the prior ERROR is discarded"
    );
}

#[test]
fn log_scan_read_failure_keeps_offset_for_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("thegn.log");
    let state = std::sync::Mutex::new((0, 0, None));
    assert_eq!(update_log_error_total_in(&state, &path), 0);
    assert_eq!(*state.lock().unwrap(), (0, 0, None));

    let content = "2026-06-05T12:00:01  ERROR thegn::a  one\n";
    std::fs::write(&path, content).unwrap();
    assert_eq!(
        update_log_error_total_in(&state, &path),
        1,
        "the error remains countable after the failed read"
    );
}

#[test]
fn log_scan_retains_partial_error_record_until_newline() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("thegn.log");
    let state = std::sync::Mutex::new((0, 0, None));
    let first = "2026-06-05T12:00:01  ERROR thegn::a  one\n2026-06-05T12:00:02  ERR";
    std::fs::write(&path, first).unwrap();
    assert_eq!(update_log_error_total_in(&state, &path), 1);
    assert_eq!(
        state.lock().unwrap().0,
        "2026-06-05T12:00:01  ERROR thegn::a  one\n".len() as u64
    );

    let full = format!("{first}OR thegn::a  two\n");
    std::fs::write(&path, &full).unwrap();
    assert_eq!(update_log_error_total_in(&state, &path), 2);
}

#[test]
fn log_scan_commit_rejects_a_stale_snapshot() {
    let state = std::sync::Mutex::new((10, 2, None));
    *state.lock().unwrap() = (20, 3, None);
    assert!(!commit_log_scan(&state, (10, 2, None), (30, 4, None)));
    assert_eq!(*state.lock().unwrap(), (20, 3, None));
}

#[test]
fn read_log_tail_lines_is_bounded_and_snaps_to_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("thegn.log");

    // Build a file larger than the tail window so the read must be bounded.
    let mut content = String::new();
    for i in 0..2000 {
        writeln!(content, "2026-06-05T12:00:00  INFO  thegn::x  line {i}")
            .expect("writing to String cannot fail");
    }
    std::fs::write(&path, content.as_bytes()).unwrap();
    let len = std::fs::metadata(&path).unwrap().len();

    // A small tail window: we must get the LAST lines, and the very first
    // (partial) line of the window must be dropped so no corrupt row leaks.
    let lines = read_log_tail_lines(&path, len, 4 * 1024);
    assert!(!lines.is_empty());
    assert!(
        lines.len() < 2000,
        "tail is bounded, not the whole file: got {}",
        lines.len()
    );
    // The last parsed line is the last log line.
    assert_eq!(lines.last().unwrap().message, "line 1999");
    // Every parsed row is well-formed (no partial first line).
    assert!(lines.iter().all(|l| l.message.starts_with("line ")));
}

/// A tail window that starts exactly on a line boundary must keep that first
/// (complete) line; only a genuinely partial first line may be dropped.
#[test]
fn read_log_tail_lines_keeps_a_whole_first_line_at_the_window_start() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("thegn.log");
    let first = "2026-06-05T12:00:00  INFO  thegn::x  line 0\n";
    let rest = "2026-06-05T12:00:01  ERROR thegn::x  line 1\n\
                2026-06-05T12:00:02  INFO  thegn::x  line 2\n";
    std::fs::write(&path, format!("{first}{rest}")).unwrap();
    let len = std::fs::metadata(&path).unwrap().len();

    let lines = read_log_tail_lines(&path, len, rest.len() as u64);
    let messages: Vec<&str> = lines.iter().map(|l| l.message.as_str()).collect();
    assert_eq!(messages, ["line 1", "line 2"]);

    // One byte less: the window now starts mid-record, which is dropped.
    let lines = read_log_tail_lines(&path, len, rest.len() as u64 - 1);
    let messages: Vec<&str> = lines.iter().map(|l| l.message.as_str()).collect();
    assert_eq!(messages, ["line 2"]);
}

#[test]
fn read_log_tail_lines_stops_at_the_sampled_length() {
    use std::io::Write as _;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("thegn.log");
    std::fs::write(&path, "2026-06-05T12:00:00  INFO  thegn::x  snapshot\n").unwrap();
    let sampled_len = std::fs::metadata(&path).unwrap().len();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"2026-06-05T12:00:01  INFO  thegn::x  appended\n")
        .unwrap();

    let lines = read_log_tail_lines(&path, sampled_len, 1024);
    let messages: Vec<&str> = lines.iter().map(|line| line.message.as_str()).collect();
    assert_eq!(messages, ["snapshot"]);
}

/// The glyph cache is a process-global mutex shared with the event loop and
/// the remote poller, which all recover a poisoned guard. A panic caught by
/// hydration's `catch_unwind` while holding it must not turn every later
/// hydration (or the Across aggregation) into a panic too.
#[test]
fn glyph_cache_readers_tolerate_a_poisoned_lock() {
    let mutex = std::sync::Mutex::new(());
    let panic_result = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let _guard = super::lock_recover(&mutex);
                panic!("poison the test-owned mutex");
            })
            .join()
    });
    assert!(panic_result.is_err(), "the intentional panic must occur");
    assert!(mutex.is_poisoned());
    let _guard = super::lock_recover(&mutex);

    let src = include_str!("hydrate.rs");
    assert!(
        src.matches("lock_recover(glyph_cache())").count() == 6,
        "all repaired glyph-cache acquisition sites must use poison recovery"
    );
}

#[test]
fn remote_placement_worktrees_survive_missing_local_dir() {
    use thegn_core::config::{Config, EnvConfig, PlacementMode};
    let mut cfg = Config::default();
    cfg.env.insert(
        "ageless".into(),
        EnvConfig {
            placement: PlacementMode::Ssh,
            ..Default::default()
        },
    );
    cfg.env.insert(
        "machine0".into(),
        EnvConfig {
            placement: PlacementMode::Provider,
            ..Default::default()
        },
    );
    cfg.env.insert(
        "kube".into(),
        EnvConfig {
            placement: PlacementMode::K8s,
            ..Default::default()
        },
    );
    cfg.env.insert(
        "host".into(),
        EnvConfig {
            placement: PlacementMode::Local,
            ..Default::default()
        },
    );

    // Non-local placements are remote even with an EMPTY location (ssh/k8s
    // never persist one; a provider whose bring-up failed hasn't yet), so the
    // local-dir reconcile must NOT reap them. This is the regression: ssh
    // (`ageless`) + provider (`machine0`) worktrees vanished on create.
    assert!(row_is_remote("", Some("ageless"), &cfg));
    assert!(row_is_remote("", Some("machine0"), &cfg));
    assert!(row_is_remote("", Some("kube"), &cfg));

    // A local env whose dir is gone IS reapable; so is an unknown/absent env.
    assert!(!row_is_remote("", Some("host"), &cfg));
    assert!(!row_is_remote("", Some("gone-env"), &cfg));
    assert!(!row_is_remote("", None, &cfg));

    // A persisted location always wins, regardless of placement.
    assert!(row_is_remote("{\"path\":\"/x\"}", Some("host"), &cfg));
    assert!(row_is_remote("{\"path\":\"/x\"}", None, &cfg));
}

#[test]
fn db_worktree_list_marks_missing_local_rows_but_never_marks_remote_rows() {
    use thegn_core::config::{Config, EnvConfig, PlacementMode};
    use thegn_core::store::WorkspaceStore;

    let dir = tempfile::tempdir().unwrap();
    let (root, _) = git_repo_with_linked_worktree(
        &dir.path().join("repo"),
        &dir.path().join("unused-linked-worktree"),
    );
    let db = thegn_core::db::Db::open_memory().unwrap();
    let ssh = dir.path().join("remote-ssh").to_string_lossy().into_owned();
    let kubernetes = dir
        .path()
        .join("remote-kubernetes")
        .to_string_lossy()
        .into_owned();
    let dormant_local = dir
        .path()
        .join("dormant-local")
        .to_string_lossy()
        .into_owned();
    for (tab, path, env) in [
        ("repo/ssh", ssh.as_str(), "ssh"),
        ("repo/kubernetes", kubernetes.as_str(), "kubernetes"),
        ("repo/dormant", dormant_local.as_str(), "local"),
    ] {
        db.put_worktree(tab, &root, path, tab, None, None).unwrap();
        db.set_worktree_env(path, env).unwrap();
    }

    let mut cfg = Config::default();
    cfg.env.insert(
        "ssh".into(),
        EnvConfig {
            placement: PlacementMode::Ssh,
            ..Default::default()
        },
    );
    cfg.env.insert(
        "kubernetes".into(),
        EnvConfig {
            placement: PlacementMode::K8s,
            ..Default::default()
        },
    );
    cfg.env.insert(
        "local".into(),
        EnvConfig {
            placement: PlacementMode::Local,
            ..Default::default()
        },
    );

    // All three paths are absent and Git never listed them. Remote rows stay
    // unmarked, while the local row remains visible with a gone marker.
    assert!(!std::path::Path::new(&ssh).exists());
    assert!(!std::path::Path::new(&kubernetes).exists());
    assert!(!std::path::Path::new(&dormant_local).exists());
    let listed = db_worktree_list(&db, &cfg);
    let mut listed_paths: Vec<_> = listed.iter().map(|row| row.path.as_str()).collect();
    listed_paths.sort_unstable();
    let mut expected_paths = vec![ssh.as_str(), kubernetes.as_str(), dormant_local.as_str()];
    expected_paths.sort_unstable();
    assert_eq!(listed_paths, expected_paths);
    let rows = db.worktrees().unwrap();
    assert!(rows.iter().any(|row| row.worktree == ssh));
    assert!(rows.iter().any(|row| row.worktree == kubernetes));
    assert!(rows.iter().any(|row| row.worktree == dormant_local));
    assert!(
        listed
            .iter()
            .find(|row| row.path == dormant_local)
            .unwrap()
            .folder_gone
    );
    assert!(
        !listed
            .iter()
            .find(|row| row.path == ssh)
            .unwrap()
            .folder_gone
    );
    assert!(
        !listed
            .iter()
            .find(|row| row.path == kubernetes)
            .unwrap()
            .folder_gone
    );
}

#[test]
fn inherited_remote_ambient_env_survives_missing_local_dir() {
    use std::sync::atomic::{AtomicU32, Ordering};
    use thegn_core::config::{Config, EnvConfig, PlacementMode};
    static N: AtomicU32 = AtomicU32::new(0);
    let p = std::env::temp_dir().join(format!(
        "tg-hydrate-ambient-{}-{}/db.sqlite",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(p.parent().unwrap()); // best-effort: test cleanup: scratch removal must never fail the test
    let db = thegn_core::db::Db::open_at(&p).unwrap();

    let mut cfg = Config::default();
    cfg.env.insert(
        "ageless".into(),
        EnvConfig {
            placement: PlacementMode::Ssh,
            ..Default::default()
        },
    );
    cfg.env.insert(
        "host".into(),
        EnvConfig {
            placement: PlacementMode::Local,
            ..Default::default()
        },
    );
    let repo = "/tmp/ambient-ssh-repo";
    let mut cache = std::collections::HashMap::new();

    // The regression: a worktree that CLEANLY INHERITS a remote ambient
    // default (env_name NULL, location empty) must be treated as remote —
    // the wizard only pins an env that differs from the ambient default, so
    // an ssh default env leaves the row's `env_name` NULL. The bare
    // `row_is_remote` sees None and would wrongly reap it.
    cfg.sandbox.default_env = "ageless".into();
    assert!(!row_is_remote("", None, &cfg));
    assert!(row_is_remote_effective(
        &db, &cfg, "", None, repo, &mut cache
    ));

    // A local ambient default leaves an inherited NULL-env row reapable.
    let mut cfg_local = cfg.clone();
    cfg_local.sandbox.default_env = "host".into();
    let mut cache2 = std::collections::HashMap::new();
    assert!(!row_is_remote_effective(
        &db,
        &cfg_local,
        "",
        None,
        repo,
        &mut cache2
    ));

    // An explicitly-pinned non-local env still wins over a local ambient.
    assert!(row_is_remote_effective(
        &db,
        &cfg_local,
        "",
        Some("ageless"),
        repo,
        &mut cache2
    ));
    // A persisted location always wins.
    assert!(row_is_remote_effective(
        &db,
        &cfg_local,
        "{\"path\":\"/x\"}",
        None,
        repo,
        &mut cache2
    ));

    let _ = std::fs::remove_dir_all(p.parent().unwrap()); // best-effort: test cleanup: scratch removal must never fail the test
}

#[test]
fn devcontainer_status_ignores_repo_host_environment_that_weakens_backend() {
    use thegn_core::config::{Config, EnvConfig, PlacementMode, SandboxBackend, SandboxOverlay};

    let repo = tempfile::tempdir().unwrap();
    std::fs::write(repo.path().join(".thegn.toml"), "env = \"host\"\n").unwrap();
    let mut cfg = Config {
        sandbox: thegn_core::config::SandboxConfig {
            backend: SandboxBackend::Bwrap,
            ..Default::default()
        },
        ..Default::default()
    };
    cfg.env.insert(
        "host".into(),
        EnvConfig {
            placement: PlacementMode::Local,
            sandbox: SandboxOverlay {
                backend: Some(SandboxBackend::None),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let environment = crate::handlers::repo_trust::effective_environment_for_worktree(
        &cfg,
        None,
        repo.path(),
        repo.path(),
        None,
        &thegn_core::config_resolve::Approvals::deny_all(),
    )
    .expect("no failed read");
    assert_eq!(environment.name, "default");
    assert_eq!(environment.sandbox.backend, SandboxBackend::Bwrap);
    assert!(environment.allows_devcontainer());

    let (_, resolved) = cfg.resolve_env_with(
        repo.path(),
        &thegn_core::remote::GitLoc::Local(repo.path().to_path_buf()),
        repo.path(),
        &thegn_core::sandbox_pin::EnvSelection::none(),
        &thegn_core::config_resolve::Approvals::deny_all(),
    );
    let event = resolved
        .events
        .iter()
        .find(|event| event.key == "env")
        .unwrap();
    assert_eq!(
        event.rule,
        thegn_core::config_resolve::RepoFieldRule::Forbidden
    );
    assert!(event.reason.contains("host"));
    assert!(event.reason.contains("sandbox.backend"));
}

// --- THE-73: only git may condemn a worktree row -----------------------

/// A real git repo at `root` with one linked worktree at `linked` (whose parent
/// must already exist). Both are created with the developer's global gitconfig
/// neutralised — a global `commit.gpgsign = true` otherwise hangs the fixture
/// waiting on a signature it cannot get in a sandboxed run.
///
/// Returns the two paths as git itself resolves them, so the assertions compare
/// against the same strings the porcelain prints even if the temp dir is a
/// symlink.
fn git_repo_with_linked_worktree(
    root: &std::path::Path,
    linked: &std::path::Path,
) -> (String, String) {
    use thegn_core::util::git_cmd;
    std::fs::create_dir_all(root).unwrap();
    std::fs::create_dir_all(linked.parent().unwrap()).unwrap();
    // test code: fixture setup, never on the event loop.
    #[expect(clippy::disallowed_methods)]
    let run = |dir: &std::path::Path, args: &[&str]| {
        assert!(
            git_cmd(dir).args(args).status().unwrap().success(),
            "git -C {dir:?} {args:?}"
        );
    };
    run(root, &["init", "-q", "-b", "main"]);
    run(root, &["config", "user.email", "t@t.t"]);
    run(root, &["config", "user.name", "t"]);
    run(root, &["config", "commit.gpgsign", "false"]);
    run(root, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let linked_arg = linked.to_string_lossy().into_owned();
    run(root, &["worktree", "add", "-q", "-b", "feat", &linked_arg]);

    let pairs = thegn_core::util::worktree_branches(root)
        .expect("worktree listing from a freshly built fixture");
    let of = |branch: &str| {
        pairs
            .iter()
            .find(|(_, b)| b.as_deref() == Some(branch))
            .map(|(p, _)| p.clone())
            .unwrap_or_else(|| panic!("git lists a {branch} worktree: {pairs:?}"))
    };
    (of("main"), of("feat"))
}

#[test]
fn row_is_git_listed_is_not_a_worktrees_dir_prefix_test() {
    // THE-73 — the local-foreign-dir sibling of the `row_is_remote` guard
    // above. A worktree git still lists is real WHEREVER it sits on disk, so
    // the guard must key on git membership and nothing else. The linked
    // worktree here lives under a second temp dir that shares no prefix with
    // the repo (nor with any plausible `[core] worktrees_dir`), so any
    // containment or path-prefix rule would wrongly condemn it.
    let base = std::env::temp_dir().join(format!("tg-the73-listed-{}", std::process::id()));
    let repo = base.join("repo");
    let far = base.join("somewhere-else-entirely").join("wt");
    let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
    let (root_s, far_s) = git_repo_with_linked_worktree(&repo, &far);

    let mut cache = std::collections::HashMap::new();
    assert!(
        row_is_git_listed(&root_s, &far_s, &mut cache),
        "a git-listed worktree outside every worktrees_dir must survive"
    );
    // The main checkout is listed too, and a trailing slash / doubled separator
    // is absorbed by component equality rather than by string munging.
    assert!(row_is_git_listed(&root_s, &root_s, &mut cache));
    assert!(row_is_git_listed(&root_s, &format!("{far_s}/"), &mut cache));
    assert!(row_is_git_listed(
        &root_s,
        &far_s.replace("/wt", "//wt"),
        &mut cache
    ));

    // The dir going missing does NOT change the verdict: git still lists the
    // worktree (as `prunable`), and only git may condemn the row.
    std::fs::remove_dir_all(&far).unwrap();
    let mut cache2 = std::collections::HashMap::new();
    assert!(
        row_is_git_listed(&root_s, &far_s, &mut cache2),
        "a missing dir is not proof of deletion while git still lists it"
    );

    let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
}

#[test]
fn row_is_git_listed_is_false_for_a_path_git_never_knew() {
    // The guard must still AUTHORISE a real reap, or it would just leak rows.
    let base = std::env::temp_dir().join(format!("tg-the73-unknown-{}", std::process::id()));
    let repo = base.join("repo");
    let far = base.join("elsewhere").join("wt");
    let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
    let (root_s, _far_s) = git_repo_with_linked_worktree(&repo, &far);

    let mut cache = std::collections::HashMap::new();
    let never = repo
        .join("never-was-a-worktree")
        .to_string_lossy()
        .into_owned();
    assert!(!row_is_git_listed(&root_s, &never, &mut cache));
    // Even a path INSIDE the repo tree is not listed — membership, not prefix.
    assert!(!row_is_git_listed(
        &root_s,
        &format!("{root_s}/sub/dir"),
        &mut cache
    ));

    let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
}

#[test]
fn row_is_git_listed_fails_safe_when_the_repo_root_is_unreadable() {
    // We could not prove deletion, so we must not destroy the row — the same
    // posture `row_is_remote` takes for an unknown placement.
    let mut cache = std::collections::HashMap::new();
    assert!(row_is_git_listed("", "/anywhere/at/all", &mut cache));
    let absent = std::env::temp_dir()
        .join(format!("tg-the73-no-such-repo-{}", std::process::id()))
        .to_string_lossy()
        .into_owned();
    let _ = std::fs::remove_dir_all(&absent); // best-effort: test cleanup: scratch removal must never fail the test
    assert!(row_is_git_listed(&absent, "/anywhere/at/all", &mut cache));
    // An empty worktree path has nothing to match either.
    assert!(row_is_git_listed("/tmp", "", &mut cache));
}

#[test]
fn row_is_git_listed_probes_each_repo_root_once() {
    // N missing rows in one repo must cost ONE subprocess, not N: the reap
    // branch is where the cost lands, so it has to stay bounded.
    let base = std::env::temp_dir().join(format!("tg-the73-memo-{}", std::process::id()));
    let repo = base.join("repo");
    let far = base.join("elsewhere").join("wt");
    let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
    let (root_s, far_s) = git_repo_with_linked_worktree(&repo, &far);

    let mut cache = std::collections::HashMap::new();
    assert!(row_is_git_listed(&root_s, &far_s, &mut cache));
    assert!(!row_is_git_listed(
        &root_s,
        &format!("{root_s}/other"),
        &mut cache
    ));
    assert_eq!(cache.len(), 1, "one probe per repo root per pass");

    // The unaskable root is memoised as `None` too, so a broken root is probed
    // at most once rather than once per condemned row.
    let absent = base.join("gone").to_string_lossy().into_owned();
    assert!(row_is_git_listed(&absent, &far_s, &mut cache));
    assert!(row_is_git_listed(&absent, &far_s, &mut cache));
    assert_eq!(cache.len(), 2);
    assert!(
        cache.get(&absent).is_some_and(|v| v.is_none()),
        "an unaskable root is cached as `None`, not re-probed"
    );

    let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
}

#[test]
fn checkout_present_treats_the_workspace_root_as_a_plain_dir() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("workspace");
    let child = root.join("remnant");
    std::fs::create_dir_all(&child).unwrap();

    let root_s = root.to_string_lossy().into_owned();
    let child_s = child.to_string_lossy().into_owned();
    assert!(checkout_present(&root_s, &root_s));
    assert!(!checkout_present(&child_s, &root_s));
}

#[test]
fn prune_keeps_a_git_listed_group_whose_dir_is_gone() {
    // The prune that runs before the first frame used to delete a registry row
    // on the strength of one `is_dir` stat. THE-73: a group git still lists
    // survives (row intact), while a group git never knew is still reaped.
    let base = std::env::temp_dir().join(format!("tg-the73-prune-{}", std::process::id()));
    let state_home = base.join("state");
    let repo = base.join("repo");
    let far = base.join("way-over-here").join("wt");
    let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
    std::fs::create_dir_all(state_home.join("thegn")).unwrap();
    let (root_s, far_s) = git_repo_with_linked_worktree(&repo, &far);

    let _env =
        crate::testenv::EnvVarGuard::set(&[("XDG_STATE_HOME", state_home.to_str().unwrap())]);
    let db = thegn_core::db::Db::open_at(&state_home.join("thegn/thegn.db")).unwrap();

    // A ghost the repo never had a worktree for — the control case.
    let ghost_s = repo.join("ghost").to_string_lossy().into_owned();
    db.put_worktree("repo/feat", &root_s, &far_s, "feat", None, None)
        .unwrap();
    db.put_worktree("repo/ghost", &root_s, &ghost_s, "ghost", None, None)
        .unwrap();

    // Both dirs are absent from disk; only the ghost was never a worktree.
    std::fs::remove_dir_all(&far).unwrap();
    let mut session = Session {
        id: root_s.clone(),
        worktrees: vec![
            WorktreeGroup::new("repo/feat", GroupKind::Branch, far_s.clone()),
            WorktreeGroup::new("repo/ghost", GroupKind::Branch, ghost_s.clone()),
        ],
        active: 0,
    };
    let pruned = prune_stale_worktree_groups(&mut session, &db, "s", &Default::default());

    assert_eq!(pruned, 1, "only the group git never listed is pruned");
    assert_eq!(
        session
            .worktrees
            .iter()
            .map(|g| g.path.as_str())
            .collect::<Vec<_>>(),
        vec![far_s.as_str()],
        "the git-listed group survives its missing dir"
    );
    let rows = db.worktrees().unwrap();
    assert!(
        rows.iter().any(|w| w.worktree == far_s),
        "the git-listed registry row must NOT be deleted"
    );
    assert!(
        rows.iter().any(|w| w.worktree == ghost_s),
        "session cleanup preserves the registry row for sidebar Forget"
    );

    drop(_env);
    let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
}

#[test]
fn prune_reaps_a_removed_group_whose_registry_row_is_already_gone() {
    // The fail-safe posture must not turn a silent deletion into a silent
    // ACCUMULATION. A worktree removed properly (`thegn wt rm` / `git worktree
    // remove`) while thegn wasn't running leaves a session group with no
    // registry row at all, so the `path → repo_root` map misses and
    // `main_worktree` can't help either (its argument is the dir that's gone).
    // The session's own id is the workspace root for every group in it, so git
    // is still askable — and git says this one is gone.
    let base = std::env::temp_dir().join(format!("tg-the73-prune-rowless-{}", std::process::id()));
    let state_home = base.join("state");
    let repo = base.join("repo");
    let far = base.join("way-over-here").join("wt");
    let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
    std::fs::create_dir_all(state_home.join("thegn")).unwrap();
    let (root_s, far_s) = git_repo_with_linked_worktree(&repo, &far);

    // Removed the way thegn removes one: git drops the entry entirely, so the
    // porcelain no longer lists it (unlike a bare `rm -rf`, which leaves a
    // still-listed `prunable` record).
    // test code: fixture teardown, never on the event loop.
    #[expect(clippy::disallowed_methods)]
    let ok = thegn_core::util::git_cmd(&repo)
        .args(["worktree", "remove", "--force", &far_s])
        .status()
        .unwrap()
        .success();
    assert!(ok, "git worktree remove");

    let _env =
        crate::testenv::EnvVarGuard::set(&[("XDG_STATE_HOME", state_home.to_str().unwrap())]);
    let db = thegn_core::db::Db::open_at(&state_home.join("thegn/thegn.db")).unwrap();

    // No `put_worktree`: the registry row is already gone, which is the case
    // that used to leave the group un-prunable forever.
    let mut session = Session {
        id: root_s.clone(),
        worktrees: vec![WorktreeGroup::new(
            "repo/feat",
            GroupKind::Branch,
            far_s.clone(),
        )],
        active: 0,
    };
    let pruned = prune_stale_worktree_groups(&mut session, &db, "s", &Default::default());

    assert_eq!(pruned, 1, "git no longer lists it, so the group is reaped");
    assert!(session.worktrees.is_empty());

    drop(_env);
    let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
}

#[test]
fn prune_reaps_a_branch_group_whose_dir_is_a_dot_git_less_remnant() {
    let base = std::env::temp_dir().join(format!("tg-the73-prune-remnant-{}", std::process::id()));
    let state_home = base.join("state");
    let repo = base.join("repo");
    let far = base.join("way-over-here").join("wt");
    let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
    let (root_s, far_s) = git_repo_with_linked_worktree(&repo, &far);

    #[expect(clippy::disallowed_methods)]
    let ok = thegn_core::util::git_cmd(&repo)
        .args(["worktree", "remove", "--force", &far_s])
        .status()
        .unwrap()
        .success();
    assert!(ok, "git worktree remove");
    std::fs::create_dir_all(&far).unwrap();
    std::fs::write(far.join("leftover"), b"remnant").unwrap();

    let db = thegn_core::db::Db::open_memory().unwrap();
    db.put_worktree("repo/feat", &root_s, &far_s, "feat", None, None)
        .unwrap();
    let mut session = Session {
        id: root_s,
        worktrees: vec![WorktreeGroup::new("repo/feat", GroupKind::Branch, far_s)],
        active: 0,
    };

    let _env =
        crate::testenv::EnvVarGuard::set(&[("XDG_STATE_HOME", state_home.to_str().unwrap())]);
    assert_eq!(
        prune_stale_worktree_groups(&mut session, &db, "s", &Default::default()),
        1
    );
    assert!(session.worktrees.is_empty());
    assert_eq!(
        db.worktrees().unwrap().len(),
        1,
        "the gone registry row remains available for explicit Forget"
    );

    let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
}

#[test]
fn prune_keeps_the_home_group_of_a_plain_dir_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let state_home = dir.path().join("state");
    let mut session = Session {
        id: dir.path().to_string_lossy().into_owned(),
        worktrees: vec![WorktreeGroup::new(
            "app/home",
            GroupKind::Home,
            dir.path().to_string_lossy().into_owned(),
        )],
        active: 0,
    };
    let db = thegn_core::db::Db::open_memory().unwrap();
    let _env =
        crate::testenv::EnvVarGuard::set(&[("XDG_STATE_HOME", state_home.to_str().unwrap())]);

    assert_eq!(
        prune_stale_worktree_groups(&mut session, &db, "s", &Default::default()),
        0
    );
    assert_eq!(session.worktrees.len(), 1);
    let p = dir.path().to_string_lossy().into_owned();
    assert!(group_checkout_present(
        &WorktreeGroup::new("app/home", GroupKind::Home, p.clone()),
        Some(&p),
    ));
    assert!(!group_checkout_present(
        &WorktreeGroup::new("app/x", GroupKind::Branch, p),
        None,
    ));
}

#[test]
fn prune_skips_session_pruning_when_worktree_registry_has_a_malformed_row() {
    use thegn_core::store::WorkspaceStore;

    let db = thegn_core::db::Db::open_memory().unwrap();
    db.put_worktree(
        "repo/remote",
        "/repo",
        "/remote/wt",
        "remote",
        Some(r#"{"host":"build-host-1","path":"/srv/wt","port":22,"forward_agent":false}"#),
        None,
    )
    .unwrap();
    db.put_worktree("repo/local", "/repo", "/wt/local", "local", None, None)
        .unwrap();
    db.conn_for_test()
        .execute(
            "UPDATE worktrees SET position='malformed' WHERE worktree='/wt/local'",
            [],
        )
        .unwrap();
    assert!(db.worktrees().is_err());

    let mut session = Session {
        id: "/repo".into(),
        worktrees: vec![WorktreeGroup::new(
            "repo/remote",
            GroupKind::Branch,
            "/remote/wt",
        )],
        active: 0,
    };

    assert_eq!(
        prune_stale_worktree_groups(&mut session, &db, "s", &Default::default()),
        0
    );
    assert_eq!(session.worktrees.len(), 1);
    assert_eq!(session.worktrees[0].path, "/remote/wt");
}

#[test]
fn db_worktree_list_marks_a_missing_local_registry_row_git_no_longer_lists() {
    let base =
        std::env::temp_dir().join(format!("tg-the73-db-remnant-gone-{}", std::process::id()));
    let state_home = base.join("state");
    let repo = base.join("repo");
    let far = base.join("way-over-here").join("wt");
    let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
    let (root_s, far_s) = git_repo_with_linked_worktree(&repo, &far);

    #[expect(clippy::disallowed_methods)]
    let ok = thegn_core::util::git_cmd(&repo)
        .args(["worktree", "remove", "--force", &far_s])
        .status()
        .unwrap()
        .success();
    assert!(ok, "git worktree remove");
    let db = thegn_core::db::Db::open_memory().unwrap();
    db.put_worktree("repo/feat", &root_s, &far_s, "feat", None, None)
        .unwrap();

    let _env =
        crate::testenv::EnvVarGuard::set(&[("XDG_STATE_HOME", state_home.to_str().unwrap())]);
    let listed = db_worktree_list(&db, &thegn_core::config::Config::default());
    assert_eq!(listed.len(), 1);
    assert!(listed[0].folder_gone);
    assert_eq!(db.worktrees().unwrap().len(), 1);

    let _ = std::fs::remove_dir_all(&base); // best-effort: test cleanup: scratch removal must never fail the test
}

#[test]
fn db_worktree_list_keeps_a_remnant_row_git_still_lists() {
    let dir = tempfile::tempdir().unwrap();
    let state_home = dir.path().join("state");
    let (root_s, far_s) =
        git_repo_with_linked_worktree(&dir.path().join("repo"), &dir.path().join("linked"));
    std::fs::remove_file(std::path::Path::new(&far_s).join(".git")).unwrap();
    std::fs::write(std::path::Path::new(&far_s).join("leftover"), b"remnant").unwrap();

    let db = thegn_core::db::Db::open_memory().unwrap();
    db.put_worktree("repo/feat", &root_s, &far_s, "feat", None, None)
        .unwrap();

    let _env =
        crate::testenv::EnvVarGuard::set(&[("XDG_STATE_HOME", state_home.to_str().unwrap())]);
    let listed = db_worktree_list(&db, &thegn_core::config::Config::default());
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].path, far_s);
    assert!(
        listed[0].folder_gone,
        "a .git-less remnant is not a live checkout"
    );
    assert_eq!(db.worktrees().unwrap().len(), 1);
}

#[test]
fn commit_load_needed_open_follows_ttl_warm_only_cold_miss() {
    let now = thegn_core::util::now();
    let fresh = ("[]".to_string(), now);
    let stale = ("[]".to_string(), now - (COMMIT_CACHE_TTL_SECS + 10));
    let ancient = ("[]".to_string(), now - (COMMIT_SUMMARY_TTL_SECS + 10));

    // Open section: honour the TTL — refresh when cold or stale, skip when fresh.
    assert!(commit_load_needed(true, None));
    assert!(commit_load_needed(true, Some(&stale)));
    assert!(!commit_load_needed(true, Some(&fresh)));

    // Warm-only (closed summary): refresh on a cold miss or once the LONGER
    // summary TTL lapses — the collapsed row's latest-commit line must not be
    // unboundedly stale, but the ticker still never re-runs `git log` per tick.
    assert!(commit_load_needed(false, None));
    assert!(!commit_load_needed(false, Some(&stale)));
    assert!(!commit_load_needed(false, Some(&fresh)));
    assert!(commit_load_needed(false, Some(&ancient)));
}

#[test]
fn branch_fetch_needed_open_follows_ttl_warm_only_cold_miss() {
    use std::time::Duration;
    let ttl = crate::branch_cache::BRANCH_CACHE_TTL;
    let fresh = Some(Duration::from_millis(0));
    let stale = Some(ttl + Duration::from_secs(1));

    // Nothing wanted → never fetch, regardless of cache state.
    assert!(!branch_fetch_needed(false, true, None, ttl, None));
    assert!(!branch_fetch_needed(false, false, None, ttl, None));

    // Open section: TTL refresh — cold or stale fetches, fresh skips.
    assert!(branch_fetch_needed(true, true, None, ttl, None));
    assert!(branch_fetch_needed(true, true, stale, ttl, None));
    assert!(!branch_fetch_needed(true, true, fresh, ttl, None));

    // Warm-only: cold miss ONLY — a cached list is reused even when stale, so the
    // repo-global `branches_full` subprocess never runs on the ticker.
    assert!(branch_fetch_needed(true, false, None, ttl, None));
    assert!(!branch_fetch_needed(true, false, stale, ttl, None));
    assert!(!branch_fetch_needed(true, false, fresh, ttl, None));
}

#[test]
fn branch_fetch_failure_backoff_suppresses_warm_and_open_refreshes() {
    use std::time::Duration;

    let ttl = crate::branch_cache::BRANCH_CACHE_TTL;
    let inside_backoff = ttl - Duration::from_millis(1);
    assert!(!branch_fetch_needed(
        true,
        false,
        None,
        ttl,
        Some(inside_backoff)
    ));
    assert!(!branch_fetch_needed(
        true,
        true,
        Some(ttl),
        ttl,
        Some(inside_backoff)
    ));
    assert!(branch_fetch_needed(true, false, None, ttl, Some(ttl)));
    assert!(branch_fetch_needed(true, true, Some(ttl), ttl, Some(ttl)));
}

fn test_branch(name: &str) -> thegn_core::gitrefs::BranchInfo {
    thegn_core::gitrefs::BranchInfo {
        name: name.into(),
        is_head: true,
        upstream: Some("origin/main".into()),
        ahead: 0,
        behind: 0,
        upstream_gone: false,
        sha: String::new(),
        date: 0,
        subject: "test branch".into(),
    }
}

#[test]
fn failed_branch_fetch_preserves_cached_observation() {
    let good = vec![test_branch("main")];
    let branches = apply_branch_refresh(
        None,
        true,
        None,
        Some(Err("failure".into())),
        Some(good.clone()),
    );
    assert_eq!(branches, good);

    let branches = apply_branch_refresh(None, true, None, Some(Err("failure".into())), None);
    assert!(branches.is_empty(), "cold failure has no fabricated data");

    let fresh = vec![test_branch("feature")];
    let branches = apply_branch_refresh(None, true, None, Some(Ok(fresh.clone())), None);
    assert_eq!(branches, fresh);
}

#[test]
fn failed_branch_fetch_does_not_poison_shared_cache() {
    let _lock = crate::branch_cache::test_lock();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let good = vec![test_branch("main")];
    crate::branch_cache::put(root, good.clone());
    let branches = apply_branch_refresh(
        Some(root),
        true,
        None,
        Some(Err("malformed branch row".into())),
        crate::branch_cache::get(root).map(|(branches, _)| branches),
    );
    assert_eq!(branches, good);
    assert!(branch_failure_age(root, std::time::Instant::now()).is_some());
    let (cached, _) = crate::branch_cache::get(root).expect("good cache entry survives failure");
    assert_eq!(cached, good);

    let fresh = vec![test_branch("feature")];
    let branches = apply_branch_refresh(
        Some(root),
        true,
        Some(crate::branch_cache::generation()),
        Some(Ok(fresh.clone())),
        None,
    );
    assert_eq!(branches, fresh);
    assert!(branch_failure_age(root, std::time::Instant::now()).is_none());
    let (cached, _) = crate::branch_cache::get(root).expect("successful refresh updates cache");
    assert_eq!(cached, fresh);
}

#[test]
fn stale_branch_refresh_is_not_stored_after_ref_invalidation() {
    let _lock = crate::branch_cache::test_lock();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let fetched_generation = crate::branch_cache::generation();
    crate::branch_cache::invalidate_all();

    let fetched = vec![test_branch("stale-feature")];
    let returned = apply_branch_refresh(
        Some(root),
        true,
        Some(fetched_generation),
        Some(Ok(fetched.clone())),
        None,
    );

    assert_eq!(
        returned, fetched,
        "the completed fetch may still serve this caller"
    );
    assert!(
        crate::branch_cache::get(root).is_none(),
        "a stale completion must not repopulate the shared list"
    );
}

#[test]
fn pr_linked_diff_emits_once_for_new_prs_only() {
    use std::collections::HashSet;
    use thegn_core::forge::model::PrHeader;
    let pr = |n: u64, head: &str| PrHeader {
        number: n,
        head_ref: head.into(),
        state: "OPEN".into(),
        url: format!("https://x/pull/{n}"),
        is_draft: false,
    };
    let worktrees = vec![
        (
            "/wt/feat".to_string(),
            "feat/x".to_string(),
            vec!["linear:ABC-1".to_string()],
        ),
        // Linked-issue-free worktree: its branch never emits.
        ("/wt/plain".to_string(), "plain".to_string(), vec![]),
    ];
    let hints = vec![(
        "ABC-2".to_string(),
        "abc-2-fix".to_string(),
        "/wt/feat".to_string(),
    )];

    // Already-open PRs are skipped; a new PR on a linked worktree's branch
    // emits, attributed to that worktree.
    let old: HashSet<String> = ["old-branch".to_string()].into();
    let got = pr_linked_notifications(
        &old,
        &[pr(1, "old-branch"), pr(2, "feat/x"), pr(3, "plain")],
        &worktrees,
        &hints,
    );
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].0, "pr:2");
    assert_eq!(got[0].2, "/wt/feat");
    assert!(got[0].1.contains("linear:ABC-1"), "{}", got[0].1);

    // A branch matching only a linked issue's branch_hint also emits.
    let got = pr_linked_notifications(&old, &[pr(4, "abc-2-fix")], &worktrees, &hints);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].0, "pr:4");
    assert!(got[0].1.contains("ABC-2"), "{}", got[0].1);

    // Unmatched branches emit nothing.
    assert!(pr_linked_notifications(&old, &[pr(5, "stranger")], &worktrees, &hints).is_empty());
}

#[test]
fn pr_linked_inputs_load_only_when_a_pr_head_is_new() {
    use std::collections::HashSet;
    use thegn_core::forge::model::PrHeader;
    let pr = |n: u64, head: &str| PrHeader {
        number: n,
        head_ref: head.into(),
        state: "OPEN".into(),
        url: format!("https://x/pull/{n}"),
        is_draft: false,
    };
    let old: HashSet<String> = ["feat/x".to_string(), "old-branch".to_string()].into();
    let linked = || {
        (
            vec![(
                "/wt/feat".to_string(),
                "feat/x".to_string(),
                vec!["linear:ABC-1".to_string()],
            )],
            vec![(
                "ABC-2".to_string(),
                "abc-2-fix".to_string(),
                "/wt/feat".to_string(),
            )],
        )
    };

    // Steady-state poll: every head was already open, so the per-worktree
    // linked-issue reads and issue-cache parses must not run at all.
    let mut loads = 0;
    let got = pr_linked_notifications_lazy(&old, &[pr(1, "feat/x"), pr(2, "old-branch")], || {
        loads += 1;
        linked()
    });
    assert!(got.is_empty());
    assert_eq!(loads, 0, "no new PR head, so the inputs are never loaded");

    // A new head loads once and joins exactly like the eager diff.
    let prs = [pr(1, "feat/x"), pr(3, "abc-2-fix")];
    let got = pr_linked_notifications_lazy(&old, &prs, || {
        loads += 1;
        linked()
    });
    assert_eq!(loads, 1);
    let (worktrees, hints) = linked();
    assert_eq!(got, pr_linked_notifications(&old, &prs, &worktrees, &hints));
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].0, "pr:3");
}

#[test]
fn tracker_cache_hydration_discards_malformed_identities_before_panel_use() {
    use thegn_core::issue::Issue;
    use thegn_core::store::CacheStore;

    let db = thegn_core::db::Db::open_memory().unwrap();
    let valid = Issue {
        id: "jira:PROJ-7".into(),
        provider: "jira".into(),
        number: "PROJ-7".into(),
        url: "https://jira.example/browse/PROJ-7".into(),
        ..Default::default()
    };
    let mut traversal = valid.clone();
    traversal.id = "jira:../admin".into();
    let mut namespace = valid.clone();
    namespace.provider = "kaneo".into();
    let mut unsafe_url = valid.clone();
    unsafe_url.url = "javascript:alert(1)".into();
    let json = serde_json::to_string(&[valid.clone(), traversal, namespace, unsafe_url]).unwrap();
    db.put_issue_cache("fixture-repo", "jira", "fixture", &json)
        .unwrap();
    let mut panel = crate::panel::PanelData::default();
    crate::hydrate_tracker::populate_tracker(
        &db,
        "fixture-repo",
        std::path::Path::new("/fixture-worktree"),
        &thegn_core::config::Config::default(),
        &mut panel,
    );
    assert_eq!(panel.tracker_issues, vec![valid]);
    // Filtering a stale cache is a read operation, not an implicit rewrite.
    let cached = db.get_all_issue_cache("fixture-repo").unwrap();
    assert_eq!(cached, vec![("jira".into(), json)]);
}

#[test]
fn tracker_diff_emits_status_changes_and_blocker_resolved_once() {
    use std::collections::HashSet;
    use thegn_core::issue::{Issue, IssueStatus};
    let issue = |id: &str, num: &str, status: IssueStatus, blocked_by: &[&str]| Issue {
        id: id.into(),
        number: num.into(),
        status,
        blocked_by: blocked_by.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    };
    let linked: HashSet<String> = ["t:A".to_string()].into();

    let old = vec![
        issue("t:A", "A", IssueStatus::Todo, &["t:B"]),
        issue("t:B", "B", IssueStatus::InProgress, &[]),
    ];
    let new = vec![
        issue("t:A", "A", IssueStatus::InProgress, &["t:B"]),
        issue("t:B", "B", IssueStatus::Done, &[]),
    ];
    let got = crate::hydrate_tracker::tracker_diff_notifications(&old, &new, &linked);
    // Linked issue A: its own status change + its blocker B resolving.
    let kinds: Vec<&str> = got.iter().map(|(k, _, _)| *k).collect();
    assert_eq!(kinds, vec!["status_changed", "blocker_resolved"]);
    assert!(got.iter().all(|(_, sr, _)| sr == "t:A"));

    // Re-running with old == new emits nothing (emit-once).
    assert!(crate::hydrate_tracker::tracker_diff_notifications(&new, &new, &linked).is_empty());
    // First fetch (empty old cache) emits nothing even with a Done blocker.
    assert!(crate::hydrate_tracker::tracker_diff_notifications(&[], &new, &linked).is_empty());
    // An unlinked issue's changes are silent.
    let unlinked: HashSet<String> = HashSet::new();
    assert!(crate::hydrate_tracker::tracker_diff_notifications(&old, &new, &unlinked).is_empty());
}

// --- heal_workspace_paths -------------------------------------------------

fn db_wt(slug: &str, repo_path: &str) -> crate::sidebar::DbWorktree {
    crate::sidebar::DbWorktree {
        slug: slug.into(),
        branch: "main".into(),
        repo_path: repo_path.into(),
        tab_name: format!("{slug}/main"),
        path: format!("/tmp/{slug}/main"),
        folder_id: None,
        sandbox_backend: None,
        env_name: None,
        env_degraded: false,
        sandbox_profile: None,
        external: false,
        folder_gone: false,
    }
}

fn db_wt_at(slug: &str, branch: &str, repo_path: &str, path: &str) -> crate::sidebar::DbWorktree {
    let mut row = db_wt(slug, repo_path);
    row.branch = branch.into();
    row.tab_name = format!("{slug}/{branch}");
    row.path = path.into();
    row
}

fn live_session(slug: &str, branch: &str, path: &str) -> Session {
    Session {
        id: "s1".into(),
        worktrees: vec![WorktreeGroup::new(
            format!("{slug}/{branch}"),
            GroupKind::Branch,
            path,
        )],
        active: 0,
    }
}

#[test]
fn heal_fills_a_lost_repo_path_from_the_registry() {
    let mut workspaces = vec![(
        "app".to_string(),
        "app".to_string(),
        "repo".to_string(),
        String::new(),
    )];
    let db_worktrees = vec![db_wt("app", "/r/app")];
    let session = live_session("app", "main", "/tmp/app/main");
    let healed = heal_workspace_paths(&mut workspaces, &db_worktrees, &session);
    assert_eq!(healed, 1);
    assert_eq!(workspaces[0].3, "/r/app");
}

#[test]
fn heal_leaves_db_backed_entries_alone() {
    let mut workspaces = vec![(
        "app".to_string(),
        "app".to_string(),
        "repo".to_string(),
        "/r/app".to_string(),
    )];
    let db_worktrees = vec![db_wt("app", "/r/other")];
    let session = live_session("app", "main", "/tmp/app/main");
    let healed = heal_workspace_paths(&mut workspaces, &db_worktrees, &session);
    assert_eq!(healed, 0);
    assert_eq!(
        workspaces[0].3, "/r/app",
        "non-empty entry must not be rewritten"
    );
}

#[test]
fn heal_is_idempotent() {
    let mut workspaces = vec![(
        "app".to_string(),
        "app".to_string(),
        "repo".to_string(),
        String::new(),
    )];
    let db_worktrees = vec![db_wt("app", "/r/app")];
    let session = live_session("app", "main", "/tmp/app/main");
    let first = heal_workspace_paths(&mut workspaces, &db_worktrees, &session);
    assert_eq!(first, 1);
    let second = heal_workspace_paths(&mut workspaces, &db_worktrees, &session);
    assert_eq!(second, 0);
    assert_eq!(workspaces[0].3, "/r/app");
}

#[test]
fn heal_does_nothing_when_the_registry_is_empty() {
    let mut workspaces = vec![(
        "app".to_string(),
        "app".to_string(),
        "repo".to_string(),
        String::new(),
    )];
    let db_worktrees: Vec<crate::sidebar::DbWorktree> = vec![];
    let session = live_session("app", "main", "/tmp/app/main");
    let healed = heal_workspace_paths(&mut workspaces, &db_worktrees, &session);
    assert_eq!(healed, 0);
    assert!(workspaces[0].3.is_empty());
}

#[test]
fn heal_requires_live_identity_and_keeps_same_basename_repos_separate() {
    let mut workspaces = vec![
        ("app".into(), "app".into(), "repo".into(), String::new()),
        ("app-2".into(), "app-2".into(), "repo".into(), String::new()),
    ];
    let session = Session {
        id: "s1".into(),
        worktrees: vec![
            WorktreeGroup::new("app/feat", GroupKind::Branch, "/tmp/app/feat"),
            WorktreeGroup::new("app-2/feat", GroupKind::Branch, "/tmp/app-2/feat"),
        ],
        active: 0,
    };
    let db_worktrees = vec![
        // An empty row cannot heal anything.
        db_wt_at("app", "feat", "", "/tmp/app/feat"),
        // A foreign row with the same slug but a different live path cannot
        // poison the recovery.
        db_wt_at("app", "feat", "/repos/foreign-app", "/tmp/foreign/feat"),
        db_wt_at("app", "feat", "/repos/app", "/tmp/app/feat"),
        // Distinct stable slug for the second repo with the same basename.
        db_wt_at("app-2", "feat", "/repos/app-2", "/tmp/app-2/feat"),
    ];
    assert_eq!(
        heal_workspace_paths(&mut workspaces, &db_worktrees, &session),
        2
    );
    assert_eq!(workspaces[0].3, "/repos/app");
    assert_eq!(workspaces[1].3, "/repos/app-2");

    let mut uncorroborated = vec![("app".into(), "app".into(), "repo".into(), String::new())];
    let foreign_only = vec![db_wt_at(
        "app",
        "feat",
        "/repos/foreign-app",
        "/tmp/foreign/feat",
    )];
    assert_eq!(
        heal_workspace_paths(&mut uncorroborated, &foreign_only, &session),
        0
    );
    assert!(uncorroborated[0].3.is_empty());
}

#[test]
fn healed_live_fallback_renders_its_registered_worktrees() {
    // A live-fallback workspace (empty repo_path) whose path was healed from
    // the registry renders its registered worktree rows; the same inputs with
    // the unhealed empty path render 0 worktree rows.
    let unhealed: Vec<(String, String, String, String)> = vec![(
        "app".to_string(),
        "app".to_string(),
        "repo".to_string(),
        String::new(),
    )];
    let mut healed = unhealed.clone();
    let mut first = db_wt("app", "/r/app");
    first.tab_name = "app/one".into();
    first.path = "/tmp/app/one".into();
    let mut second = db_wt("app", "/r/app");
    second.tab_name = "app/two".into();
    second.path = "/tmp/app/two".into();
    let mut third = db_wt("app", "/r/app");
    third.tab_name = "app/three".into();
    third.path = "/tmp/app/three".into();
    let db_worktrees = vec![first, second, third];
    let session = live_session("app", "one", "/tmp/app/one");
    heal_workspace_paths(&mut healed, &db_worktrees, &session);
    assert_eq!(healed[0].3, "/r/app");

    let session = Session {
        id: "s1".into(),
        worktrees: vec![WorktreeGroup::new(
            "app/one",
            GroupKind::Branch,
            "/tmp/app/one",
        )],
        active: 0,
    };

    // Use a deterministic ViewState (flat layout, no filters, all expanded).
    let view = crate::sidebar::ViewState::default();
    let status = crate::sidebar::SidebarStatus::default();
    let db_folders: Vec<thegn_core::models::FolderRow> = vec![];
    let db_terminals: Vec<thegn_core::models::TerminalRow> = vec![];

    // Unhealed: empty path → only the live session worktree rows render;
    // the repo_path guard (gather_groups) blocks all registry rows.
    let unhealed_rows = crate::sidebar::build_rows(
        &session,
        &unhealed,
        &view,
        &status,
        &db_worktrees,
        &db_folders,
        &db_terminals,
    );
    let unhealed_wt_count = unhealed_rows
        .iter()
        .filter(|r| matches!(r.kind, crate::sidebar::RowKind::Worktree))
        .count();
    // Live session group still renders.
    assert!(
        unhealed_wt_count >= 1,
        "unhealed: live session group must still render, got {unhealed_wt_count}"
    );

    // Healed: real path → live group + ≥2 registry rows.
    let healed_rows = crate::sidebar::build_rows(
        &session,
        &healed,
        &view,
        &status,
        &db_worktrees,
        &db_folders,
        &db_terminals,
    );
    let healed_wt_count = healed_rows
        .iter()
        .filter(|r| matches!(r.kind, crate::sidebar::RowKind::Worktree))
        .count();
    assert!(
        healed_wt_count > 2,
        "healed: live group + ≥2 registry rows, got {healed_wt_count}"
    );
    assert!(
        healed_wt_count > unhealed_wt_count,
        "healing must unlock registry rows: healed={healed_wt_count} vs unhealed={unhealed_wt_count}"
    );
}
#[test]
fn automation_pr_edges_come_from_typed_old_and_new_forge_facts() {
    let old = thegn_core::forge::model::PrStatus {
        checks: thegn_core::forge::model::ChecksSummary {
            pending: 1,
            total: 1,
            ..Default::default()
        },
        review_decision: Some("APPROVED".into()),
        ..Default::default()
    };
    let new = thegn_core::forge::model::PrStatus {
        checks: thegn_core::forge::model::ChecksSummary {
            passed: 1,
            total: 1,
            ..Default::default()
        },
        review_decision: Some("REVIEW_REQUIRED".into()),
        ..Default::default()
    };
    assert_eq!(
        crate::hydrate::pr_automation_edges(&old, &new),
        (Some(true), true)
    );
    assert_eq!(
        crate::hydrate::pr_automation_edges(&new, &new),
        (None, false)
    );
}

#[test]
fn repo_badges_require_a_stamped_cache_and_the_current_root_origin() {
    use thegn_core::forge::model::{PrBranchCache, PrHeader, repo_identity_from_remote_url};
    let dir = tempfile::tempdir().unwrap();
    let (root, _) =
        git_repo_with_linked_worktree(&dir.path().join("repo"), &dir.path().join("feat"));
    let root_path = std::path::Path::new(&root);
    assert!(thegn_core::util::git_ok(
        root_path,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/repo.git"
        ]
    ));
    let db = thegn_core::db::Db::open_memory().unwrap();
    assert!(scoped_open_pr_maps(&db, &root).is_none());
    let row = PrHeader {
        number: 7,
        head_ref: "feat".into(),
        state: "OPEN".into(),
        url: "https://github.com/acme/repo/pull/7".into(),
        is_draft: false,
    };
    let feed = PrBranchCache {
        rows: vec![row.clone()],
        source_repo: repo_identity_from_remote_url("https://github.com/acme/repo").unwrap(),
    };
    db.put_pr_branch_cache(&root, &serde_json::to_string(&feed).unwrap())
        .unwrap();
    let (counts, numbers) = scoped_open_pr_maps(&db, &root).unwrap();
    assert_eq!(counts.get("feat"), Some(&1));
    assert_eq!(numbers.get("feat"), Some(&7));
    assert!(thegn_core::util::git_ok(
        root_path,
        &[
            "remote",
            "set-url",
            "origin",
            "https://other.example/acme/repo.git"
        ]
    ));
    assert!(scoped_open_pr_maps(&db, &root).is_none());
    assert!(thegn_core::util::git_ok(
        root_path,
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/acme/repo.git"
        ]
    ));
    db.put_pr_branch_cache(&root, &serde_json::to_string(&vec![row]).unwrap())
        .unwrap();
    assert!(
        scoped_open_pr_maps(&db, &root).is_none(),
        "legacy arrays have no producer scope"
    );
}

#[test]
fn auto_clean_refuses_a_target_origin_change_before_and_during_state_lookup() {
    use thegn_core::forge::model::{PrBranchCache, PrHeader, repo_identity_from_remote_url};
    let dir = tempfile::tempdir().unwrap();
    let (root, target) =
        git_repo_with_linked_worktree(&dir.path().join("repo"), &dir.path().join("feat"));
    let root_path = std::path::Path::new(&root);
    let target_path = std::path::Path::new(&target);
    for args in [
        vec![
            "remote",
            "add",
            "origin",
            "https://github.com/acme/repo.git",
        ],
        vec!["config", "extensions.worktreeConfig", "true"],
        // Remote URLs are multi-valued: a worktree-local URL does not replace
        // the first shared URL. Give each checkout its own effective origin.
        vec![
            "config",
            "--worktree",
            "remote.origin.url",
            "https://github.com/acme/repo.git",
        ],
        vec!["config", "--local", "--unset-all", "remote.origin.url"],
    ] {
        assert!(thegn_core::util::git_ok(root_path, &args));
    }
    let set_target_origin = |url: &str| {
        assert!(thegn_core::util::git_ok(
            target_path,
            &["config", "--worktree", "remote.origin.url", url]
        ));
        assert_eq!(
            thegn_core::util::git_out(target_path, &["remote", "get-url", "origin"]).as_deref(),
            Some(url)
        );
        assert_eq!(
            thegn_core::util::git_out(root_path, &["remote", "get-url", "origin"]).as_deref(),
            Some("https://github.com/acme/repo.git")
        );
    };
    let db = thegn_core::db::Db::open_memory().unwrap();
    db.put_worktree("repo/feat", &root, &target, "feat", None, None)
        .unwrap();
    let source = repo_identity_from_remote_url("https://github.com/acme/repo").unwrap();
    let feed = PrBranchCache {
        source_repo: source.clone(),
        rows: vec![PrHeader {
            number: 7,
            head_ref: "feat".into(),
            state: "OPEN".into(),
            url: "https://github.com/acme/repo/pull/7".into(),
            is_draft: false,
        }],
    };
    db.put_pr_branch_cache(&root, &serde_json::to_string(&feed).unwrap())
        .unwrap();
    let artifacts = target_path.join("target");
    std::fs::create_dir(&artifacts).unwrap();
    let sentinel = artifacts.join("keep-me");
    std::fs::write(&sentinel, "build artifacts").unwrap();
    let cfg = thegn_core::config::DiskConfig {
        auto_clean_on_merge: true,
        clean_on_pr_closed: true,
        ..Default::default()
    };
    set_target_origin("https://github.com/other/repo.git");
    let mut lookups = 0;
    maybe_clean_merged_worktrees_with_state(&db, root_path, &root, &[], &source, &cfg, |_, _| {
        lookups += 1;
        Some("MERGED".into())
    });
    assert_eq!(
        lookups, 0,
        "a foreign origin must not be queried as this PR"
    );
    assert!(sentinel.exists());
    set_target_origin("https://github.com/acme/repo.git");
    maybe_clean_merged_worktrees_with_state(
        &db,
        root_path,
        &root,
        &[],
        &source,
        &cfg,
        |_, branch| {
            lookups += 1;
            assert_eq!(branch, "feat");
            set_target_origin("https://github.com/other/repo.git");
            Some("MERGED".into())
        },
    );
    assert_eq!(lookups, 1);
    assert!(
        sentinel.exists(),
        "a scope change during the provider request must prevent cleanup"
    );
}

/// THE-516: two legacy registry rows sharing one slugged tab are quarantined —
/// neither is surfaced for tab-keyed routing — while a same-named tab in a
/// DIFFERENT repository and the uncontested rows are unaffected.
#[test]
fn ambiguous_legacy_tabs_are_quarantined_from_the_registry_list() {
    use thegn_core::store::WorkspaceStore;
    let db = thegn_core::db::Db::open_memory().unwrap();
    db.put_worktree("app/feat-a", "/r/app", "/wt/one", "feat/a", None, None)
        .unwrap();
    db.put_worktree("app/feat-a", "/r/app", "/wt/two", "feat-a", None, None)
        .unwrap();
    db.put_worktree("app/feat-a", "/r/other", "/wt/three", "feat-a", None, None)
        .unwrap();
    let rows = db.worktrees().unwrap();
    let ambiguous = super::ambiguous_registry_tabs(&rows);
    assert_eq!(ambiguous.len(), 1);
    assert!(ambiguous.contains(&("/r/app".to_string(), "app/feat-a".to_string())));
}

/// Rows with an empty repo root or tab name carry no legacy tab key: several
/// of them must not read as an ambiguous claim, or every hydrate pass warns
/// and rewrites the quarantine stamp.
#[test]
fn rows_with_empty_repo_root_or_tab_name_are_never_ambiguous() {
    use thegn_core::store::WorkspaceStore;
    let db = thegn_core::db::Db::open_memory().unwrap();
    db.put_worktree("", "/r/app", "/wt/one", "one", None, None)
        .unwrap();
    db.put_worktree("", "/r/app", "/wt/two", "two", None, None)
        .unwrap();
    db.put_worktree("app/x", "", "/wt/three", "three", None, None)
        .unwrap();
    db.put_worktree("app/x", "", "/wt/four", "four", None, None)
        .unwrap();
    let rows = db.worktrees().unwrap();
    assert_eq!(rows.len(), 4, "fixture rows must all be stored");
    assert!(super::ambiguous_registry_tabs(&rows).is_empty());
}

/// Minimal pipeline rows have no legacy tab identity and must not produce a
/// quarantine warning or stamp during the hydrate registry pass.
#[test]
fn empty_pipeline_registry_rows_do_not_warn_or_write_quarantine() {
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex};
    use thegn_core::store::WorkspaceStore;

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

    let db = thegn_core::db::Db::open_memory().unwrap();
    for (index, path) in ["/pipeline/one", "/pipeline/two", "/pipeline/three"]
        .iter()
        .enumerate()
    {
        db.set_worktree_env(path, "pipeline").unwrap();
        assert_eq!(index + 1, db.worktrees().unwrap().len());
    }

    let capture = Capture(Arc::new(Mutex::new(Vec::new())));
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .without_time()
        .with_ansi(false)
        .with_writer(capture.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        let (listed, _) =
            super::db_worktree_list_with_snapshot(&db, &thegn_core::config::Config::default());
        assert!(listed.is_empty(), "empty tab names are not sidebar tabs");
    });

    let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(
        !log.contains("quarantined ambiguous legacy tab"),
        "empty pipeline rows must not be reported as ambiguous: {log}"
    );
    assert!(
        db.quarantined_worktree_rows().unwrap().is_empty(),
        "empty pipeline rows must not receive quarantine stamps"
    );
}

/// THE-516: `db_worktree_list` omits EXACTLY the contested rows (so nothing
/// routes to an arbitrary claimant), keeps every other row, deletes nothing,
/// and stamps the contested rows so the startup notice and `thegn doctor` can
/// report the worktrees that are missing from the sidebar.
#[test]
fn db_worktree_list_omits_only_contested_rows_and_stamps_them() {
    use thegn_core::store::WorkspaceStore;
    let scratch = std::env::temp_dir().join(format!(
        "tg-hydrate-quarantine-{}-{}",
        std::process::id(),
        thegn_core::util::now()
    ));
    let paths: Vec<String> = ["one", "two", "three", "solo"]
        .iter()
        .map(|name| {
            let path = scratch.join(name);
            std::fs::create_dir_all(&path).unwrap();
            path.to_string_lossy().into_owned()
        })
        .collect();
    let db = thegn_core::db::Db::open_memory().unwrap();
    // `feat/a` and `feat-a` both slugged to `app/feat-a` before THE-516.
    db.put_worktree("app/feat-a", "/r/app", &paths[0], "feat/a", None, None)
        .unwrap();
    db.put_worktree("app/feat-a", "/r/app", &paths[1], "feat-a", None, None)
        .unwrap();
    // Same tab text, different repository: not contested.
    db.put_worktree("app/feat-a", "/r/other", &paths[2], "feat-a", None, None)
        .unwrap();
    db.put_worktree("app/solo", "/r/app", &paths[3], "solo", None, None)
        .unwrap();

    let listed = super::db_worktree_list(&db, &thegn_core::config::Config::default());
    let shown: Vec<&str> = listed.iter().map(|w| w.path.as_str()).collect();
    assert_eq!(
        shown,
        vec![paths[3].as_str(), paths[2].as_str()],
        "exactly the two contested rows are withheld from routing"
    );
    assert_eq!(
        db.worktrees().unwrap().len(),
        4,
        "no registry row is deleted"
    );
    assert_eq!(
        db.quarantined_worktree_rows().unwrap(),
        {
            let mut expect = vec![
                (
                    paths[0].clone(),
                    super::QUARANTINE_AMBIGUOUS_TAB.to_string(),
                ),
                (
                    paths[1].clone(),
                    super::QUARANTINE_AMBIGUOUS_TAB.to_string(),
                ),
            ];
            expect.sort();
            expect
        },
        "contested rows are stamped so doctor/startup can report them"
    );
    // The stamp is reconciled, not sticky: removing one claimant clears it.
    db.del_worktree(&paths[1]).unwrap();
    let listed = super::db_worktree_list(&db, &thegn_core::config::Config::default());
    assert_eq!(listed.len(), 3, "the surviving claimant comes back");
    assert!(db.quarantined_worktree_rows().unwrap().is_empty());
    // best-effort: test cleanup
    let _ = std::fs::remove_dir_all(&scratch);
}

/// THE-706 regression guard. `build_model` runs on every hydration, including
/// the 5 s safety-net ticker while the TUI is idle, and the file's standing
/// rule is that the steady state spawns NO subprocess. Reconciling the
/// registry's stale `branch` column against git must therefore be an in-process
/// read: this fails if `db_worktree_list_with_snapshot` shells out (the first
/// cut ran one `git worktree list` per repo root every tick). A remote row must
/// not exec ssh either: it has no bridge here, so it is `Unavailable`.
/// Run under nextest: `git_spawn_count` is process-global.
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture: blocking git in a temp repo, never on the event loop"
)]
#[test]
fn warm_hydration_of_local_rows_spawns_no_git_subprocess() {
    use thegn_core::store::WorkspaceStore;
    let temp = tempfile::TempDir::new().unwrap();
    let repo = temp.path().join("repo");
    let linked = temp.path().join("linked");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = thegn_core::util::git_cmd(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "user.email", "test@example.invalid"]);
    std::fs::write(repo.join("f"), "x\n").unwrap();
    git(&repo, &["add", "f"]);
    git(
        &repo,
        &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"],
    );
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "created",
            linked.to_str().unwrap(),
        ],
    );
    // The branch moved after creation; the registry still says `created`.
    git(&linked, &["checkout", "-q", "-b", "moved"]);

    let db = thegn_core::db::Db::open_memory().unwrap();
    let repo_s = repo.to_string_lossy().into_owned();
    let linked_s = linked.to_string_lossy().into_owned();
    db.put_worktree("app/created", &repo_s, &linked_s, "created", None, None)
        .unwrap();
    // A remote row (unreachable host): hydration must never exec ssh for it.
    let remote_path = "/srv/remote-wt";
    let location =
        thegn_core::remote::GitLoc::remote_db_string("nonexistent.invalid", 22, false, remote_path);
    db.put_worktree(
        "app/remote",
        &repo_s,
        remote_path,
        "remote-reg",
        Some(&location),
        None,
    )
    .unwrap();

    let before = thegn_svc::git::git_spawn_count();
    let (listed, observed) =
        super::db_worktree_list_with_snapshot(&db, &thegn_core::config::Config::default());
    let after = thegn_svc::git::git_spawn_count();
    assert_eq!(
        after - before,
        0,
        "hydration spawned a git subprocess in the steady state"
    );
    assert_eq!(
        observed[&linked_s],
        crate::worktree_snapshot::BranchObservation::Unavailable,
        "uncached rows are not read during sidebar hydration"
    );
    let shown = listed.iter().find(|w| w.path == linked_s).unwrap();
    assert_eq!(shown.branch, "created", "registry label is the fallback");
    assert_eq!(
        observed[remote_path],
        crate::worktree_snapshot::BranchObservation::Unavailable,
        "an un-bridged remote row is never read from hydration"
    );
}

#[test]
fn branch_list_load_distinguishes_cache_fetch_failure_backoff_and_pending() {
    use crate::hydrate::branch_list_load;
    use crate::panel::gitui::DocLoad;
    use thegn_core::gitrefs::BranchInfo;

    let branch = BranchInfo {
        name: "main".into(),
        is_head: true,
        upstream: None,
        ahead: 0,
        behind: 0,
        upstream_gone: false,
        sha: String::new(),
        date: 0,
        subject: String::new(),
    };
    assert_eq!(branch_list_load(false, None, true, false), DocLoad::Ready);
    assert_eq!(
        branch_list_load(false, Some(&Ok(vec![branch])), false, false),
        DocLoad::Ready
    );
    assert_eq!(
        branch_list_load(true, Some(&Err("git unavailable".into())), false, false),
        DocLoad::Failed("git unavailable".into())
    );
    assert_eq!(
        branch_list_load(
            true,
            Some(&Err("git unavailable\nfatal: details".into())),
            false,
            false
        ),
        DocLoad::Failed("git unavailable".into())
    );
    assert_eq!(
        branch_list_load(false, None, false, true),
        DocLoad::Failed("branch list unavailable; retrying".into())
    );
    assert_eq!(
        branch_list_load(false, None, false, false),
        DocLoad::Pending
    );
}

#[test]
fn typed_branch_ref_failure_does_not_report_local_list_as_ready() {
    use crate::hydrate::{branch_list_load, branch_refs_load};
    use crate::panel::gitui::DocLoad;

    let local_load = branch_list_load(false, None, true, false);
    let load = branch_refs_load(Some(&"typed refs unavailable".to_string()));

    assert_eq!(local_load, DocLoad::Ready);
    assert_eq!(load, Some(DocLoad::Failed("typed refs unavailable".into())));
}

#[test]
fn glyph_scan_preserves_binary_diff_counts() {
    let (row, clean) = merge_glyph_scan(
        None,
        Ok(true),
        Ok(None),
        Ok(Some("feat".into())),
        "/repo".into(),
        Ok((
            thegn_svc::git::DiffCount::Binary,
            thegn_svc::git::DiffCount::Binary,
        )),
        Ok(Some((
            thegn_svc::git::DiffCount::Binary,
            thegn_svc::git::DiffCount::Binary,
        ))),
        Ok(false),
        Ok(thegn_svc::git::BranchMeta::default()),
    );

    assert!(clean);
    assert_eq!(row.add, thegn_svc::git::DiffCount::Binary);
    assert_eq!(row.del, thegn_svc::git::DiffCount::Binary);
    assert_eq!(
        row.branch_diff,
        Some((
            thegn_svc::git::DiffCount::Binary,
            thegn_svc::git::DiffCount::Binary
        ))
    );
}

#[test]
fn an_idle_tick_with_no_event_rescans_nothing() {
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    let tick = Duration::from_secs(5);
    let ttls = crate::hydrate_tuning::glyph_ttls_from(None, None, Duration::from_millis(300), tick);
    let started = Instant::now();
    let paths: Vec<String> = (0..35)
        .map(|index| format!("/worktrees/row-{index}"))
        .collect();
    let row = glyph_row(true, 0, 0, Some("main"), "/repo", 0, 0, None);
    let cache: HashMap<String, (GlyphRow, Instant)> = paths
        .iter()
        .cloned()
        .map(|path| (path, (row.clone(), started)))
        .collect();
    let no_locations = HashMap::new();
    let no_activity = HashMap::new();

    let earliest_due = paths
        .iter()
        .map(|path| crate::hydrate_tuning::jittered(ttls.safety, std::path::Path::new(path)))
        .min()
        .unwrap();
    for elapsed in (5..)
        .step_by(5)
        .map(Duration::from_secs)
        .take_while(|elapsed| *elapsed < earliest_due)
    {
        let (to_scan, _, _) = partition_glyph_paths(
            &paths,
            &cache,
            &no_locations,
            GlyphPartitionConfig {
                active_path: None,
                busy_paths: &std::collections::HashSet::new(),
                active_print_unchanged: false,
                gate_remote_scans: false,
                now: started + elapsed,
                ttls: &ttls,
                since_active: &no_activity,
                fingerprint_changed: &std::collections::HashSet::new(),
                since_ref_move: None,
            },
        );
        assert!(
            to_scan.is_empty(),
            "unexpected scans at {elapsed:?}: {to_scan:?}"
        );
    }
}

#[test]
fn partition_scans_only_rows_with_a_changed_fingerprint_before_safety() {
    use std::collections::{HashMap, HashSet};
    use std::time::{Duration, Instant};

    let now = Instant::now();
    let ttls = crate::hydrate_tuning::glyph_ttls_from(
        None,
        None,
        Duration::from_millis(300),
        Duration::from_secs(5),
    );
    let paths: Vec<String> = (0..35)
        .map(|index| format!("/worktrees/cached-{index}"))
        .collect();
    let row = glyph_row(true, 0, 0, Some("main"), "/repo", 0, 0, None);
    let cached_at = now - Duration::from_secs(121);
    let cache: HashMap<String, (GlyphRow, Instant)> = paths
        .iter()
        .cloned()
        .map(|path| (path, (row.clone(), cached_at)))
        .collect();
    let may_scan = HashMap::new();
    let no_activity = HashMap::new();
    let no_changes = HashSet::new();
    let (to_scan, _, _) = partition_glyph_paths(
        &paths,
        &cache,
        &may_scan,
        GlyphPartitionConfig {
            active_path: None,
            busy_paths: &no_changes,
            active_print_unchanged: false,
            gate_remote_scans: false,
            now,
            ttls: &ttls,
            since_active: &no_activity,
            fingerprint_changed: &no_changes,
            since_ref_move: None,
        },
    );
    assert!(
        to_scan.is_empty(),
        "quiet cached rows should wait for safety"
    );

    let changed = HashSet::from([paths[7].clone()]);
    let (to_scan, _, _) = partition_glyph_paths(
        &paths,
        &cache,
        &may_scan,
        GlyphPartitionConfig {
            active_path: None,
            busy_paths: &no_changes,
            active_print_unchanged: false,
            gate_remote_scans: false,
            now,
            ttls: &ttls,
            since_active: &no_activity,
            fingerprint_changed: &changed,
            since_ref_move: None,
        },
    );
    assert_eq!(to_scan, vec![paths[7].clone()]);
}

#[test]
fn offscreen_idle_waits_for_safety_while_visible_rows_keep_the_busy_cadence() {
    use std::collections::{HashMap, HashSet};
    use std::time::{Duration, Instant};

    let now = Instant::now();
    let quiet = "/worktrees/offscreen-idle".to_string();
    let visible = "/worktrees/visible".to_string();
    let paths = vec![quiet.clone(), visible.clone()];
    let cached_at = now - Duration::from_secs(60);
    let row = glyph_row(true, 0, 0, Some("main"), "/repo", 0, 0, None);
    let cache = HashMap::from([
        (quiet.clone(), (row.clone(), cached_at)),
        (visible.clone(), (row, cached_at)),
    ]);
    let busy_paths = HashSet::from([visible.clone()]);
    let ttls = crate::hydrate_tuning::glyph_ttls_from(
        None,
        None,
        Duration::from_millis(300),
        Duration::from_secs(5),
    );
    let (to_scan, reused, _) = partition_glyph_paths(
        &paths,
        &cache,
        &HashMap::new(),
        GlyphPartitionConfig {
            active_path: None,
            busy_paths: &busy_paths,
            active_print_unchanged: false,
            gate_remote_scans: false,
            now,
            ttls: &ttls,
            since_active: &HashMap::new(),
            fingerprint_changed: &HashSet::new(),
            since_ref_move: None,
        },
    );

    assert_eq!(to_scan, vec![visible]);
    assert_eq!(reused.len(), 1);
    assert_eq!(reused[0].0, quiet);
}

#[test]
fn rows_never_all_expire_in_the_same_tick() {
    use std::collections::HashMap;
    use std::time::Duration;

    let ttls = crate::hydrate_tuning::glyph_ttls_from(
        None,
        None,
        Duration::from_millis(300),
        Duration::from_secs(5),
    );
    let paths: Vec<String> = (0..35)
        .map(|index| format!("/worktrees/row-{index}"))
        .collect();
    let mut idle_buckets = HashMap::new();
    let mut busy_buckets = HashMap::new();
    for path in paths {
        let path_ref = std::path::Path::new(&path);
        let idle_window = crate::hydrate_tuning::glyph_window(false, false, path_ref, &ttls);
        let busy_window = crate::hydrate_tuning::glyph_window(false, true, path_ref, &ttls);
        let idle_tick = idle_window.as_secs().div_ceil(5);
        let busy_tick = busy_window.as_secs().div_ceil(5);
        *idle_buckets.entry(idle_tick).or_insert(0usize) += 1;
        *busy_buckets.entry(busy_tick).or_insert(0usize) += 1;
    }

    assert!(idle_buckets.len() >= 6, "idle due ticks: {idle_buckets:?}");
    assert!(
        idle_buckets.values().all(|count| *count <= 9),
        "idle due ticks: {idle_buckets:?}"
    );
    assert!(
        busy_buckets.values().all(|count| *count < 35),
        "busy due ticks: {busy_buckets:?}"
    );
}

#[test]
fn glyph_scan_error_with_prior_keeps_typed_counts() {
    let prior = glyph_row(true, 4, 1, Some("feat"), "/repo", 42, 7, Some((310, 84)));
    let (row, clean) = merge_glyph_scan(
        Some(&prior),
        Ok(true),
        Ok(Some((4, 1))),
        Ok(Some("feat".into())),
        "/repo".into(),
        Err(()),
        Err(()),
        Ok(false),
        Err(()),
    );

    assert_eq!(row.add, thegn_svc::git::DiffCount::Exact(42));
    assert_eq!(row.del, thegn_svc::git::DiffCount::Exact(7));
    assert_eq!(row.branch_diff, prior.branch_diff);
    assert!(!clean);
}

#[test]
fn glyph_scan_branch_diff_error_preserves_prior_no_base() {
    let prior = glyph_row(true, 0, 0, Some("feat"), "/repo", 4, 1, None);
    let (row, clean) = merge_glyph_scan(
        Some(&prior),
        Ok(true),
        Ok(Some((0, 0))),
        Ok(Some("feat".into())),
        "/repo".into(),
        Ok((
            thegn_svc::git::DiffCount::Exact(4),
            thegn_svc::git::DiffCount::Exact(1),
        )),
        Err(()),
        Ok(false),
        Err(()),
    );

    assert_eq!(row.branch_diff, None);
    assert!(!clean);
}

#[test]
fn first_scan_row_requires_truthful_dirty_status() {
    assert!(keep_glyph_scan_row(false, false, true));
    assert!(keep_glyph_scan_row(false, true, false));
    assert!(keep_glyph_scan_row(true, false, false));
    assert!(!keep_glyph_scan_row(false, false, false));
}

fn idle_glyph_partition(
    active_print_unchanged: bool,
    changed: bool,
    cached: bool,
) -> (Vec<String>, Vec<(String, GlyphRow)>) {
    use std::collections::{HashMap, HashSet};
    use std::time::{Duration, Instant};

    let active = "/worktree/active".to_string();
    let now = Instant::now();
    let row = glyph_row(true, 0, 0, Some("main"), "/repo", 0, 0, None);
    let cache = if cached {
        HashMap::from([(active.clone(), (row, now - Duration::from_secs(10)))])
    } else {
        HashMap::new()
    };
    let fingerprint_changed = if changed {
        HashSet::from([active.clone()])
    } else {
        HashSet::new()
    };
    let ttls = crate::hydrate_tuning::glyph_ttls_from(
        None,
        None,
        Duration::from_millis(300),
        Duration::from_secs(5),
    );
    let (to_scan, reused, _) = partition_glyph_paths(
        std::slice::from_ref(&active),
        &cache,
        &HashMap::new(),
        GlyphPartitionConfig {
            active_path: Some(&active),
            busy_paths: &HashSet::new(),
            active_print_unchanged,
            gate_remote_scans: false,
            now,
            ttls: &ttls,
            since_active: &HashMap::new(),
            fingerprint_changed: &fingerprint_changed,
            since_ref_move: None,
        },
    );
    (to_scan, reused)
}

#[test]
fn idle_glyph_active_row_is_reused_while_the_print_is_unchanged() {
    let (to_scan, reused) = idle_glyph_partition(true, false, true);
    assert!(to_scan.is_empty());
    assert_eq!(reused.len(), 1);
    assert_eq!(reused[0].0, "/worktree/active");
}

#[test]
fn idle_glyph_active_row_rescans_when_the_print_moved() {
    let (to_scan, reused) = idle_glyph_partition(false, false, true);
    assert_eq!(to_scan, vec!["/worktree/active"]);
    assert!(reused.is_empty());
}

#[test]
fn idle_glyph_active_row_rescans_on_fingerprint_change_even_if_print_unchanged() {
    let (to_scan, reused) = idle_glyph_partition(true, true, true);
    assert_eq!(to_scan, vec!["/worktree/active"]);
    assert!(reused.is_empty());
}

#[test]
fn idle_glyph_active_row_without_a_cached_row_is_scanned() {
    let (to_scan, reused) = idle_glyph_partition(true, false, false);
    assert_eq!(to_scan, vec!["/worktree/active"]);
    assert!(reused.is_empty());
}

#[test]
fn idle_glyph_unchanged_flag_never_affects_background_rows() {
    use std::collections::{HashMap, HashSet};
    use std::time::{Duration, Instant};

    let active = "/worktree/active".to_string();
    let background = "/worktree/background".to_string();
    let now = Instant::now();
    let row = glyph_row(true, 0, 0, Some("main"), "/repo", 0, 0, None);
    let cache = HashMap::from([(background.clone(), (row, now - Duration::from_secs(10)))]);
    let ttls = crate::hydrate_tuning::glyph_ttls_from(
        Some(0),
        None,
        Duration::from_millis(300),
        Duration::from_secs(5),
    );
    for active_print_unchanged in [false, true] {
        let (to_scan, reused, _) = partition_glyph_paths(
            std::slice::from_ref(&background),
            &cache,
            &HashMap::new(),
            GlyphPartitionConfig {
                active_path: Some(&active),
                busy_paths: &HashSet::new(),
                active_print_unchanged,
                gate_remote_scans: false,
                now,
                ttls: &ttls,
                since_active: &HashMap::new(),
                fingerprint_changed: &HashSet::new(),
                since_ref_move: None,
            },
        );
        assert_eq!(to_scan, vec![background.clone()]);
        assert!(reused.is_empty());
    }
}

#[test]
fn across_skips_ci_cached_for_another_branch() {
    use thegn_core::store::{CacheStore, WorkspaceStore};

    let db = thegn_core::db::Db::open_memory().unwrap();
    db.put_worktree("app/c", "/repo", "/wt/none", "topic", None, None)
        .unwrap();
    let cache = serde_json::to_string(&thegn_core::ci::CiRunCache {
        runs: vec![thegn_core::ci::CiRun {
            id: "101".into(),
            state: thegn_core::ci::CiState::Fail,
            ..Default::default()
        }],
        context: String::new(),
        ..Default::default()
    })
    .unwrap();
    db.put_ci_cache("/wt/none", "old-topic", &cache).unwrap();
    let rows = db.worktrees().unwrap();
    let observed = std::collections::HashMap::from([(
        "/wt/none".to_string(),
        crate::worktree_snapshot::BranchObservation::Branch("topic".into()),
    )]);

    let across = across_from_rows(
        &db,
        &rows,
        None,
        &thegn_core::config::CiConfig::default(),
        &observed,
    );

    assert!(across.is_empty());
}

#[test]
fn across_keeps_ci_cached_for_the_current_branch() {
    use thegn_core::store::{CacheStore, WorkspaceStore};

    // A known provider context is required for a cached row to count as current.
    let gh_bin = tempfile::tempdir().unwrap();
    let _gh = thegn_core::testenv::EnvGuard::fake_gh_account(gh_bin.path(), "41");
    let repo = tempfile::tempdir().unwrap();
    for args in [
        &["init", "-q", "-b", "topic"][..],
        &["remote", "add", "origin", "https://github.com/o/b.git"][..],
    ] {
        assert!(
            ls_files_run_git(repo.path(), args)
                .unwrap()
                .status
                .success()
        );
    }
    let wt = repo.path().to_str().unwrap();
    let db = thegn_core::db::Db::open_memory().unwrap();
    db.put_worktree("app/c", "/repo", wt, "topic", None, None)
        .unwrap();
    let cache = serde_json::to_string(&thegn_core::ci::CiRunCache {
        runs: vec![thegn_core::ci::CiRun {
            id: "101".into(),
            state: thegn_core::ci::CiState::Fail,
            ..Default::default()
        }],
        context: "github:github.com/o/b#account:41".into(),
        ..Default::default()
    })
    .unwrap();
    db.put_ci_cache(wt, "topic", &cache).unwrap();
    let rows = db.worktrees().unwrap();
    let observed = std::collections::HashMap::from([(
        wt.to_string(),
        crate::worktree_snapshot::BranchObservation::Branch("topic".into()),
    )]);

    let across = across_from_rows(
        &db,
        &rows,
        None,
        &thegn_core::config::CiConfig::default(),
        &observed,
    );

    assert!(!across.is_empty());
}

#[test]
fn ls_files_nul_framed_keeps_a_newline_filename_once() {
    assert_eq!(
        tracked_files_from_ls_files(b"a\nb\0c.rs\0").unwrap(),
        vec!["a\nb", "c.rs"]
    );
}

#[test]
fn ls_files_nul_parser_rejects_lossy_or_malformed_paths() {
    for (output, expected) in [
        (&b"path"[..], "truncated NUL-framed"),
        (&b"a\0\0"[..], "empty path"),
        (&b"a\0a\0"[..], "duplicate path"),
        (&b"bad-\xff\0"[..], "non-UTF-8 path"),
    ] {
        let error = tracked_files_from_ls_files(output).unwrap_err().to_string();
        assert!(error.contains(expected), "{output:?}: {error}");
    }
}

#[test]
fn ls_files_nul_parser_enforces_record_and_path_budgets() {
    let long_path = vec![b'x'; MAX_TRACKED_FILE_PATH_BYTES + 1];
    let mut long_record = long_path;
    long_record.push(0);
    assert!(
        tracked_files_from_ls_files(&long_record)
            .unwrap_err()
            .to_string()
            .contains("path exceeds")
    );

    // Distinct paths: a repeated one is refused as a duplicate first.
    let mut too_many = Vec::new();
    for index in 0..=MAX_TRACKED_FILE_RECORDS {
        too_many.extend_from_slice(format!("p{index}").as_bytes());
        too_many.push(0);
    }
    assert!(
        tracked_files_from_ls_files(&too_many)
            .unwrap_err()
            .to_string()
            .contains("too many paths")
    );
}

#[test]
fn ls_files_local_and_remote_argv_is_nul_framed() {
    assert_eq!(ls_files_args(false), &["ls-files", "-z", "--deduplicate"]);
    assert_eq!(ls_files_args(true), &["ls-files", "-z", "--deduplicate"]);
}

#[expect(
    clippy::disallowed_methods,
    reason = "test drives and reaps a real git fixture"
)]
fn ls_files_run_git(dir: &std::path::Path, args: &[&str]) -> std::io::Result<std::process::Output> {
    thegn_core::util::git_cmd(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
}

#[test]
fn ls_files_real_git_lists_a_newline_filename_exactly() {
    if cfg!(windows) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    match ls_files_run_git(dir.path(), &["--version"]) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            tracing::info!("skipping real-git ls-files fixture: git is unavailable");
            return;
        }
        Err(error) => panic!("failed to start git: {error}"),
    }
    let init = ls_files_run_git(dir.path(), &["init", "-q"]).unwrap();
    assert!(init.status.success(), "git init failed: {:?}", init.stderr);
    std::fs::write(dir.path().join("a\nb"), b"newline path\n").unwrap();
    std::fs::write(dir.path().join("é.txt"), b"unicode path\n").unwrap();
    let add = ls_files_run_git(
        dir.path(),
        &["-c", "commit.gpgsign=false", "add", "--", "a\nb", "é.txt"],
    )
    .unwrap();
    assert!(add.status.success(), "git add failed: {:?}", add.stderr);
    let listed = ls_files_run_git(dir.path(), ls_files_args(false)).unwrap();
    assert!(
        listed.status.success(),
        "git ls-files failed: {:?}",
        listed.stderr
    );
    let mut paths = tracked_files_from_ls_files(&listed.stdout).unwrap();
    paths.sort();
    assert_eq!(paths, vec!["a\nb", "é.txt"]);
}

#[test]
fn startup_registration_read_error_never_registers() {
    let registration = startup_registration(Err(anyhow::anyhow!("database is locked")), true);
    match &registration {
        StartupRegistration::Unknown(reason) => {
            assert!(reason.contains("database is locked"));
        }
        other => panic!("expected an unknown removal record, got {other:?}"),
    }
    assert_ne!(registration, StartupRegistration::Register);
}

#[test]
fn startup_registration_removed_workspace_is_not_registered() {
    assert_eq!(
        startup_registration(Ok(true), true),
        StartupRegistration::Removed
    );
}

#[test]
fn startup_registration_live_workspace_is_registered() {
    assert_eq!(
        startup_registration(Ok(false), true),
        StartupRegistration::Register
    );
}

#[test]
fn startup_registration_missing_dir_is_never_registered() {
    assert_eq!(
        startup_registration(Ok(false), false),
        StartupRegistration::NotADir
    );
    assert_eq!(
        startup_registration(Ok(true), false),
        StartupRegistration::NotADir
    );
    assert_eq!(
        startup_registration(Err(anyhow::anyhow!("x")), false),
        StartupRegistration::NotADir
    );
}

#[test]
fn unreadable_env_chips_mark_the_chip_unknown() {
    let cfg = thegn_core::config::Config {
        env: std::collections::BTreeMap::from([(
            "m0".into(),
            thegn_core::config::EnvConfig {
                placement: thegn_core::config::PlacementMode::Provider,
                ..thegn_core::config::EnvConfig::default()
            },
        )]),
        ..thegn_core::config::Config::default()
    };
    let (kind, label, backend) = unreadable_env_chips(&cfg, Some("database is locked")).unwrap();
    assert_eq!(kind.as_deref(), Some("env?"));
    assert!(label.unwrap().contains("database is locked"));
    assert!(backend.is_empty());
    assert!(unreadable_env_chips(&cfg, None).is_none());
}

#[test]
fn unreadable_env_chips_keep_a_local_only_config() {
    assert!(
        unreadable_env_chips(
            &thegn_core::config::Config::default(),
            Some("database is locked"),
        )
        .is_none()
    );
}

/// Hydration classifies external worktrees from the repo root, thegn's
/// checkout layout and the trusted `[project.<slug>] worktree_roots` (tilde
/// expanded), with no I/O.
#[test]
fn row_is_external_honours_layout_and_worktree_roots() {
    let mut cfg = thegn_core::config::Config {
        worktrees_dir: "/wt".into(),
        worktree_mode: thegn_core::config::WorktreeMode::Global,
        ..Default::default()
    };
    let mut cache = std::collections::HashMap::new();
    let mut ext = |path: &str, folder: Option<i64>, cfg: &thegn_core::config::Config| {
        row_is_external("/src/app", path, folder, cfg, &mut cache)
    };
    assert!(!ext("/wt/app/feat--1", None, &cfg));
    assert!(!ext("/src/app", None, &cfg));
    assert!(ext("/agents/app/x", None, &cfg));
    assert!(!ext("/agents/app/x", Some(1), &cfg));

    // A bound project block's `worktree_roots` adopts the directory. The roots
    // are cached per repo root, so classify with a fresh cache.
    cfg.workspace.insert(
        "app".into(),
        thegn_core::config::WorkspaceConfig {
            repo_path: Some("/src/app".into()),
            worktree_roots: vec!["/agents".into(), "  ".into()],
            ..Default::default()
        },
    );
    let mut cache = std::collections::HashMap::new();
    assert!(!row_is_external(
        "/src/app",
        "/agents/app/x",
        None,
        &cfg,
        &mut cache
    ));
    assert!(row_is_external(
        "/src/app",
        "/agents2/x",
        None,
        &cfg,
        &mut cache
    ));
}

#[test]
fn files_load_from_table() {
    use crate::panel::gitui::DocLoad;
    let reason = "git ls-files exited 128".to_string();
    assert_eq!(files_load_from(None), DocLoad::Pending);
    assert_eq!(files_load_from(Some(Ok(()))), DocLoad::Ready);
    assert_eq!(
        files_load_from(Some(Err(&reason))),
        DocLoad::Failed(reason.clone())
    );
}

#[cfg(target_os = "linux")]
#[test]
fn ls_files_supervisor_stops_overflow_and_closes_inherited_stderr_promptly() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("producer.pid");
    let script = format!(
        "echo $$ > '{}'; sleep 30 >&2 & exec yes x",
        pid_file.display()
    );
    let loc = thegn_core::remote::GitLoc::Provider {
        control_prefix: vec!["/bin/sh".into(), "-c".into(), script],
        path: "/workspace".into(),
    };
    let started = Instant::now();
    let error = bounded_ls_files_output(&loc).unwrap_err();
    assert_eq!(
        error.to_string(),
        "git ls-files output exceeds the path-list byte limit"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "overflow must not wait for a descendant holding stderr open"
    );
    let pid = std::fs::read_to_string(pid_file).unwrap();
    assert!(
        !std::path::Path::new("/proc").join(pid.trim()).exists(),
        "supervisor must reap the direct producer process"
    );
}

#[test]
fn workspace_list_gives_the_sessions_own_fallback_its_root() {
    let db = thegn_core::db::Db::open_memory().unwrap();
    db.put_workspace("/r/beta", "beta", "repo").unwrap();
    let session = Session {
        id: "/r/app".into(),
        worktrees: vec![WorktreeGroup::new("app/home", GroupKind::Home, "/r/app")],
        active: 0,
    };
    let list = workspace_list(&session, Some(&db));
    let app = list
        .iter()
        .find(|w| w.0 == "app")
        .expect("own fallback listed");
    assert_eq!(app.3, "/r/app");
    let beta = list.iter().find(|w| w.0 == "beta").unwrap();
    assert_eq!(beta.3, "/r/beta");
}
#[test]
fn my_work_branch_evidence_requires_a_matching_tracker_issue_key() {
    assert!(super::branch_names_issue("the-3036-fix", "THE-3036"));
    assert!(super::branch_names_issue("the-123/the-12", "THE-12"));
    assert!(!super::branch_names_issue("the-1/xthe-12", "THE-12"));
    assert!(super::branch_names_issue("fix-the-12", "THE-12"));
    assert!(super::branch_names_issue("ops-123/the-12", "THE-12"));
    assert!(super::branch_names_issue("feature/the-12-fix", "THE-12"));
    assert!(!super::branch_names_issue(
        "release-2026.12",
        "RELEASE-2026"
    ));
    assert!(!super::branch_names_issue("the-3036-fix", "THE-3037"));
}
#[test]
fn forget_requires_confirmed_absence_and_accepts_git_listed_remnants() {
    let root = tempfile::tempdir().expect("temporary root");
    let remnant = root.path().join("remnant");
    std::fs::create_dir(&remnant).expect("create remnant");
    assert!(crate::hydrate::confirmed_gone_forget(
        remnant.to_str().expect("utf8 path"),
        root.path().to_str().expect("utf8 root"),
        Some(true),
    ));
    assert!(!crate::hydrate::confirmed_gone_forget(
        remnant.to_str().expect("utf8 path"),
        root.path().to_str().expect("utf8 root"),
        None,
    ));

    let live = root.path().join("live");
    std::fs::create_dir(&live).expect("create live checkout");
    std::fs::write(live.join(".git"), "gitdir: ../.git/worktrees/live").expect("git marker");
    assert!(!crate::hydrate::confirmed_gone_forget(
        live.to_str().expect("utf8 path"),
        root.path().to_str().expect("utf8 root"),
        Some(false),
    ));

    let missing = root.path().join("missing");
    let missing = missing.to_str().expect("utf8 path");
    let repo = root.path().to_str().expect("utf8 root");
    assert!(crate::hydrate::confirmed_gone_forget(
        missing,
        repo,
        Some(false)
    ));
    assert!(!crate::hydrate::confirmed_gone_forget(
        missing,
        repo,
        Some(true)
    ));
    assert!(!crate::hydrate::confirmed_gone_forget(missing, repo, None));
    assert!(!crate::hydrate::confirmed_gone_forget(
        "/bad\0path",
        repo,
        Some(false)
    ));
}

#[test]
fn notification_scope_is_per_hydrated_panel() {
    // Lives here, not in hydrate_feed.rs: the UI-writer ratchet scans non-test
    // sources, and this fixture seeds worktree rows.
    use thegn_core::store::{NotificationStore, WorkspaceStore};

    let db = thegn_core::db::Db::open_memory().unwrap();
    db.put_worktree("pane-a", "/repo-a", "/repo-a/wt", "main", None, None)
        .unwrap();
    db.put_worktree("pane-b", "/repo-b", "/repo-b/wt", "main", None, None)
        .unwrap();
    db.put_notification("assigned", "A-1", "repo a", "/repo-a/wt")
        .unwrap();
    db.put_notification("assigned", "B-1", "repo b", "/repo-b/wt")
        .unwrap();

    let config = thegn_core::config::Config::default();
    let mut pane_a = crate::panel::PanelData::default();
    let mut pane_b = crate::panel::PanelData::default();
    let scope_a = crate::panel::scope::PanelScope::default();
    let scope_b = crate::panel::scope::PanelScope::default();
    crate::hydrate_feed::populate_notifications(
        &db,
        std::path::Path::new("/repo-a"),
        &config,
        &scope_a,
        &mut pane_a,
    );
    crate::hydrate_feed::populate_notifications(
        &db,
        std::path::Path::new("/repo-b"),
        &config,
        &scope_b,
        &mut pane_b,
    );
    assert_eq!(pane_a.notifications.len(), 1);
    assert_eq!(pane_a.notifications[0].source_ref, "A-1");
    assert_eq!(pane_b.notifications.len(), 1);
    assert_eq!(pane_b.notifications[0].source_ref, "B-1");

    let mut widened_a = crate::panel::PanelData::default();
    let widened_scope = crate::panel::scope::PanelScope {
        system_all: true,
        ..Default::default()
    };
    crate::hydrate_feed::populate_notifications(
        &db,
        std::path::Path::new("/repo-a"),
        &config,
        &widened_scope,
        &mut widened_a,
    );
    assert_eq!(widened_a.notifications.len(), 2);
    assert_eq!(pane_b.notifications.len(), 1);
    assert_eq!(pane_b.notifications[0].source_ref, "B-1");
}

/// Ask for a refresh the way the event loop does, with no waker or heal gate.
fn ask_for_refresh() -> tokio_mpsc::UnboundedReceiver<(u64, FrameModel)> {
    let (tx, rx) = tokio_mpsc::unbounded_channel();
    request_model_refresh(
        tx,
        7,
        Session::default(),
        None,
        HydrateHints::default(),
        None,
    );
    rx
}

#[tokio::test(flavor = "multi_thread")]
async fn request_model_refresh_is_a_noop_in_remote_mode() {
    let _remote = crate::remote_mode::set_for_test();
    let mut rx = ask_for_refresh();
    // The only sender went into the call. A closed, empty channel means it was
    // dropped there: no worker holds one, so no model can arrive later either.
    assert!(matches!(
        rx.try_recv(),
        Err(tokio_mpsc::error::TryRecvError::Disconnected)
    ));
}

#[test]
fn request_model_refresh_builds_a_model_in_local_mode() {
    let _state = crate::testenv::IsolatedState::new();
    let rt = tokio::runtime::Runtime::new().expect("test runtime");
    let (generation, _model) = rt
        .block_on(async {
            let mut rx = ask_for_refresh();
            tokio::time::timeout(std::time::Duration::from_secs(30), rx.recv()).await
        })
        .expect("a local refresh answers")
        .expect("with a model");
    assert_eq!(generation, 7);
}

#[test]
fn a_remote_client_starts_with_an_empty_session_and_no_database() {
    let state = crate::testenv::IsolatedState::new();
    let _remote = crate::remote_mode::set_for_test();
    let (session, seeded, db) = load_or_seed_session_with_db(
        std::path::Path::new("/"),
        &thegn_core::config::Config::default(),
    );
    assert!(session.worktrees.is_empty() && !seeded && db.is_none());
    assert!(!state.state_home().join("thegn/thegn.db").exists());
}
