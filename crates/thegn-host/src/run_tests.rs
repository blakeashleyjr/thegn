use super::*;
use crate::hydrate::load_or_seed_session;
use thegn_svc::git::GitBackend;

fn admitted_log_config(dir: &std::path::Path) -> thegn_core::config_admission::AdmittedConfig {
    use thegn_core::config::{Config, EnvSource, PathExpansionContext};
    use thegn_core::config_admission::{AdmissionInputs, SourceInput, admit};
    use thegn_core::host_definition_snapshot::HostDefinitionsSnapshot;

    let body = format!(
        "[log]\nfile = true\ndir = {:?}\nrotation_size_mb = 1\nmax_files = 2\n",
        dir.to_string_lossy()
    );
    struct EmptyEnv;
    impl EnvSource for EmptyEnv {
        fn get(&self, _key: &str) -> Option<String> {
            None
        }
    }
    let env = EmptyEnv;
    let hosts = HostDefinitionsSnapshot::empty(thegn_core::db::SCHEMA_VERSION);
    let paths = PathExpansionContext::from_home(std::env::temp_dir());
    admit(AdmissionInputs {
        defaults: Config::default(),
        base: SourceInput::bytes("base", false, body.as_bytes()),
        profile: None,
        env: &env,
        overrides: &[],
        hosts: &hosts,
        paths: &paths,
    })
    .expect("valid admitted logging configuration")
}

#[test]
fn host_logging_preserves_admitted_file_sink_settings() {
    let configured = thegn_core::config::LogConfig {
        file: true,
        dir: "/tmp/thegn-host-log-test".into(),
        rotation_size_mb: 17,
        max_files: 9,
        ..thegn_core::config::LogConfig::default()
    };

    let resolved = super::host_log_config(&configured, false);
    assert!(resolved.file);
    assert_eq!(resolved.dir, configured.dir);
    assert_eq!(resolved.rotation_size_mb, 17);
    assert_eq!(resolved.max_files, 9);
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test re-runs its own test binary as a bounded child"
)]
fn host_logger_initialization_uses_admitted_settings_and_rotates() {
    const CHILD_DIR: &str = "THEGN_HOST_LOG_TEST_DIR";
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        let admitted = admitted_log_config(std::path::Path::new(&dir));
        super::install_host_logger(&admitted, false);
        tracing::info!(target: "thegn::startup", "host logger integration marker");
        return;
    }

    let compact_run: String = include_str!("run.rs").split_whitespace().collect();
    assert!(compact_run.contains("install_host_logger(admitted.as_ref(),"));
    let dir = tempfile::tempdir().unwrap();
    let active = dir.path().join("thegn.log");
    let mut oversized = std::fs::File::create(&active).unwrap();
    use std::io::Write as _;
    oversized.write_all(&vec![b'x'; 1024 * 1024 + 1]).unwrap();
    drop(oversized);

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "run::tests::host_logger_initialization_uses_admitted_settings_and_rotates",
            "--nocapture",
        ])
        .env(CHILD_DIR, dir.path())
        .env_remove("THEGN_LOG")
        .env_remove("THEGN_LOG_LEVEL")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "host logger child failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        std::fs::read_to_string(&active)
            .unwrap()
            .contains("host logger integration marker")
    );
    assert_eq!(
        std::fs::metadata(dir.path().join("thegn.log.1"))
            .unwrap()
            .len(),
        1024 * 1024 + 1
    );
}

#[test]
fn host_logging_filter_request_enables_file_sink() {
    let configured = thegn_core::config::LogConfig::default();
    assert!(!super::host_log_config(&configured, false).file);
    assert!(super::host_log_config(&configured, true).file);
}

#[test]
fn commit_page_acceptance_drops_in_flight_ref_changes_even_at_same_tip() {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        #[expect(clippy::disallowed_methods, reason = "test fixture git")]
        let output = thegn_core::util::git_cmd(dir.path())
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.test")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.test")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(dir.path().join("history.txt"), "one\n").unwrap();
    git(&["add", "history.txt"]);
    git(&["commit", "-q", "-m", "one"]);
    std::fs::write(dir.path().join("history.txt"), "two\n").unwrap();
    git(&["commit", "-q", "-am", "two"]);
    let captured_tip = git(&["rev-parse", "HEAD"]);
    let loc = thegn_core::remote::GitLoc::for_worktree(dir.path());
    let initial_checkout =
        super::parse_commit_checkout(&git(&["status", "--porcelain=v2", "--branch"])).unwrap();
    assert_eq!(initial_checkout, (captured_tip.clone(), "main".into()));
    let in_flight_page = thegn_svc::git::CliGit
        .log_commits_page(&loc, &captured_tip, 1, 80)
        .unwrap();
    assert_eq!(in_flight_page.len(), 1);

    git(&["branch", "same-tip"]);
    git(&["checkout", "-q", "same-tip"]);
    let same_tip_other_branch =
        super::parse_commit_checkout(&git(&["status", "--porcelain=v2", "--branch"])).unwrap();
    assert_eq!(same_tip_other_branch.0, captured_tip);
    assert!(!crate::panel::gitui::commit_page_is_current(
        &initial_checkout.0,
        Some(&same_tip_other_branch.0),
        &initial_checkout.1,
        &same_tip_other_branch.1,
        1,
        1,
    ));

    std::fs::write(dir.path().join("history.txt"), "three\n").unwrap();
    git(&["commit", "-q", "-am", "three"]);
    let moved_tip = git(&["rev-parse", "HEAD"]);
    let moved_checkout =
        super::parse_commit_checkout(&git(&["status", "--porcelain=v2", "--branch"])).unwrap();
    assert_eq!(moved_checkout.0, moved_tip);
    assert!(!crate::panel::gitui::commit_page_is_current(
        &same_tip_other_branch.0,
        Some(&moved_checkout.0),
        &same_tip_other_branch.1,
        &moved_checkout.1,
        1,
        1,
    ));
}

#[test]
fn selected_local_branch_template_vars_are_scoped_to_local_rows() {
    let row = |kind| crate::panel::BranchRow {
        kind,
        full_ref: "refs/heads/release".into(),
        name: "release".into(),
        is_head: false,
        held_by: Vec::new(),
        upstream: Some("origin/release".into()),
        ahead: 0,
        behind: 0,
        upstream_gone: false,
        sha: "a".repeat(40),
        date: 0,
        subject: String::new(),
        pr: None,
    };
    assert!(
        super::selected_local_branch_vars(Some(row(thegn_svc::git::BranchRefKind::Tag))).is_none()
    );
    assert!(
        super::selected_local_branch_vars(Some(row(thegn_svc::git::BranchRefKind::RemoteTracking)))
            .is_none()
    );
    assert_eq!(
        super::selected_local_branch_vars(Some(row(thegn_svc::git::BranchRefKind::Local)))
            .map(|vars| vars.name),
        Some("release".into())
    );
}

#[test]
#[expect(clippy::disallowed_methods, reason = "test fixture invokes git")]
fn forget_worker_removes_only_confirmed_local_rows_and_preserves_branches() {
    use thegn_core::store::WorkspaceStore;
    let repo = tempfile::tempdir().expect("temporary repository");
    let git = |args: &[&str]| {
        let output = thegn_core::util::git_cmd(repo.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .output()
            .expect("git fixture command starts");
        assert!(
            output.status.success(),
            "git fixture failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(repo.path().join("tracked"), "content\n").expect("write tracked file");
    git(&["add", "tracked"]);
    git(&["commit", "-q", "-m", "initial"]);
    git(&["branch", "topic"]);

    let remnant = repo.path().join(".worktrees/remnant");
    git(&[
        "worktree",
        "add",
        "--detach",
        "--no-checkout",
        remnant.to_str().expect("utf8 remnant"),
        "HEAD",
    ]);
    std::fs::remove_file(remnant.join(".git")).expect("remove checkout marker");

    let live = repo.path().join("live");
    std::fs::create_dir(&live).expect("create live checkout");
    std::fs::write(live.join(".git"), "gitdir: fixture").expect("write checkout marker");
    let db = thegn_core::db::Db::open_memory().expect("open memory database");
    let paths = [
        remnant.to_string_lossy().into_owned(),
        repo.path()
            .join(".worktrees/absent")
            .to_string_lossy()
            .into_owned(),
        live.to_string_lossy().into_owned(),
        "/bad\0path".to_string(),
        repo.path()
            .join(".worktrees/provider")
            .to_string_lossy()
            .into_owned(),
        repo.path()
            .join(".worktrees/other-repo")
            .to_string_lossy()
            .into_owned(),
    ];
    for path in &paths[..5] {
        db.put_worktree(
            "tab",
            repo.path().to_str().unwrap(),
            path,
            "topic",
            None,
            None,
        )
        .expect("register fixture row");
    }
    db.put_worktree("tab", "/other/repo", &paths[5], "topic", None, None)
        .expect("register cross-repo fixture row");
    db.set_worktree_location(&paths[4], "provider-location")
        .expect("mark provider placement");

    let removed = forget_confirmed_gone_worktrees(
        &db,
        repo.path().to_str().unwrap(),
        &paths,
        &thegn_core::config::Config::default(),
    )
    .expect("forget worker succeeds");

    assert_eq!(removed, 2);
    assert!(db.worktree_record(&paths[0]).unwrap().is_none());
    assert!(db.worktree_record(&paths[1]).unwrap().is_none());
    for retained in [&paths[2], &paths[3], &paths[4], &paths[5]] {
        assert!(
            db.worktree_record(retained).unwrap().is_some(),
            "{retained}"
        );
    }
    let branches = thegn_core::util::git_cmd(repo.path())
        .args(["branch", "--list", "topic"])
        .output()
        .expect("git branch query starts");
    assert!(branches.status.success());
    assert!(String::from_utf8_lossy(&branches.stdout).contains("topic"));
}

#[test]
fn rollback_confirmation_requires_the_bound_visible_worktree() {
    let worktree_a = std::path::Path::new("/worktrees/a");
    let worktree_b = std::path::Path::new("/worktrees/b");
    let opened_for = Some(worktree_a);

    // The modal's paths came from A, but the sidebar activated B before Enter.
    assert!(!rollback_confirm_allowed(opened_for, worktree_b, false));
    // Enter must also be inert when resizing hides the modal below its minimum.
    let resized_cols = 19;
    let resized_rows = 5;
    let too_small = resized_cols < crate::layout::MIN_TERMINAL_COLS
        || resized_rows < crate::layout::MIN_TERMINAL_ROWS;
    assert!(!rollback_confirm_allowed(opened_for, worktree_a, too_small));
    assert!(rollback_confirm_allowed(opened_for, worktree_a, false));
}

#[test]
fn host_minimum_frame_survives_damage_and_normal_frame_returns_after_resize() {
    let mut undersized = Surface::new(12, 6);
    assert!(render_minimum_size_frame(&mut undersized, 12, 6));
    undersized.add_change(termwiz::surface::Change::CursorPosition {
        x: termwiz::surface::Position::Absolute(0),
        y: termwiz::surface::Position::Absolute(0),
    });
    undersized.add_change(termwiz::surface::Change::Text("overlay damage".into()));
    assert!(render_minimum_size_frame(&mut undersized, 12, 6));
    assert!(undersized.screen_chars_to_string().contains("Terminal"));
    assert!(!undersized.screen_chars_to_string().contains("overlay"));

    let mut resized = Surface::new(20, 5);
    assert!(!render_minimum_size_frame(&mut resized, 20, 5));
    let rendered = resized.screen_chars_to_string();
    assert!(!rendered.contains("Terminal too small"));
    assert!(rendered.trim().is_empty());
}

#[test]
fn terminal_input_loss_distinguishes_eof_from_retryable_errors() {
    let eof = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
    assert!(terminal_input_was_lost(&eof));

    let interrupted = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::Interrupted));
    assert!(!terminal_input_was_lost(&interrupted));
}

#[test]
fn poll_wake_source_distinguishes_terminal_waker_from_input_and_timers() {
    assert_eq!(
        classify_poll_wake_source(Some(&InputEvent::Wake), false),
        crate::perf::WakeSource::Waker
    );
    assert_eq!(
        classify_poll_wake_source(Some(&mk_key(KeyCode::Char('x'))), false),
        crate::perf::WakeSource::Input
    );
    assert_eq!(
        classify_poll_wake_source(None, true),
        crate::perf::WakeSource::Timer
    );
}

#[test]
fn submodule_scan_coalesces_refreshes_and_ignores_completion_after_reset() {
    let mut scans = ScanCoalescer::default();
    let first = scans.request().unwrap();
    assert_eq!(scans.request(), None);
    for _ in 0..16 {
        assert_eq!(scans.request(), None);
    }
    assert!(scans.complete(first));
    let successor = scans.request().unwrap();

    for _ in 0..16 {
        assert_eq!(scans.request(), None);
    }
    assert!(scans.complete(successor));
    let latest = scans.request().unwrap();
    scans.reset();
    let current = scans.request().unwrap();
    assert!(!scans.complete(latest));
    assert_eq!(scans.request(), None);
    assert!(scans.complete(current));
}

#[test]
fn submodule_scan_cancel_reset_raises_the_old_flag_and_installs_a_fresh_one() {
    let mut scans = ScanCoalescer::default();
    let old = scans.cancel_flag();
    assert!(!old.load(std::sync::atomic::Ordering::Acquire));

    scans.reset();

    assert!(old.load(std::sync::atomic::Ordering::Acquire));
    let fresh = scans.cancel_flag();
    assert!(!fresh.load(std::sync::atomic::Ordering::Acquire));
    assert!(!std::sync::Arc::ptr_eq(&old, &fresh));
    assert!(scans.request().is_some());
    assert!(!fresh.load(std::sync::atomic::Ordering::Acquire));
}

#[test]
fn submodule_scan_unconfirmed_cleanup_keeps_capacity_across_reset() {
    let mut scans = ScanCoalescer::default();
    assert!(scans.request().is_some());

    scans.hold_for_unconfirmed_cleanup();
    scans.reset();

    assert_eq!(scans.request(), None);
}

#[test]
fn submodule_scan_skipped_while_print_unchanged_for_the_merged_worktree() {
    let seen = crate::diff_watch::Seen::new();
    let active = std::path::Path::new("/wt/active");
    let print = crate::diff_watch::WatchPrint::for_test(1, 2);
    seen.mark(active, Some(print));

    assert!(!submodule_scan_due(
        &seen,
        active,
        Some(print),
        Some(active),
        false,
    ));
}

#[test]
fn submodule_scan_runs_when_the_print_moved() {
    let seen = crate::diff_watch::Seen::new();
    let active = std::path::Path::new("/wt/active");
    seen.mark(active, Some(crate::diff_watch::WatchPrint::for_test(1, 2)));

    assert!(submodule_scan_due(
        &seen,
        active,
        Some(crate::diff_watch::WatchPrint::for_test(2, 2)),
        Some(active),
        false,
    ));
}

#[test]
fn submodule_scan_runs_without_a_live_print() {
    let seen = crate::diff_watch::Seen::new();
    let active = std::path::Path::new("/wt/active");
    seen.mark(active, Some(crate::diff_watch::WatchPrint::for_test(1, 2)));

    assert!(submodule_scan_due(&seen, active, None, Some(active), false));
}

#[test]
fn submodule_scan_runs_after_switching_worktrees() {
    let seen = crate::diff_watch::Seen::new();
    let active = std::path::Path::new("/wt/active");
    let other = std::path::Path::new("/wt/other");
    let print = crate::diff_watch::WatchPrint::for_test(1, 2);
    seen.mark(active, Some(print));

    assert!(submodule_scan_due(
        &seen,
        active,
        Some(print),
        Some(other),
        false,
    ));
}

#[test]
fn submodule_scan_runs_before_any_complete_scan() {
    let seen = crate::diff_watch::Seen::new();
    let active = std::path::Path::new("/wt/active");

    assert!(submodule_scan_due(&seen, active, None, None, false));
}

#[test]
fn submodule_scan_runs_while_gitlink_rows_are_shown() {
    let seen = crate::diff_watch::Seen::new();
    let active = std::path::Path::new("/wt/active");
    let print = crate::diff_watch::WatchPrint::for_test(1, 2);
    seen.mark(active, Some(print));

    assert!(submodule_scan_due(
        &seen,
        active,
        Some(print),
        Some(active),
        true,
    ));
}

/// Sets `XDG_STATE_HOME` for a test's lifetime and RESTORES the prior value on
/// drop — a blind `remove_var` at test end leaked an unset into later
/// in-process tests that read `XDG_STATE_HOME` (only visible under `cargo test`,
/// not the process-isolated `nextest` gate). The caller already holds ENV_LOCK.
struct XdgGuard(Option<std::ffi::OsString>);
impl XdgGuard {
    fn set(path: &std::path::Path) -> Self {
        let prev = std::env::var_os("XDG_STATE_HOME");
        // SAFETY: the caller holds ENV_LOCK for the guard's whole lifetime.
        unsafe { std::env::set_var("XDG_STATE_HOME", path) };
        XdgGuard(prev)
    }
}
impl Drop for XdgGuard {
    fn drop(&mut self) {
        // SAFETY: ENV_LOCK is still held until the guard finishes dropping.
        unsafe {
            match self.0.take() {
                Some(v) => std::env::set_var("XDG_STATE_HOME", v),
                None => std::env::remove_var("XDG_STATE_HOME"),
            }
        }
    }
}

/// Isolate config and launcher overrides for a test that loads the host model.
/// The caller holds `ENV_LOCK` for this guard's lifetime.
struct HydrationEnvironment(Vec<(std::ffi::OsString, Option<std::ffi::OsString>)>);
impl HydrationEnvironment {
    fn new(home: &std::path::Path, config_home: &std::path::Path) -> Self {
        let mut keys: Vec<std::ffi::OsString> = std::env::vars_os()
            .filter_map(|(key, _)| {
                key.to_str()
                    .is_some_and(|key| key.starts_with("THEGN_"))
                    .then_some(key)
            })
            .collect();
        keys.extend(["HOME", "XDG_CONFIG_HOME"].map(std::ffi::OsString::from));
        keys.sort();
        keys.dedup();

        let mut restore = Vec::with_capacity(keys.len());
        for key in keys {
            let previous = std::env::var_os(&key);
            // SAFETY: the caller holds ENV_LOCK, serializing this process-wide environment update.
            unsafe { std::env::remove_var(&key) };
            restore.push((key, previous));
        }
        // SAFETY: the caller holds ENV_LOCK for this guard's whole lifetime.
        unsafe {
            std::env::set_var("HOME", home);
            std::env::set_var("XDG_CONFIG_HOME", config_home);
        }
        Self(restore)
    }
}
impl Drop for HydrationEnvironment {
    fn drop(&mut self) {
        // SAFETY: ENV_LOCK remains held until this guard has been dropped.
        unsafe {
            for (key, previous) in self.0.drain(..) {
                match previous {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}
use crate::center::CenterTree;
use crate::drawer_state::DrawerPool;
use crate::hydrate::build_model;
use crate::naming::issue_branch_tail;
use crate::session::{GroupKind, Session, WorktreeGroup};

#[test]
fn container_health_recomputes_for_active_worktree_from_cached_rows() {
    let rows = vec![thegn_core::sandbox::ContainerInfo {
        name: "thegn-next".into(),
        image: "image".into(),
        status: "Exited (0)".into(),
        ours: true,
        backend: "docker".into(),
        cpu: String::new(),
        mem: String::new(),
        net: String::new(),
        containment: "worktree+caches".into(),
        mounts: String::new(),
    }];
    assert_eq!(
        container_health_for("thegn-next", &rows),
        crate::chrome::ContainerHealth::Degraded("Exited (0)".into())
    );
    assert_eq!(
        container_health_for("thegn-other", &rows),
        crate::chrome::ContainerHealth::Unknown
    );
}

#[test]
fn schema_refusal_is_sticky_and_retains_the_last_good_model_until_recovery() {
    use crate::chrome::StateDbAvailability;

    let mut current = FrameModel {
        worktree: "last-good".into(),
        sidebar_rows: vec![crate::sidebar::SidebarRow::base(
            crate::sidebar::RowKind::Worktree,
            1,
            "kept-row",
            "/repo/wt",
        )],
        ..Default::default()
    };
    let refused = FrameModel {
        state_db: StateDbAvailability::SchemaRefused {
            observed: 72,
            build: 67,
        },
        ..Default::default()
    };
    assert!(retain_model_for_hydration_failure(&mut current, &refused));
    assert_eq!(current.worktree, "last-good");
    assert_eq!(current.sidebar_rows[0].label, "kept-row");
    assert!(!current.state_db.mutations_allowed());

    let generic_failure = FrameModel {
        state_db: StateDbAvailability::Unavailable {
            detail: "locked".into(),
        },
        ..Default::default()
    };
    assert!(retain_model_for_hydration_failure(
        &mut current,
        &generic_failure
    ));
    assert_eq!(current.state_db, refused.state_db);

    let recovered = FrameModel::default();
    assert!(!retain_model_for_hydration_failure(
        &mut current,
        &recovered
    ));
    current = recovered;
    assert_eq!(current.state_db, StateDbAvailability::Available);
}

#[test]
fn first_hydration_refusal_is_explicit_and_mutating_actions_fail_closed() {
    use crate::chrome::StateDbAvailability;
    use crate::keymap::Action;

    let mut first_frame = FrameModel::default();
    let refused = FrameModel {
        state_db: StateDbAvailability::SchemaRefused {
            observed: 68,
            build: 67,
        },
        ..Default::default()
    };
    assert!(retain_model_for_hydration_failure(
        &mut first_frame,
        &refused
    ));
    let banner = first_frame.state_db.banner().expect("visible refusal");
    assert!(banner.contains("disk v68 > build v67"), "{banner}");
    assert!(banner.contains("rebuild/reinstall"), "{banner}");
    assert!(banner.contains("restart host/daemon"), "{banner}");
    assert!(!action_allowed_during_schema_refusal(&Action::NewWorktree));
    assert!(!action_allowed_during_schema_refusal(
        &Action::BranchFromIssue
    ));
    assert!(action_allowed_during_schema_refusal(&Action::Help));
    assert!(action_allowed_during_schema_refusal(&Action::Quit));
}

#[test]
fn claimed_intents_are_drained_before_a_stale_hydration_is_rejected() {
    let row = |id, kind: &str| thegn_core::store::IntentRow {
        id,
        kind: kind.into(),
        payload: format!(r#"{{"id":{id}}}"#),
        created_at: 1,
    };
    let mut model = FrameModel {
        intents: vec![row(1, "focus_workspace"), row(2, "focus_workspace")],
        preset_intents: vec![row(3, "launch_preset")],
        adopt_intents: vec![row(4, "adopt_session")],
        open_editor_intents: vec![row(5, "open_editor"), row(6, "open_editor")],
        ..Default::default()
    };
    let (mut focus, mut preset) = (None, None);
    let (mut adopts, mut editor_opens) = (Vec::new(), Vec::new());

    // The event loop calls this before comparing the snapshot generation.
    // Therefore the subsequent stale-model `continue` cannot lose rows that
    // hydration already deleted from SQLite.
    drain_hydration_intents(
        &mut model,
        &mut focus,
        &mut preset,
        &mut adopts,
        &mut editor_opens,
    );

    assert_eq!(focus.as_ref().map(|row| row.id), Some(2));
    assert_eq!(preset.as_ref().map(|row| row.id), Some(3));
    assert_eq!(adopts.iter().map(|row| row.id).collect::<Vec<_>>(), [4]);
    assert_eq!(
        editor_opens.iter().map(|row| row.id).collect::<Vec<_>>(),
        [5, 6]
    );
    assert!(model.intents.is_empty());
    assert!(model.preset_intents.is_empty());
    assert!(model.adopt_intents.is_empty());
    assert!(model.open_editor_intents.is_empty());
}

#[test]
fn issue_branch_tail_prefers_hint_then_slugifies() {
    // A provider branch hint is used verbatim (trimmed).
    assert_eq!(
        issue_branch_tail("ABC-1", "Fix the thing", Some("abc-1-fix-the-thing")),
        "abc-1-fix-the-thing"
    );
    // No hint → slug of number + title, dash-collapsed and lowercased.
    assert_eq!(
        issue_branch_tail("42", "Fix: the   Thing!", None),
        "42-fix-the-thing"
    );
    // Empty hint falls back to the slug.
    assert_eq!(issue_branch_tail("7", "Hi", Some("  ")), "7-hi");
    // Leading/trailing junk never yields edge dashes.
    let t = issue_branch_tail("#9", "!!!", None);
    assert!(!t.starts_with('-') && !t.ends_with('-'), "{t:?}");
}

#[test]
fn test_cache_load_fence_rejects_old_switches_and_preserves_pending_sync() {
    use super::run_test_cache::TestCacheLoadResult::Loaded;

    let mut fence = super::run_test_cache::TestCacheLoad::default();
    let mut ui = crate::panel::PanelUi::default();

    let a_first = fence.begin_switch("/wt/a");
    let b = fence.begin_switch("/wt/b");
    assert!(!fence.accept("/wt/a", a_first, "/wt/b", &mut ui, Loaded(None)));
    assert!(fence.accept("/wt/b", b, "/wt/b", &mut ui, Loaded(None)));

    let a_old = fence.begin_switch("/wt/a");
    let b_again = fence.begin_switch("/wt/b");
    let a_last = fence.begin_switch("/wt/a");
    assert!(!fence.accept("/wt/a", a_old, "/wt/a", &mut ui, Loaded(None)));
    assert!(!fence.accept("/wt/b", b_again, "/wt/a", &mut ui, Loaded(None)));
    assert!(fence.accept("/wt/a", a_last, "/wt/a", &mut ui, Loaded(None)));

    let late = fence.begin_switch("/wt/a");
    assert!(!fence.begin_sync("/wt/a", true));
    assert!(fence.accept("/wt/a", late, "/wt/a", &mut ui, Loaded(None)));
    assert!(!fence.begin_sync("/wt/a", true));
}

#[test]
fn dropped_test_cache_load_is_retried_by_the_next_sync() {
    use super::run_test_cache::TestCacheLoadResult;

    let mut fence = super::run_test_cache::TestCacheLoad::default();
    let mut ui = crate::panel::PanelUi::default();

    let dropped = fence.begin_switch("/wt/a");
    assert!(fence.accept(
        "/wt/a",
        dropped,
        "/wt/a",
        &mut ui,
        TestCacheLoadResult::Dropped
    ));
    assert!(!fence.is_pending("/wt/a"), "a dropped load stops deferring");
    assert!(
        fence.begin_sync("/wt/a", true),
        "Tests entry retries the dropped load"
    );

    let retry = fence.begin_switch("/wt/a");
    assert!(fence.accept(
        "/wt/a",
        retry,
        "/wt/a",
        &mut ui,
        TestCacheLoadResult::Loaded(None)
    ));
    assert!(
        !fence.begin_sync("/wt/a", true),
        "a completed load is not re-read"
    );
}

#[test]
fn explicit_test_actions_do_not_retry_a_dropped_cache_read() {
    use super::run_test_cache::TestCacheLoadResult::Dropped;

    let mut fence = super::run_test_cache::TestCacheLoad::default();
    let mut ui = crate::panel::PanelUi::default();
    ui.tests.task = Some(crate::panel::TestTask::new(
        "tests",
        "cargo test",
        "cargo-test",
    ));

    for _ in 0..2 {
        let dropped = fence.begin_switch("/wt/a");
        assert!(fence.accept("/wt/a", dropped, "/wt/a", &mut ui, Dropped));
        assert!(!fence.begin_sync("/wt/a", false));
        assert!(!fence.is_pending("/wt/a"));
        assert!(
            ui.tests.task.is_some(),
            "known task remains available to run"
        );
    }
}

#[test]
fn cache_retry_preserves_discovery_applied_after_a_dropped_read() {
    use super::run_test_cache::TestCacheLoadResult::{Dropped, Loaded};
    use crate::testkit::model::{TestNode, TestNodeKind, TestState};

    let mut fence = super::run_test_cache::TestCacheLoad::default();
    let mut ui = crate::panel::PanelUi::default();
    let dropped = fence.begin_switch("/wt/a");
    assert!(fence.accept("/wt/a", dropped, "/wt/a", &mut ui, Dropped));

    let live = TestNode {
        id: "live::case".into(),
        label: "live case".into(),
        depth: 0,
        kind: TestNodeKind::Test,
        state: TestState::Unknown,
        location: None,
        message: None,
        placeholder: false,
    };
    ui.tests.merge_discovered(std::slice::from_ref(&live));
    fence.mark_live_update("/wt/a");
    assert!(fence.begin_sync("/wt/a", true));
    let retry = fence.begin_switch("/wt/a");
    let stale = crate::panel::TestCache {
        nodes: vec![TestNode {
            id: "stale::case".into(),
            label: "stale case".into(),
            depth: 0,
            kind: TestNodeKind::Test,
            state: TestState::Pass,
            location: None,
            message: None,
            placeholder: false,
        }],
        ..Default::default()
    };
    assert!(fence.accept(
        "/wt/a",
        retry,
        "/wt/a",
        &mut ui,
        Loaded(Some(Box::new(stale)))
    ));
    assert!(ui.tests.nodes.iter().any(|node| node.id == "live::case"));
    assert!(!ui.tests.nodes.iter().any(|node| node.id == "stale::case"));
}

#[test]
fn test_run_waits_for_pending_cache_then_overwrites_cached_status() {
    use super::run_test_cache::TestCacheLoadResult::Loaded;
    use crate::testkit::model::{TestNode, TestNodeKind, TestRunRec, TestState};

    let mut fence = super::run_test_cache::TestCacheLoad::default();
    let mut ui = crate::panel::PanelUi::default();
    let seq = fence.begin_switch("/wt/a");
    let cached = crate::panel::TestCache {
        nodes: vec![TestNode {
            id: "unit::case".into(),
            label: "case".into(),
            depth: 0,
            kind: TestNodeKind::Test,
            state: TestState::Pass,
            location: None,
            message: None,
            placeholder: false,
        }],
        history: vec![TestRunRec {
            passed: 1,
            ..Default::default()
        }],
        ..Default::default()
    };
    let run_result = TestNode {
        id: "unit::case".into(),
        label: "case".into(),
        depth: 0,
        kind: TestNodeKind::Test,
        state: TestState::Fail,
        location: None,
        message: None,
        placeholder: false,
    };
    let mut deferred = Vec::new();

    if fence.is_pending("/wt/a") {
        deferred.push(run_result);
    } else {
        ui.tests.merge_results(&[run_result]);
    }
    assert!(ui.tests.nodes.is_empty());
    assert_eq!(deferred.len(), 1);

    assert!(fence.accept(
        "/wt/a",
        seq,
        "/wt/a",
        &mut ui,
        Loaded(Some(Box::new(cached)))
    ));
    for result in deferred {
        ui.tests.merge_results(&[result]);
    }
    assert_eq!(ui.tests.history.len(), 1);
    let case = ui
        .tests
        .nodes
        .iter()
        .find(|node| node.id == "unit::case")
        .expect("run result should replace the cached case");
    assert_eq!(case.state, TestState::Fail);
}

#[test]
fn active_worktree_test_outcomes_apply_without_a_prior_switch() {
    // The old gate compared against an empty loaded_tests_worktree on startup.
    assert_eq!(
        super::run_test_cache::outcome_disposition("/wt/a", 3, "/wt/a", 3, false),
        super::run_test_cache::OutcomeDisposition::Apply
    );
}

#[test]
fn test_outcome_disposition_checks_worktree_generation_then_cache_fence() {
    use super::run_test_cache::OutcomeDisposition as D;

    assert_eq!(
        super::run_test_cache::outcome_disposition("/wt/b", 3, "/wt/a", 3, false),
        D::DropOtherWorktree
    );
    assert_eq!(
        super::run_test_cache::outcome_disposition("/wt/a", 2, "/wt/a", 3, false),
        D::DropStaleGeneration
    );
    assert!(D::DropStaleGeneration.clears_active_latch());
    assert!(!D::DropOtherWorktree.clears_active_latch());
    assert_eq!(
        super::run_test_cache::outcome_disposition("/wt/a", 3, "/wt/a", 3, true),
        D::Defer
    );
}

#[test]
fn stale_generation_is_dropped() {
    use super::run_test_cache::OutcomeDisposition as D;

    assert_eq!(
        super::run_test_cache::outcome_disposition("/wt/a", 7, "/wt/a", 7, false),
        D::Apply
    );
    assert_eq!(
        super::run_test_cache::outcome_disposition("/wt/a", 6, "/wt/a", 7, false),
        D::DropStaleGeneration
    );
}

#[test]
fn test_cache_load_roundtrips_and_rejects_corrupt_json() {
    use thegn_core::store::CacheStore as _;

    let root = tempfile::Builder::new()
        .prefix("thegn-test-cache-")
        .tempdir()
        .unwrap();
    let db = thegn_core::db::Db::open_at(&root.path().join("thegn.db")).unwrap();

    let panel = crate::panel::TestPanelState::default();
    let expected = panel.to_cache();
    let json = serde_json::to_string(&expected).unwrap();
    db.put_test_cache("/wt/a", &json).unwrap();
    assert_eq!(
        super::run_test_cache::load_test_cache(&db, "/wt/a"),
        Some(expected)
    );

    db.put_test_cache("/wt/b", "not json").unwrap();
    assert_eq!(super::run_test_cache::load_test_cache(&db, "/wt/b"), None);
}

#[test]
fn loop_startup_registers_come_from_the_client_prefs() {
    let mut cfg = thegn_core::config::Config::default();

    crate::client_prefs::reset_for_test();
    crate::client_prefs::update(|prefs| {
        prefs.registers.set('a', "saved register");
    });

    // Default: yank retention is off; stale rows are not loaded and are dropped
    // from the client preferences.
    let (registers, _) = load_loop_startup_prefs(&cfg);
    assert_eq!(registers.get('a'), None);
    assert!(crate::client_prefs::snapshot().registers.pairs().is_empty());

    crate::client_prefs::update(|prefs| {
        prefs.registers.set('a', "saved register");
    });
    cfg.clipboard.persist_registers = true;
    let (registers, prefs) = load_loop_startup_prefs(&cfg);
    assert_eq!(registers.get('a'), Some("saved register"));
    assert_eq!(
        prefs,
        crate::monitor::MonitorPrefs::from_config(&cfg.monitor)
    );

    crate::client_prefs::reset_for_test();
    let (registers, _) = load_loop_startup_prefs(&cfg);
    assert_eq!(registers.get('a'), None);
    assert_eq!(registers.persistent().count(), 0);
}

#[test]
fn a_yank_is_remembered_by_the_client_prefs_but_the_clipboard_register_is_not() {
    crate::client_prefs::reset_for_test();
    let mut registers = thegn_core::registers::Registers::new();
    store_yank(&mut registers, 'b', "named".into(), true);
    store_yank(
        &mut registers,
        thegn_core::registers::CLIPBOARD,
        "clip".into(),
        true,
    );

    let saved = crate::client_prefs::snapshot().registers;
    assert_eq!(saved.get('b'), Some("named"));
    // A named yank also lands in the default register (vim semantics), the
    // volatile clipboard register never persists.
    assert_eq!(saved.get(thegn_core::registers::DEFAULT), Some("clip"));
    assert_eq!(saved.get(thegn_core::registers::CLIPBOARD), None);
    crate::client_prefs::reset_for_test();
}

#[test]
fn a_nonpersisted_yank_moves_the_payload_into_the_default_register() {
    crate::client_prefs::reset_for_test();
    let mut registers = thegn_core::registers::Registers::new();
    let payload = String::from("a nonempty yank payload");
    let original = payload.as_ptr();

    store_yank(
        &mut registers,
        thegn_core::registers::DEFAULT,
        payload,
        false,
    );

    let stored = registers
        .get(thegn_core::registers::DEFAULT)
        .expect("default register holds the yank");
    assert_eq!(stored.as_ptr(), original);
    assert!(crate::client_prefs::snapshot().registers.pairs().is_empty());
    crate::client_prefs::reset_for_test();
}

#[test]
fn rebase_status_error_keeps_todo_locked_and_unchanged() {
    let todos = vec![thegn_core::rebase_todo::TodoEntry {
        action: thegn_core::rebase_todo::TodoAction::Pick,
        sha: "abc123".into(),
        subject: "keep this plan".into(),
    }];
    let original = todos.clone();
    let mut flow = crate::panel::gitui::GitFlow::Rebase(crate::panel::gitui::RebaseUi {
        running: true,
        todos_synced: false,
        todos,
        ..Default::default()
    });

    let message = apply_rebase_doc(&mut flow, Err("sequencer unreadable".into()));
    let crate::panel::gitui::GitFlow::Rebase(rebase) = flow else {
        panic!("rebase flow changed");
    };
    assert_eq!(message.as_deref(), Some("sequencer unreadable"));
    assert!(!rebase.todos_synced);
    assert_eq!(rebase.todos, original);
}

#[test]
fn rebase_status_success_syncs_live_todo_state() {
    let remaining = vec![thegn_core::rebase_todo::TodoEntry {
        action: thegn_core::rebase_todo::TodoAction::Edit,
        sha: "def456".into(),
        subject: "live sequencer todo".into(),
    }];
    let status = thegn_svc::git::RebaseStatus {
        onto: "base".into(),
        head_name: "topic".into(),
        stopped_sha: Some("def456".into()),
        done: Vec::new(),
        remaining: remaining.clone(),
        paused: thegn_svc::git::PauseReason::Edit,
    };
    let mut flow = crate::panel::gitui::GitFlow::Rebase(crate::panel::gitui::RebaseUi {
        running: true,
        ..Default::default()
    });

    assert_eq!(
        apply_rebase_doc(&mut flow, Ok(thegn_svc::git::RebaseState::Running(status))),
        None
    );
    let crate::panel::gitui::GitFlow::Rebase(rebase) = flow else {
        panic!("rebase flow changed");
    };
    assert!(rebase.todos_synced);
    assert_eq!(rebase.todos, remaining);
    assert_eq!(rebase.baseline, remaining);
    assert_eq!(rebase.stopped_sha.as_deref(), Some("def456"));
}

#[test]
fn rebase_status_unknown_keeps_todo_locked_and_unchanged() {
    let todos = vec![thegn_core::rebase_todo::TodoEntry {
        action: thegn_core::rebase_todo::TodoAction::Pick,
        sha: "abc123".into(),
        subject: "keep this plan".into(),
    }];
    let original = todos.clone();
    let mut flow = crate::panel::gitui::GitFlow::Rebase(crate::panel::gitui::RebaseUi {
        running: true,
        todos_synced: true,
        todos,
        ..Default::default()
    });

    let message = apply_rebase_doc(
        &mut flow,
        Ok(thegn_svc::git::RebaseState::Unknown(
            "sequencer unreadable".into(),
        )),
    );
    assert_eq!(message.as_deref(), Some("sequencer unreadable"));
    let crate::panel::gitui::GitFlow::Rebase(rebase) = flow else {
        panic!("rebase flow changed");
    };
    assert!(!rebase.todos_synced);
    assert_eq!(rebase.todos, original);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn env_remove_worker_returns_before_blocking_remover_and_toasts_afterward() {
    let (refresh_tx, mut refresh_rx) = tokio_mpsc::unbounded_channel();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    spawn_env_remove_with(
        "staging".into(),
        refresh_tx,
        || {},
        move |name| {
            entered_tx.send(name.to_owned()).unwrap();
            release_rx.recv().unwrap();
            format!("removed env '{name}'")
        },
    );

    assert_eq!(
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap(),
        "staging"
    );
    assert!(refresh_rx.try_recv().is_err());
    release_tx.send(()).unwrap();
    let toast = tokio::time::timeout(std::time::Duration::from_secs(2), refresh_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        toast,
        RefreshKind::Toast {
            message,
            priority: thegn_core::notification::Priority::Info
        } if message == "removed env 'staging'"
    ));
}

// ---- test-run scope narrowing (item 518) -------------------------------
fn t_node(
    id: &str,
    label: &str,
    depth: usize,
    kind: crate::panel::TestNodeKind,
    state: crate::panel::TestState,
    path: Option<&str>,
) -> crate::panel::TestNode {
    crate::panel::TestNode {
        id: id.into(),
        label: label.into(),
        depth,
        kind,
        state,
        location: path.map(|p| crate::panel::TestLocation {
            path: p.into(),
            line: 1,
            column: None,
        }),
        message: None,
        placeholder: false,
    }
}

/// A group `mod` with one test child; `cursor` selects within `nodes` order.
fn tests_state(matcher_path: Option<&str>, cursor: usize) -> crate::panel::TestPanelState {
    use crate::panel::{TestNodeKind, TestState};
    // `TestPanelState` has private fields, so a struct literal isn't possible
    // here — build via default + field assignment.
    #[allow(clippy::field_reassign_with_default)]
    let mut st = crate::panel::TestPanelState::default();
    st.nodes = vec![
        t_node(
            "mymod",
            "mymod",
            0,
            TestNodeKind::Group,
            TestState::Unknown,
            None,
        ),
        t_node(
            "mymod::test_a",
            "test_a",
            1,
            TestNodeKind::Test,
            TestState::Pass,
            matcher_path,
        ),
    ];
    st.cursor = cursor;
    st
}

#[test]
fn test_run_selected_appends_test_id() {
    let st = tests_state(Some("src/lib.rs"), 1);
    let base = crate::panel::TestTask::new("cargo test", "cargo test", "cargo-test");
    let task = test_task_for_run(&st, TestRun::Selected, base);
    assert!(
        task.command.ends_with("'mymod::test_a'"),
        "{}",
        task.command
    );
    assert!(task.name.contains("test_a"));
}

#[test]
fn test_run_package_targets_parent_group() {
    // Cursor on the test node → Package resolves to the enclosing `mymod`.
    let st = tests_state(Some("src/lib.rs"), 1);
    let base = crate::panel::TestTask::new("cargo test", "cargo test", "cargo-test");
    let task = test_task_for_run(&st, TestRun::Package, base);
    assert!(task.command.ends_with("'mymod'"), "{}", task.command);
    assert!(!task.command.contains("test_a"), "{}", task.command);
}

#[test]
fn test_run_file_uses_path_for_pytest() {
    let st = tests_state(Some("tests/test_x.py"), 1);
    let base = crate::panel::TestTask::new("pytest", "pytest", "pytest");
    let task = test_task_for_run(&st, TestRun::File, base);
    assert!(
        task.command.ends_with("'tests/test_x.py'"),
        "{}",
        task.command
    );
    assert!(task.name.contains("test_x.py"));
}

#[test]
fn test_run_file_falls_back_to_module_for_cargo() {
    // cargo has no file selector → File runs the enclosing module.
    let st = tests_state(Some("src/lib.rs"), 1);
    let base = crate::panel::TestTask::new("cargo test", "cargo test", "cargo-test");
    let task = test_task_for_run(&st, TestRun::File, base);
    assert!(task.command.ends_with("'mymod'"), "{}", task.command);
    assert!(!task.command.contains("lib.rs"), "{}", task.command);
}

#[test]
fn test_run_all_runs_whole_suite() {
    let st = tests_state(Some("src/lib.rs"), 1);
    let base = crate::panel::TestTask::new("cargo test", "cargo test", "cargo-test");
    let task = test_task_for_run(&st, TestRun::All, base.clone());
    assert_eq!(
        task.command, base.command,
        "All leaves the command untouched"
    );
}

#[test]
fn test_run_go_uses_run_flag() {
    let st = tests_state(Some("x_test.go"), 1);
    let base = crate::panel::TestTask::new("go test", "go test ./...", "go-test");
    let task = test_task_for_run(&st, TestRun::Selected, base);
    assert!(
        task.command.contains("-run '^mymod::test_a$'"),
        "{}",
        task.command
    );
}

#[test]
fn go_test_reruns_anchor_and_escape_test_ids() {
    use crate::panel::{TestNodeKind, TestState};

    let mut selected = tests_state(None, 1);
    selected.nodes = vec![t_node(
        "TestFoo/[case](1)",
        "TestFoo/[case](1)",
        0,
        TestNodeKind::Test,
        TestState::Pass,
        None,
    )];
    selected.cursor = 0;
    let task = test_task_for_run(
        &selected,
        TestRun::Selected,
        crate::panel::TestTask::new("go test", "go test ./...", "go-test"),
    );
    assert!(
        task.command
            .contains("-run '^TestFoo$/^\\[case\\]\\(1\\)$'"),
        "{}",
        task.command
    );

    let mut failed = tests_state(None, 0);
    failed.nodes = vec![
        t_node(
            "TestA",
            "TestA",
            0,
            TestNodeKind::Test,
            TestState::Fail,
            None,
        ),
        t_node(
            "TestB",
            "TestB",
            0,
            TestNodeKind::Test,
            TestState::Fail,
            None,
        ),
    ];
    let task = test_task_for_run(
        &failed,
        TestRun::Failed,
        crate::panel::TestTask::new("go test", "go test ./...", "go-test"),
    );
    assert!(
        task.command.ends_with("-run '^TestA$|^TestB$'"),
        "{}",
        task.command
    );

    failed.nodes = vec![
        t_node(
            "TestFoo/[case](1)",
            "[case](1)",
            1,
            TestNodeKind::Test,
            TestState::Fail,
            None,
        ),
        t_node(
            "TestOther/failed",
            "failed",
            1,
            TestNodeKind::Test,
            TestState::Fail,
            None,
        ),
    ];
    let task = test_task_for_run(
        &failed,
        TestRun::Failed,
        crate::panel::TestTask::new("go test", "go test ./...", "go-test"),
    );
    assert!(
        task.command
            .ends_with("-run '^TestFoo$/^\\[case\\]\\(1\\)$|^TestOther$/^failed$'"),
        "{}",
        task.command
    );

    failed.nodes = vec![t_node(
        "TestFoo",
        "TestFoo",
        0,
        TestNodeKind::Test,
        TestState::Fail,
        None,
    )];
    let task = test_task_for_run(
        &failed,
        TestRun::Failed,
        crate::panel::TestTask::new("go test", "go test ./...", "go-test"),
    );
    assert!(
        task.command.ends_with("-run '^TestFoo$'"),
        "{}",
        task.command
    );
}

#[test]
fn commit_message_prefill_from_entities() {
    use thegn_core::semantic::{EntityChange, EntityKind, EntitySummary, Touch};
    // No entity summary → empty prefill (user types their own).
    let mut panel = crate::panel::PanelData::default();
    assert_eq!(commit_message_prefill(&panel), "");

    // With an entity summary → the structural message.
    panel.entities = Some(EntitySummary::new(vec![(
        "src/lib.rs".into(),
        vec![EntityChange {
            kind: EntityKind::Function,
            name: "go".into(),
            added: 4,
            deleted: 0,
            touch: Touch::Added,
            start_line: 1,
        }],
    )]));
    let msg = commit_message_prefill(&panel);
    assert!(msg.starts_with("add `go`"), "{msg}");
    assert!(msg.contains("src/lib.rs:"), "{msg}");
}

/// Tests that set `XDG_STATE_HOME` race each other (the env is process
/// global); serialize them. Crate-wide so `agent`'s sandbox tests (which
/// also redirect `XDG_STATE_HOME`) serialize against these too — a
/// per-module lock would leave that cross-module race open. Poisoning is
/// fine to ignore — the env is re-set by the next holder either way.
use crate::testenv::ENV_LOCK;

fn one_tab_session() -> Session {
    Session {
        id: "s1".into(),
        worktrees: vec![WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app")],
        active: 0,
    }
}

fn two_worktree_session() -> Session {
    Session {
        id: "s1".into(),
        worktrees: vec![
            WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app"),
            WorktreeGroup::new("app/feat", GroupKind::Branch, "/tmp/app-feat"),
        ],
        active: 0,
    }
}

#[test]
fn workspace_order_follows_pinned_sidebar_order() {
    // Two DB-backed workspaces; pinning the second floats it to the top of
    // the rendered tree. Shift+Alt+↑/↓ must step through *that* order — the
    // visible one — not the raw DB position order, so a pinned workspace
    // navigates first just as it renders first.
    let session = Session {
        id: "/tmp/app".into(),
        worktrees: vec![
            WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app"),
            WorktreeGroup::new("lib/home", GroupKind::Home, "/tmp/lib"),
        ],
        active: 0,
    };
    let workspaces = vec![
        ("app".into(), "app".into(), "repo".into(), "/tmp/app".into()),
        ("lib".into(), "lib".into(), "repo".into(), "/tmp/lib".into()),
    ];
    let view = crate::sidebar::ViewState {
        pins: vec!["lib".into()],
        ..Default::default()
    };
    let rows = crate::sidebar::build_rows(
        &session,
        &workspaces,
        &view,
        &crate::sidebar::SidebarStatus::default(),
        &[],
        &[],
        &[],
    );
    // Pinned "lib" workspace floats first; order is by repo path.
    assert_eq!(
        sidebar_workspace_order(&rows),
        vec!["/tmp/lib".to_string(), "/tmp/app".to_string()],
    );
}

#[test]
fn summon_workspace_target_picks_nth_visible_workspace() {
    // Same pinned layout: visible order is [lib, app] (Ctrl+1 → lib,
    // Ctrl+2 → app). The active workspace is "/tmp/app".
    let session = Session {
        id: "/tmp/app".into(),
        worktrees: vec![
            WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app"),
            WorktreeGroup::new("lib/home", GroupKind::Home, "/tmp/lib"),
        ],
        active: 0,
    };
    let workspaces = vec![
        ("app".into(), "app".into(), "repo".into(), "/tmp/app".into()),
        ("lib".into(), "lib".into(), "repo".into(), "/tmp/lib".into()),
    ];
    let view = crate::sidebar::ViewState {
        pins: vec!["lib".into()],
        ..Default::default()
    };
    let rows = crate::sidebar::build_rows(
        &session,
        &workspaces,
        &view,
        &crate::sidebar::SidebarStatus::default(),
        &[],
        &[],
        &[],
    );
    // The active workspace is identified by slug ("app"), not raw path.
    let active = Some("app");
    // Ctrl+1 → the first visible (pinned) workspace, "lib".
    assert_eq!(
        summon_workspace_target(&rows, 1, active),
        Some("/tmp/lib".to_string()),
    );
    // Ctrl+2 → "app", which IS the active one → no-op (None).
    assert_eq!(summon_workspace_target(&rows, 2, active), None);
    // Ctrl+2 from a different active workspace → switches to "app".
    assert_eq!(
        summon_workspace_target(&rows, 2, Some("other")),
        Some("/tmp/app".to_string()),
    );
    // n=0 and out-of-range are no-ops.
    assert_eq!(summon_workspace_target(&rows, 0, active), None);
    assert_eq!(summon_workspace_target(&rows, 3, active), None);
    assert_eq!(summon_workspace_target(&rows, 9, active), None);
}

/// A minimal terminal row for the unified-ring tests. `kind`/`connection`
/// drive the host grouping (see `sidebar::terminal_host`).
fn mk_term(name: &str, conn: &str, kind: &str) -> thegn_core::models::TerminalRow {
    thegn_core::models::TerminalRow {
        id: 0,
        name: name.into(),
        kind: kind.into(),
        connection_string: conn.into(),
        folder_id: None,
        created_at: 0,
        last_active: 0,
        position: 0,
        sandbox_backend: String::new(),
        observed_backend: String::new(),
        env_name: String::new(),
    }
}

// The stop the handler's `ring_step` lands on, for tests that assert about the
// destination rather than its index. Skipping is on (the shipped default);
// these rings are fully expanded, so it only exercises the real path.
fn stepped(ring: &[RingStop], cur: usize, next_dir: bool) -> RingStop {
    ring[ring_step(ring, cur, next_dir, true).expect("ring can move")].clone()
}

#[test]
fn unified_ring_crosses_workspaces_and_terminals() {
    // One workspace + two terminal hosts (local sorts first, then "prod").
    // The ring is [app, local, prod]; stepping from the workspace crosses
    // into the terminals region and wraps back — the two sections read as
    // one. This is exactly the traversal that was silently a no-op before.
    let session = Session {
        id: "/tmp/app".into(),
        worktrees: vec![WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app")],
        active: 0,
    };
    let workspaces = vec![("app".into(), "app".into(), "repo".into(), "/tmp/app".into())];
    let terminals = vec![
        mk_term("shell1", "", "local"),
        mk_term("box", "ssh dave@prod", "ssh"),
    ];
    let rows = crate::sidebar::build_rows(
        &session,
        &workspaces,
        &crate::sidebar::ViewState::default(),
        &crate::sidebar::SidebarStatus::default(),
        &[],
        &[],
        &terminals,
    );
    let ring = unified_ring(&rows, &terminals);
    assert_eq!(
        ring,
        vec![
            RingStop::Workspace {
                slug: "app".into(),
                repo_path: Some("/tmp/app".into()),
                collapsed: false,
            },
            RingStop::TerminalHost {
                key: "local".into(),
                collapsed: false,
            },
            RingStop::TerminalHost {
                key: "prod".into(),
                collapsed: false,
            },
        ],
    );
    // From the workspace (resolved by slug), Next crosses into terminals…
    let cur = ring_current_index(&ring, Some("app"), None).unwrap();
    assert_eq!(cur, 0);
    assert_eq!(
        stepped(&ring, cur, true),
        RingStop::TerminalHost {
            key: "local".into(),
            collapsed: false,
        },
    );
    // …and Prev wraps backward from the workspace onto the last terminal host.
    assert_eq!(
        stepped(&ring, cur, false),
        RingStop::TerminalHost {
            key: "prod".into(),
            collapsed: false,
        },
    );
    // From a terminal host, resolution is by host key; Next wraps to the
    // workspace, crossing the boundary the other way.
    let cur_t = ring_current_index(&ring, None, Some("prod")).unwrap();
    assert_eq!(cur_t, 2);
    assert_eq!(
        stepped(&ring, cur_t, true),
        RingStop::Workspace {
            slug: "app".into(),
            repo_path: Some("/tmp/app".into()),
            collapsed: false,
        },
    );
}

#[test]
fn ring_resolves_by_slug_and_keeps_live_fallback() {
    // A live-fallback workspace (empty repo_path in the workspace list) is
    // DROPPED by `sidebar_workspace_order`, which is what made the old
    // `position(|p| *p == session.id)` lookup return None → silent no-op.
    // The ring KEEPS it (with `repo_path: None`) and resolves the current
    // position by slug, so the motion still works.
    let session = Session {
        id: "/tmp/app".into(),
        worktrees: vec![WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app")],
        active: 0,
    };
    // Empty repo_path marks a live fallback (see hydrate::workspace_list).
    let workspaces = vec![("app".into(), "app".into(), "repo".into(), String::new())];
    let terminals = vec![mk_term("shell1", "", "local")];
    let rows = crate::sidebar::build_rows(
        &session,
        &workspaces,
        &crate::sidebar::ViewState::default(),
        &crate::sidebar::SidebarStatus::default(),
        &[],
        &[],
        &terminals,
    );
    // The old path-based order drops the live fallback entirely.
    assert!(sidebar_workspace_order(&rows).is_empty());
    // The ring keeps it, and slug resolution locates it (never a no-op).
    let ring = unified_ring(&rows, &terminals);
    assert_eq!(
        ring,
        vec![
            RingStop::Workspace {
                slug: "app".into(),
                repo_path: None,
                collapsed: false,
            },
            RingStop::TerminalHost {
                key: "local".into(),
                collapsed: false,
            },
        ],
    );
    assert_eq!(ring_current_index(&ring, Some("app"), None), Some(0));
    // Next crosses into the terminals region rather than no-op.
    assert_eq!(
        stepped(&ring, 0, true),
        RingStop::TerminalHost {
            key: "local".into(),
            collapsed: false,
        },
    );
}

#[test]
fn ring_current_index_none_when_active_absent() {
    // When neither the active slug nor host key is on screen, the resolver
    // returns None and the handler starts from 0 (still moves, never no-op).
    let ring = vec![
        RingStop::Workspace {
            slug: "app".into(),
            repo_path: Some("/tmp/app".into()),
            collapsed: false,
        },
        RingStop::TerminalHost {
            key: "local".into(),
            collapsed: false,
        },
    ];
    assert_eq!(ring_current_index(&ring, Some("ghost"), None), None);
    assert_eq!(ring_current_index(&ring, None, Some("ghost")), None);
}

#[test]
fn ring_navigates_back_to_top_workspace() {
    // Two DB-backed workspaces: thegn at index 0 (the top) and school at index 1.
    // The session is currently in school. Stepping Up must land on thegn with a
    // real repo_path — never a live fallback, which would silently block the switch.
    // This is the exact scenario: "Shift+Alt+Up does not select thegn (the top one)."
    let school_session = Session {
        id: "/tmp/school".into(),
        worktrees: vec![WorktreeGroup::new(
            "school/home",
            GroupKind::Home,
            "/tmp/school",
        )],
        active: 0,
    };
    let workspaces = vec![
        (
            "thegn".into(),
            "thegn".into(),
            "repo".into(),
            "/tmp/thegn".into(),
        ),
        (
            "school".into(),
            "school".into(),
            "repo".into(),
            "/tmp/school".into(),
        ),
    ];
    let rows = crate::sidebar::build_rows(
        &school_session,
        &workspaces,
        &crate::sidebar::ViewState::default(),
        &crate::sidebar::SidebarStatus::default(),
        &[],
        &[],
        &[],
    );
    let ring = unified_ring(&rows, &[]);
    // thegn is the top workspace with a real path (not a live fallback).
    assert_eq!(
        ring,
        vec![
            RingStop::Workspace {
                slug: "thegn".into(),
                repo_path: Some("/tmp/thegn".into()),
                collapsed: false,
            },
            RingStop::Workspace {
                slug: "school".into(),
                repo_path: Some("/tmp/school".into()),
                collapsed: false,
            },
        ],
    );
    // From school (cur=1), Prev (Up) steps back to thegn (cur=0).
    let cur = ring_current_index(&ring, Some("school"), None).unwrap();
    assert_eq!(cur, 1);
    assert_eq!(
        stepped(&ring, cur, false),
        RingStop::Workspace {
            slug: "thegn".into(),
            repo_path: Some("/tmp/thegn".into()),
            collapsed: false,
        },
    );
    // From thegn (cur=0), Next (Down) steps to school (cur=1).
    let cur_thegn = ring_current_index(&ring, Some("thegn"), None).unwrap();
    assert_eq!(cur_thegn, 0);
    assert_eq!(
        stepped(&ring, cur_thegn, true),
        RingStop::Workspace {
            slug: "school".into(),
            repo_path: Some("/tmp/school".into()),
            collapsed: false,
        },
    );
}

#[test]
fn forgetting_closed_worktree_registry_prevents_restart_readoption() {
    let root = std::env::temp_dir().join(format!(
        "thegn-close-worktree-{}-{}",
        std::process::id(),
        now_secs()
    ));
    let repo = root.join("app");
    let feat = root.join("app-feat");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&feat).unwrap();
    let db = thegn_core::db::Db::open_at(&root.join("state/thegn.db")).unwrap();
    let repo_s = repo.to_string_lossy().into_owned();
    let feat_s = feat.to_string_lossy().into_owned();
    let mut session = Session {
        id: repo_s.clone(),
        worktrees: vec![
            WorktreeGroup::new("app/home", GroupKind::Home, &repo_s),
            WorktreeGroup::new("app/feat", GroupKind::Branch, &feat_s),
        ],
        active: 1,
    };
    session.persist(&db, &repo_s, now_secs()).unwrap();
    db.put_worktree("app/feat", &repo_s, &feat_s, "feat", None, None)
        .unwrap();
    // Queue the branch for merge: forgetting the worktree must also reap this row
    // so the statusbar MQ badge stops counting a branch we just closed.
    db.enqueue_merge(&feat_s, "feat", "main").unwrap();
    assert_eq!(db.list_merge_queue().unwrap().len(), 1);

    let closing = session.worktrees[1].clone();
    forget_worktree_group(&db, &session.id, &closing, true, None);
    assert!(
        db.list_merge_queue().unwrap().is_empty(),
        "closing a worktree should drop its merge-queue row"
    );
    session.close_active_group();
    session.persist(&db, &repo_s, now_secs()).unwrap();

    let resurrected = Session::resurrect(&db, &repo_s).unwrap();
    assert_eq!(
        resurrected
            .worktrees
            .iter()
            .map(|g| g.name.as_str())
            .collect::<Vec<_>>(),
        vec!["app/home"]
    );
    assert!(
        db.worktree_for_tab(&thegn_core::db::session(), "app/feat")
            .unwrap()
            .is_none()
    );
    let _ = std::fs::remove_dir_all(&root); // best-effort: test cleanup: scratch removal must never fail the test
}

#[test]
fn resurrect_orders_worktrees_by_persisted_position() {
    let root = std::env::temp_dir().join(format!(
        "thegn-resurrect-order-{}-{}",
        std::process::id(),
        now_secs()
    ));
    let repo = root.join("app");
    let alpha = root.join("app-alpha");
    let beta = root.join("app-beta");
    for d in [&repo, &alpha, &beta] {
        std::fs::create_dir_all(d).unwrap();
    }
    let db = thegn_core::db::Db::open_at(&root.join("state/thegn.db")).unwrap();
    let repo_s = repo.to_string_lossy().into_owned();
    let alpha_s = alpha.to_string_lossy().into_owned();
    let beta_s = beta.to_string_lossy().into_owned();

    let session = Session {
        id: repo_s.clone(),
        worktrees: vec![
            WorktreeGroup::new("app/home", GroupKind::Home, &repo_s),
            WorktreeGroup::new("app/alpha", GroupKind::Branch, &alpha_s),
            WorktreeGroup::new("app/beta", GroupKind::Branch, &beta_s),
        ],
        active: 0,
    };
    session.persist(&db, &repo_s, now_secs()).unwrap();
    // Register both branches; positions are assigned in call order.
    db.put_worktree("app/alpha", &repo_s, &alpha_s, "alpha", None, None)
        .unwrap();
    db.put_worktree("app/beta", &repo_s, &beta_s, "beta", None, None)
        .unwrap();

    // home leads the raw vec; registered branches trail it newest first
    // (beta before alpha), directly below the main checkout.
    let r = Session::resurrect(&db, &repo_s).unwrap();
    assert_eq!(
        r.worktrees
            .iter()
            .map(|g| g.name.as_str())
            .collect::<Vec<_>>(),
        vec!["app/home", "app/beta", "app/alpha"]
    );

    // A manual reorder (swap positions) survives resurrect: alpha now
    // precedes beta.
    db.swap_worktree_positions(&alpha_s, &beta_s).unwrap();
    let r = Session::resurrect(&db, &repo_s).unwrap();
    assert_eq!(
        r.worktrees
            .iter()
            .map(|g| g.name.as_str())
            .collect::<Vec<_>>(),
        vec!["app/home", "app/alpha", "app/beta"]
    );

    let _ = std::fs::remove_dir_all(&root); // best-effort: test cleanup: scratch removal must never fail the test
}

#[test]
fn center_context_hints_include_close_tab_and_split_controls() {
    let cfg = thegn_core::config::Config::default();
    let focus = crate::focus::FocusState::default();
    let panel = crate::panel::PanelUi::default();
    let hints = crate::keyhint::context_hints(&focus, &panel, &cfg);

    let has = |c: &str, l: &str| hints.iter().any(|(hc, hl)| hc == c && hl == l);
    // Smart close on `Alt-x`; worktree-removal escalates to `Alt-X` (distinct
    // hint so both surface in the context bar). Chords render hyphenated
    // (`to_hint`), the same form as the cheatsheet and the help page.
    assert!(has("Alt-x", "close"), "hints were {hints:?}");
    assert!(has("Alt-X", "del wt"), "hints were {hints:?}");
    assert!(has("Alt-n", "split↓"), "hints were {hints:?}");
    assert!(has("Alt-N", "split→"), "hints were {hints:?}");
}

#[test]
fn center_context_hints_follow_keybind_overrides() {
    let mut cfg = thegn_core::config::Config::default();
    cfg.keybinds.insert("close".into(), "Ctrl Alt x".into());
    let focus = crate::focus::FocusState::default();
    let panel = crate::panel::PanelUi::default();
    let hints = crate::keyhint::context_hints(&focus, &panel, &cfg);

    let has = |c: &str, l: &str| hints.iter().any(|(hc, hl)| hc == c && hl == l);
    assert!(has("Ctrl-Alt-x", "close"), "hints were {hints:?}");
    assert!(!has("Alt-x", "close"), "hints were {hints:?}");
}

#[test]
fn pane_event_channel_capacity_is_small_for_backpressure() {
    assert_eq!(PANE_EVENT_CHANNEL_CAPACITY, 256);
}

#[test]
fn pane_event_channel_is_actually_bounded() {
    let (tx, mut rx) = tokio_mpsc::channel::<PaneEvent>(PANE_EVENT_CHANNEL_CAPACITY);
    for _ in 0..PANE_EVENT_CHANNEL_CAPACITY {
        tx.try_send(PaneEvent::Output(1, Vec::new()))
            .expect("within capacity should enqueue");
    }
    assert!(
        matches!(
            tx.try_send(PaneEvent::Output(1, Vec::new())),
            Err(tokio_mpsc::error::TrySendError::Full(_))
        ),
        "PTY readers must hit backpressure instead of buffering unbounded output"
    );
    assert!(rx.try_recv().is_ok(), "draining releases capacity");
    tx.try_send(PaneEvent::Output(1, Vec::new()))
        .expect("one drained slot should be reusable");
}

#[test]
fn drawer_pool_respects_zero_limit_and_evicts_oldest() {
    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(PANE_EVENT_CHANNEL_CAPACITY);
    let mut panes = Panes::new(tx);
    let mut pool = DrawerPool::default();
    let a = std::path::Path::new("/tmp/a");
    let b = std::path::Path::new("/tmp/b");
    let a_key = crate::drawer_state::DrawerPoolKey::worktree(a, "files");
    let b_key = crate::drawer_state::DrawerPoolKey::worktree(b, "files");

    // limit 0 = no pooling; the just-hidden pane is torn down immediately.
    pool.stash_key(a_key.clone(), 1, 0, &mut panes);
    assert!(!pool.contains_key(&a_key));

    // limit 1 keeps only the most recent; stashing b evicts a.
    pool.stash_key(a_key.clone(), 1, 1, &mut panes);
    assert!(pool.contains_key(&a_key));
    pool.stash_key(b_key.clone(), 2, 1, &mut panes);
    assert!(!pool.contains_key(&a_key));
    assert!(pool.contains_key(&b_key));
    assert_eq!(pool.take_key(&b_key), Some(2));
    assert!(!pool.contains_key(&b_key));

    // remove_id forgets a pooled drawer whose process exited on its own.
    pool.stash_key(a_key.clone(), 3, 2, &mut panes);
    assert!(pool.remove_id(3));
    assert!(!pool.remove_id(3));
}

#[test]
fn font_palette_has_escape_ctrl_c_and_empty_q_cancels() {
    let mut p = crate::palette::Palette::new(vec![crate::palette::PaletteItem::new(
        "font:JetBrainsMono Nerd Font",
        "JetBrainsMono Nerd Font",
    )]);
    assert!(palette_cancel_key(&p, &KeyCode::Escape, Modifiers::NONE));
    assert!(palette_cancel_key(
        &p,
        &KeyCode::Char('\x1b'),
        Modifiers::NONE
    ));
    assert!(palette_cancel_key(&p, &KeyCode::Char('c'), Modifiers::CTRL));
    assert!(palette_cancel_key(&p, &KeyCode::Char('q'), Modifiers::NONE));

    p.push_char('j');
    assert!(!palette_cancel_key(
        &p,
        &KeyCode::Char('q'),
        Modifiers::NONE
    ));
}

#[test]
fn generic_command_palette_does_not_treat_plain_q_as_cancel() {
    let p = crate::palette::Palette::new(vec![crate::palette::PaletteItem::new("quit", "Quit")]);
    assert!(!palette_cancel_key(
        &p,
        &KeyCode::Char('q'),
        Modifiers::NONE
    ));
    assert!(palette_cancel_key(&p, &KeyCode::Escape, Modifiers::NONE));
    assert!(palette_cancel_key(
        &p,
        &KeyCode::Char('\x1b'),
        Modifiers::NONE
    ));
}

/// A SidebarState whose `persist` writes to a temp DB scope rather than the
/// user DB — set via XDG_STATE_HOME guarded by the test itself is avoided;
/// instead these tests exercise only in-memory state transitions and the
/// rebuilt row visibility (persistence is covered by db.rs::ui_state tests).
fn focused_state(model: &mut FrameModel, session: &Session) -> SidebarState {
    let mut sb = SidebarState {
        focused: true,
        ..Default::default()
    };
    sb.rebuild(model, session);
    sb
}

fn press(
    sb: &mut SidebarState,
    ch: char,
    model: &mut FrameModel,
    session: &Session,
) -> SidebarOutcome {
    sb.handle_key(&KeyCode::Char(ch), Modifiers::NONE, model, session)
}

#[test]
fn sidebar_filter_hides_nonmatching_rows() {
    let session = two_worktree_session();
    let mut model = build_initial_model(&session, None);
    model.sidebar_workspaces = vec![("app".into(), "app".into(), "repo".into(), String::new())];
    let mut sb = focused_state(&mut model, &session);

    press(&mut sb, '/', &mut model, &session);
    for c in "feat".chars() {
        press(&mut sb, c, &mut model, &session);
    }
    let visible: Vec<String> = model
        .sidebar_rows
        .iter()
        .filter(|r| r.visible)
        .map(|r| r.label.clone())
        .collect();
    assert!(visible.contains(&"feat".to_string()));
    assert!(!visible.contains(&"home".to_string()));
}

#[test]
fn sidebar_enter_activates_cursor_row() {
    let session = two_worktree_session();
    let mut model = build_initial_model(&session, None);
    model.sidebar_workspaces = vec![("app".into(), "app".into(), "repo".into(), String::new())];
    let mut sb = focused_state(&mut model, &session);
    // Rows: app(ws), home, feat. Move to feat and Enter → activate it.
    press(&mut sb, 'j', &mut model, &session);
    press(&mut sb, 'j', &mut model, &session);
    let out = sb.handle_key(&KeyCode::Enter, Modifiers::NONE, &mut model, &session);
    match out {
        SidebarOutcome::Activate(crate::sidebar::RowTarget::Tab(gi, ti)) => {
            assert_eq!(session.worktrees[gi].name, "app/feat");
            assert_eq!(ti, 0);
        }
        _ => panic!("expected Activate"),
    }
    // Digit keys are no longer a hidden quick-jump (no numbers shown).
    assert!(matches!(
        press(&mut sb, '3', &mut model, &session),
        SidebarOutcome::NotHandled
    ));
}

fn three_worktree_session() -> Session {
    Session {
        id: "s1".into(),
        worktrees: vec![
            WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app"),
            WorktreeGroup::new("app/alpha", GroupKind::Branch, "/tmp/app-alpha"),
            WorktreeGroup::new("app/beta", GroupKind::Branch, "/tmp/app-beta"),
        ],
        active: 2, // beta
    }
}

#[test]
fn rebuild_reanchors_focused_cursor_by_identity_across_a_resort() {
    // A rebuild that reorders rows (sort change, hydration re-rank, prune)
    // must keep the highlight on the same ROW, not the same index — a raw
    // index would silently retarget a queued `d`/`Enter` at whichever row
    // inherited the slot.
    let session = Session {
        id: "s1".into(),
        worktrees: vec![
            WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app"),
            WorktreeGroup::new("app/zeta", GroupKind::Branch, "/tmp/app-zeta"),
            WorktreeGroup::new("app/alpha", GroupKind::Branch, "/tmp/app-alpha"),
        ],
        active: 0,
    };
    let mut model = build_initial_model(&session, None);
    model.sidebar_workspaces = vec![("app".into(), "app".into(), "repo".into(), String::new())];
    let mut sb = focused_state(&mut model, &session);

    // Manual order: [app(ws), home, zeta, alpha]. Park the cursor on alpha.
    sb.cursor = 3;
    sb.sync(&mut model);
    assert_eq!(sb.selected_row(&model).unwrap().label, "alpha");

    // Name sort reorders to [app(ws), home, alpha, zeta]; the cursor follows
    // alpha to its new slot instead of staying on index 3 (now zeta).
    sb.view.sort = crate::sidebar::SortMode::Name;
    sb.rebuild(&mut model, &session);
    assert_eq!(sb.selected_row(&model).unwrap().label, "alpha");
    assert_eq!(sb.cursor, 2);

    // Unfocused rebuilds still follow the active worktree, not the anchor.
    sb.focused = false;
    sb.rebuild(&mut model, &session);
    assert_eq!(sb.cursor, visible_index_of_active(&model));
}

#[test]
fn home_and_up_reach_a_removed_projects_fallback_header() {
    // Startup after removing the current project reconstructs a transient
    // workspace entry from the live session. THE-2378's fixture includes the
    // recovered root from ef25cedd90, so this exercises keyboard navigation
    // with the same top fallback row that the user reported.
    let session = Session {
        id: "/tmp/removed-app".into(),
        worktrees: vec![WorktreeGroup::new(
            "removed-app/home",
            GroupKind::Home,
            "/tmp/removed-app",
        )],
        active: 0,
    };
    let db = thegn_core::db::Db::open_memory().unwrap();
    db.tombstone_workspace("/tmp/removed-app").unwrap();
    assert!(db.workspaces().unwrap().is_empty());
    let mut model = build_initial_model(&session, Some(&db));
    // The startup workspace list must keep this tombstoned project transient
    // while carrying the root recovered by ef25cedd90.
    assert!(db.workspace_tombstoned("/tmp/removed-app").unwrap());
    assert_eq!(model.sidebar_workspaces.len(), 1);
    assert_eq!(model.sidebar_workspaces[0].3, "/tmp/removed-app");
    let mut sb = focused_state(&mut model, &session);
    let fallback = model
        .sidebar_rows
        .iter()
        .find(|row| row.kind == crate::sidebar::RowKind::Workspace)
        .expect("startup fallback workspace row is present");
    assert_eq!(fallback.pin_key, "removed-app");
    assert_eq!(fallback.worktree_path.as_deref(), Some("/tmp/removed-app"));
    assert_eq!(
        model
            .sidebar_rows
            .iter()
            .filter(|row| row.visible)
            .position(|row| row.pin_key == "removed-app"),
        Some(0),
        "the fallback is the first visible row"
    );

    sb.handle_key(&KeyCode::Home, Modifiers::NONE, &mut model, &session);
    assert_eq!(sb.cursor, 0, "Home lands on the fallback project row");
    assert_eq!(sb.selected_row(&model).unwrap().pin_key, "removed-app");

    // From the active home worktree immediately below its project header,
    // Up must visit that header rather than skipping over it.
    sb.cursor = 1;
    sb.sync(&mut model);
    sb.handle_key(&KeyCode::UpArrow, Modifiers::NONE, &mut model, &session);
    assert_eq!(sb.cursor, 0, "Up lands on the fallback project row");
    assert_eq!(sb.selected_row(&model).unwrap().pin_key, "removed-app");
}

/// The freeze arms on the focus edge and is held by focus, and `rebuild`'s lazy
/// expiry drops it once focus is gone — the no-timer contract. This is the
/// mechanism the loop wires at the `sidebar_focus_gained` edge; the loop body
/// itself isn't callable from a test, so the helpers are driven directly.
#[test]
fn the_sort_freeze_arms_on_focus_and_expires_lazily_once_focus_is_gone() {
    let session = Session {
        id: "s1".into(),
        worktrees: vec![
            WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app"),
            WorktreeGroup::new("app/zeta", GroupKind::Branch, "/tmp/app-zeta"),
        ],
        active: 0,
    };
    let mut model = build_initial_model(&session, None);
    model.sidebar_workspaces = vec![("app".into(), "app".into(), "repo".into(), String::new())];
    model
        .sidebar_status
        .activity_recency
        .insert("/tmp/app-zeta".into(), 500.0);
    let mut sb = focused_state(&mut model, &session);
    sb.freeze_sort = true;
    sb.view.sort = crate::sidebar::SortMode::Live;

    // Focus gain arms it, and the mirrored flag reaches the renderer.
    crate::sidebar_freeze::arm(&mut sb, &model.sidebar_status);
    assert!(sb.view.freeze.is_some());
    sb.sync(&mut model);
    assert!(model.sidebar_sort_frozen);

    // Re-arming while held is a no-op: tracking the live keys on every
    // keystroke would freeze nothing at all.
    let held = sb.view.freeze.clone();
    model
        .sidebar_status
        .activity_recency
        .insert("/tmp/app".into(), 900.0);
    crate::sidebar_freeze::arm(&mut sb, &model.sidebar_status);
    assert_eq!(sb.view.freeze, held, "the original snapshot must be kept");

    // Still focused ⇒ a rebuild does NOT expire it, however long it has been.
    sb.freeze_until = Some(std::time::Instant::now() - std::time::Duration::from_secs(60));
    sb.rebuild(&mut model, &session);
    assert!(
        sb.view.freeze.is_some(),
        "focus outranks the grace deadline"
    );

    // Focus gone and the grace expired ⇒ the NEXT rebuild drops it. No timer
    // fired; the rebuild was going to happen anyway.
    sb.focused = false;
    sb.rebuild(&mut model, &session);
    assert!(sb.view.freeze.is_none());
    assert!(sb.freeze_until.is_none());
    sb.sync(&mut model);
    assert!(!model.sidebar_sort_frozen);
}

/// A pane-driven `Alt+↑/↓` arms a grace freeze with the sidebar unfocused; it
/// must survive rebuilds until the deadline, or the hydration tick landing
/// 0-500ms later re-ranks the list the user is stepping through.
#[test]
fn a_grace_freeze_outlives_rebuilds_while_the_sidebar_is_unfocused() {
    let session = Session {
        id: "s1".into(),
        worktrees: vec![WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app")],
        active: 0,
    };
    let mut model = build_initial_model(&session, None);
    model.sidebar_workspaces = vec![("app".into(), "app".into(), "repo".into(), String::new())];
    let mut sb = focused_state(&mut model, &session);
    sb.freeze_sort = true;
    sb.view.sort = crate::sidebar::SortMode::Live;
    sb.focused = false;

    crate::sidebar_freeze::arm(&mut sb, &model.sidebar_status);
    sb.freeze_until = Some(std::time::Instant::now() + std::time::Duration::from_secs(30));
    sb.rebuild(&mut model, &session);
    assert!(sb.view.freeze.is_some(), "the grace holds without focus");

    sb.freeze_until = Some(std::time::Instant::now() - std::time::Duration::from_millis(1));
    sb.rebuild(&mut model, &session);
    assert!(sb.view.freeze.is_none(), "and lapses once it runs out");
}

/// The freeze is off for the sorts that cannot move a row on their own, and off
/// entirely when the config key is.
#[test]
fn the_sort_freeze_never_arms_for_static_sorts_or_when_disabled() {
    let session = Session {
        id: "s1".into(),
        worktrees: vec![WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app")],
        active: 0,
    };
    let mut model = build_initial_model(&session, None);
    let mut sb = focused_state(&mut model, &session);
    sb.freeze_sort = true;

    for mode in [
        crate::sidebar::SortMode::Manual,
        crate::sidebar::SortMode::Name,
        crate::sidebar::SortMode::Recent,
    ] {
        sb.view.sort = mode;
        crate::sidebar_freeze::arm(&mut sb, &model.sidebar_status);
        assert!(sb.view.freeze.is_none(), "{mode:?} has nothing to hold");
    }

    sb.view.sort = crate::sidebar::SortMode::Live;
    sb.freeze_sort = false;
    crate::sidebar_freeze::arm(&mut sb, &model.sidebar_status);
    assert!(sb.view.freeze.is_none(), "[ui] sidebar_freeze_sort = false");

    // `rearm` re-snapshots while focused (a sort/filter change), and is a plain
    // thaw once focus is elsewhere.
    sb.freeze_sort = true;
    crate::sidebar_freeze::arm(&mut sb, &model.sidebar_status);
    assert!(sb.view.freeze.is_some());
    crate::sidebar_freeze::rearm(&mut sb, &model.sidebar_status);
    assert!(
        sb.view.freeze.is_some(),
        "still on the bar: hold the new order"
    );
    sb.focused = false;
    crate::sidebar_freeze::rearm(&mut sb, &model.sidebar_status);
    assert!(sb.view.freeze.is_none());
}

#[test]
fn move_active_worktree_reorders_within_workspace_and_anchors_home() {
    // Holds the env lock: move_active_worktree opens the user DB to persist
    // the swap; point it at a throwaway scope (the swap no-ops on unknown
    // paths — we assert the in-memory reorder, which is the user-visible bit).
    let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let state_home = std::env::temp_dir().join(format!(
        "thegn-move-wt-{}-{}",
        std::process::id(),
        now_secs()
    ));
    // SAFETY: test holds ENV_LOCK; sets/clears an XDG var around the calls.
    let _xdg = XdgGuard::set(&state_home);

    let mut session = three_worktree_session();
    let mut model = build_initial_model(&session, None);
    model.sidebar_workspaces = vec![("app".into(), "app".into(), "repo".into(), String::new())];
    let mut sb = SidebarState::default();
    sb.rebuild(&mut model, &session);

    // Move beta up: it swaps with alpha and remains active.
    assert!(sb.move_active_worktree(&mut model, &mut session, true));
    let order: Vec<&str> = session.worktrees.iter().map(|g| g.name.as_str()).collect();
    assert_eq!(order, vec!["app/home", "app/beta", "app/alpha"]);
    assert_eq!(session.worktrees[session.active].name, "app/beta");
    // The cursor follows the moved worktree (now the active row) so the
    // highlight travels with the item rather than stranding on its old slot.
    assert_eq!(sb.cursor, visible_index_of_active(&model));
    assert!(sb.selected_row(&model).is_some_and(|r| r.active));

    // Move beta up again: the slot above is home — blocked, nothing moves.
    assert!(!sb.move_active_worktree(&mut model, &mut session, true));
    let order: Vec<&str> = session.worktrees.iter().map(|g| g.name.as_str()).collect();
    assert_eq!(order, vec!["app/home", "app/beta", "app/alpha"]);

    let _ = std::fs::remove_dir_all(&state_home); // best-effort: test cleanup: scratch removal must never fail the test
}

#[test]
fn move_under_computed_sort_flips_to_manual() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let state_home = std::env::temp_dir().join(format!(
        "thegn-move-flip-{}-{}",
        std::process::id(),
        now_secs()
    ));
    // SAFETY: test holds ENV_LOCK; sets/clears an XDG var around the calls.
    let _xdg = XdgGuard::set(&state_home);

    let mut session = three_worktree_session();
    let mut model = build_initial_model(&session, None);
    model.sidebar_workspaces = vec![("app".into(), "app".into(), "repo".into(), String::new())];
    let mut sb = SidebarState::default();
    sb.view.sort = crate::sidebar::SortMode::Name;
    sb.rebuild(&mut model, &session);

    // Moving under a computed sort flips the workspace to Manual so the move
    // is visible and persists.
    assert!(sb.move_active_worktree(&mut model, &mut session, true));
    assert_eq!(sb.view.sort, crate::sidebar::SortMode::Manual);

    let _ = std::fs::remove_dir_all(&state_home); // best-effort: test cleanup: scratch removal must never fail the test
}

#[test]
fn sidebar_multiselect_marks_and_bulk_delete_targets_marked() {
    let session = two_worktree_session();
    let mut model = build_initial_model(&session, None);
    model.sidebar_workspaces = vec![("app".into(), "app".into(), "repo".into(), String::new())];
    let mut sb = focused_state(&mut model, &session);
    // Move to the home worktree row (index 1) and mark it.
    press(&mut sb, 'j', &mut model, &session);
    press(&mut sb, ' ', &mut model, &session);
    assert!(model.sidebar_marked.contains(&1));
    // Move to feat (index 2) and mark it too.
    press(&mut sb, 'j', &mut model, &session);
    press(&mut sb, ' ', &mut model, &session);
    // `d` opens the close-or-delete chooser for the whole marked set (the
    // old X/D pair is gone — removed keys fall through to the keymap).
    let out = sb.handle_key(&KeyCode::Char('d'), Modifiers::NONE, &mut model, &session);
    match out {
        SidebarOutcome::ConfirmCloseOrDelete(t) => {
            assert_eq!(t.len(), 2);
        }
        _ => panic!("expected ConfirmCloseOrDelete"),
    }
    for removed in ['X', 'D'] {
        let out = sb.handle_key(
            &KeyCode::Char(removed),
            Modifiers::NONE,
            &mut model,
            &session,
        );
        assert!(
            matches!(out, SidebarOutcome::NotHandled),
            "{removed} must no longer be a sidebar action",
        );
    }
}

#[test]
fn sidebar_delete_reports_skips_and_confirms_live_marked_worktree() {
    use crate::session::{GroupKind, Session, WorktreeGroup};

    let session = Session {
        id: "s1".into(),
        worktrees: vec![
            WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app"),
            WorktreeGroup::new("lib/live", GroupKind::Branch, "/tmp/lib-live"),
        ],
        active: 0,
    };
    let mut model = build_initial_model(&session, None);
    model.sidebar_workspaces = vec![
        ("app".into(), "app".into(), "repo-app".into(), String::new()),
        ("lib".into(), "lib".into(), "repo-lib".into(), String::new()),
    ];
    let mut sb = focused_state(&mut model, &session);
    let mut dormant =
        crate::sidebar::SidebarRow::base(crate::sidebar::RowKind::Worktree, 1, "dormant", "app");
    dormant.pin_key = "app/dormant".into();
    dormant.tab_target = Some(crate::sidebar::RowTarget::Workspace {
        repo_path: "/tmp/app".into(),
        group: Some("app/dormant".into()),
    });
    model.sidebar_rows.push(dormant);

    let live_idx = model
        .sidebar_rows
        .iter()
        .position(|row| row.pin_key == "lib/live")
        .expect("the live worktree row is present");
    sb.cursor = live_idx;
    sb.marked
        .extend(["app".into(), "app/dormant".into(), "lib/live".into()]);

    let outcome = sb.handle_key(&KeyCode::Char('d'), Modifiers::NONE, &mut model, &session);
    assert!(
        matches!(outcome, SidebarOutcome::ConfirmCloseOrDelete(groups) if groups == vec![1]),
        "expected confirmation for only the marked live group"
    );
    assert_eq!(
        model.status,
        "1 project and 1 dormant worktree skipped — open projects first; select live worktrees to close/delete"
    );
}

#[test]
fn sidebar_destructive_actions_reanchor_cursor_to_active_row() {
    let mut session = two_worktree_session();
    let mut model = build_initial_model(&session, None);
    model.sidebar_workspaces = vec![("app".into(), "app".into(), "repo".into(), String::new())];
    let mut sb = focused_state(&mut model, &session);
    sb.cursor = 0; // stale cursor on the workspace header after a delete/re-sort

    session.switch_to(1);
    refresh_tab_model(&mut model, &session, &mut sb);
    sb.focus_active_row(&mut model);

    let row = sb
        .selected_row(&model)
        .expect("active row should be visible");
    assert!(row.active, "cursor should land on active row, got {row:?}");
    assert_eq!(row.label, "feat");
}

#[test]
fn sidebar_width_adjust_clamps_and_relayouts() {
    // Persisting width opens the global DB; redirect it to a temp dir so the
    let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // test never touches the user's state (mirrors the other DB tests here).
    let state_home = std::env::temp_dir().join(format!("tg-host-width-{}", std::process::id()));
    // SAFETY: test is single-threaded; sets/clears an XDG var around calls.
    let _xdg = XdgGuard::set(&state_home);
    let writer = crate::handlers::sidebar_persist::SidebarWriterTestGuard::new();

    let session = one_tab_session();
    let mut model = build_initial_model(&session, None);
    let mut sb = focused_state(&mut model, &session);
    crate::layout::set_sidebar_width_cfg(Some(150), None);
    crate::layout::set_window_cols(160);
    let first_narrow = press(&mut sb, '<', &mut model, &session);
    assert!(matches!(first_narrow, SidebarOutcome::Relayout));
    assert_eq!(
        sb.width,
        Some(78),
        "nudge starts from the clamped resting width"
    );
    sb.width = Some(150);
    let first_narrow_after_resize = press(&mut sb, '<', &mut model, &session);
    assert!(matches!(
        first_narrow_after_resize,
        SidebarOutcome::Relayout
    ));
    assert_eq!(
        sb.width,
        Some(78),
        "nudge starts from the clamped stored width after a resize"
    );
    crate::layout::set_sidebar_width_cfg(None, None);
    crate::layout::set_window_cols(0);
    // Narrow past the minimum: clamps at SIDEBAR_MIN_WIDTH.
    for _ in 0..20 {
        let _ = press(&mut sb, '<', &mut model, &session); // best-effort: test: the keypress effect is the point; the assert below checks it
    }
    assert_eq!(sb.width, Some(crate::layout::SIDEBAR_MIN_WIDTH));
    let out = press(&mut sb, '>', &mut model, &session);
    assert!(matches!(out, SidebarOutcome::Relayout));
    // The landing width is reported: a nudge that hits the clamp must not read
    // as a dead key.
    assert!(
        model.status.contains("sidebar width"),
        "nudge should report the width it landed on, got {:?}",
        model.status
    );

    writer.flush();
    // SAFETY: test is single-threaded.
    let _ = std::fs::remove_dir_all(&state_home); // best-effort: test cleanup: scratch removal must never fail the test
}

#[test]
fn sidebar_width_nudge_ceiling_is_half_the_window() {
    // The nudge shares the Wide expand's ceiling instead of stopping at the
    // old fixed 48, and it follows the window rather than being frozen.
    let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let state_home = std::env::temp_dir().join(format!("tg-host-wmax-{}", std::process::id()));
    // SAFETY: test is single-threaded; sets/clears an XDG var around calls.
    let _xdg = XdgGuard::set(&state_home);
    let writer = crate::handlers::sidebar_persist::SidebarWriterTestGuard::new();

    let session = one_tab_session();
    let mut model = build_initial_model(&session, None);
    let mut sb = focused_state(&mut model, &session);

    crate::layout::set_window_cols(200);
    for _ in 0..100 {
        let _ = press(&mut sb, '>', &mut model, &session); // best-effort: test: the keypress effect is the point; the assert below checks it
    }
    assert_eq!(sb.width, Some(100), "ceiling should be half of 200 columns");
    assert!(
        sb.width.unwrap() > crate::layout::SIDEBAR_MAX_WIDTH,
        "the raised ceiling must clear the old fixed cap"
    );

    // Shrinking the window pulls the ceiling in on the next nudge.
    crate::layout::set_window_cols(100);
    let _ = press(&mut sb, '>', &mut model, &session); // best-effort: test: the keypress effect is the point; the assert below checks it
    assert_eq!(sb.width, Some(50));

    crate::layout::set_window_cols(0);
    writer.flush();
    // SAFETY: test is single-threaded.
    let _ = std::fs::remove_dir_all(&state_home); // best-effort: test cleanup: scratch removal must never fail the test
}

#[test]
fn sidebar_width_nudge_safely_clamps_a_huge_restored_width() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let state_home = std::env::temp_dir().join(format!("tg-host-whuge-{}", std::process::id()));
    // SAFETY: test is single-threaded; sets/clears an XDG var around calls.
    let _xdg = XdgGuard::set(&state_home);
    crate::layout::set_window_cols(80);

    let mut sb = SidebarState {
        width: Some(usize::MAX),
        ..SidebarState::default()
    };
    let nudged = sb.adjust_width(2);
    let width = sb.width;

    crate::layout::set_window_cols(0);
    // SAFETY: test is single-threaded.
    let _ = std::fs::remove_dir_all(&state_home); // best-effort: test cleanup
    assert_eq!(nudged, 40);
    assert_eq!(width, Some(40));
}

#[test]
fn configured_sidebar_width_and_wide_ratio_drive_effective_cols() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut sb = SidebarState::default();

    // `[ui] sidebar_width` replaces the built-in resting default...
    crate::layout::set_sidebar_width_cfg(Some(40), Some(0.25));
    assert_eq!(sb.effective_cols(160), 40);
    // ...and `sidebar_wide_ratio` sizes the Wide expand (floored at the
    // resting width: a wide expand never narrows).
    sb.expanded = true;
    assert_eq!(sb.effective_cols(160), 40); // 160/4 == the resting 40
    assert_eq!(sb.effective_cols(240), 60); // 240/4 wins over 40
    sb.expanded = false;

    // A width the user nudged or dragged still wins over the config key.
    sb.width = Some(20);
    assert_eq!(sb.effective_cols(160), 20);

    crate::layout::set_sidebar_width_cfg(None, None);
    assert_eq!(
        SidebarState::default().effective_cols(160),
        crate::layout::SIDEBAR_COLS
    );
}

#[test]
fn configured_resting_sidebar_width_is_capped_at_half_the_window() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    crate::layout::set_sidebar_width_cfg(Some(150), None);

    let sb = SidebarState::default();
    assert_eq!(sb.effective_cols(160), 80);

    crate::layout::set_sidebar_width_cfg(None, None);
}

#[test]
fn effective_cols_per_sidebar_mode() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    use crate::layout::{RAIL_COLS, SIDEBAR_COLS, SidebarMode};
    let mut sb = SidebarState::default();
    // Full (default): the layout default width.
    assert_eq!(sb.mode, SidebarMode::Full);
    assert_eq!(sb.effective_cols(160), SIDEBAR_COLS);
    // Rail: the fixed slim width regardless of window size or expand.
    sb.mode = SidebarMode::Rail;
    sb.expanded = true;
    assert_eq!(sb.effective_cols(160), RAIL_COLS);
    // Back to Full + expanded → ~half the window.
    sb.mode = SidebarMode::Full;
    assert_eq!(sb.effective_cols(160), 80);
}

#[test]
fn sidebar_sync_mirrors_mode_for_the_masthead_hidden_chip() {
    // THE-2032: the masthead's hidden-sidebar chip reads `model.sidebar_mode`,
    // so `sync` must carry every leg of the cycle (not only the rail flag).
    use crate::layout::SidebarMode;
    let session = one_tab_session();
    let mut model = build_initial_model(&session, None);
    let mut sb = SidebarState::default();
    for mode in [SidebarMode::Rail, SidebarMode::Hidden, SidebarMode::Full] {
        sb.mode = mode;
        sb.sync(&mut model);
        assert_eq!(model.sidebar_mode, mode);
        assert_eq!(model.sidebar_rail, mode == SidebarMode::Rail);
    }
}

/// THE-4646: on a phone-width terminal `FocusSidebar` shows whole worktree
/// names (the rail's initials cannot tell these two apart), whatever mode is
/// saved.
#[test]
fn focusing_the_sidebar_on_a_phone_shows_readable_worktree_names() {
    use crate::layout::SidebarMode;
    let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let session = Session {
        id: "s1".into(),
        worktrees: vec![
            WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app"),
            WorktreeGroup::new("app/fix-login", GroupKind::Branch, "/tmp/app-login"),
            WorktreeGroup::new("app/fix-logout", GroupKind::Branch, "/tmp/app-logout"),
        ],
        active: 0,
    };
    let supervisor = crate::pins::PinSupervisor::new(true, 0.2);
    for mode in [SidebarMode::Full, SidebarMode::Rail, SidebarMode::Hidden] {
        let mut model = build_initial_model(&session, None);
        model.sidebar_workspaces = vec![("app".into(), "app".into(), "repo".into(), String::new())];
        let mut sb = focused_state(&mut model, &session);
        sb.mode = mode;
        assert!(sb.reveal_full(45));
        assert!(!sb.reveal_full(45), "already open");
        sb.sync(&mut model);
        assert!(!model.sidebar_rail);

        let chrome = crate::handlers::pane_zoom::compute_chrome(
            45,
            25,
            sb.wants_columns(),
            true,
            false,
            sb.overlay,
            crate::layout::PanelWidth::Normal,
            sb.effective_cols(45),
            None,
            &supervisor,
            0,
            false,
            true,
            true,
        );
        let rect = chrome.sidebar.expect("the overlay is on screen");
        let mut surface = Surface::new(45, 25);
        crate::sidebar_view::draw_sidebar(&mut surface, rect, &model);
        let text = surface.screen_chars_to_string();
        for name in ["fix-login", "fix-logout"] {
            assert!(text.contains(name), "{name} from {mode:?}:\n{text}");
        }
    }
}

/// THE-4646: the preferences file is shared with the user's wide terminals, so
/// nothing about the overlay reaches it, and closing it restores the saved mode.
#[test]
fn the_narrow_sidebar_overlay_never_saves_a_mode() {
    use crate::focus::{FocusState, Zone};
    use crate::layout::SidebarMode;
    let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    crate::client_prefs::reset_for_test();
    let saved = || crate::client_prefs::snapshot().sidebar.mode;
    let mut sb = SidebarState::default();
    sb.persist("sidebar_mode", "full");

    assert!(sb.reveal_full(45));
    assert_eq!(saved().as_deref(), Some("full"));
    assert_eq!(sb.mode, SidebarMode::Full);

    // Held while focused and narrow; closed by losing focus or by a resize.
    assert!(!sb.close_stale_overlay(true, 45));
    assert!(sb.close_stale_overlay(false, 45));
    assert!(!sb.close_stale_overlay(false, 45), "already closed");
    assert!(sb.reveal_full(45));
    assert!(sb.close_stale_overlay(true, 160));

    // The mode toggle dismisses the overlay instead of cycling the saved mode.
    assert!(sb.reveal_full(45));
    let mut focus = FocusState {
        zone: Zone::Sidebar,
        locked: false,
    };
    cycle_sidebar_mode(&mut sb, &mut focus, Zone::Sidebar, 45);
    assert!(!sb.overlay);
    assert_eq!(focus.zone, Zone::Center);
    assert_eq!(sb.mode, SidebarMode::Full);
    assert_eq!(saved().as_deref(), Some("full"));

    // Leaving the overlay with `Esc` keeps a Wide expand saved by a wide
    // terminal; once the overlay is closed the collapse works as before.
    let saved_wide = || crate::client_prefs::snapshot().sidebar.expanded;
    sb.expanded = true;
    sb.persist("sidebar_expanded", "1");
    assert!(sb.reveal_full(45));
    assert!(!sb.collapse_wide());
    assert!(sb.expanded);
    assert!(saved_wide());
    assert!(sb.close_stale_overlay(false, 45));
    assert!(sb.collapse_wide());
    assert!(!sb.expanded);
    assert!(!saved_wide());

    // A wide screen still promotes the rail and saves that choice.
    sb.mode = SidebarMode::Rail;
    sb.persist("sidebar_mode", "rail");
    assert!(sb.reveal_full(160));
    assert!(!sb.overlay);
    assert_eq!(saved().as_deref(), Some("full"));
}

#[test]
fn sidebar_e_toggles_wide_expand_and_persists() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Persisting the flag writes the client preferences; redirect them to a temp dir.
    crate::client_prefs::reset_for_test();
    let state_home = std::env::temp_dir().join(format!("tg-host-expand-{}", std::process::id()));
    // SAFETY: test is single-threaded; sets/clears an XDG var around calls.
    let _xdg = XdgGuard::set(&state_home);
    let _writer = crate::handlers::sidebar_persist::SidebarWriterTestGuard::new();

    let session = one_tab_session();
    let mut model = build_initial_model(&session, None);
    let mut sb = focused_state(&mut model, &session);

    // Resting: not expanded; effective width is the layout default.
    assert!(!sb.expanded);
    assert_eq!(sb.effective_cols(160), crate::layout::SIDEBAR_COLS);

    // `e` flips to Wide and asks for a relayout; effective width ≈ half.
    let out = press(&mut sb, 'e', &mut model, &session);
    assert!(matches!(out, SidebarOutcome::Relayout));
    assert!(sb.expanded);
    assert_eq!(sb.effective_cols(160), 80);

    // `e` again restores.
    let _ = press(&mut sb, 'e', &mut model, &session); // best-effort: test: the keypress effect is the point; the assert below checks it
    assert!(!sb.expanded);

    // The flag round-trips through the client preferences: re-expand, then a
    // fresh state loaded from them comes back expanded.
    let _ = press(&mut sb, 'e', &mut model, &session); // best-effort: test: the keypress effect is the point; the assert below checks it
    let mut reloaded = SidebarState::default();
    reloaded.load(&crate::client_prefs::snapshot().sidebar);
    assert!(reloaded.expanded, "expanded state restored from the prefs");

    // A fine `<` nudge drops out of Wide so the change is visible.
    let _ = press(&mut sb, '<', &mut model, &session); // best-effort: test: the keypress effect is the point; the assert below checks it
    assert!(!sb.expanded);

    // SAFETY: test is single-threaded.
    _writer.flush();
    let _ = std::fs::remove_dir_all(&state_home); // best-effort: test cleanup: scratch removal must never fail the test
}

/// `i` cycles the per-row detail line and the choice survives a reload. This
/// is the runtime toggle for `[ui] sidebar_focus_detail`, which used to be
/// reachable only by editing config.
#[test]
fn sidebar_i_cycles_row_detail_and_persists() {
    use thegn_core::config::FocusDetail;
    let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    crate::client_prefs::reset_for_test();
    let state_home = std::env::temp_dir().join(format!("tg-host-detail-{}", std::process::id()));
    // SAFETY: test is single-threaded; sets/clears an XDG var around calls.
    let _xdg = XdgGuard::set(&state_home);
    let _writer = crate::handlers::sidebar_persist::SidebarWriterTestGuard::new();

    let session = one_tab_session();
    let mut model = build_initial_model(&session, None);
    let mut sb = focused_state(&mut model, &session);

    // Resting: config default (all rows), no override held.
    assert_eq!(sb.focus_detail(), FocusDetail::All);

    for expected in [
        FocusDetail::Cursor,
        FocusDetail::Off,
        FocusDetail::All,
        FocusDetail::Cursor,
    ] {
        let out = press(&mut sb, 'i', &mut model, &session);
        assert!(matches!(out, SidebarOutcome::Redraw));
        assert_eq!(sb.focus_detail(), expected);
        // The model the renderer reads follows immediately.
        assert_eq!(model.sidebar_display.focus_detail, expected);
    }
    assert!(!model.status.is_empty(), "the mode change is announced");

    // Round-trips through the client preferences.
    let mut reloaded = SidebarState::default();
    reloaded.load(&crate::client_prefs::snapshot().sidebar);
    assert_eq!(reloaded.focus_detail_override, Some(FocusDetail::Cursor));

    _writer.flush();
    let _ = std::fs::remove_dir_all(&state_home); // best-effort: test cleanup: scratch removal must never fail the test
}

#[test]
fn sidebar_escape_defocuses() {
    let session = one_tab_session();
    let mut model = build_initial_model(&session, None);
    let mut sb = focused_state(&mut model, &session);
    let out = sb.handle_key(&KeyCode::Escape, Modifiers::NONE, &mut model, &session);
    assert!(matches!(out, SidebarOutcome::Defocus));
}

#[test]
fn workspace_pin_persists_globally_not_per_active_workspace() {
    // Regression: pins used to be keyed by `session.id` (the active
    // workspace's repo path), so a pin made while workspace A was active was
    // stranded under A's scope and never reloaded under any other workspace
    // — the sidebar rendered unpinned. Pins now live in the global
    // client preferences: they reload regardless of the active workspace.
    crate::client_prefs::reset_for_test();
    let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let state_home = std::env::temp_dir().join(format!("tg-host-wspin-{}", std::process::id()));
    // SAFETY: test is single-threaded; sets/clears an XDG var around calls.
    let _xdg = XdgGuard::set(&state_home);
    let _writer = crate::handlers::sidebar_persist::SidebarWriterTestGuard::new();

    // Two DB-backed workspaces; the active one is "/tmp/app" (session.id).
    let session = Session {
        id: "/tmp/app".into(),
        worktrees: vec![
            WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app"),
            WorktreeGroup::new("zeta/home", GroupKind::Home, "/tmp/zeta"),
            WorktreeGroup::new("alpha/home", GroupKind::Home, "/tmp/alpha"),
            WorktreeGroup::new("beta/home", GroupKind::Home, "/tmp/beta"),
        ],
        active: 0,
    };
    let mut model = build_initial_model(&session, None);
    model.sidebar_workspaces = vec![
        ("app".into(), "app".into(), "repo".into(), "/tmp/app".into()),
        (
            "zeta".into(),
            "zeta".into(),
            "repo".into(),
            "/tmp/zeta".into(),
        ),
        (
            "alpha".into(),
            "alpha".into(),
            "repo".into(),
            "/tmp/alpha".into(),
        ),
        (
            "beta".into(),
            "beta".into(),
            "repo".into(),
            "/tmp/beta".into(),
        ),
    ];
    let mut sb = focused_state(&mut model, &session);

    // Pin zeta, then alpha through the normal key action; the display order
    // must survive the database's key-sorted readback.
    for slug in ["zeta", "alpha"] {
        sb.cursor = model
            .sidebar_rows
            .iter()
            .filter(|r| r.visible)
            .position(|r| r.kind == crate::sidebar::RowKind::Workspace && r.workspace_slug == slug)
            .expect("workspace row is visible");
        press(&mut sb, 'p', &mut model, &session);
    }

    assert_eq!(sb.view.pins, vec!["zeta", "alpha"]);
    assert_eq!(
        sidebar_workspace_order(&model.sidebar_rows),
        vec![
            "/tmp/zeta".to_string(),
            "/tmp/alpha".to_string(),
            "/tmp/app".to_string(),
            "/tmp/beta".to_string(),
        ],
    );

    // The pin is stored in the sidebar's one global preference group, which
    // has no per-workspace key at all — the heart of the fix.
    let global = crate::client_prefs::snapshot().sidebar;
    assert_eq!(
        global.pins,
        vec!["zeta", "alpha"],
        "pins saved, in order, in the global sidebar preferences",
    );

    // It reloads in pin order — independent of which workspace is active at
    // startup (the cross-workspace failure mode).
    let mut reloaded = SidebarState::default();
    reloaded.load(&global);
    assert_eq!(reloaded.view.pins, vec!["zeta", "alpha"]);

    // Workspace removal clears this pin while the current in-memory vector
    // may still contain zeta. A subsequent pin must not recreate it.
    sb.unpersist("pin:zeta");
    sb.cursor = model
        .sidebar_rows
        .iter()
        .filter(|r| r.visible)
        .position(|r| r.kind == crate::sidebar::RowKind::Workspace && r.workspace_slug == "beta")
        .expect("beta workspace row is visible");
    press(&mut sb, 'p', &mut model, &session);
    let mut reloaded = SidebarState::default();
    reloaded.load(&crate::client_prefs::snapshot().sidebar);
    assert_eq!(reloaded.view.pins, vec!["alpha", "beta"]);

    // SAFETY: test is single-threaded.
    let _ = std::fs::remove_dir_all(&state_home); // best-effort: test cleanup: scratch removal must never fail the test
}

#[test]
fn load_or_seed_session_recovers_tabs_from_db_when_present() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let state_home = std::env::temp_dir().join(format!("test_db_{}", std::process::id()));
    let db_path = state_home.join("thegn/thegn.db");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();

    let db = thegn_core::db::Db::open_at(&db_path).unwrap();
    let _ = db.put_workspace("/tmp/app", "app", "repo"); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
    // The worktree dir must exist on disk — vanished dirs are pruned at
    // load (git is the source of truth).
    let wt_dir = state_home.join("app-feat");
    std::fs::create_dir_all(&wt_dir).unwrap();
    let wt_path = wt_dir.to_string_lossy().into_owned();
    db.put_tab_group(
        "/tmp/app",
        &thegn_core::models::TabGroupRow {
            name: "app/feat".into(),
            kind: "branch".into(),
            worktree: wt_path.clone(),
            ordinal: 0,
            active_tab: 0,
        },
    )
    .unwrap();
    db.put_group_tab(
        "/tmp/app",
        &thegn_core::models::GroupTabRow {
            group_name: "app/feat".into(),
            ordinal: 0,
            title: "1".into(),
            pane_tree: r#"{"leaf":0}"#.into(),
            focused_pane: 0,
            pane_cwds: String::new(),
            pane_cmds: String::new(),
            pane_sessions: String::new(),
            scrollback_snapshot: String::new(),
        },
    )
    .unwrap();

    // SAFETY: test is single-threaded; sets/clears an XDG var around one call.
    let _xdg = XdgGuard::set(&state_home);

    let (session, seeded) =
        load_or_seed_session(std::path::Path::new("/tmp/app"), &Default::default());

    assert_eq!(session.worktrees.len(), 1);
    assert_eq!(session.worktrees[0].name, "app/feat");
    assert_eq!(session.id, "/tmp/app");
    assert!(!seeded, "a resurrected session is not a fresh seed");
}

#[test]
fn load_or_seed_session_ignores_launch_directory() {
    // Directory-agnostic: launching from an unrelated cwd reopens the
    // most-recently-active workspace, never a workspace keyed to the cwd.
    let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let state_home = std::env::temp_dir().join(format!("test_db_agnostic_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&state_home); // best-effort: test cleanup: scratch removal must never fail the test
    let db_path = state_home.join("thegn/thegn.db");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();

    let db = thegn_core::db::Db::open_at(&db_path).unwrap();
    // A registered workspace unrelated to the launch cwd below.
    let _ = db.put_workspace("/tmp/app", "app", "repo"); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
    let wt_dir = state_home.join("app-feat");
    std::fs::create_dir_all(&wt_dir).unwrap();
    db.put_tab_group(
        "/tmp/app",
        &thegn_core::models::TabGroupRow {
            name: "app/feat".into(),
            kind: "branch".into(),
            worktree: wt_dir.to_string_lossy().into_owned(),
            ordinal: 0,
            active_tab: 0,
        },
    )
    .unwrap();

    // SAFETY: test holds ENV_LOCK; sets/clears an XDG var around one call.
    let _xdg = XdgGuard::set(&state_home);
    // Launch from a directory unrelated to either workspace.
    let (session, _) = load_or_seed_session(
        std::path::Path::new("/tmp/somewhere-unrelated"),
        &Default::default(),
    );
    let _ = std::fs::remove_dir_all(&state_home); // best-effort: test cleanup: scratch removal must never fail the test

    assert_eq!(
        session.id, "/tmp/app",
        "should reopen the most-recently-active workspace, not the cwd"
    );
    assert!(
        session.worktrees.iter().any(|g| g.name == "app/feat"),
        "the recent workspace's worktree should be present"
    );
}

#[test]
fn load_or_seed_session_reports_fresh_seed() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let state_home =
        std::env::temp_dir().join(format!("test_db_seed_{}_state", std::process::id()));
    let _ = std::fs::remove_dir_all(&state_home); // best-effort: test cleanup: scratch removal must never fail the test
    std::fs::create_dir_all(state_home.join("thegn")).unwrap();

    // SAFETY: test holds ENV_LOCK; sets/clears an XDG var around one call.
    let _xdg = XdgGuard::set(&state_home);
    let (session, seeded) =
        load_or_seed_session(std::path::Path::new("/tmp/Fresh-Repo"), &Default::default());

    assert!(seeded, "an empty DB seeds a fresh home group");
    assert_eq!(session.worktrees.len(), 1);
    assert_eq!(
        session.worktrees[0].name, "fresh-repo/home",
        "seeded home group is slug-keyed"
    );
}

#[test]
fn hydration_worker_loads_real_workspaces_into_sidebar() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::tempdir().unwrap();
    let config_home = home.path().join("config");
    std::fs::create_dir_all(&config_home).unwrap();
    let state_home =
        std::env::temp_dir().join(format!("test_db_sidebar_{}_state", std::process::id()));
    let db_path = state_home.join("thegn/thegn.db");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();

    let db = thegn_core::db::Db::open_at(&db_path).unwrap();
    let _ = db.put_workspace("/tmp/repo1", "repo1", "repo"); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
    // Ensure some time passes so timestamps are distinctly different
    std::thread::sleep(std::time::Duration::from_millis(10));
    let _ = db.put_workspace("/tmp/repo2", "repo2", "repo"); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth

    let _config = HydrationEnvironment::new(home.path(), &config_home);
    // SAFETY: test holds ENV_LOCK; sets/restores XDG_STATE_HOME around calls.
    let _xdg = XdgGuard::set(&state_home);

    let (session, _) =
        load_or_seed_session(std::path::Path::new("/tmp/repo1"), &Default::default());
    let model = build_model(&session, &db, crate::hydrate::HydrateHints::default());

    let slugs: Vec<&str> = model
        .sidebar_workspaces
        .iter()
        .map(|(s, _, _, _)| s.as_str())
        .collect();
    assert!(
        slugs.contains(&"repo1"),
        "Sidebar should contain repo1, got: {slugs:?}"
    );
    assert!(
        slugs.contains(&"repo2"),
        "Sidebar should contain repo2, got: {slugs:?}"
    );
}

#[test]
fn palette_worktree_switch_persists_active_tab_for_target_workspace() {
    let db_path = std::env::temp_dir().join(format!(
        "tg-host-palette-switch-{}-{}.sqlite",
        std::process::id(),
        now_secs()
    ));
    let db = thegn_core::db::Db::open_at(&db_path).unwrap();
    db.put_workspace("/tmp/repo-a", "repo-a", "repo").unwrap();
    db.put_workspace("/tmp/repo-b", "repo-b", "repo").unwrap();

    let row = |name: &str, ord: i64| thegn_core::models::TabGroupRow {
        name: name.into(),
        kind: "branch".into(),
        worktree: format!("/tmp/{name}"),
        ordinal: ord,
        active_tab: 0,
    };
    db.put_tab_group("/tmp/repo-b", &row("repo-b/home", 0))
        .unwrap();
    db.put_tab_group("/tmp/repo-b", &row("repo-b/feature-x", 1))
        .unwrap();

    let mut session = Session {
        id: "/tmp/repo-a".into(),
        worktrees: vec![WorktreeGroup::new(
            "repo-a/home",
            GroupKind::Home,
            "/tmp/repo-a",
        )],
        active: 0,
    };

    let prepared = Session::prepare_workspace_switch(
        "/tmp/repo-b",
        &db,
        &thegn_core::config::Config::default(),
        false,
    )
    .unwrap();
    session.apply_workspace_switch(
        "/tmp/repo-b",
        prepared,
        &thegn_core::config::Config::default(),
    );
    assert!(session.land_on_group("repo-b/feature-x"));

    assert_eq!(session.id, "/tmp/repo-b");
    assert_eq!(session.active_group().unwrap().name, "repo-b/feature-x");
    // The layout + active-tab write is DEFERRED in production: the cold path
    // of `run::switch_workspace` enqueues the post-remap snapshot on the
    // db_task writer. Apply the same snapshot here (against this test's
    // isolated db) and assert the landing tab persists through it.
    Session::write_layout(&db, &session.layout_snapshot(&session.id, now_secs())).unwrap();
    assert_eq!(
        db.active_tab("/tmp/repo-b").unwrap().as_deref(),
        Some("repo-b/feature-x")
    );
}

fn sidebar_labels(model: &FrameModel) -> Vec<String> {
    model.sidebar_rows.iter().map(|r| r.label.clone()).collect()
}

#[test]
fn refresh_tab_model_updates_sidebar_tree_when_tabs_change() {
    let mut session = one_tab_session();
    let mut model = build_initial_model(&session, None);
    let mut sb = SidebarState::default();

    refresh_tab_model(&mut model, &session, &mut sb);
    assert!(
        sidebar_labels(&model)
            .iter()
            .any(|row| row.contains("home")),
        "sidebar should show the initial home worktree: {:?}",
        sidebar_labels(&model)
    );

    session.add_group(WorktreeGroup::new(
        "app/feature-x",
        GroupKind::Branch,
        "/tmp/app-feature-x",
    ));
    refresh_tab_model(&mut model, &session, &mut sb);

    assert_eq!(model.worktree, "app/feature-x");
    assert!(
        sidebar_labels(&model)
            .iter()
            .any(|row| row.contains("feature-x")),
        "sidebar should include newly-created worktrees immediately: {:?}",
        sidebar_labels(&model)
    );
}

#[test]
fn removing_workspace_drops_its_rows_without_a_hydration() {
    // Regression: "Remove workspace" pruned the DB + live groups but the
    // sidebar row lingered, because refresh_tab_model rebuilds the workspace
    // list from a cached (non-DB) snapshot. The post-confirm handler now
    // prunes the cached lists synchronously; refresh_tab_model must then
    // render no trace of the removed workspace.
    let session = one_tab_session(); // only "app/home" is live
    let mut model = build_initial_model(&session, None);
    let mut sb = SidebarState::default();

    // Two DB-backed workspaces in the cached list; "lib" has no live group.
    model.sidebar_workspaces = vec![
        ("app".into(), "app".into(), "repo".into(), "/tmp/app".into()),
        ("lib".into(), "lib".into(), "repo".into(), "/tmp/lib".into()),
    ];
    model.sidebar_db_worktrees = vec![crate::sidebar::DbWorktree {
        slug: "lib".into(),
        branch: "home".into(),
        repo_path: "/tmp/lib".into(),
        tab_name: "lib/home".into(),
        path: "/tmp/lib".into(),
        folder_id: None,
        sandbox_backend: None,
        env_name: None,
        env_degraded: false,
        sandbox_profile: None,
        external: false,
        folder_gone: false,
    }];

    // The synchronous prune the RemoveWorkspace handler performs (same code).
    crate::handlers::workspace_remove::forget_workspace_in_model(&mut model, "lib", "/tmp/lib");

    refresh_tab_model(&mut model, &session, &mut sb);

    assert!(
        !model.sidebar_rows.iter().any(|r| r.workspace_slug == "lib"),
        "removed workspace and its worktrees should vanish: {:?}",
        sidebar_labels(&model)
    );
    assert!(
        model
            .sidebar_rows
            .iter()
            .any(|r| r.kind == crate::sidebar::RowKind::Workspace && r.workspace_slug == "app"),
        "surviving workspace should still render: {:?}",
        sidebar_labels(&model)
    );
}

#[test]
fn new_workspace_discovery_finds_repos_under_repo_roots() {
    // With repo_roots pointing at a dir containing a git repo, the fuzzy
    // picker's off-loop discovery source finds it.
    let tmp = std::env::temp_dir().join(format!(
        "tg-host-discover-{}-{}",
        std::process::id(),
        now_secs()
    ));
    let repo = tmp.join("myrepo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let repo_s = repo.to_string_lossy().into_owned();

    let cfg = thegn_core::config::Config {
        repo_roots: vec![tmp.to_string_lossy().into_owned()],
        repo_scan_depth: 3,
        ..Default::default()
    };
    let repos = thegn_core::repo::discover_repos(&cfg);
    assert!(
        repos.iter().any(|p| p == &repo_s),
        "discover_repos should find the temp repo: {repos:?}"
    );

    let _ = std::fs::remove_dir_all(&tmp); // best-effort: test cleanup: scratch removal must never fail the test
}

/// End-to-end input path for the Ctrl+1..9 workspace jump: raw terminal
/// bytes → termwiz parse → `normalize_key` → keymap dispatch → action. This
/// is the link the unit tests above can't cover — it proves a real
/// `modifyOtherKeys`/CSI-u terminal report for Ctrl+digit actually reaches
/// `Action::SummonWorkspace(n)` rather than collapsing to a control byte.
fn dispatch_bytes(bytes: &[u8]) -> crate::sequence::MatchResult {
    let mut parser = termwiz::input::InputParser::new();
    let evs = parser.parse_as_vec(bytes, false);
    let key = evs
        .into_iter()
        .find_map(|e| match e {
            InputEvent::Key(k) => Some(k),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no key event decoded from {bytes:?}"));
    let k = normalize_key(key);
    let input_key = crate::sequence::Key::modified(k.key, k.modifiers);
    crate::keymap::default_keymap().dispatch(crate::keymap::Mode::Normal, input_key)
}

#[test]
fn ctrl_digit_csi_u_bytes_reach_summon_workspace() {
    use crate::keymap::Action;
    use crate::sequence::MatchResult::Matched;
    // The CSI-u form a modifyOtherKeys/kitty terminal sends for Ctrl+<digit>
    // (`ESC [ <ascii> ; 5 u`, 5 = 1+ctrl-bit). 49/50/57 = '1'/'2'/'9'.
    assert_eq!(
        dispatch_bytes(b"\x1b[49;5u"),
        Matched(Action::SummonWorkspace(1)),
        "Ctrl+1 (CSI 49;5u) must reach SummonWorkspace(1)"
    );
    assert_eq!(
        dispatch_bytes(b"\x1b[50;5u"),
        Matched(Action::SummonWorkspace(2)),
        "Ctrl+2 (CSI 50;5u) must reach SummonWorkspace(2)"
    );
    assert_eq!(
        dispatch_bytes(b"\x1b[57;5u"),
        Matched(Action::SummonWorkspace(9)),
        "Ctrl+9 (CSI 57;5u) must reach SummonWorkspace(9)"
    );
    // The fixterms / modifyOtherKeys=2 alternate spelling (`CSI 27;5;<n>~`)
    // must decode the same way.
    assert_eq!(
        dispatch_bytes(b"\x1b[27;5;50~"),
        Matched(Action::SummonWorkspace(2)),
        "Ctrl+2 (CSI 27;5;50~) must reach SummonWorkspace(2)"
    );
}

#[test]
fn legacy_nul_byte_does_not_trigger_summon_workspace() {
    use crate::keymap::Action;
    use crate::sequence::MatchResult;
    // Without modifyOtherKeys a terminal sends Ctrl+2 as a bare NUL, which
    // is ambiguous with Ctrl+Space — `normalize_key` resolves it to
    // Ctrl+Space, NOT SummonWorkspace. This documents why thegn relies on
    // the CSI-u report (and why the digit is the discoverable affordance).
    let r = dispatch_bytes(b"\x00");
    assert_ne!(
        r,
        MatchResult::Matched(Action::SummonWorkspace(2)),
        "a bare NUL must not be read as Ctrl+2 → SummonWorkspace"
    );
}

/// The top-level app-tab intercept in `run()` used to claim these chords with
/// `k.modifiers.contains(Modifiers::ALT)` (true for Ctrl+Alt) and then
/// `continue` before `keymap.dispatch` ever ran, so `summon-pin-N` was dead
/// whenever a second app tab existed and GrowStrip/ShrinkStrip were dead on
/// every configuration. The intercept now matches `== Modifiers::ALT`; these
/// assert the chords are bound and reachable once they get there.
#[test]
fn ctrl_alt_digits_reach_summon_pin() {
    use crate::keymap::Action;
    use crate::sequence::MatchResult::Matched;
    // `ESC [ <ascii> ; 7 u` — 7 = 1 + alt(2) + ctrl(4). 49..57 = '1'..'9'.
    for n in 1u8..=9 {
        let bytes = format!("\x1b[{};7u", 48 + n as u32).into_bytes();
        assert_eq!(
            dispatch_bytes(&bytes),
            Matched(Action::SummonPin(n)),
            "Ctrl+Alt+{n} must reach SummonPin({n})"
        );
    }
}

#[test]
fn ctrl_alt_brackets_reach_strip_resize() {
    use crate::keymap::Action;
    use crate::sequence::MatchResult::Matched;
    // 93 = ']', 91 = '['.
    assert_eq!(
        dispatch_bytes(b"\x1b[93;7u"),
        Matched(Action::GrowStrip),
        "Ctrl+Alt+] must reach GrowStrip"
    );
    assert_eq!(
        dispatch_bytes(b"\x1b[91;7u"),
        Matched(Action::ShrinkStrip),
        "Ctrl+Alt+[ must reach ShrinkStrip"
    );
}

#[test]
fn normalize_key_maps_nul_to_ctrl_space() {
    let nul = termwiz::input::KeyEvent {
        key: KeyCode::Char('\0'),
        modifiers: Modifiers::NONE,
    };
    let n = normalize_key(nul);
    assert_eq!(n.key, KeyCode::Char(' '));
    assert!(n.modifiers.contains(Modifiers::CTRL));
    // Already-decoded Ctrl+Space (kitty CSI-u) passes through unchanged.
    let kitty = termwiz::input::KeyEvent {
        key: KeyCode::Char(' '),
        modifiers: Modifiers::CTRL,
    };
    let k = normalize_key(kitty.clone());
    assert_eq!(k.key, kitty.key);
    assert_eq!(k.modifiers, kitty.modifiers);
}

#[test]
fn normalize_key_canonicalizes_kitty_csi_u_control_chars() {
    // Shift+Tab over the kitty protocol arrives as Char('\t') + SHIFT; it
    // must become Tab + SHIFT so key_bytes emits the `ESC [ Z` back-tab
    // (and so apps like Claude Code see a real Shift+Tab, not a plain Tab).
    let shift_tab = normalize_key(termwiz::input::KeyEvent {
        key: KeyCode::Char('\t'),
        modifiers: Modifiers::SHIFT,
    });
    assert_eq!(shift_tab.key, KeyCode::Tab);
    assert_eq!(shift_tab.modifiers, Modifiers::SHIFT);
    assert_eq!(
        crate::input::key_bytes(&shift_tab.key, shift_tab.modifiers).unwrap(),
        b"\x1b[Z"
    );
    // The same canonicalization covers the other ASCII control keys.
    assert_eq!(
        normalize_key(termwiz::input::KeyEvent {
            key: KeyCode::Char('\r'),
            modifiers: Modifiers::SHIFT,
        })
        .key,
        KeyCode::Enter
    );
    assert_eq!(
        normalize_key(termwiz::input::KeyEvent {
            key: KeyCode::Char('\x7f'),
            modifiers: Modifiers::CTRL,
        })
        .key,
        KeyCode::Backspace
    );
    // An unmodified control char (a literal Tab/Esc) is left untouched so
    // is_escape_key and the plain-Tab path keep working.
    assert_eq!(
        normalize_key(termwiz::input::KeyEvent {
            key: KeyCode::Char('\t'),
            modifiers: Modifiers::NONE,
        })
        .key,
        KeyCode::Char('\t')
    );
}

// ── drain helpers ────────────────────────────────────────────────────────

fn mk_key(code: KeyCode) -> InputEvent {
    InputEvent::Key(termwiz::input::KeyEvent {
        key: code,
        modifiers: Modifiers::NONE,
    })
}

fn mk_wheel(up: bool) -> InputEvent {
    use termwiz::input::{MouseButtons, MouseEvent};
    let mut buttons = MouseButtons::VERT_WHEEL;
    if up {
        buttons |= MouseButtons::WHEEL_POSITIVE;
    }
    InputEvent::Mouse(MouseEvent {
        x: 1,
        y: 1,
        mouse_buttons: buttons,
        modifiers: Modifiers::NONE,
    })
}

#[test]
fn drain_key_repeats_coalesces_identical_keys() {
    let key = termwiz::input::KeyEvent {
        key: KeyCode::DownArrow,
        modifiers: Modifiers::NONE,
    };
    // Three identical repeats then a different key.
    let mut q: std::collections::VecDeque<InputEvent> = [
        mk_key(KeyCode::DownArrow),
        mk_key(KeyCode::DownArrow),
        mk_key(KeyCode::Char('x')),
    ]
    .into();
    let (n, leftover) = drain_key_repeats(&key, || q.pop_front());
    assert_eq!(n, 3);
    assert!(matches!(
        leftover,
        Some(InputEvent::Key(k)) if k.key == KeyCode::Char('x')
    ));
    // Empty queue → just the first (count = 1).
    let (n, leftover) = drain_key_repeats(&key, || None);
    assert_eq!(n, 1);
    assert!(leftover.is_none());
}

#[test]
fn drain_key_repeats_stops_on_different_modifiers() {
    let key = termwiz::input::KeyEvent {
        key: KeyCode::DownArrow,
        modifiers: Modifiers::NONE,
    };
    // Same key but with Shift — must stop the drain.
    let shifted = InputEvent::Key(termwiz::input::KeyEvent {
        key: KeyCode::DownArrow,
        modifiers: Modifiers::SHIFT,
    });
    let mut q: std::collections::VecDeque<InputEvent> =
        [mk_key(KeyCode::DownArrow), shifted].into();
    let (n, leftover) = drain_key_repeats(&key, || q.pop_front());
    assert_eq!(n, 2); // first + one plain repeat
    assert!(matches!(
        leftover,
        Some(InputEvent::Key(k)) if k.modifiers == Modifiers::SHIFT
    ));
}

#[test]
fn drain_wheel_ticks_coalesces_same_direction() {
    // 4 up ticks then a down tick.
    let mut q: std::collections::VecDeque<InputEvent> = [
        mk_wheel(true),
        mk_wheel(true),
        mk_wheel(true),
        mk_wheel(false), // opposite direction — stops drain
    ]
    .into();
    let (n, leftover) = drain_wheel_ticks(true, || q.pop_front());
    assert_eq!(n, 4, "first tick + 3 repeats = 4 total");
    assert!(
        matches!(&leftover, Some(InputEvent::Mouse(m)) if !m.mouse_buttons.contains(termwiz::input::MouseButtons::WHEEL_POSITIVE)),
        "leftover should be the down-wheel event"
    );
    // The leftover is back in the caller's hands; the queue should be empty now.
    assert!(q.is_empty());
}

#[test]
fn drain_wheel_ticks_stops_on_direction_reversal() {
    // Only one tick in the queue before a reversal.
    let mut q: std::collections::VecDeque<InputEvent> = [mk_wheel(false)].into();
    let (n, leftover) = drain_wheel_ticks(true, || q.pop_front());
    // count = 1 (the original event the caller already consumed), leftover = the down.
    assert_eq!(n, 1);
    assert!(leftover.is_some());
}

#[test]
fn drain_wheel_ticks_stops_on_non_wheel_event() {
    // A keypress interrupts the wheel drain.
    let mut q: std::collections::VecDeque<InputEvent> =
        [mk_wheel(true), mk_key(KeyCode::Char('q'))].into();
    let (n, leftover) = drain_wheel_ticks(true, || q.pop_front());
    assert_eq!(n, 2, "first + one more wheel = 2");
    assert!(matches!(leftover, Some(InputEvent::Key(_))));
}

#[test]
fn drain_wheel_ticks_empty_queue_returns_one() {
    let (n, leftover) = drain_wheel_ticks(true, || None);
    assert_eq!(n, 1);
    assert!(leftover.is_none());
}

#[test]
fn drain_wheel_ticks_down_direction() {
    // Symmetric: draining down-wheel events.
    let mut q: std::collections::VecDeque<InputEvent> =
        [mk_wheel(false), mk_wheel(false), mk_wheel(true)].into();
    let (n, leftover) = drain_wheel_ticks(false, || q.pop_front());
    assert_eq!(n, 3);
    assert!(
        matches!(&leftover, Some(InputEvent::Mouse(m)) if m.mouse_buttons.contains(termwiz::input::MouseButtons::WHEEL_POSITIVE))
    );
}

fn mk_drag(x: u16, y: u16) -> InputEvent {
    use termwiz::input::{MouseButtons, MouseEvent};
    InputEvent::Mouse(MouseEvent {
        x,
        y,
        mouse_buttons: MouseButtons::LEFT,
        modifiers: Modifiers::NONE,
    })
}

fn mk_release(x: u16, y: u16) -> InputEvent {
    use termwiz::input::{MouseButtons, MouseEvent};
    InputEvent::Mouse(MouseEvent {
        x,
        y,
        mouse_buttons: MouseButtons::NONE,
        modifiers: Modifiers::NONE,
    })
}

fn first_drag(x: u16, y: u16) -> termwiz::input::MouseEvent {
    match mk_drag(x, y) {
        InputEvent::Mouse(m) => m,
        _ => unreachable!(),
    }
}

#[test]
fn drain_drag_keeps_only_the_latest_position() {
    // Three drag samples queued behind the first; only the last position
    // should survive, and the release is handed back to requeue.
    let mut q: std::collections::VecDeque<InputEvent> =
        [mk_drag(5, 5), mk_drag(7, 9), mk_release(7, 9)].into();
    let (last, leftover, crossed_slop) =
        drain_drag_events(first_drag(2, 2), Some((1, 1)), || q.pop_front());
    assert_eq!((last.x, last.y), (7, 9), "latest drag wins");
    assert!(crossed_slop, "movement beyond one cell crosses drag slop");
    assert!(
        matches!(&leftover, Some(InputEvent::Mouse(m)) if !m.mouse_buttons.contains(termwiz::input::MouseButtons::LEFT)),
        "the release stops the drain and is returned"
    );
    assert!(q.is_empty());
}

#[test]
fn drain_drag_empty_queue_returns_first() {
    let (last, leftover, crossed_slop) = drain_drag_events(first_drag(3, 4), Some((2, 3)), || None);
    assert_eq!((last.x, last.y), (3, 4));
    assert!(leftover.is_none());
    assert!(!crossed_slop, "the press position stays within slop");
}

#[test]
fn drain_drag_stops_on_non_drag_event() {
    // A keypress mid-drag interrupts coalescing and is returned.
    let mut q: std::collections::VecDeque<InputEvent> =
        [mk_drag(6, 6), mk_key(KeyCode::Char('x'))].into();
    let (last, leftover, crossed_slop) =
        drain_drag_events(first_drag(1, 1), Some((0, 0)), || q.pop_front());
    assert_eq!((last.x, last.y), (6, 6));
    assert!(matches!(leftover, Some(InputEvent::Key(_))));
    assert!(crossed_slop);
}

#[test]
fn drain_event_repeats_stops_on_first_mismatch() {
    // Exercise the generic core directly with an arbitrary predicate over
    // InputEvent: accept only Char('a') keys; stop on Char('b').
    let mut q: std::collections::VecDeque<InputEvent> = [
        mk_key(KeyCode::Char('a')),
        mk_key(KeyCode::Char('a')),
        mk_key(KeyCode::Char('b')), // mismatch → leftover
        mk_key(KeyCode::Char('a')), // unreachable in this drain
    ]
    .into();
    let (n, leftover) = drain_event_repeats(
        |ev| matches!(ev, InputEvent::Key(k) if k.key == KeyCode::Char('a')),
        || q.pop_front(),
    );
    assert_eq!(n, 3); // first + 2 repeats
    assert!(matches!(
        leftover,
        Some(InputEvent::Key(k)) if k.key == KeyCode::Char('b')
    ));
    // The 4th event is still in the queue (not consumed by the drain).
    assert_eq!(q.len(), 1);
}

#[test]
fn drain_event_repeats_all_matching_drains_to_empty() {
    let mut q: std::collections::VecDeque<InputEvent> =
        [mk_key(KeyCode::Char('a')), mk_key(KeyCode::Char('a'))].into();
    let (n, leftover) = drain_event_repeats(
        |ev| matches!(ev, InputEvent::Key(k) if k.key == KeyCode::Char('a')),
        || q.pop_front(),
    );
    assert_eq!(n, 3); // first + 2 from queue
    assert!(leftover.is_none());
    assert!(q.is_empty());
}

#[test]
fn prune_vanished_group_lands_on_home_and_returns_pane_ids() {
    let mut session = Session {
        id: "/r/app".into(),
        worktrees: vec![
            WorktreeGroup::new("app/home", GroupKind::Home, "/r/app"),
            WorktreeGroup::new("app/feat", GroupKind::Branch, "/wt/feat"),
        ],
        active: 1,
    };
    // Point the doomed group's tab at a known pane id.
    session.worktrees[1].tabs[0].center = crate::center::CenterTree::Leaf(7);

    let mut counts = std::collections::HashMap::new();
    let mut fired = std::collections::HashSet::new();
    let mut extended = std::collections::HashSet::new();
    let ids = prune_vanished_group(
        &mut session,
        1,
        &mut crate::handlers::tab_keys::GroupIndexedState {
            respawn_crash_count: &mut counts,
            shell_watchdog_fired: &mut fired,
            shell_watchdog_extended: &mut extended,
        },
    );
    assert_eq!(ids, vec![7]);
    assert_eq!(session.worktrees.len(), 1);
    assert_eq!(session.active_group().unwrap().name, "app/home");

    // Out of range is a no-op.
    assert!(
        prune_vanished_group(
            &mut session,
            9,
            &mut crate::handlers::tab_keys::GroupIndexedState {
                respawn_crash_count: &mut counts,
                shell_watchdog_fired: &mut fired,
                shell_watchdog_extended: &mut extended,
            },
        )
        .is_empty()
    );
    assert_eq!(session.worktrees.len(), 1);
}

#[test]
fn workspace_pool_stash_take_roundtrips_trees() {
    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
    let mut panes = Panes::new(tx);
    let mut pool = WorkspacePool::default();
    assert!(!pool.contains("/r/a"));
    pool.stash(
        "/r/a".into(),
        ResidentWorkspace {
            worktrees: vec![WorktreeGroup::new("a/home", GroupKind::Home, "/r/a")],
            active: 0,
        },
        &mut panes,
    );
    assert!(pool.contains("/r/a"));
    let rw = pool.take("/r/a").expect("stashed");
    assert_eq!(rw.worktrees.len(), 1);
    assert_eq!(rw.worktrees[0].name, "a/home");
    assert!(!pool.contains("/r/a"), "take removes the entry");
    assert!(pool.take("/r/a").is_none());
}

/// The reported bug: create a terminal in a project, work in it, switch away —
/// and every later visit to that project lands in the terminal instead of the
/// work ("going between workspaces magically jumps to the terminals").
///
/// A terminal shares `session.worktrees` but belongs to a global region: the
/// registry is not scoped to a repo and the group migrates between sessions
/// (`take_terminal_group`). So a workspace's parked landing group must be one of
/// its WORKTREES, whatever the active pointer happened to be at park time.
#[test]
fn parking_a_workspace_from_the_terminals_region_lands_back_on_a_worktree() {
    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
    let mut panes = Panes::new(tx);
    let mut pool = WorkspacePool::default();

    let term = live_terminal(&mut panes, "music", 5);
    pool.stash(
        "/r/a".into(),
        resident_of(
            vec![
                WorktreeGroup::new("a/home", GroupKind::Home, "/r/a"),
                WorktreeGroup::new("a/feat", GroupKind::Branch, "/r/a-feat"),
                term,
            ],
            2, // the user was standing in the terminal
        ),
        &mut panes,
    );

    let rw = pool.take("/r/a").expect("parked");
    assert_eq!(
        rw.worktrees[rw.active].kind,
        GroupKind::Home,
        "resumes on a worktree, never on the terminal that merely resided here"
    );
    assert_eq!(
        rw.worktrees.len(),
        3,
        "the terminal group itself is still parked — only the pointer moved"
    );
}

/// The pointer is only rewritten when it actually names a terminal: a workspace
/// parked while the user was on a worktree resumes on exactly that worktree.
#[test]
fn parking_from_a_worktree_keeps_the_exact_landing_group() {
    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
    let mut panes = Panes::new(tx);
    let mut pool = WorkspacePool::default();
    pool.stash(
        "/r/a".into(),
        resident_of(
            vec![
                WorktreeGroup::new("a/home", GroupKind::Home, "/r/a"),
                WorktreeGroup::new("a/feat", GroupKind::Branch, "/r/a-feat"),
            ],
            1,
        ),
        &mut panes,
    );
    let rw = pool.take("/r/a").expect("parked");
    assert_eq!(rw.active, 1);
    assert_eq!(rw.worktrees[rw.active].name, "a/feat");
}

/// A workspace with nothing BUT a terminal has no worktree to fall back to; the
/// pointer is left alone rather than clamped to something that doesn't exist.
#[test]
fn parking_a_terminal_only_workspace_leaves_the_pointer_alone() {
    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
    let mut panes = Panes::new(tx);
    let mut pool = WorkspacePool::default();
    let term = live_terminal(&mut panes, "solo", 6);
    pool.stash("/r/a".into(), resident_of(vec![term], 0), &mut panes);
    let rw = pool.take("/r/a").expect("parked");
    assert_eq!(rw.active, 0);
}

/// `region_last_w` is a group NAME, not an index. Two things re-index
/// `session.worktrees` underneath the bookmark — a workspace switch, and a
/// terminal migrating out via `take_terminal_group` — and an index bookmark
/// silently landed on whichever worktree had shifted into that slot.
#[test]
fn worktree_landing_resolves_the_bookmark_by_name_across_a_reindex() {
    let mut session = Session {
        id: "/r/a".into(),
        worktrees: vec![
            WorktreeGroup::new("a/home", GroupKind::Home, "/r/a"),
            WorktreeGroup::terminal("music"),
            WorktreeGroup::new("a/feat", GroupKind::Branch, "/r/a-feat"),
        ],
        active: 1,
    };
    // "a/feat" is at index 2 here…
    assert_eq!(worktree_landing(&session, Some("a/feat")), Some(2));
    // …and at index 1 once the terminal migrates to another project. The name
    // still finds it; the old index would now have named "a/feat" -> the wrong
    // group had the order differed.
    session.worktrees.remove(1);
    assert_eq!(worktree_landing(&session, Some("a/feat")), Some(1));

    // An unresolvable bookmark degrades to the home worktree, never to a
    // terminal and never to nothing.
    assert_eq!(worktree_landing(&session, Some("b/gone")), Some(0));
    assert_eq!(worktree_landing(&session, None), Some(0));
}

/// The bookmark must never resolve to a terminal even when one carries the
/// name — leaving the terminals region has to land in the worktree region.
#[test]
fn worktree_landing_never_lands_on_a_terminal() {
    let session = Session {
        id: "/r/a".into(),
        worktrees: vec![
            WorktreeGroup::terminal("music"),
            WorktreeGroup::new("a/home", GroupKind::Home, "/r/a"),
        ],
        active: 0,
    };
    assert_eq!(worktree_landing(&session, Some("music")), Some(1));
    let only_terminals = Session {
        id: "/r/a".into(),
        worktrees: vec![WorktreeGroup::terminal("music")],
        active: 0,
    };
    assert_eq!(worktree_landing(&only_terminals, None), None);
}

/// Build a one-tab workspace whose single leaf pane has id `pane_id`, and
/// register a live `PtyPane` for it in `panes` so eviction has something to reap.
#[cfg(test)]
fn resident_with_live_pane(
    panes: &mut Panes,
    repo: &str,
    name: &str,
    pane_id: u32,
) -> ResidentWorkspace {
    let mut g = WorktreeGroup::new(name, GroupKind::Home, repo);
    g.tabs[0].center = crate::center::CenterTree::Leaf(pane_id);
    panes.insert_test_pane(pane_id);
    ResidentWorkspace {
        worktrees: vec![g],
        active: 0,
    }
}

#[test]
fn workspace_pool_evicts_lru_and_reaps_its_panes_past_the_limit() {
    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
    let mut panes = Panes::new(tx);
    let mut pool = WorkspacePool::default();
    pool.set_limit(2);

    // Park three workspaces (limit 2): the least-recently parked ("/r/a") is
    // evicted and its live pane reaped from the table; the other two survive.
    let a = resident_with_live_pane(&mut panes, "/r/a", "a/home", 1);
    let b = resident_with_live_pane(&mut panes, "/r/b", "b/home", 2);
    let c = resident_with_live_pane(&mut panes, "/r/c", "c/home", 3);
    pool.stash("/r/a".into(), a, &mut panes);
    pool.stash("/r/b".into(), b, &mut panes);
    pool.stash("/r/c".into(), c, &mut panes);

    assert!(!pool.contains("/r/a"), "LRU workspace evicted");
    assert!(pool.contains("/r/b"));
    assert!(pool.contains("/r/c"));
    assert!(
        !panes.table.contains_key(&1),
        "evicted workspace's pane reaped"
    );
    assert!(panes.table.contains_key(&2), "resident pane kept alive");
    assert!(panes.table.contains_key(&3));
}

/// A parked workspace holding `groups`, focused on index `active`.
#[cfg(test)]
fn resident_of(groups: Vec<WorktreeGroup>, active: usize) -> ResidentWorkspace {
    ResidentWorkspace {
        worktrees: groups,
        active,
    }
}

/// A terminal group whose single leaf is `pane_id`, live in `panes`.
#[cfg(test)]
fn live_terminal(panes: &mut Panes, name: &str, pane_id: u32) -> WorktreeGroup {
    let mut g = WorktreeGroup::terminal(name);
    g.tabs[0].center = CenterTree::Leaf(pane_id);
    g.tabs[0].focused_pane = pane_id;
    panes.insert_test_pane(pane_id);
    g
}

/// The core of the cross-project terminal fix: a terminal parked with another
/// project is MIGRATED out of the pool, keeping its live pane ids — so the
/// activating session sees no missing leaf and nothing respawns.
#[test]
fn take_terminal_group_migrates_the_live_group_out_of_its_parked_workspace() {
    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
    let mut panes = Panes::new(tx);
    let mut pool = WorkspacePool::default();

    let term = live_terminal(&mut panes, "prod", 7);
    pool.stash(
        "/r/a".into(),
        resident_of(
            vec![
                WorktreeGroup::new("a/home", GroupKind::Home, "/r/a"),
                term,
                WorktreeGroup::new("a/feat", GroupKind::Branch, "/r/a-feat"),
            ],
            2,
        ),
        &mut panes,
    );

    let (donor, g) = pool.take_terminal_group("prod").expect("parked terminal");
    assert_eq!(donor, "/r/a", "the donor session is named for the delete");
    assert_eq!(g.kind, GroupKind::Terminal);
    assert_eq!(
        g.tabs[0].center,
        CenterTree::Leaf(7),
        "the live pane id travels with the group — no respawn"
    );
    assert!(panes.table.contains_key(&7), "the pane is never detached");

    // The donor keeps its worktrees, and its `active` index follows the group
    // it was pointing at ("a/feat", which shifted from 2 to 1).
    let rw = pool.take("/r/a").expect("donor still parked");
    assert_eq!(
        rw.worktrees
            .iter()
            .map(|g| g.name.as_str())
            .collect::<Vec<_>>(),
        vec!["a/home", "a/feat"]
    );
    assert_eq!(rw.active, 1, "active follows the group it pointed at");
}

/// A workspace whose only group was the migrated terminal is dropped outright:
/// leaving an empty shell behind would make `contains` claim it is resident and
/// a warm switch restore a session with no groups at all.
#[test]
fn take_terminal_group_drops_an_emptied_workspace() {
    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
    let mut panes = Panes::new(tx);
    let mut pool = WorkspacePool::default();
    let term = live_terminal(&mut panes, "solo", 4);
    pool.stash("/r/a".into(), resident_of(vec![term], 0), &mut panes);

    assert!(pool.take_terminal_group("solo").is_some());
    assert!(!pool.contains("/r/a"), "emptied workspace left the pool");
}

/// Only terminals migrate. A worktree belongs to its repo — the sidebar's
/// `Workspace` target switches to that project instead — so a same-named
/// worktree group must never be pulled out from under a parked workspace.
#[test]
fn take_terminal_group_refuses_a_worktree_group() {
    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
    let mut panes = Panes::new(tx);
    let mut pool = WorkspacePool::default();
    pool.stash(
        "/r/a".into(),
        resident_of(
            vec![WorktreeGroup::new("prod", GroupKind::Branch, "/r/a-prod")],
            0,
        ),
        &mut panes,
    );

    assert!(pool.take_terminal_group("prod").is_none());
    assert!(pool.contains("/r/a"), "the workspace is untouched");
}

/// `remap_group_ids` must carry `pane_sessions` and `pane_scrollback` onto the
/// new ids: those two ARE the restore (daemon reattach + repainted tail), so
/// leaving either under the old key downgrades a restore to a blank shell.
#[test]
fn remap_group_ids_carries_the_reattach_state_onto_the_new_ids() {
    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
    let mut panes = Panes::new(tx);
    // Occupy ids so the remap demonstrably lands past every live pane.
    let live = panes.reserve_ids(5);
    panes.insert_test_pane(live);

    let mut g = WorktreeGroup::terminal("prod");
    g.tabs[0].center = CenterTree::Leaf(2);
    g.tabs[0].focused_pane = 2;
    g.tabs[0].pane_sessions.insert(
        2,
        crate::session::ProviderSession {
            provider: "daemon".into(),
            id: "local".into(),
            session: "sess-42".into(),
        },
    );
    g.tabs[0]
        .pane_scrollback
        .insert(2, "the tail I was reading\n".into());

    crate::workspace_pool::remap_group_ids(&mut g, &mut panes);

    let CenterTree::Leaf(new) = g.tabs[0].center else {
        panic!("still a single leaf");
    };
    assert!(new > live, "remapped past every live pane id");
    assert_eq!(g.tabs[0].focused_pane, new);
    assert_eq!(
        g.tabs[0]
            .pane_sessions
            .get(&new)
            .map(|s| s.session.as_str()),
        Some("sess-42"),
        "the daemon session follows the leaf, so materialize reattaches"
    );
    assert_eq!(
        g.tabs[0].pane_scrollback.get(&new).map(String::as_str),
        Some("the tail I was reading\n")
    );
}

/// A one-tab workspace group whose single leaf pane (`pane_id`) is live in
/// `panes` and has emitted the OSC-2 window title `title`. `focused_pane` is
/// wired to `pane_id` so [`collect_window_titles`] finds it.
#[cfg(test)]
fn titled_group(
    panes: &mut Panes,
    name: &str,
    path: &str,
    pane_id: u32,
    title: &str,
) -> WorktreeGroup {
    let mut g = WorktreeGroup::new(name, GroupKind::Home, path);
    g.tabs[0].center = CenterTree::Leaf(pane_id);
    g.tabs[0].focused_pane = pane_id;
    panes.insert_test_pane(pane_id);
    // Feed an OSC-2 set-title sequence so the pane's emulator reports `title`.
    panes
        .table
        .get_mut(&pane_id)
        .expect("just inserted")
        .repaint_scrollback(&format!("\x1b]2;{title}\x07"));
    g
}

/// The dynamic (OSC) worktree titles are collected for BOTH the active
/// workspace and every parked (warm) workspace whose panes stay live — so an
/// unfocused workspace's rows keep their dynamic names instead of reverting to
/// the branch name.
#[test]
fn collect_window_titles_covers_active_and_parked_workspaces() {
    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
    let mut panes = Panes::new(tx);

    // Active workspace: its worktree's live pane emits a title.
    let active = titled_group(&mut panes, "a/home", "/r/a", 1, "active-title");
    let session = Session {
        id: "/r/a".into(),
        worktrees: vec![active],
        active: 0,
    };

    // Parked workspace: its pane stays live in the same table.
    let parked = titled_group(&mut panes, "b/home", "/r/b", 2, "parked-title");
    let mut pool = WorkspacePool::default();
    pool.stash(
        "/r/b".into(),
        ResidentWorkspace {
            worktrees: vec![parked],
            active: 0,
        },
        &mut panes,
    );

    let titles = collect_window_titles(&session, &pool, &panes);
    assert_eq!(
        titles.get("/r/a").map(String::as_str),
        Some("active-title"),
        "active workspace title collected"
    );
    assert_eq!(
        titles.get("/r/b").map(String::as_str),
        Some("parked-title"),
        "parked workspace's live pane title collected, not dropped to the branch name"
    );
}

#[test]
fn title_source_focus_change_refreshes_sidebar_without_osc_event() {
    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
    let mut panes = Panes::new(tx);
    let mut group = titled_group(&mut panes, "a/home", "/r/a", 1, "first-title");
    group.tabs.push(group.tabs[0].clone());
    group.tabs[1].center = CenterTree::Leaf(2);
    group.tabs[1].focused_pane = 2;
    panes.insert_test_pane(2);
    panes
        .table
        .get_mut(&2)
        .expect("just inserted")
        .repaint_scrollback("\x1b]2;second-title\x07");
    let session = Session {
        id: "/r/a".into(),
        worktrees: vec![group],
        active: 0,
    };
    let pool = WorkspacePool::default();

    let before = collect_window_titles(&session, &pool, &panes);
    let sources_before = window_title_sources(&session, &pool);
    assert_eq!(before.get("/r/a").map(String::as_str), Some("first-title"));

    let mut session = session;
    session.worktrees[0].active_tab = 1;
    let sources_after = window_title_sources(&session, &pool);
    assert_ne!(
        sources_before, sources_after,
        "selected title source changed"
    );
    assert!(window_titles_need_refresh(
        false,
        sources_before != sources_after
    ));
    let after = collect_window_titles(&session, &pool, &panes);
    assert_eq!(after.get("/r/a").map(String::as_str), Some("second-title"));
}

#[test]
fn workspace_pool_limit_zero_reaps_on_every_stash() {
    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
    let mut panes = Panes::new(tx);
    let mut pool = WorkspacePool::default();
    pool.set_limit(0);

    let a = resident_with_live_pane(&mut panes, "/r/a", "a/home", 1);
    pool.stash("/r/a".into(), a, &mut panes);

    assert!(!pool.contains("/r/a"), "limit 0 disables pooling");
    assert!(!panes.table.contains_key(&1), "pane reaped immediately");
}

/// The pool drops evicted/reaped panes as an INCIDENTAL drop: it marks each one
/// detach-on-drop before removing it from the table, so a daemon-backed pane's
/// server-side session keeps running (the daemon owns it; the next visit
/// warm-reattaches) instead of being killed. Regression guard for the bug where
/// leaving a workspace killed its still-running shell and the return spawned a
/// fresh one.
#[test]
fn workspace_pool_detaches_reaped_panes_so_daemon_sessions_survive() {
    use std::sync::atomic::Ordering;

    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
    let mut panes = Panes::new(tx);
    let mut pool = WorkspacePool::default();
    pool.set_limit(0); // reap on every stash

    let a = resident_with_live_pane(&mut panes, "/r/a", "a/home", 1);
    // Capture the pane's detach-on-drop flag before it leaves the table — it's
    // an Arc, so it stays observable after the pane is dropped.
    let flag = panes
        .table
        .get(&1)
        .and_then(|p| p.detach_flag_handle())
        .expect("a stream pane carries a detach-on-drop flag");
    assert!(
        !flag.load(Ordering::Relaxed),
        "flag starts false (kill-on-drop default)"
    );

    pool.stash("/r/a".into(), a, &mut panes);

    assert!(!panes.table.contains_key(&1), "pane left the table on reap");
    assert!(
        flag.load(Ordering::Relaxed),
        "an incidentally-reaped pane must be marked detached so the daemon keeps its session"
    );
}

#[test]
fn remap_cold_workspace_ids_moves_ids_past_the_live_range() {
    // A cold-resurrected workspace's persisted ids must be rewritten onto a
    // fresh range so they can't alias the live panes of a parked workspace.
    let mut session = two_worktree_session();
    session.worktrees[0].tabs[0].center = crate::center::CenterTree::Leaf(3);
    session.worktrees[0].tabs[0].focused_pane = 3;
    session.worktrees[0].tabs[0]
        .pane_cwds
        .insert(3, "/x".into());
    session.worktrees[1].tabs[0].center = crate::center::CenterTree::Leaf(8);

    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
    let mut panes = Panes::new(tx);
    // Pretend ids 1..=10 are already issued to live panes.
    let reserved = panes.reserve_ids(10);
    assert_eq!(reserved, 1);

    remap_cold_workspace_ids(&mut session, &mut panes);

    let mut ids: Vec<u32> = session
        .worktrees
        .iter()
        .flat_map(|g| g.tabs.iter())
        .flat_map(|t| t.center.pane_ids())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids.len(), 2);
    assert!(
        ids.iter().all(|&id| id > 10),
        "remapped ids are disjoint from the live range: {ids:?}"
    );
    // The cwd key and focus followed the leaf through the remap.
    let new0 = session.worktrees[0].tabs[0].center.pane_ids()[0];
    assert_eq!(session.worktrees[0].tabs[0].focused_pane, new0);
    assert_eq!(
        session.worktrees[0].tabs[0]
            .pane_cwds
            .get(&new0)
            .map(String::as_str),
        Some("/x")
    );
}

#[test]
fn initial_resurrect_remap_prevents_fresh_spawns_aliasing_restored_ids() {
    // Repro of the cross-worktree mirror after a restart: a resurrected
    // session carries pane ids the PREVIOUS process allocated from 1, while
    // this process's `Panes` also starts `next_id` at 1. Two different
    // worktrees here hold low restored ids; without the up-front remap a
    // freshly-spawned pane would reuse one of them, and `missing_leaves`
    // would skip the still-unmaterialized tab — aliasing two trees onto one
    // live PtyPane (the mirror).
    let mut session = two_worktree_session();
    session.worktrees[0].tabs[0].center = crate::center::CenterTree::Leaf(1);
    session.worktrees[0].tabs[0].focused_pane = 1;
    session.worktrees[1].tabs[0].center = crate::center::CenterTree::Leaf(2);
    session.worktrees[1].tabs[0].focused_pane = 2;

    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
    let mut panes = Panes::new(tx); // fresh registry, next_id == 1

    remap_cold_workspace_ids(&mut session, &mut panes);

    // Every restored leaf id is unique across the whole session.
    let mut ids: Vec<u32> = session
        .worktrees
        .iter()
        .flat_map(|g| g.tabs.iter())
        .flat_map(|t| t.center.pane_ids())
        .collect();
    let total = ids.len();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), total, "restored ids are unique: {ids:?}");

    // The next id any future spawn (pin/drawer/shell) will take is past
    // every restored leaf — so a fresh pane can never alias a tab tree.
    let next = panes.reserve_ids(1);
    assert!(
        ids.iter().all(|&id| id < next),
        "fresh spawn id {next} is disjoint from restored ids {ids:?}"
    );
}

#[test]
fn workspace_switch_does_not_duplicate_sidebar_workspaces() {
    // Post-switch state: the DB-hydrated list already names both
    // workspaces; the session now holds only the switched-to workspace's
    // (slug-keyed) live home group.
    let session = Session {
        id: "/r/school".into(),
        worktrees: vec![WorktreeGroup::new(
            "school/home",
            GroupKind::Home,
            "/r/school",
        )],
        active: 0,
    };
    let mut model = build_initial_model(&session, None);
    model.sidebar_workspaces = vec![
        (
            "thegn".into(),
            "thegn".into(),
            "repo".into(),
            "/r/thegn".into(),
        ),
        (
            "school".into(),
            "SCHOOL".into(),
            "repo".into(),
            "/r/school".into(),
        ),
    ];
    let mut sb = SidebarState::default();

    // Refresh repeatedly (every hydration intake calls this): the list
    // must stay stable — the old behavior appended a duplicate per call.
    refresh_tab_model(&mut model, &session, &mut sb);
    refresh_tab_model(&mut model, &session, &mut sb);

    let slugs: Vec<_> = model
        .sidebar_workspaces
        .iter()
        .map(|(s, _, _, _)| s.as_str())
        .collect();
    assert_eq!(slugs, vec!["thegn", "school"]);

    let home_rows: Vec<_> = model
        .sidebar_rows
        .iter()
        .filter(|r| r.label == "home" && r.workspace_slug == "school")
        .collect();
    assert_eq!(
        home_rows.len(),
        1,
        "exactly one home row for the live workspace: {:?}",
        sidebar_labels(&model)
    );
    assert!(home_rows[0].active, "and it is the active (live) row");
}

#[test]
fn new_tab_stays_within_the_worktree_and_tabbar_scopes_to_it() {
    let mut session = two_worktree_session();
    let mut model = build_initial_model(&session, None);
    let mut sb = SidebarState::default();

    // A new tab in the active worktree (Alt+t): the tabbar shows ONLY this
    // worktree's chips, never other worktrees.
    session.active_group_mut().unwrap().add_tab();
    refresh_tab_model(&mut model, &session, &mut sb);

    assert_eq!(model.worktree, "app/home");
    assert_eq!(model.tabs, vec!["1".to_string(), "2".to_string()]);
    assert_eq!(model.active_tab, 1);

    // Switching worktree swaps the whole strip (tabs live WITHIN a worktree).
    session.next_worktree();
    refresh_tab_model(&mut model, &session, &mut sb);
    assert_eq!(model.worktree, "app/feat");
    assert_eq!(model.tabs, vec!["1".to_string()]);
    assert_eq!(model.active_tab, 0);

    // And switching back restores the remembered tab.
    session.prev_worktree();
    refresh_tab_model(&mut model, &session, &mut sb);
    assert_eq!(model.worktree, "app/home");
    assert_eq!(model.active_tab, 1);
}

#[test]
fn preset_tab_creation_updates_the_live_tab_strip_before_redraw() {
    let mut session = two_worktree_session();
    let mut model = build_initial_model(&session, None);
    let mut sb = SidebarState::default();

    for _ in 0..3 {
        add_preset_tab(&mut session, &mut model, &mut sb);
    }

    assert_eq!(model.worktree, "app/home");
    assert_eq!(
        model.tabs,
        vec![
            "1".to_string(),
            "2".to_string(),
            "3".to_string(),
            "4".to_string(),
        ]
    );
    assert_eq!(model.active_tab, 3);
    assert_eq!(
        session.active_group().unwrap().active_tab,
        model.active_tab,
        "the focused live tab is the highlighted tab"
    );
}

#[test]
fn tab_switch_refreshes_model_without_changing_chrome_layout() {
    let mut session = one_tab_session();
    session.add_group(WorktreeGroup::new(
        "app/feat",
        GroupKind::Branch,
        "/tmp/app-feat",
    ));
    let mut model = build_initial_model(&session, None);
    let mut sb = SidebarState::default();
    let chrome = layout::compute(160, 40, true, true);
    let before = chrome.clone();

    session.switch_to(1);
    refresh_tab_model(&mut model, &session, &mut sb);

    assert_eq!(model.worktree, "app/feat");
    assert_eq!(model.tabs, vec!["1".to_string()]);
    assert_eq!(
        chrome, before,
        "worktree switches must reuse the chrome snapshot"
    );
    assert_eq!(chrome.panel.unwrap().cols, layout::PANEL_COLS);
}

#[test]
fn dirty_ui_frames_render_before_pty_drain() {
    assert!(render_before_pty_drain(true));
    assert!(!render_before_pty_drain(false));
}

#[test]
fn warmed_tab_remap_rewrites_tree_and_focus() {
    let mut tab = crate::session::Tab::new("1");
    tab.center = CenterTree::Split {
        dir: crate::center::Dir::Row,
        children: vec![
            crate::center::Branch {
                weight: 1.0,
                child: CenterTree::Leaf(3),
            },
            crate::center::Branch {
                weight: 1.0,
                child: CenterTree::Leaf(4),
            },
        ],
    };
    tab.focused_pane = 4;

    assert!(remap_warmed_tab_ids(&mut tab, 4, &[(3, 20), (4, 21)]));

    assert_eq!(tab.center.pane_ids(), vec![20, 21]);
    assert_eq!(tab.focused_pane, 21);
}

#[test]
fn warmed_tab_remap_rejects_stale_tree() {
    let mut tab = crate::session::Tab::new("1");
    tab.center = CenterTree::Leaf(99);
    tab.focused_pane = 99;
    let before = tab.clone();

    assert!(!remap_warmed_tab_ids(&mut tab, 4, &[(3, 20), (4, 21)]));
    assert_eq!(tab, before);
}

#[test]
fn crash_count_fast_exits_increment_and_reach_limit() {
    let mut counts = std::collections::HashMap::new();
    let key = (0usize, 0usize);
    let threshold = std::time::Duration::from_secs(2);

    // Three consecutive fast crashes (< 2s) hit the limit.
    assert_eq!(
        update_crash_count(
            &mut counts,
            key,
            std::time::Duration::from_millis(50),
            threshold
        ),
        1
    );
    assert_eq!(
        update_crash_count(
            &mut counts,
            key,
            std::time::Duration::from_millis(50),
            threshold
        ),
        2
    );
    assert_eq!(
        update_crash_count(
            &mut counts,
            key,
            std::time::Duration::from_millis(50),
            threshold
        ),
        3
    );
    assert_eq!(counts[&key], 3);
}

#[test]
fn crash_count_slow_exit_resets_after_fast_crashes() {
    let mut counts = std::collections::HashMap::new();
    let key = (0usize, 0usize);
    let threshold = std::time::Duration::from_secs(2);

    // Two fast crashes build up the count.
    update_crash_count(
        &mut counts,
        key,
        std::time::Duration::from_millis(50),
        threshold,
    );
    update_crash_count(
        &mut counts,
        key,
        std::time::Duration::from_millis(50),
        threshold,
    );
    assert_eq!(counts[&key], 2);

    // A slow exit (user typed `exit` normally) resets the counter.
    let remaining = update_crash_count(
        &mut counts,
        key,
        std::time::Duration::from_secs(10),
        threshold,
    );
    assert_eq!(remaining, 0);
    assert!(!counts.contains_key(&key));
}

#[test]
fn crash_count_zero_age_treated_as_fast_crash() {
    // pane_age() returns None → unwrap_or_default() → Duration::ZERO.
    // A pane with no recorded spawn time exiting should count as a crash.
    let mut counts = std::collections::HashMap::new();
    let key = (1usize, 2usize);
    let threshold = std::time::Duration::from_secs(2);
    let result = update_crash_count(&mut counts, key, std::time::Duration::ZERO, threshold);
    assert_eq!(result, 1);
}

#[test]
fn crash_count_keys_are_independent() {
    let mut counts = std::collections::HashMap::new();
    let threshold = std::time::Duration::from_secs(2);
    let fast = std::time::Duration::from_millis(50);
    let key_a = (0usize, 0usize);
    let key_b = (0usize, 1usize);

    update_crash_count(&mut counts, key_a, fast, threshold);
    update_crash_count(&mut counts, key_a, fast, threshold);
    update_crash_count(&mut counts, key_b, fast, threshold);

    assert_eq!(counts[&key_a], 2);
    assert_eq!(counts[&key_b], 1);

    // A slow exit on key_b doesn't affect key_a.
    update_crash_count(
        &mut counts,
        key_b,
        std::time::Duration::from_secs(10),
        threshold,
    );
    assert_eq!(counts[&key_a], 2);
    assert!(!counts.contains_key(&key_b));
}

// ---- THE-73: a rendered registry row must also be openable ----------------

/// A real directory (the local-dir adoption check demands one), unique per call.
fn the73_worktree_dir(tag: &str) -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let p = std::env::temp_dir().join(format!(
        "tg-run-the73-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&p); // best-effort: test cleanup: scratch removal must never fail the test
    std::fs::create_dir_all(&p).unwrap();
    p.to_string_lossy().into_owned()
}

#[test]
fn a_warm_switch_adopts_worktrees_registered_while_it_was_parked() {
    // THE-73: a warm switch now swaps immediately; the DB-writer adoption
    // result appends a worktree registered while this workspace sat in the
    // pool (`thegn wt new` from another shell).
    //
    // `switch_workspace`'s warm arm queues an off-loop `set_active_workspace`
    // on the process-global db_task writer, which opens the REAL state DB —
    // hold ENV_LOCK and redirect XDG_STATE_HOME so this test can't write there.
    let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let state_home =
        std::env::temp_dir().join(format!("tg-run-the73-warm-{}-state", std::process::id()));
    let _ = std::fs::remove_dir_all(&state_home); // best-effort: test cleanup: scratch removal must never fail the test
    std::fs::create_dir_all(state_home.join("thegn")).unwrap();
    // SAFETY: test holds ENV_LOCK; sets/restores an XDG var around the switch.
    let _xdg = XdgGuard::set(&state_home);

    let db = thegn_core::db::Db::open_at(&state_home.join("thegn/thegn.db")).unwrap();
    let repo_a = "/tmp/the73-warm-a";
    let repo_b = "/tmp/the73-warm-b";
    let slug_b = thegn_core::repo::repo_slug_with(&db, std::path::Path::new(repo_b));

    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
    let mut panes = Panes::new(tx);
    let mut pool = WorkspacePool::default();

    // Park workspace B carrying only its home group.
    pool.stash(
        repo_b.into(),
        ResidentWorkspace {
            worktrees: vec![WorktreeGroup::new(
                format!("{slug_b}/home"),
                GroupKind::Home,
                repo_b,
            )],
            active: 0,
        },
        &mut panes,
    );

    // ...then register a new worktree for B while it is parked.
    let fresh = format!("{slug_b}/fresh");
    let wt = the73_worktree_dir("fresh");
    db.put_worktree(&fresh, repo_b, &wt, "fresh", None, None)
        .unwrap();

    let mut session = Session {
        id: repo_a.into(),
        worktrees: vec![WorktreeGroup::new("a/home", GroupKind::Home, repo_a)],
        active: 0,
    };
    let (mut need_relayout, mut clear) = (false, false);
    assert_eq!(
        switch_workspace(
            repo_b,
            Some(&fresh),
            &mut session,
            &mut panes,
            &mut pool,
            &mut need_relayout,
            &mut clear,
        ),
        SwitchStart::Switched,
        "the warm swap happens synchronously"
    );

    assert_eq!(session.id, repo_b);
    assert!(!session.worktrees.iter().any(|g| g.name == fresh));
    let adopted = Session::prepare_registered_adoption(
        &session.id,
        &session.worktrees,
        &db,
        &thegn_core::config::Config::default(),
    );
    session.apply_registered_adoption(adopted);
    assert!(session.land_on_group(&fresh));
    assert!(
        session.worktrees.iter().any(|g| g.name == fresh),
        "the row registered while B was parked is now a live group: {:?}",
        session
            .worktrees
            .iter()
            .map(|g| &g.name)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        session.active_group().unwrap().name,
        fresh,
        "and `land_on` reaches it, so the click isn't a dead one"
    );
}

#[test]
fn activating_a_not_yet_loaded_group_of_the_active_workspace_lands_on_it() {
    // THE-73: the active-workspace switch stays immediate; a missing group is
    // appended and focused only after registry adoption is applied.
    let db_path = std::env::temp_dir().join(format!(
        "tg-run-the73-active-{}-{}.sqlite",
        std::process::id(),
        now_secs()
    ));
    let _ = std::fs::remove_file(&db_path); // best-effort: test cleanup: scratch removal must never fail the test
    let db = thegn_core::db::Db::open_at(&db_path).unwrap();
    let repo = "/tmp/the73-active";
    let slug = thegn_core::repo::repo_slug_with(&db, std::path::Path::new(repo));

    let late = format!("{slug}/late");
    let wt = the73_worktree_dir("late");
    db.put_worktree(&late, repo, &wt, "late", None, None)
        .unwrap();

    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
    let mut panes = Panes::new(tx);
    let mut pool = WorkspacePool::default();
    let mut session = Session {
        id: repo.into(),
        worktrees: vec![WorktreeGroup::new(
            format!("{slug}/home"),
            GroupKind::Home,
            repo,
        )],
        active: 0,
    };
    let (mut need_relayout, mut clear) = (false, false);

    assert_eq!(
        switch_workspace(
            repo,
            Some(&late),
            &mut session,
            &mut panes,
            &mut pool,
            &mut need_relayout,
            &mut clear,
        ),
        SwitchStart::Switched
    );
    assert!(!session.worktrees.iter().any(|g| g.name == late));
    let adopted = Session::prepare_registered_adoption(
        &session.id,
        &session.worktrees,
        &db,
        &thegn_core::config::Config::default(),
    );
    session.apply_registered_adoption(adopted);
    assert!(session.land_on_group(&late));
    assert_eq!(
        session.active_group().unwrap().name,
        late,
        "the row is adopted and focused instead of silently doing nothing: {:?}",
        session
            .worktrees
            .iter()
            .map(|g| &g.name)
            .collect::<Vec<_>>()
    );
}

#[test]
fn a_failed_terminal_activation_reports_failure_to_merge_queue_route() {
    // The merge-queue sidebar outcome must not open a panel after this seam
    // fails: the activation status is the only diagnostic the user gets for a
    // deleted or unreadable dormant workspace.
    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(1);
    let mut panes = Panes::new(tx);
    let mut session = one_tab_session();
    let mut model = FrameModel::default();
    let mut sb = SidebarState::default();
    let mut drawer_runtime = DrawerRuntime::default();
    let mut workspace_pool = WorkspacePool::default();
    let mut need_relayout = false;
    let mut clear_on_next_frame = false;

    let activated = activate_row_target(
        crate::sidebar::RowTarget::Workspace {
            repo_path: "terminal".into(),
            group: None,
        },
        &mut session,
        &mut model,
        &mut sb,
        &mut panes,
        &mut drawer_runtime,
        &mut workspace_pool,
        &thegn_core::config::Config::default(),
        crate::compositor::Rect {
            x: 0,
            y: 0,
            cols: 80,
            rows: 24,
        },
        &mut need_relayout,
        &mut clear_on_next_frame,
        None,
    );

    assert!(matches!(
        activated,
        crate::handlers::sidebar_activate::Activation::Failed
    ));
    assert!(model.status.is_empty());
}

/// Zoom a non-first pane in one worktree, switch to another through the
/// sidebar, and come back: the same pane is still zoomed, and the other
/// worktree was never zoomed. (Activation used to reset every tab's focus to
/// its leftmost pane, and zoom was one global flag — so the first pane came
/// back zoomed, and the zoom leaked into every worktree you visited.)
#[test]
fn sidebar_round_trip_keeps_the_zoomed_pane_per_tab() {
    use crate::center::{CenterTree, Dir, Grow};
    // Activation persists the active pointer off-loop (`spawn_blocking` →
    // the REAL state DB): hold ENV_LOCK, redirect XDG_STATE_HOME, and give it
    // a runtime. The runtime is declared last so it drops first, draining the
    // blocking write before the env is restored.
    let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let state_home =
        std::env::temp_dir().join(format!("tg-run-zoom-trip-{}-state", std::process::id()));
    let _ = std::fs::remove_dir_all(&state_home); // best-effort: test cleanup: scratch removal must never fail the test
    std::fs::create_dir_all(state_home.join("thegn")).unwrap();
    let _xdg = XdgGuard::set(&state_home);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _rt = rt.enter();
    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(1);
    let mut panes = Panes::new(tx);
    let mut session = two_worktree_session();
    let mut model = FrameModel::default();
    let mut sb = SidebarState::default();
    let mut drawer_runtime = DrawerRuntime::default();
    let mut workspace_pool = WorkspacePool::default();
    let mut need_relayout = false;
    let mut clear_on_next_frame = false;
    let center = crate::compositor::Rect {
        x: 0,
        y: 0,
        cols: 80,
        rows: 24,
    };
    // app/home: a top/bottom split, the BOTTOM pane (2) zoomed.
    {
        let tab = &mut session.worktrees[0].tabs[0];
        let mut tree = CenterTree::single(1);
        tree.split(1, Dir::Col, 2);
        tab.center = tree;
        tab.focused_pane = 2;
        tab.grow = Grow::Maximized;
    }
    // app/feat: a side-by-side split, tiled, focus on its right pane (4).
    {
        let tab = &mut session.worktrees[1].tabs[0];
        let mut tree = CenterTree::single(3);
        tree.split(3, Dir::Row, 4);
        tab.center = tree;
        tab.focused_pane = 4;
    }
    let mut activate = |session: &mut Session, gi: usize| {
        activate_row_target(
            crate::sidebar::RowTarget::Tab(gi, 0),
            session,
            &mut model,
            &mut sb,
            &mut panes,
            &mut drawer_runtime,
            &mut workspace_pool,
            &thegn_core::config::Config::default(),
            center,
            &mut need_relayout,
            &mut clear_on_next_frame,
            None,
        );
    };

    activate(&mut session, 1);
    let feat = session.active_tab().unwrap();
    assert_eq!(feat.focused_pane, 4, "the other tab keeps its own focus");
    assert_eq!(feat.grow, Grow::Tiled, "zoom does not leak across tabs");

    activate(&mut session, 0);
    let home = session.active_tab().unwrap();
    assert_eq!(home.focused_pane, 2, "the zoomed pane is the one you left");
    assert_eq!(home.grow, Grow::Maximized, "and it is still zoomed");
    assert_eq!(
        crate::handlers::pane_zoom::displayed_tree(&session).layout(center)[0].0,
        2
    );
}

#[test]
fn activation_repairs_only_a_stale_focus() {
    use crate::center::{CenterTree, Dir};
    let center = crate::compositor::Rect {
        x: 0,
        y: 0,
        cols: 80,
        rows: 24,
    };
    let mut tab = crate::session::Tab::new("1");
    let mut tree = CenterTree::single(1);
    tree.split(1, Dir::Row, 2);
    tab.center = tree;
    tab.focused_pane = 2;
    crate::handlers::sidebar_activate::repair_stale_focus(&mut tab, center);
    assert_eq!(tab.focused_pane, 2, "a valid focus is left alone");
    tab.focused_pane = 77;
    crate::handlers::sidebar_activate::repair_stale_focus(&mut tab, center);
    assert_eq!(
        tab.focused_pane, 1,
        "a dead id falls back to the leftmost pane"
    );
}

/// The regression this whole change exists for: a terminal created in one
/// project, then activated from ANOTHER, must be REUNITED with its running
/// shell — not forked into a second group with a fresh one.
///
/// The tell is the pane id. A migrated group carries the live leaf ids it was
/// parked with, so `missing_leaves` is empty and the materialize path never
/// runs; the old behaviour pushed a group holding a freshly reserved
/// placeholder, which materialized as a brand-new shell while the original kept
/// running, invisible, in the pane daemon.
#[test]
fn activating_a_terminal_parked_with_another_project_migrates_its_live_shell() {
    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(1);
    let mut panes = Panes::new(tx);
    let mut session = one_tab_session();
    let mut model = FrameModel::default();
    let mut sb = SidebarState::default();
    let mut drawer_runtime = DrawerRuntime::default();
    let mut workspace_pool = WorkspacePool::default();
    let mut need_relayout = false;
    let mut clear_on_next_frame = false;

    // A terminal live in the project the user just left.
    let term = live_terminal(&mut panes, "prod", 11);
    workspace_pool.stash(
        "/r/other".into(),
        resident_of(
            vec![
                WorktreeGroup::new("o/home", GroupKind::Home, "/r/other"),
                term,
            ],
            0,
        ),
        &mut panes,
    );
    let groups_before = session.worktrees.len();

    activate_row_target(
        crate::sidebar::RowTarget::Workspace {
            repo_path: "terminal".into(),
            group: Some("prod".into()),
        },
        &mut session,
        &mut model,
        &mut sb,
        &mut panes,
        &mut drawer_runtime,
        &mut workspace_pool,
        &thegn_core::config::Config::default(),
        crate::compositor::Rect {
            x: 0,
            y: 0,
            cols: 80,
            rows: 24,
        },
        &mut need_relayout,
        &mut clear_on_next_frame,
        None,
    );

    assert_eq!(session.worktrees.len(), groups_before + 1);
    let g = session.active_group().expect("landed on the terminal");
    assert_eq!(g.name, "prod");
    assert_eq!(g.kind, GroupKind::Terminal);
    assert_eq!(
        g.tabs[0].center,
        CenterTree::Leaf(11),
        "the live pane id came across — not a fresh placeholder"
    );
    assert!(
        panes.missing_leaves(&g.tabs[0]).is_empty(),
        "nothing is missing, so nothing materializes and no shell respawns"
    );
    assert!(panes.table.contains_key(&11), "the running shell is intact");
    assert!(
        workspace_pool.take_terminal_group("prod").is_none(),
        "the pool no longer holds a second copy to fork from"
    );
}

// `neutralize_paste_markers` and its tests moved to `crate::pane_writer`
// alongside `build_paste_bytes` (the bracketed-paste chunk builder).

#[test]
fn worktree_disk_inspection_never_falls_back_to_process_cwd() {
    let temp = tempfile::tempdir().unwrap();
    let real = WorktreeGroup::new("app/home", GroupKind::Home, temp.path().to_string_lossy());
    assert_eq!(worktree_disk_cwd(&real).as_deref(), Some(temp.path()));

    let terminal = WorktreeGroup::terminal("prod");
    assert_eq!(worktree_disk_cwd(&terminal), None);

    let missing = WorktreeGroup::new(
        "app/gone",
        GroupKind::Branch,
        temp.path().join("gone").to_string_lossy(),
    );
    assert_eq!(worktree_disk_cwd(&missing), None);
}

#[test]
fn pending_folder_intent_is_generation_scoped_and_identity_checked() {
    let folders = vec![thegn_core::models::FolderRow {
        folder_id: 7,
        repo_path: "/repo".into(),
        name: "Waiting".into(),
        position: 0,
        created_at: 0,
    }];
    let mut pending = PendingFolder::from([
        (
            11,
            (
                "/repo".into(),
                crate::handlers::sidebar_keys::SidebarFolderIntent {
                    folder_id: 7,
                    name: "Waiting".into(),
                },
            ),
        ),
        (
            12,
            (
                "/repo".into(),
                crate::handlers::sidebar_keys::SidebarFolderIntent {
                    folder_id: 8,
                    name: "Review".into(),
                },
            ),
        ),
    ]);

    // Two in-flight creations consume only their own generation and retain
    // the captured folder ID and name.
    assert_eq!(
        take_pending_folder_for_path(&mut pending, 11, "/wt/11", &folders),
        Some(("/wt/11".into(), "/repo".into(), 7))
    );
    assert!(take_pending_folder_for_path(&mut pending, 11, "/wt/11", &folders).is_none());

    // A deleted folder consumes the intent without recreating or selecting a
    // same-named replacement.
    assert!(take_pending_folder_for_path(&mut pending, 12, "/wt/12", &folders).is_none());
    assert!(pending.is_empty());

    pending.insert(
        13,
        (
            "/repo".into(),
            crate::handlers::sidebar_keys::SidebarFolderIntent {
                folder_id: 7,
                name: "Waiting".into(),
            },
        ),
    );
    discard_pending_folder(&mut pending, 13);
    assert!(
        pending.is_empty(),
        "failed/cancel cleanup is generation-local"
    );
}

#[test]
fn terminal_process_failure_returns_after_close_and_reopen() {
    let mut model = FrameModel::default();
    let process_failure = Some("process sampler stopped");

    sync_process_failure_visibility(&mut model, process_failure, false);
    assert_eq!(
        model.process_state,
        crate::model_eq::ProcessViewState::Failed("process sampler stopped")
    );

    // Closing the monitor clears its displayed body. Reopening must consult
    // the loop-owned terminal reason even though no worker can publish again.
    reconcile_process_view_transition(&mut model, process_failure, true, false, true, false, false);
    reconcile_process_view_transition(
        &mut model,
        process_failure,
        false,
        true,
        false,
        false,
        false,
    );
    assert_eq!(
        model.process_state,
        crate::model_eq::ProcessViewState::Failed("process sampler stopped")
    );
}

#[test]
fn paused_process_failure_waits_for_resume_without_thawing_rows() {
    let mut model = FrameModel::default();
    model.procs.total = 7;
    model.process_state = crate::model_eq::ProcessViewState::Fresh;
    let process_failure = Some("process sampler stopped");

    sync_process_failure_visibility(&mut model, process_failure, true);
    assert_eq!(
        model.process_state,
        crate::model_eq::ProcessViewState::Fresh
    );
    assert_eq!(model.procs.total, 7);

    sync_process_failure_visibility(&mut model, process_failure, false);
    assert_eq!(
        model.process_state,
        crate::model_eq::ProcessViewState::Failed("process sampler stopped")
    );
    assert_eq!(model.procs.total, 0);
}

#[test]
fn startup_process_failure_without_control_is_restored_after_reopen() {
    let mut model = FrameModel::default();
    let process_failure = Some("process sampler unavailable");

    // This is the startup-spawn-failure path: there is no Control to query,
    // so the event loop must retain the reason independently of the worker.
    sync_process_failure_visibility(&mut model, process_failure, false);
    reconcile_process_view_transition(&mut model, process_failure, true, false, true, false, false);
    reconcile_process_view_transition(
        &mut model,
        process_failure,
        false,
        true,
        false,
        false,
        false,
    );
    assert_eq!(
        model.process_state,
        crate::model_eq::ProcessViewState::Failed("process sampler unavailable")
    );
}

#[test]
fn halted_folder_intent_uses_the_generation_owned_group_path() {
    let session = Session {
        id: "session".into(),
        worktrees: vec![WorktreeGroup::new(
            "repo/feature",
            GroupKind::Branch,
            "/wt/feature",
        )],
        active: 0,
    };
    let folders = vec![thegn_core::models::FolderRow {
        folder_id: 7,
        repo_path: "/repo".into(),
        name: "Waiting".into(),
        position: 0,
        created_at: 0,
    }];
    let mut pending = PendingFolder::from([(
        21,
        (
            "/repo".into(),
            crate::handlers::sidebar_keys::SidebarFolderIntent {
                folder_id: 7,
                name: "Waiting".into(),
            },
        ),
    )]);
    assert_eq!(
        take_pending_folder_for_group(
            &mut pending,
            21,
            &session,
            &("repo/feature".into(), 0),
            &folders,
        ),
        Some(("/wt/feature".into(), "/repo".into(), 7))
    );
    assert!(pending.is_empty());
}

#[test]
fn halted_creation_routes_folder_intent_without_consuming_another_generation() {
    use crate::handlers::creating::{InFlight, on_halted};
    let mut session = Session {
        id: "/repo".into(),
        worktrees: vec![
            WorktreeGroup::new("repo/first", GroupKind::Branch, "/wt/first"),
            WorktreeGroup::new("repo/second", GroupKind::Branch, "/wt/second"),
        ],
        active: 1,
    };
    let first_key = ("repo/first".into(), 0);
    let second_key = ("repo/second".into(), 0);
    let mut inflight = InFlight {
        progress: std::collections::HashMap::from([
            (41, crate::wizard::CreationProgress::new("first".into())),
            (42, crate::wizard::CreationProgress::new("second".into())),
        ]),
        gen_tab: std::collections::HashMap::from([
            (41, first_key.clone()),
            (42, second_key.clone()),
        ]),
        wizard_gen: Some(42),
    };
    let mut model = FrameModel::default();
    let mut sidebar = SidebarState::default();
    let mut loading = crate::loading::track::LoadingTracker::default();
    let mut creating = std::collections::HashSet::from([first_key.clone(), second_key.clone()]);
    let mut wizard = None;
    let mut wizard_tx = None;
    let folder = thegn_core::models::FolderRow {
        folder_id: 7,
        repo_path: "/repo".into(),
        name: "Waiting".into(),
        position: 0,
        created_at: 0,
    };
    let mut pending = PendingFolder::from([41, 42].map(|generation| {
        (
            generation,
            (
                "/repo".into(),
                crate::handlers::sidebar_keys::SidebarFolderIntent {
                    folder_id: 7,
                    name: "Waiting".into(),
                },
            ),
        )
    }));
    let kept = on_halted(
        &mut session,
        &mut model,
        &mut sidebar,
        &mut loading,
        &mut creating,
        &mut inflight,
        &mut wizard,
        &mut wizard_tx,
        41,
    )
    .unwrap();
    assert_eq!(kept, first_key);
    assert_eq!(session.active, 0);
    assert_eq!(
        session.worktrees.len(),
        2,
        "Halted retains the registered worktree"
    );
    assert_eq!(
        take_pending_folder_for_group(&mut pending, 41, &session, &kept, &[folder]),
        Some(("/wt/first".into(), "/repo".into(), 7))
    );
    assert!(!pending.contains_key(&41));
    assert!(pending.contains_key(&42));
    assert!(inflight.progress.contains_key(&42));
    assert_eq!(inflight.gen_tab.get(&42), Some(&second_key));
    assert_eq!(inflight.wizard_gen, Some(42));
    assert!(creating.contains(&second_key));
    assert!(!creating.contains(&first_key));
    assert!(
        on_halted(
            &mut session,
            &mut model,
            &mut sidebar,
            &mut loading,
            &mut creating,
            &mut inflight,
            &mut wizard,
            &mut wizard_tx,
            41
        )
        .is_none()
    );
    assert!(
        pending.contains_key(&42),
        "a duplicate terminal event leaves the other intent alone"
    );
}

#[test]
fn pending_folder_intent_refuses_a_changed_name_before_completion() {
    let mut pending = PendingFolder::from([(
        51,
        (
            "/repo".into(),
            crate::handlers::sidebar_keys::SidebarFolderIntent {
                folder_id: 7,
                name: "Waiting".into(),
            },
        ),
    )]);
    let folder = thegn_core::models::FolderRow {
        folder_id: 7,
        repo_path: "/repo".into(),
        name: "Other work".into(),
        position: 0,
        created_at: 0,
    };
    assert!(take_pending_folder_for_path(&mut pending, 51, "/wt/first", &[folder]).is_none());
    assert!(
        pending.is_empty(),
        "do not resurrect stale intent on a later event"
    );
}

#[test]
fn wheel_delta_rows_is_bounded_and_proportional() {
    assert_eq!(wheel_delta_rows(0), WHEEL_ROWS_PER_TICK);
    assert_eq!(wheel_delta_rows(1), WHEEL_ROWS_PER_TICK);
    assert_eq!(wheel_delta_rows(3), 3 * WHEEL_ROWS_PER_TICK);
    assert_eq!(
        wheel_delta_rows(WHEEL_MAX_TICKS),
        WHEEL_MAX_TICKS * WHEEL_ROWS_PER_TICK
    );
    // A huge backlog never jumps past the ceiling.
    assert_eq!(
        wheel_delta_rows(10_000),
        WHEEL_MAX_TICKS * WHEEL_ROWS_PER_TICK
    );
}

#[test]
fn drain_wheel_ticks_stops_at_cap_and_leaves_rest_queued() {
    use termwiz::input::{MouseButtons, MouseEvent};
    let ev = || {
        InputEvent::Mouse(MouseEvent {
            x: 0,
            y: 0,
            mouse_buttons: MouseButtons::VERT_WHEEL | MouseButtons::WHEEL_POSITIVE,
            modifiers: termwiz::input::Modifiers::NONE,
        })
    };
    let mut q: std::collections::VecDeque<InputEvent> =
        (0..WHEEL_MAX_TICKS + 5).map(|_| ev()).collect();
    let (n, leftover) = drain_wheel_ticks(true, || q.pop_front());
    assert_eq!(n, WHEEL_MAX_TICKS);
    assert!(leftover.is_none());
    assert_eq!(q.len(), 6, "ticks past the cap stay queued");
}

#[test]
fn panel_section_flow_stays_inside_the_active_tab() {
    let mut ui = crate::panel::PanelUi {
        tab: crate::panel::PanelTab::Help,
        open: crate::panel::Section::Help,
        ..Default::default()
    };
    assert_eq!(
        prev_section_in_order(crate::panel::Section::Help, &ui),
        None
    );

    ui.tab = crate::panel::PanelTab::Git;
    let git_sections = ui.tab_sections();
    let first_git = git_sections[0];
    let last_git = *git_sections.last().expect("Git tab has sections");
    assert_eq!(prev_section_in_order(first_git, &ui), None);
    assert_eq!(next_section_in_order(last_git, &ui), None);
}

#[test]
fn switching_panel_tabs_resets_scroll_to_the_top() {
    let mut ui = crate::panel::PanelUi {
        scroll: 7,
        ..Default::default()
    };
    ui.switch_tab(crate::panel::PanelTab::Help);
    assert_eq!(ui.scroll, 0);
}

#[test]
fn scroll_step_handles_paging_keys_and_clamps_to_extent() {
    use termwiz::input::{KeyCode, Modifiers};

    let ext = crate::panel::sections::ScrollExtent {
        max: 20,
        owns_nav: true,
    };
    let step = crate::panel::sections::scroll_step;
    assert_eq!(
        step(ext, &KeyCode::PageDown, Modifiers::NONE, 10, 8),
        Some(18)
    );
    assert_eq!(step(ext, &KeyCode::PageUp, Modifiers::NONE, 10, 8), Some(2));
    assert_eq!(
        step(ext, &KeyCode::Char('d'), Modifiers::CTRL, 10, 8),
        Some(14)
    );
    assert_eq!(
        step(ext, &KeyCode::Char('u'), Modifiers::CTRL, 10, 8),
        Some(6)
    );
    assert_eq!(
        step(ext, &KeyCode::Char('g'), Modifiers::NONE, 10, 8),
        Some(0)
    );
    assert_eq!(
        step(ext, &KeyCode::Char('G'), Modifiers::NONE, 10, 8),
        Some(20)
    );
    assert_eq!(step(ext, &KeyCode::Home, Modifiers::NONE, 10, 8), Some(0));
    assert_eq!(step(ext, &KeyCode::End, Modifiers::NONE, 10, 8), Some(20));
    assert_eq!(
        step(ext, &KeyCode::PageDown, Modifiers::NONE, 18, 8),
        Some(20)
    );
    assert_eq!(step(ext, &KeyCode::PageUp, Modifiers::NONE, 2, 8), Some(0));
    assert_eq!(
        step(ext, &KeyCode::Char('j'), Modifiers::NONE, 20, 1),
        Some(20)
    );
    assert_eq!(
        step(ext, &KeyCode::Char('k'), Modifiers::NONE, 0, 1),
        Some(0)
    );
    assert_eq!(
        step(ext, &KeyCode::Char('j'), Modifiers::NONE, 10, 1),
        Some(11)
    );
    assert_eq!(
        step(ext, &KeyCode::Char('k'), Modifiers::NONE, 10, 1),
        Some(9)
    );

    let stash_ext = crate::panel::sections::ScrollExtent {
        max: 20,
        owns_nav: false,
    };
    assert_eq!(
        step(stash_ext, &KeyCode::PageDown, Modifiers::NONE, 10, 8),
        Some(18)
    );
    assert_eq!(
        step(stash_ext, &KeyCode::Char('G'), Modifiers::NONE, 10, 8),
        None
    );
}

#[test]
fn section_scroll_falls_through_at_both_scroll_boundaries() {
    let ext = crate::panel::sections::ScrollExtent {
        max: 5,
        owns_nav: true,
    };
    let can_move = crate::panel::sections::scroll_moves;
    assert!(!can_move(ext, true, 0));
    assert!(!can_move(ext, false, ext.max));
    assert!(can_move(ext, true, 1));
    assert!(can_move(ext, false, ext.max - 1));
}

#[test]
fn normalize_key_uppercases_shift_letters() {
    use termwiz::input::KeyEvent;

    let shifted = normalize_key(KeyEvent {
        key: KeyCode::Char('a'),
        modifiers: Modifiers::SHIFT,
    });
    assert_eq!(shifted.key, KeyCode::Char('A'));
    assert_eq!(shifted.modifiers, Modifiers::SHIFT);

    for (key, modifiers) in [
        (KeyCode::Char('a'), Modifiers::CTRL | Modifiers::SHIFT),
        (KeyCode::Char('1'), Modifiers::SHIFT),
        (KeyCode::Char('A'), Modifiers::SHIFT),
    ] {
        let normalized = normalize_key(KeyEvent { key, modifiers });
        assert_eq!(normalized.key, key);
        assert_eq!(normalized.modifiers, modifiers);
    }

    let mut parser = termwiz::input::InputParser::new();
    let decoded = parser.parse_as_vec(b"\x1b[97;2u", false);
    let decoded = decoded
        .into_iter()
        .find_map(|event| match event {
            InputEvent::Key(key) => Some(key),
            _ => None,
        })
        .expect("CSI-u Shift+a decodes as a key");
    let normalized = normalize_key(decoded);
    assert_eq!(normalized.key, KeyCode::Char('A'));
    assert_eq!(normalized.modifiers, Modifiers::SHIFT);
    let shifted_j = normalize_key(KeyEvent {
        key: KeyCode::Char('j'),
        modifiers: Modifiers::SHIFT,
    });
    assert_eq!(shifted_j.key, KeyCode::Char('J'));
    assert_eq!(
        crate::panel::accordion_key(
            &shifted_j.key,
            shifted_j.modifiers,
            &crate::panel::PanelUi::default(),
        ),
        Some(crate::panel::PanelMsg::NextSection)
    );
}

#[test]
fn test_run_failed_covers_every_failure() {
    use crate::panel::{TestNodeKind, TestState};

    let mut state = tests_state(None, 3);
    state.nodes = vec![
        t_node("mod::a", "a", 0, TestNodeKind::Test, TestState::Fail, None),
        t_node("mod::b", "b", 0, TestNodeKind::Test, TestState::Fail, None),
        t_node("mod::c", "c", 0, TestNodeKind::Test, TestState::Fail, None),
        t_node(
            "mod::pass",
            "pass",
            0,
            TestNodeKind::Test,
            TestState::Pass,
            None,
        ),
    ];

    let nextest = test_task_for_run(
        &state,
        TestRun::Failed,
        crate::panel::TestTask::new("nextest", "cargo nextest run", "nextest"),
    );
    for id in ["mod::a", "mod::b", "mod::c"] {
        assert!(
            nextest.command.contains(&format!("'{id}'")),
            "{}",
            nextest.command
        );
    }
    assert!(nextest.name.contains("3 failed"));

    let go = test_task_for_run(
        &state,
        TestRun::Failed,
        crate::panel::TestTask::new("go", "go test ./...", "go-test"),
    );
    assert!(
        go.command.ends_with("-run '^mod::a$|^mod::b$|^mod::c$'"),
        "{}",
        go.command
    );
    assert_eq!(go.command.matches("-run").count(), 1);

    let cargo = test_task_for_run(
        &state,
        TestRun::Failed,
        crate::panel::TestTask::new("cargo", "cargo test", "cargo-test"),
    );
    assert!(cargo.command.contains(" -- "), "{}", cargo.command);
    for id in ["mod::a", "mod::b", "mod::c"] {
        assert!(
            cargo.command.contains(&format!("'{id}'")),
            "{}",
            cargo.command
        );
    }
}

#[test]
fn test_run_failed_single_and_none_unchanged() {
    use crate::panel::{TestNodeKind, TestState};

    let mut one_failure = tests_state(None, 0);
    one_failure.nodes = vec![
        t_node(
            "mod::bad",
            "bad",
            0,
            TestNodeKind::Test,
            TestState::Fail,
            None,
        ),
        t_node(
            "mod::pass",
            "pass",
            0,
            TestNodeKind::Test,
            TestState::Pass,
            None,
        ),
    ];
    let base = crate::panel::TestTask::new("cargo test", "cargo test", "cargo-test");
    let task = test_task_for_run(&one_failure, TestRun::Failed, base.clone());
    assert_eq!(task.command, "cargo test 'mod::bad'");

    let no_failures = tests_state(None, 1);
    let task = test_task_for_run(&no_failures, TestRun::Failed, base);
    assert_eq!(task.command, "cargo test 'mymod::test_a'");
}

#[test]
fn test_run_failed_caps_to_whole_suite() {
    use crate::panel::{TestNodeKind, TestState};

    let mut state = tests_state(None, 0);
    state.nodes = (0..65)
        .map(|index| {
            let id = format!("suite::case_{index}");
            t_node(&id, &id, 0, TestNodeKind::Test, TestState::Fail, None)
        })
        .collect();
    let base = crate::panel::TestTask::new("cargo test", "cargo test --workspace", "cargo-test");
    let task = test_task_for_run(&state, TestRun::Failed, base.clone());

    assert_eq!(task.command, base.command);
    assert!(
        task.name.contains("65 failed: whole suite"),
        "{}",
        task.name
    );
}

#[test]
fn cold_request_changes_nothing_until_apply() {
    let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(1);
    let mut panes = Panes::new(tx);
    let mut session = one_tab_session();
    let original_id = session.id.clone();
    let original_active = session.active;
    let original_worktrees = session.worktrees.clone();
    let mut pool = WorkspacePool::default();
    let (mut need_relayout, mut clear_on_next_frame) = (false, false);

    assert_eq!(
        switch_workspace(
            "/cold-target",
            None,
            &mut session,
            &mut panes,
            &mut pool,
            &mut need_relayout,
            &mut clear_on_next_frame,
        ),
        SwitchStart::NeedsCold
    );
    assert_eq!(session.id, original_id);
    assert_eq!(session.active, original_active);
    assert_eq!(session.worktrees, original_worktrees);
    assert!(!need_relayout);
    assert!(!clear_on_next_frame);
}

#[test]
fn quit_key_opens_prompt_when_confirm_quit_is_on_and_runs_at_once_when_off() {
    use crate::handlers::quit_confirm::{self, QuitKind};
    // Seam flag: the quit body only runs when `request` says so.
    let mut body_ran = false;
    let mut active_menu: Option<MenuOverlay> = None;
    if quit_confirm::request(true, &mut active_menu, QuitKind::Detach, || (2, 1)) {
        body_ran = true;
    }
    assert!(!body_ran, "the detach body must not run behind a prompt");
    assert_eq!(
        active_menu.as_ref().and_then(quit_confirm::is_quit_prompt),
        Some(QuitKind::Detach)
    );
    // A repeat quit while the prompt is open does not re-open it.
    assert!(quit_confirm::request(
        true,
        &mut active_menu,
        QuitKind::Detach,
        || (0, 0)
    ));

    let mut off: Option<MenuOverlay> = None;
    if quit_confirm::request(false, &mut off, QuitKind::Detach, || (2, 1)) {
        body_ran = true;
    }
    assert!(body_ran && off.is_none());
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test-only: waits on a short harmless shell child, never on the event loop"
)]
fn custom_shell_action_never_writes_to_the_host_terminal() {
    // `output()` captures stdout/stderr only when they were left at their
    // default; a detached action must have them pinned to /dev/null, otherwise
    // it inherits (and paints over) the TUI's raw-mode controlling terminal.
    let Some(shell) = crate::platform::known_test_shell() else {
        return;
    };
    let mut cmd = custom_shell_action_command_with_shell(shell, "echo out; echo err >&2", None);
    let output = cmd.output().expect("run the custom action shell");
    assert!(output.status.success());
    assert!(
        output.stdout.is_empty(),
        "stdout leaked: {:?}",
        output.stdout
    );
    assert!(
        output.stderr.is_empty(),
        "stderr leaked: {:?}",
        output.stderr
    );
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test-only: waits on a short harmless shell child, never on the event loop"
)]
fn custom_shell_action_runs_in_the_active_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("ran");
    let Some(shell) = crate::platform::known_test_shell() else {
        return;
    };
    let mut cmd =
        custom_shell_action_command_with_shell(shell, "touch ran", Some(dir.path().to_path_buf()));
    assert!(cmd.status().expect("run the custom action shell").success());
    assert!(marker.exists());
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test-only: a nested test process checks detached child stdin"
)]
fn custom_shell_action_detaches_stdin_from_the_parent() {
    let Some(shell) = crate::platform::known_test_shell() else {
        return;
    };
    if let Some(marker) = std::env::var_os("THEGN_TEST_DETACH_MARKER") {
        let path = PathBuf::from(marker);
        let script = format!("cat > {}", test_shell_quote(&path.display().to_string()));
        let mut cmd = custom_shell_action_command_with_shell(shell, &script, None);
        assert!(cmd.status().expect("run detached action").success());
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("stdin");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("custom_shell_action_detaches_stdin_from_the_parent")
        .env("THEGN_TEST_DETACH_MARKER", &marker)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn nested test process");
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"parent input\n")
        .unwrap();
    assert!(
        child
            .wait()
            .expect("wait for nested test process")
            .success()
    );
    assert_eq!(std::fs::read(marker).unwrap(), b"");
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test-only: a nested test process checks detached profile stdin"
)]
fn profile_window_launch_detaches_stdio() {
    let Some(shell) = crate::platform::known_test_shell() else {
        return;
    };
    if let Some(marker) = std::env::var_os("THEGN_TEST_PROFILE_MARKER") {
        let script = format!(
            "cat > {}; printf PROFILE_STDOUT_SENTINEL; printf PROFILE_STDERR_SENTINEL >&2",
            test_shell_quote(&PathBuf::from(marker).display().to_string())
        );
        let argv = vec![shell.to_string(), "-c".into(), script];
        let profile = thegn_core::profile::active();
        let mut cmd = profile_window_command(&argv, &profile);
        assert!(cmd.status().expect("run detached profile launch").success());
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("stdin");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("profile_window_launch_detaches_stdio")
        .env("THEGN_TEST_PROFILE_MARKER", &marker)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("spawn nested test process");
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"parent input\n")
        .unwrap();
    let output = child
        .wait_with_output()
        .expect("wait for nested test process");
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("PROFILE_STDOUT_SENTINEL"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("PROFILE_STDERR_SENTINEL"));
    assert_eq!(std::fs::read(marker).unwrap(), b"");
}

#[test]
fn profile_window_command_rebinds_instance_owned_state_dir() {
    // THE-4034: THEGN_STATE_DIR outranks XDG_STATE_HOME, so a profile window
    // must not inherit the source profile's value.
    let source = tempfile::tempdir().unwrap();
    let _env = crate::testenv::EnvVarGuard::set(&[(
        thegn_core::util::THEGN_STATE_DIR_ENV,
        source.path().to_str().unwrap(),
    )]);
    let profile = thegn_core::profile::active();
    let cmd = profile_window_command(&["true".to_string()], &profile);
    let base_state = thegn_core::profile::default_state_home();
    let bound = cmd
        .get_envs()
        .find(|(key, _)| *key == std::ffi::OsStr::new("THEGN_STATE_DIR"))
        .and_then(|(_, value)| value);
    assert_eq!(bound, Some(base_state.as_os_str()));
}

#[test]
fn container_logs_argv_keeps_free_form_oci_host_as_one_argument() {
    let cfg = thegn_core::config::SandboxConfig {
        oci_host: "ssh://core@build-host-1/run/podman.sock?secure=true&x=1".into(),
        ..Default::default()
    };
    let argv = container_logs_argv(&cfg, thegn_core::sandbox::Backend::Podman, "thegn-wt");
    assert_eq!(argv[0], "podman");
    assert_eq!(argv[1], "--url");
    assert_eq!(
        argv[2],
        "ssh://core@build-host-1/run/podman.sock?secure=true&x=1"
    );
    let expected_tail = vec![
        "logs".to_string(),
        "--tail".to_string(),
        "200".to_string(),
        "-f".to_string(),
        "thegn-wt".to_string(),
    ];
    assert_eq!(&argv[3..], expected_tail.as_slice());
}

#[test]
fn layout_file_path_expands_a_leading_tilde() {
    let home = thegn_core::util::home();
    assert_eq!(
        layout_file_path("  ~/layouts/dev.json \n", &home),
        home.join("layouts/dev.json")
    );
    assert_eq!(
        layout_file_path("~//layouts/dev.json", &home),
        home.join("layouts/dev.json")
    );
    assert_eq!(
        layout_file_path("/tmp/a.json", &home),
        PathBuf::from("/tmp/a.json")
    );
    assert_eq!(
        layout_file_path("rel/a.json", &home),
        PathBuf::from("rel/a.json")
    );

    if let Some(component) = crate::platform::non_utf8_path_component_for_test() {
        let dir = tempfile::tempdir().unwrap();
        let native_home = dir.path().join(component);
        assert_eq!(
            layout_file_path("~/layouts/dev.json", &native_home),
            native_home.join("layouts/dev.json")
        );
    }
}

#[test]
fn split_rotation_dispatch_ignores_alt_open_bracket_after_non_wheel_mouse_then_rotates_later() {
    use crate::center::{Branch, CenterTree, Dir};
    use crate::compositor::Rect;
    use crate::keymap::Action;
    use crate::sequence::MatchResult::Matched;
    use termwiz::input::{InputEvent, Modifiers, MouseButtons, MouseEvent};

    let t0 = std::time::Instant::now();
    let soon = t0 + std::time::Duration::from_millis(100);
    let later = t0 + std::time::Duration::from_millis(201);
    let mut last_mouse = None;
    let drag_motion = MouseEvent {
        x: 12,
        y: 8,
        mouse_buttons: MouseButtons::LEFT,
        modifiers: Modifiers::NONE,
    };
    crate::apps::note_mouse_event(&mut last_mouse, &drag_motion, t0);
    assert_eq!(last_mouse, Some(t0));

    let key_from_bytes = |bytes: &[u8]| {
        let mut parser = termwiz::input::InputParser::new();
        parser
            .parse_as_vec(bytes, false)
            .into_iter()
            .find_map(|event| match event {
                InputEvent::Key(key) => Some(normalize_key(key)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no key event decoded from {bytes:?}"))
    };

    let mut center = CenterTree::Split {
        dir: Dir::Row,
        children: vec![
            Branch {
                weight: 0.5,
                child: CenterTree::Leaf(1),
            },
            Branch {
                weight: 0.5,
                child: CenterTree::Leaf(2),
            },
        ],
    };
    let bounds = Rect {
        x: 0,
        y: 0,
        cols: 80,
        rows: 24,
    };
    let initial_layout = center.layout(bounds);
    assert_eq!(initial_layout[0].1.cols, 40);
    assert_eq!(initial_layout[0].1.rows, 24);

    // CSI-u reports exercise the terminal parser, normalized key and default
    // keymap before the host's mouse residue guard.
    for (bytes, expected_action, at) in [
        (b"\x1b[91;3u".as_slice(), Action::RotateSplitCcw, soon),
        (
            b"\x1b[93;3u".as_slice(),
            Action::RotateSplitCw,
            t0 + std::time::Duration::from_millis(150),
        ),
    ] {
        let key = key_from_bytes(bytes);
        let input = crate::sequence::Key::modified(key.key, key.modifiers);
        let Matched(action) =
            crate::keymap::default_keymap().dispatch(crate::keymap::Mode::Normal, input)
        else {
            panic!("terminal input did not dispatch an Alt bracket split action");
        };
        assert_eq!(action, expected_action);
        if !(crate::apps::is_mouse_residue_chord(key.modifiers, &key.key)
            && crate::apps::mouse_chord_is_residue(last_mouse, at))
        {
            assert_eq!(
                super::dispatch_split_rotation(&mut center, 1, &action, last_mouse, at),
                Some(true),
                "an unguarded Alt bracket action should rotate the focused split"
            );
        }
        assert_eq!(center.layout(bounds), initial_layout);
    }

    let alt_open_bracket = key_from_bytes(b"\x1b[91;3u");
    let input = crate::sequence::Key::modified(alt_open_bracket.key, alt_open_bracket.modifiers);
    let Matched(action) =
        crate::keymap::default_keymap().dispatch(crate::keymap::Mode::Normal, input)
    else {
        panic!("Alt+[ should dispatch through the default keymap");
    };
    assert!(
        !(crate::apps::is_mouse_residue_chord(alt_open_bracket.modifiers, &alt_open_bracket.key)
            && crate::apps::mouse_chord_is_residue(last_mouse, later))
    );
    assert_eq!(
        super::dispatch_split_rotation(&mut center, 1, &action, last_mouse, later),
        Some(true),
    );
    let rotated_layout = center.layout(bounds);
    assert_ne!(rotated_layout, initial_layout);
    assert_eq!(rotated_layout[0].1.cols, 80);
    assert_eq!(rotated_layout[0].1.rows, 12);
}
/// THE-4070: the approvals chip and the `lead-approvals` chord run the same
/// handler and focus the panel, and the handler widens the scope before the
/// open spawns the hydration that captures it.
#[test]
fn lead_approvals_chip_and_chord_share_one_handler() {
    let run: String = include_str!("run.rs").split_whitespace().collect();
    for arm in [
        "Some(crate::panel::PanelHit::LeadApprovals)=>{",
        "Action::LeadApprovals=>{",
    ] {
        let (_, body) = run.split_once(arm).expect(arm);
        // This arm only: up to its focus move, which must follow the call.
        let (body, _) = body
            .split_once("focus.zone=crate::focus::Zone::Panel;}")
            .expect("the arm focuses the panel");
        assert_eq!(body.matches("=>").count(), 0, "{arm} never focuses: {body}");
        assert!(body.contains("model.status=open_lead_approvals("), "{arm}");
    }
    let (_, handler) = run
        .split_once("fnopen_lead_approvals(")
        .expect("shared handler");
    let widen = handler.find("set_system_all(true)").expect("widens scope");
    let open = handler.find("open_panel_section(").expect("opens section");
    assert!(widen < open);
}

/// THE-4070: review waits for the all-repos hydration, then selects its
/// cross-repo pending row; an empty accepted queue does not enable row mode.
#[test]
fn lead_approvals_completes_after_all_repos_hydration() {
    let mut panel = crate::panel::PanelData::default();
    panel
        .notifications
        .push(thegn_core::notification::Notification {
            id: 1,
            kind: thegn_core::notification::NotificationKind::AgentAttention,
            source_ref: thegn_core::approval_request::source_ref(
                "linear:THE-1",
                "review",
                &"a".repeat(40),
            ),
            message: "request".into(),
            created_at_ms: 1,
            read: false,
            worktree_path: "/repo-a/wt".into(),
        });
    panel
        .pending_approval_refs
        .insert(panel.notifications[0].source_ref.clone());
    let mut ui = crate::panel::PanelUi {
        open: crate::panel::Section::Notifications,
        ..Default::default()
    };

    assert_eq!(super::complete_lead_approvals(&panel, &mut ui), None);
    assert!(!ui.row_mode);

    let mut panel = crate::panel::PanelData::default();
    panel.scope.system_all = true;
    panel
        .notifications
        .push(thegn_core::notification::Notification {
            id: 2,
            kind: thegn_core::notification::NotificationKind::AgentAttention,
            source_ref: thegn_core::approval_request::source_ref(
                "linear:THE-2",
                "review",
                &"b".repeat(40),
            ),
            message: "cross-repo request".into(),
            created_at_ms: 1,
            read: false,
            worktree_path: "/repo-b/wt".into(),
        });
    let source = panel.notifications[0].source_ref.clone();
    panel.pending_approval_refs.insert(source.clone());

    assert_eq!(
        super::complete_lead_approvals(&panel, &mut ui),
        Some("Approvals (all repos): y approve · n reject")
    );
    assert!(ui.row_mode);
    assert_eq!(ui.notifications_cursor, 0);
    assert_eq!(
        crate::panel::sections::notifications::selected_notification(&panel, &ui)
            .map(|row| row.source_ref.as_str()),
        Some(source.as_str())
    );

    panel.notifications.clear();
    panel.pending_approval_refs.clear();
    assert_eq!(
        super::complete_lead_approvals(&panel, &mut ui),
        Some("No pending approvals across repos")
    );
    assert!(!ui.row_mode);
}
fn focus_in(zone: crate::focus::Zone, locked: bool) -> crate::focus::FocusState {
    crate::focus::FocusState { zone, locked }
}

#[test]
fn pty_target_prefers_center_when_drawer_open_but_unfocused() {
    // Regression (THE-4271): the locked-key path used `drawer.unwrap_or(focused)`,
    // which sent every locked keystroke to the drawer while typing in the center.
    // `focused_program` shares this target, so program remaps follow the center pane.
    let locked = focus_in(crate::focus::Zone::Center, true);
    assert_eq!(pty_target(&locked, 3, Some(7), None), 3);
    let unlocked = focus_in(crate::focus::Zone::Center, false);
    assert_eq!(pty_target(&unlocked, 3, Some(7), None), 3);
}

#[test]
fn pty_target_routes_to_drawer_and_corner_only_when_focused() {
    use crate::focus::Zone;
    assert_eq!(
        pty_target(&focus_in(Zone::Drawer, false), 3, Some(7), None),
        7
    );
    assert_eq!(
        pty_target(&focus_in(Zone::Corner, false), 3, None, Some(9)),
        9
    );
    assert_eq!(pty_target(&focus_in(Zone::Drawer, false), 3, None, None), 3);
    assert_eq!(
        pty_target(&focus_in(Zone::Corner, false), 3, Some(7), None),
        3
    );
    assert_eq!(
        pty_target(&focus_in(Zone::Sidebar, false), 3, Some(7), Some(9)),
        3
    );
    assert_eq!(
        pty_target(&focus_in(Zone::Panel, false), 3, Some(7), Some(9)),
        3
    );
}

#[test]
fn sync_broadcast_ids_covers_every_center_pane_when_on() {
    assert_eq!(
        sync_broadcast_ids(true, None, || vec![1, 2, 3]),
        Some(vec![1, 2, 3])
    );
    let called = std::cell::Cell::new(false);
    let ids = || {
        called.set(true);
        vec![1]
    };
    assert_eq!(sync_broadcast_ids(false, None, ids), None);
    assert_eq!(sync_broadcast_ids(true, Some(7), ids), None);
    assert!(!called.get());
}
