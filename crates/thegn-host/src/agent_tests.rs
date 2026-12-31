use super::*;

#[cfg(target_os = "linux")]
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "deterministic bwrap and Git fixture processes, test only"
)]
fn local_bwrap_pipeline_handoff_is_host_visible_and_worktree_scoped() {
    let Some(bwrap) = thegn_core::util::which_path("bwrap") else {
        assert!(!thegn_core::testenv::require_or_skip(
            "bwrap on PATH",
            false
        ));
        return;
    };
    let probe = std::process::Command::new(&bwrap)
        .args([
            "--unshare-user",
            "--uid",
            "0",
            "--gid",
            "0",
            "--ro-bind",
            "/",
            "/",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--",
            "true",
        ])
        .output()
        .expect("probe bwrap user namespaces");
    if !probe.status.success() {
        assert!(!thegn_core::testenv::require_or_skip(
            "working bwrap user namespaces",
            false
        ));
        return;
    }
    // The profile directory (`target/debug`) holds the CLI. Cargo places the
    // test executable in `deps/` or, with a separate build dir, deeper under
    // `build/<pkg>/<hash>/out/`, so walk up instead of assuming a depth.
    let cli = std::env::current_exe()
        .ok()
        .and_then(|test_exe| {
            test_exe
                .ancestors()
                .skip(1)
                .map(|dir| dir.join("thegn"))
                .find(|candidate| candidate.is_file())
        })
        .map(|path| path.to_string_lossy().into_owned())
        .or_else(|| thegn_core::util::which_path("thegn"))
        .expect("built thegn CLI beside test artifacts or on PATH");
    let cli = std::fs::canonicalize(cli).expect("canonical thegn CLI");
    let state = crate::testenv::IsolatedState::new();
    let first = tempfile::tempdir().expect("first worktree");
    let second = tempfile::tempdir().expect("second worktree");
    let agent_home = tempfile::tempdir().expect("agent home");
    // Stage workers commit, so readiness holds a main checkout whose git
    // object store stays read-only; both fixtures are linked worktrees of
    // one repository, as pipeline lanes are.
    let repo = tempfile::tempdir().expect("main checkout");
    let git = |dir: &std::path::Path, args: &[&str]| {
        assert!(
            thegn_core::util::git_cmd(dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .status()
                .expect("run git fixture command")
                .success(),
            "git {args:?}"
        );
    };
    git(repo.path(), &["init", "-q", "-b", "main"]);
    git(
        repo.path(),
        &[
            "-c",
            "user.name=Thegn Test",
            "-c",
            "user.email=thegn-test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "base",
        ],
    );
    // Nested branch names: commit-only git refuses a top-level branch and
    // keeps its object store read-only.
    for (dir, branch) in [(first.path(), "lane/first"), (second.path(), "lane/second")] {
        git(
            repo.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                branch,
                &dir.to_string_lossy(),
            ],
        );
    }
    let state_home = state.state_home();
    let shared_db = state_home.join("thegn/thegn.db");
    std::fs::create_dir_all(shared_db.parent().expect("database parent"))
        .expect("database directory");
    // A real state database: the launch reads this worktree's isolation
    // setting from it before the sandbox starts.
    drop(thegn_core::db::Db::open_at(&shared_db).expect("database fixture"));
    let cli_destination = first.path().join(".thegn-test-cli");
    std::fs::copy(&cli, &cli_destination).expect("copy CLI into test worktree");
    let first_handoff =
        crate::cmd::issue::issue_handoff_dir_at(first.path(), "THE-3117", &state_home)
            .expect("first handoff path");
    let other_handoff =
        crate::cmd::issue::issue_handoff_dir_at(second.path(), "THE-3117", &state_home)
            .expect("other handoff path");
    std::fs::create_dir_all(&other_handoff).expect("host-provisioned other handoff");
    let cli = thegn_core::util::sh_quote(&cli_destination.to_string_lossy());
    let agent_home = thegn_core::util::sh_quote(&agent_home.path().to_string_lossy());
    let other_note =
        thegn_core::util::sh_quote(&other_handoff.join("must-not-exist").to_string_lossy());
    let db_marker = thegn_core::util::sh_quote(&shared_db.to_string_lossy());
    let script = format!(
        "export HOME={agent_home}; unset XDG_STATE_HOME; reported=$({cli} issue handoff THE-3117) || exit; printf 'CLI_PATH=%s\\n' \"$reported\"; printf 'pipeline note' > \"$reported/pipeline-note.md\"; printf 'NOTE='; cat \"$reported/pipeline-note.md\"; if printf 'wrong' > {other_note} 2>/dev/null; then echo OTHER_WRITABLE; fi; if printf 'wrong' > {db_marker} 2>/dev/null; then echo DB_WRITABLE; fi"
    );
    let mut cfg = Config::default();
    cfg.sandbox.backend = thegn_core::config::SandboxBackend::Bwrap;
    cfg.sandbox.default_backend = thegn_core::config::SandboxBackend::Bwrap;
    cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
    cfg.sandbox.file_access = thegn_core::config::FileAccess::Worktree;
    cfg.sandbox.inject_devshell = false;
    cfg.sandbox.auto_caches = false;
    cfg.sandbox.mounts.push(format!(
        "{}:{}:ro",
        shared_db.display(),
        shared_db.display()
    ));
    cfg.pipeline
        .stages
        .push(thegn_core::config_pipeline::PipelineStage {
            name: "worker".into(),
            agent: "shell".into(),
            ..Default::default()
        });
    let launch = crate::agent::launch_spec_full(
        &cfg,
        &first.path().to_string_lossy(),
        None,
        "shell",
        false,
        LaunchExtras {
            cmd_override: Some(&script),
            stage: Some("worker"),
            handoff_issue: Some("THE-3117"),
            suppress_agent_record: true,
            ..LaunchExtras::default()
        },
    )
    .expect("resolve staged local bwrap launch");
    let db_before = std::fs::read(&shared_db).expect("shared database");
    let output = std::process::Command::new(&launch.argv[0])
        .args(&launch.argv[1..])
        .envs(launch.env.clone())
        .output()
        .expect("start staged bwrap process");
    assert!(
        output.status.success(),
        "staged bwrap launch failed after the independent probe: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&format!("CLI_PATH={}", first_handoff.display())),
        "{stdout}"
    );
    assert!(stdout.contains("NOTE=pipeline note"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(first_handoff.join("pipeline-note.md")).expect("host note"),
        "pipeline note"
    );
    assert!(!stdout.contains("OTHER_WRITABLE"));
    assert!(!stdout.contains("DB_WRITABLE"));
    assert!(!other_handoff.join("must-not-exist").exists());
    assert_eq!(
        std::fs::read(&shared_db).expect("shared database"),
        db_before,
        "the sandboxed agent must not change the shared database"
    );
}

#[test]
fn mount_drift_refusal_is_terminal_for_auto_backend_fallback() {
    let drift = anyhow::Error::new(thegn_core::sandbox::Refusal {
        class: thegn_core::sandbox::RefusalClass::MountDrift,
        backend: "docker".into(),
        path: Some("/worktree/src".into()),
        message: "sandbox mount drift after create".into(),
    });
    let other = anyhow::Error::new(thegn_core::sandbox::Refusal {
        class: thegn_core::sandbox::RefusalClass::ContainerOwner,
        backend: "docker".into(),
        path: None,
        message: "container owner mismatch".into(),
    });

    assert!(is_mount_drift_refusal(&drift));
    assert!(!is_mount_drift_refusal(&other));
}

#[test]
fn missing_local_ssh_client_produces_typed_install_halt_only_for_ssh_placements() {
    let halt = missing_ssh_client_halt("remote", "ssh:example-host", true, false)
        .expect("an SSH launch without its local client must halt");
    assert_eq!(halt.placement, "ssh:example-host");
    assert!(halt.reason.contains("OpenSSH client `ssh` is missing"));
    assert!(halt.reason.contains("install an OpenSSH client"));
    assert!(missing_ssh_client_halt("local", "local", false, false).is_none());
    assert!(missing_ssh_client_halt("remote", "ssh:example-host", true, true).is_none());
}

#[test]
fn missing_backend_halt_names_the_selected_backend_executable() {
    let mut reason = "no container backend available".to_string();
    missing_backend_tool_hints(&mut reason, &["systemd-run".to_string()]);
    assert!(reason.contains("`systemd-run` is missing"));
    assert!(reason.contains("install systemd-run"));
}

#[test]
fn missing_git_for_remote_sync_produces_typed_install_halt() {
    let halt = missing_git_sync_halt("default", "ssh:example-host", false);
    assert!(halt.reason.contains("remote worktree sync requires `git`"));
    assert!(halt.reason.contains("install Git"));
    assert_eq!(halt.placement, "ssh:example-host");
}

#[test]
fn missing_nix_spawn_error_has_an_actionable_optional_operation_hint() {
    let error = HomeClosurePushError::NixMissing;
    assert!(error.to_string().contains("nix is missing"));
    assert!(error.to_string().contains("install Nix"));
}

#[test]
fn close_projection_unmount_failure_is_logged_with_worktree_context() {
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex};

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

    let capture = Capture(Arc::new(Mutex::new(Vec::new())));
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .without_time()
        .with_ansi(false)
        .with_writer(capture.clone())
        .finish();

    tracing::subscriber::with_default(subscriber, || {
        report_projection_teardown(
            "/tmp/worktree-fixture",
            Err(anyhow::anyhow!("fixture unmount failure")),
        );
    });

    let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("projection teardown failed"), "log: {log}");
    assert!(log.contains("fixture unmount failure"), "log: {log}");
    assert!(log.contains("/tmp/worktree-fixture"), "log: {log}");
}

#[test]
fn sandbox_resolution_does_not_authorize_implicit_host_fallback() {
    use thegn_core::config::{SandboxBackend, SandboxConfig};
    use thegn_core::placement::Placement;

    let local = Placement::Local;
    let mut requested = SandboxConfig {
        enabled: true,
        backend: SandboxBackend::Auto,
        ..Default::default()
    };
    assert!(!host_fallback_allowed(&local, &requested, false));
    assert!(host_fallback_allowed(&local, &requested, true));

    requested.backend = SandboxBackend::None;
    assert!(host_fallback_allowed(&local, &requested, false));
    requested.enabled = false;
    requested.backend = SandboxBackend::Auto;
    assert!(host_fallback_allowed(&local, &requested, false));
}

#[test]
fn sandbox_profile_pin_requires_enforcement_while_global_disabled_profile_does_not() {
    use thegn_core::config::SandboxProfile;

    assert!(!sealed_pin_requires_sandbox(
        false,
        None,
        SandboxProfile::Sealed
    ));
    assert!(sealed_pin_requires_sandbox(
        false,
        Some(SandboxProfile::Sealed),
        SandboxProfile::Sealed
    ));
    assert!(!sealed_pin_requires_sandbox(
        false,
        Some(SandboxProfile::Hardened),
        SandboxProfile::Hardened
    ));
    // Only a pin that itself hides $HOME refuses: a `standard` pin under a
    // repo-overlay or zone-sealed effective profile keeps the opt-out.
    assert!(!sealed_pin_requires_sandbox(
        false,
        Some(SandboxProfile::Hardened),
        SandboxProfile::Sealed
    ));
    assert!(sealed_pin_requires_sandbox(
        false,
        Some(SandboxProfile::SealedTunnel),
        SandboxProfile::Sealed
    ));
}

#[test]
fn sealed_worktree_pin_refuses_a_disabled_sandbox_on_the_launch_path() {
    use thegn_core::config::SandboxProfile;
    use thegn_core::sandbox_pin::EnvSelection;
    use thegn_core::store::WorkspaceStore;

    with_temp_state("launch-sealed-pin-disabled", || {
        let worktree = std::env::temp_dir()
            .join(format!("tg-launch-sealed-pin-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree("app/wt", "/x/app", &worktree, "tg/wt", None, None)
            .unwrap();
        db.set_worktree_sandbox_profile(&worktree, Some(SandboxProfile::Sealed))
            .unwrap();
        drop(db);

        let mut cfg = Config::default();
        cfg.sandbox.enabled = false;
        let loc = GitLoc::from_db(&worktree, None);
        let error = prepare_sandbox_env_with_selection(
            &cfg,
            Path::new("/repo"),
            &worktree,
            &loc,
            None,
            false,
            &EnvSelection::none(),
            None,
        )
        .expect_err("a sealed worktree pin must refuse a disabled sandbox");
        let halt = error
            .downcast_ref::<SandboxHalt>()
            .expect("the refusal is a typed launch halt");
        assert!(halt.sealed_home);
        assert!(
            halt.reason.contains("requires a sandbox that hides $HOME"),
            "{}",
            halt.reason
        );
    });
}

#[test]
fn pane_launch_halts_when_zone_membership_cannot_be_read() {
    use thegn_core::config::Config;
    use thegn_core::sandbox_pin::EnvSelection;
    use thegn_core::store::ZoneStore as _;
    use thegn_core::zone::ZoneConfig;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("thegn.db");
    let db = thegn_core::db::Db::open_at(&path).unwrap();
    let zone = db.create_zone("corp", 0).unwrap();
    db.assign_workspace_zone(root.path().to_str().unwrap(), Some(zone))
        .unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("ALTER TABLE zones RENAME TO zones_unreadable;")
        .unwrap();

    let cfg = Config {
        sandbox: thegn_core::config::SandboxConfig {
            enabled: false,
            ..Default::default()
        },
        zone: std::collections::BTreeMap::from([("corp".into(), ZoneConfig::default())]),
        ..Config::default()
    };
    let worktree = root.path().to_string_lossy().into_owned();
    let loc = GitLoc::from_db(&worktree, None);
    let error = prepare_sandbox_env_with_selection(
        &cfg,
        root.path(),
        &worktree,
        &loc,
        None,
        false,
        &EnvSelection::named("missing-env"),
        Some(&db),
    )
    .expect_err("unreadable configured zone membership must halt pane launch");
    // Surfaced as the worktree-isolation read failure, whose source is the halt.
    let halt = error
        .chain()
        .find_map(|source| source.downcast_ref::<SandboxHalt>())
        .expect("zone membership refusal is surfaced as a typed halt");
    assert!(halt.reason.contains("zone membership"), "{}", halt.reason);
}

#[test]
fn unpinned_global_sealed_profile_opens_under_a_disabled_sandbox() {
    use thegn_core::config::SandboxProfile;
    use thegn_core::sandbox_pin::EnvSelection;
    use thegn_core::store::WorkspaceStore;

    with_temp_state("launch-global-sealed-disabled", || {
        let worktree = std::env::temp_dir()
            .join(format!("tg-launch-global-sealed-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree("app/wt", "/x/app", &worktree, "tg/wt", None, None)
            .unwrap();
        // No pin: the worktree inherits the global sealed profile.
        drop(db);

        let mut cfg = Config::default();
        cfg.sandbox.enabled = false;
        cfg.sandbox.profile = SandboxProfile::Sealed;
        let loc = GitLoc::from_db(&worktree, None);
        let outcome = prepare_sandbox_env_with_selection(
            &cfg,
            Path::new("/repo"),
            &worktree,
            &loc,
            None,
            false,
            &EnvSelection::none(),
            None,
        )
        .expect("an unpinned global sealed profile keeps its opt-out");
        assert!(
            outcome.spec.is_none(),
            "the disabled sandbox opens on the host"
        );
    });
}

#[test]
fn pinned_worktree_candidate_check_uses_off_floor_by_default() {
    let sandbox = thegn_core::config::SandboxConfig::default();
    let worktree = "candidate-floor-host-pin-regression";
    request_force_host(worktree);
    let floor = candidate_floor_in_force(&sandbox, worktree);
    clear_force_host(worktree);

    assert_eq!(floor, thegn_core::config::IsolationFloor::Off);
}

#[test]
fn clear_force_host_clears_failed_sandbox_memo_for_worktree() {
    let _guard = crate::sandbox_fallback_memo::TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::sandbox_fallback_memo::reset_for_test();
    let worktree = "/repo/retry-wt";
    let key = crate::sandbox_fallback_memo::Key::new("dev", "local", worktree);
    crate::sandbox_fallback_memo::remember_failure(1, key.clone(), "podman", "failed");

    clear_force_host(worktree);

    assert!(crate::sandbox_fallback_memo::is_empty_for_test());
    assert!(crate::sandbox_fallback_memo::reusable_failure(false, 1, &key, "podman").is_none());
}

#[test]
fn on_missing_fail_refuses_the_pane_instead_of_exiting() {
    with_temp_state("auto-host-on-missing-fail", || {
        let mut cfg = cfg_with(&[], &[]);
        // Host-semantics fixture: a `sealed` profile refuses a host landing.
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
        cfg.sandbox.backend_chain = vec!["host".to_string()];
        // host-semantics fixture: the THE-419 default floor would refuse this chain-host landing
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::Off);
        cfg.sandbox.on_missing = thegn_core::config::OnMissing::Fail;
        let worktree =
            std::env::temp_dir().join(format!("tg-agent-on-missing-{}", std::process::id()));
        // Before: `msg::die` exited the test process here.
        let err = launch_spec(&cfg, &worktree.to_string_lossy(), None, "shell")
            .expect_err("on_missing = fail refuses the pane");
        assert!(format!("{err:#}").contains("on_missing"), "{err:#}");
        assert!(
            err.downcast_ref::<SandboxHalt>()
                .is_some_and(SandboxHalt::no_local_backend),
            "{err:#}"
        );
    });
}

#[test]
fn automatic_prewarm_keeps_remote_native_specs() {
    let spec = |remote| LaunchSpec {
        argv: vec!["ssh".into()],
        cwd: None,
        env: Vec::new(),
        secret_env_file: None,
        backend: "host".into(),
        warnings: Vec::new(),
        degraded: false,
        remote,
        provider_sandbox: false,
    };
    // A remote native pane labels itself `host` but is not a local host shell.
    let mut remote = Ok(vec![(1, spec(true))]);
    reject_host_prewarm(&mut remote);
    assert!(remote.is_ok());
    let mut local = Ok(vec![(1, spec(false))]);
    reject_host_prewarm(&mut local);
    assert!(matches!(
        local,
        Err(crate::handlers::provision::SpecError::PrewarmSkipped)
    ));
}

#[test]
fn only_a_configured_auto_chain_naming_the_host_lands_there() {
    use thegn_core::config::{SandboxBackend, SandboxConfig};

    let mut sb = SandboxConfig {
        enabled: true,
        backend: SandboxBackend::Auto,
        ..Default::default()
    };
    // A chain-listed host is a fallback preference, not the shipped default.
    assert!(!auto_chain_names_host(&sb));
    sb.backend_chain = vec!["host".into()];
    assert!(auto_chain_names_host(&sb));
    sb.backend_chain = vec!["none".into()];
    assert!(auto_chain_names_host(&sb));
    // A chain without the host must not inherit the implicit host tail.
    sb.backend_chain = vec!["podman-rootless".into(), "bwrap".into()];
    assert!(!auto_chain_names_host(&sb));
    // An explicit backend is a containment request, whatever the chain says.
    sb.backend_chain = vec!["host".into()];
    sb.backend = SandboxBackend::Bwrap;
    assert!(!auto_chain_names_host(&sb));
    // Disabled is the separate explicit-host policy, not this rule.
    sb.backend = SandboxBackend::Auto;
    sb.enabled = false;
    assert!(!auto_chain_names_host(&sb));
}

#[test]
fn auto_chain_without_host_halts_instead_of_opening_a_host_shell() {
    with_temp_state("auto-no-host", || {
        let mut cfg = cfg_with(&[], &[]);
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
        // `wsl` is a reserved kind: the chain skips it outright on every OS, so
        // no runtime is probed and only the implicit host tail remains.
        cfg.sandbox.backend_chain = vec!["wsl".to_string()];
        let worktree =
            std::env::temp_dir().join(format!("tg-agent-auto-no-host-{}", std::process::id()));
        let err = launch_spec(&cfg, &worktree.to_string_lossy(), None, "shell")
            .expect_err("a chain that never names the host must not open a host shell");
        let halt = err
            .downcast_ref::<crate::agent::SandboxHalt>()
            .expect("a missing backend must use the typed sandbox halt route");
        assert!(
            halt.to_string()
                .contains("will not silently fall back to the host"),
            "actionable halt: {halt}"
        );
    });
}

#[test]
#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "test launcher: re-exec the PATH-mutating test in an isolated process"
)]
fn compose_policy_miss_halts_before_auto_chain_host_entry() {
    const TEST_PATH: &str = "agent::tests::compose_policy_miss_halts_before_auto_chain_host_entry";
    if std::env::var_os("THEGN_COMPOSE_POLICY_CHILD").is_none() {
        let output = std::process::Command::new(
            std::env::current_exe().expect("agent test executable is available"),
        )
        .args(["--exact", TEST_PATH, "--test-threads=1", "--nocapture"])
        .env("THEGN_COMPOSE_POLICY_CHILD", "1")
        .output()
        .expect("re-exec the isolated Compose policy test");
        assert!(
            output.status.success(),
            "isolated Compose policy child failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let fake_root = tempfile::tempdir().unwrap();
    let fake_bin = fake_root.path().join("bin");
    std::fs::create_dir_all(&fake_bin).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    // A fake `docker` whose `version` succeeds: an OCI backend that resolves
    // (smol, used here before, is reserved and never a candidate).
    let fake_docker = fake_bin.join("docker");
    std::fs::write(&fake_docker, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&fake_docker, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Pre-warm the shim. A freshly written executable's first exec can stall
    // for seconds under load (macOS scans new binaries), and the liveness
    // probe that resolves this backend is bounded at ~5s: a cold first exec
    // would time out, the fake runtime would not be seen, and the launch would
    // fall to the host floor. Run it once here with no deadline so the probe
    // under test hits a warm binary.
    assert!(
        std::process::Command::new(&fake_docker)
            .arg("version")
            .status()
            .expect("pre-warm the fake docker shim")
            .success()
    );
    let path = format!("{}:/usr/bin:/bin", fake_bin.display());
    let _state = crate::testenv::IsolatedState::with_env(&[("PATH", &path)]);
    let mut cfg = Config::default();
    cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
    // A config value (the backend chain), not a runtime invocation.
    cfg.sandbox.backend_chain = ["docker", "none"].map(String::from).to_vec();
    cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
    cfg.sandbox.compose = Some(
        thegn_core::sandbox_compose::ComposeSpec {
            files: vec!["compose.yml".into()],
            service: Some("worker".into()),
            run_services: Vec::new(),
        }
        .encode(),
    );
    let loc = GitLoc::from_db("/wt/compose-halt", None);
    let error = prepare_sandbox_env(
        &cfg,
        Path::new("/repo"),
        "/wt/compose-halt",
        &loc,
        None,
        false,
        None,
    )
    .expect_err("refused Compose must not reach the local host entry");
    let halt = error
        .downcast_ref::<crate::agent::SandboxHalt>()
        .unwrap_or_else(|| {
            panic!("compose policy refusal must downcast to SandboxHalt, got: {error:#}")
        });
    assert!(
        halt.reason.contains("Compose cannot enforce"),
        "{}",
        halt.reason
    );
}

/// Put a fake `ssh` first on PATH. It appends its full argument list (one line per call) to the returned log file and answers
/// with the runtime-present sentinel. The tests inspect the log to prove only probes reached it.
#[cfg(unix)]
/// The recorded ssh calls, one per call, with each base64-wrapped remote
/// script (see `thegn_core::remote::ssh_remote_command`) decoded.
fn recorded_ssh_scripts(log: &Path) -> Vec<String> {
    use base64::Engine as _;
    std::fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|line| {
            let Some((_, rest)) = line.split_once("decoded=$(printf %s ") else {
                return line.to_owned();
            };
            let payload = rest.split_once(' ').map_or(rest, |(payload, _)| payload);
            let script = base64::engine::general_purpose::STANDARD
                .decode(payload)
                .expect("decode SSH command");
            String::from_utf8(script).expect("SSH command is UTF-8")
        })
        .collect()
}

#[cfg(unix)]
fn fake_ssh_recorder(scratch: &Path) -> (String, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = scratch.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = scratch.join("ssh-calls.log");
    let ssh = bin.join("ssh");
    std::fs::write(
        &ssh,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nprintf %s __TG_HAVE__\nexit 0\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let git = bin.join("git");
    std::fs::write(&git, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
    (format!("{}:/usr/bin:/bin", bin.display()), log)
}

#[cfg(unix)]
fn remote_compose_cfg(host: &str) -> Config {
    let mut cfg: Config = toml::from_str(&format!(
        r#"
[sandbox]
backend = "podman"

[env.zerospawn]
placement = "ssh"
[env.zerospawn.ssh]
host = "{host}"
transport = "ssh"
"#
    ))
    .unwrap();
    cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
    cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::Off);
    cfg.sandbox.compose = Some(
        thegn_core::sandbox_compose::ComposeSpec {
            files: vec!["compose.yml".into()],
            service: Some("worker".into()),
            run_services: Vec::new(),
        }
        .encode(),
    );
    cfg
}

// Positive control: this locks the real prepare loop's plan/admit/apply order.
#[test]
#[cfg(unix)]
fn remote_compose_refusal_runs_only_runtime_probes_on_the_remote() {
    let scratch = tempfile::tempdir().unwrap();
    let (path, log) = fake_ssh_recorder(scratch.path());
    let _state = crate::testenv::IsolatedState::with_env(&[("PATH", &path)]);
    let cfg = remote_compose_cfg("zerospawn-a.test");
    let loc = GitLoc::from_db("/wt/zerospawn-a", None);
    let error = prepare_sandbox_env(
        &cfg,
        Path::new("/repo"),
        "/wt/zerospawn-a",
        &loc,
        None,
        false,
        Some("zerospawn"),
    )
    .expect_err("a Compose-refused remote plan must not launch");
    assert!(
        format!("{error:#}").contains("Compose cannot enforce"),
        "the refusal must come from the Compose policy gate: {error:#}"
    );
    let scripts = recorded_ssh_scripts(&log);
    let calls = scripts.join("\n");
    assert!(
        !scripts.is_empty(),
        "the runtime probe must have used the fake ssh"
    );
    assert!(
        scripts.iter().all(|script| script.contains("command -v")),
        "only runtime probes may reach the remote, got: {calls}"
    );
    assert!(!calls.contains("thegn-worktrees"));
}

// Positive control: this locks the real prepare loop's plan/admit/apply order.
#[test]
#[cfg(unix)]
fn remote_compose_refusal_never_creates_or_execs_a_container() {
    let scratch = tempfile::tempdir().unwrap();
    let (path, log) = fake_ssh_recorder(scratch.path());
    let _state = crate::testenv::IsolatedState::with_env(&[("PATH", &path)]);
    let mut cfg = remote_compose_cfg("zerospawn-b.test");
    cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
    cfg.sandbox.backend_chain = vec![String::from("podman")];
    let loc = GitLoc::from_db("/wt/zerospawn-b", None);
    let error = prepare_sandbox_env(
        &cfg,
        Path::new("/repo"),
        "/wt/zerospawn-b",
        &loc,
        None,
        false,
        Some("zerospawn"),
    )
    .expect_err("a Compose-refused remote plan must halt");
    let halt = error
        .downcast_ref::<crate::agent::SandboxHalt>()
        .expect("the chain refusal must surface as SandboxHalt");
    assert!(
        halt.reason.contains("Compose cannot enforce"),
        "{}",
        halt.reason
    );
    let scripts = recorded_ssh_scripts(&log);
    let calls = scripts.join("\n");
    assert!(
        !scripts.is_empty(),
        "the runtime probe must have used the fake ssh"
    );
    assert!(
        scripts.iter().all(|script| script.contains("command -v")),
        "only runtime probes may reach the remote, got: {calls}"
    );
    for effect in [
        " run ",
        " create ",
        " exec ",
        "thegn-worktrees",
        "git bundle",
    ] {
        assert!(
            !calls.contains(effect),
            "refused placement must not issue {effect:?}: {calls}"
        );
    }
}

#[test]
#[cfg(unix)]
fn prepare_sandbox_env_reuses_failed_podman_probe_and_keeps_warnings() {
    if thegn_core::sandbox_backend::host_os() != thegn_core::sandbox_backend::HostOs::Linux {
        return;
    }
    let _memo_guard = crate::sandbox_fallback_memo::TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let scratch = tempfile::tempdir().unwrap();
    let bin = scratch.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let counter = scratch.path().join("podman-attempts");
    let podman = bin.join("podman");
    let bwrap = bin.join("bwrap");
    std::fs::write(
        &podman,
        format!(
            "#!/bin/sh\nif [ \"$1\" = version ]; then exit 0; fi\necho attempt >> '{}';\nexit 1\n",
            counter.display()
        ),
    )
    .unwrap();
    std::fs::write(&bwrap, "#!/bin/sh\nexit 0\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&podman, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&bwrap, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let _state = crate::testenv::IsolatedState::with_env(&[("PATH", &path)]);
    crate::sandbox_fallback_memo::reset_for_test();

    let mut cfg = Config::default();
    cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
    cfg.sandbox.backend_chain = vec!["podman-rootless".into(), "bwrap".into()];
    cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::Off);
    let loc = GitLoc::from_db("/wt/memo", None);
    // THE-3109-S3: the failure memo is reused only under a readable recheck
    // epoch, so this resolution needs a DB.
    let db = Db::open().unwrap();
    let first = prepare_sandbox_env_with_selection(
        &cfg,
        Path::new("/repo"),
        "/wt/memo",
        &loc,
        None,
        false,
        &thegn_core::sandbox_pin::EnvSelection::none(),
        Some(&db),
    )
    .expect("bwrap fake succeeds after podman ensure fails");
    assert_eq!(first.backend_label, "bwrap");
    assert_eq!(crate::sandbox_fallback_memo::attempts_for_test(), 1);
    let podman_runs = std::fs::read_to_string(&counter).unwrap().lines().count();
    assert!(podman_runs > 0, "the first resolution must attempt podman");

    let second = prepare_sandbox_env_with_selection(
        &cfg,
        Path::new("/repo"),
        "/wt/memo",
        &loc,
        None,
        false,
        &thegn_core::sandbox_pin::EnvSelection::none(),
        Some(&db),
    )
    .expect("memoized podman failure still falls through to bwrap");
    assert_eq!(second.backend_label, "bwrap");
    assert_eq!(
        second.spec.as_ref().map(|spec| spec.backend),
        first.spec.as_ref().map(|spec| spec.backend)
    );
    assert_eq!(second.shell, first.shell);
    assert_eq!(second.is_remote, first.is_remote);
    assert_eq!(second.cwd_override, first.cwd_override);
    assert_eq!(second.location, first.location);
    assert_eq!(second.degraded_from_provider, first.degraded_from_provider);
    assert_eq!(second.route_ssh_target, first.route_ssh_target);
    assert_eq!(crate::sandbox_fallback_memo::attempts_for_test(), 1);
    assert_eq!(crate::sandbox_fallback_memo::reused_for_test(), 1);
    assert_eq!(
        second.warnings,
        [
            first.warnings,
            vec!["sandbox podman-rootless: reused this session's earlier failed probe".into()]
        ]
        .concat()
    );
    assert_eq!(
        std::fs::read_to_string(counter).unwrap().lines().count(),
        podman_runs,
        "the second resolution must not spawn podman again"
    );
    crate::sandbox_fallback_memo::clear_all();
}

#[cfg(target_os = "linux")]
#[test]
fn prepare_sandbox_env_refuses_unrepresentable_hidden_paths_before_host_fallback() {
    use std::os::unix::ffi::OsStringExt;

    let _memo_guard = crate::sandbox_fallback_memo::TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::sandbox_fallback_memo::reset_for_test();
    let scratch = tempfile::tempdir().unwrap();
    let home = scratch
        .path()
        .join(std::ffi::OsString::from_vec(b"home-\xff".to_vec()));
    std::fs::create_dir_all(home.join(".aws")).unwrap();
    let bin = scratch.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let podman = bin.join("podman");
    std::fs::write(&podman, "#!/bin/sh\nexit 0\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&podman, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = std::ffi::OsString::from(format!("{}:/usr/bin:/bin", bin.display()));
    let _env = thegn_core::testenv::EnvGuard::set_os(&[
        ("HOME", home.as_os_str()),
        ("PATH", path.as_os_str()),
    ]);
    thegn_core::sandbox_backend::clear_probe_cache();

    let mut cfg = Config::default();
    cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
    cfg.sandbox.backend_chain = vec!["podman-rootless".into(), "host".into()];
    cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::Off);
    let worktree = "/wt/non-utf8-home";
    let key = crate::sandbox_fallback_memo::Key::new("dev", "local", worktree);
    let generation =
        crate::config_startup::display().map_or(0, |admitted| admitted.revision().generation);
    crate::sandbox_fallback_memo::remember_failure(
        generation,
        key,
        "podman-rootless",
        "earlier runtime failure",
    );
    let loc = GitLoc::from_db(worktree, None);
    let error = prepare_sandbox_env(&cfg, Path::new("/repo"), worktree, &loc, None, false, None)
        .expect_err("unrepresentable hidden paths must refuse before host fallback");
    let halt = error
        .downcast_ref::<crate::agent::SandboxHalt>()
        .unwrap_or_else(|| panic!("hidden-path policy must surface as a pane halt: {error:#}"));
    assert!(
        halt.reason.contains("hidden-path-unrepresentable"),
        "{}",
        halt.reason
    );
    assert!(halt.reason.contains("\\u{fffd}"), "{}", halt.reason);
    thegn_core::sandbox_backend::clear_probe_cache();
    crate::sandbox_fallback_memo::clear_all();
}

#[test]
fn vpn_attach_failure_is_classified_by_its_typed_error() {
    let error = anyhow::Error::new(super::VpnAttachFailed("fixture failure".into()));
    assert!(error.downcast_ref::<super::VpnAttachFailed>().is_some());
}

#[test]
fn remote_native_resolution_never_uses_the_local_none_host_fallback() {
    with_temp_state("remote-none-resolution", || {
        let cfg: Config = toml::from_str(
            r#"
[sandbox]
backend = "none"
# Compatibility profile: the built-in `sealed` default (THE-419) refuses native
# remote execution, which is what this fixture exercises.
profile = "standard"
network = "nat"

[env.ssh]
placement = "ssh"
[env.ssh.ssh]
host = "unreachable.test"
transport = "ssh"

[env.provider]
placement = "provider"
[env.provider.provider]
provider = "custom"
id = "fixture"
exec_command = ["fixture-exec", "{id}", "--"]
"#,
        )
        .unwrap();
        let loc = GitLoc::from_db("/local/worktree", None);

        // The nested `backend = none` is a valid native remote execution
        // choice. It must return a remote spec before the final no-candidate
        // refusal, without probing a live SSH/provider service.
        let ssh = prepare_sandbox_env(
            &cfg,
            Path::new("/repo"),
            "/local/worktree",
            &loc,
            None,
            false,
            Some("ssh"),
        )
        .expect("native ssh resolution does not need a host fallback");
        assert!(ssh.spec.is_some());
        assert!(ssh.is_remote);
        // `Backend::None` labels itself "host"; `is_remote` (and LaunchSpec.remote)
        // is what distinguishes it from a local host shell for prewarm.
        assert_eq!(ssh.backend_label, "host");

        // The provider fixture is likewise resolved by its injected static
        // placement outcome; no provider API or availability probe is needed.
        let provider = prepare_sandbox_env(
            &cfg,
            Path::new("/repo"),
            "/local/worktree",
            &loc,
            None,
            false,
            Some("provider"),
        )
        .expect("native provider resolution does not need a host fallback");
        assert!(provider.spec.is_some());
        assert!(provider.is_remote);
        assert_eq!(provider.backend_label, "host");

        // A disabled remote environment still has a remote placement and must
        // not turn a missing nested backend into a local host shell: it either
        // halts (a disabled sandbox resolves no remote spec, so the non-local
        // no-candidate halt fires).
        let mut disabled = cfg.clone();
        disabled.sandbox.enabled = false;
        let err = prepare_sandbox_env(
            &disabled,
            Path::new("/repo"),
            "/local/worktree",
            &loc,
            None,
            false,
            Some("ssh"),
        )
        .expect_err("a disabled remote env refuses rather than opening a local shell");
        assert!(
            err.downcast_ref::<crate::agent::SandboxHalt>().is_some(),
            "{err:#}"
        );
    });
}

#[test]
fn provider_sync_upload_is_not_attempted_for_a_refused_launch() {
    with_temp_state("provider-sync-refused", || {
        let cfg: Config = toml::from_str(
            r#"
[sandbox]
backend = "none"
enabled = false

[env.provider]
placement = "provider"
data = "sync"
[env.provider.provider]
provider = "custom"
id = "fixture"
exec_command = ["fixture-exec", "{id}", "--"]
"#,
        )
        .unwrap();
        let worktree = "/wt/provider-sync-refused";
        let loc = GitLoc::from_db(worktree, None);
        let result = prepare_sandbox_env(
            &cfg,
            Path::new("/repo"),
            worktree,
            &loc,
            None,
            false,
            Some("provider"),
        );

        assert!(result.is_err(), "disabled provider sandbox refuses");
        assert!(
            !super::provider_sync_attempts_for_test()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&worktree.to_string()),
            "refused provider launch must not attempt the worktree upload"
        );
    });
}

#[test]
fn provider_isolation_floor_refusal_precedes_sync_upload_on_real_launch_route() {
    with_temp_state("provider-sync-floor-refused", || {
        let cfg: Config = toml::from_str(
            r#"
[sandbox]
backend = "none"
profile = "standard"
isolation_floor = "shared-kernel"
on_floor_miss = "fail"

[env.provider]
placement = "provider"
data = "sync"
[env.provider.provider]
provider = "custom"
id = "fixture"
exec_command = ["fixture-exec", "{id}", "--"]
"#,
        )
        .unwrap();
        let worktree = "/wt/provider-sync-floor-refused";
        let loc = GitLoc::from_db(worktree, None);

        let result = prepare_sandbox_env(
            &cfg,
            Path::new("/repo"),
            worktree,
            &loc,
            None,
            false,
            Some("provider"),
        );

        assert!(
            matches!(
                &result,
                Err(error)
                    if error
                        .downcast_ref::<thegn_core::sandbox_floor::ProviderRefusal>()
                        .is_some_and(|refusal| {
                            refusal.request
                                == thegn_core::sandbox_floor::ExplicitIsolation::FailClosedFloor(
                                    thegn_core::config::IsolationFloor::SharedKernel,
                                )
                        })
            ),
            "provider placement must be refused for the explicit fail-closed floor: {result:?}"
        );
        assert!(
            !super::provider_sync_attempts_for_test()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&worktree.to_string()),
            "a real launch-route floor refusal must happen before provider sync"
        );
    });
}

#[test]
fn provider_sync_upload_is_attempted_once_for_an_admitted_launch() {
    with_temp_state("provider-sync-admitted", || {
        let cfg: Config = toml::from_str(
            r#"
[sandbox]
backend = "none"
# Compatibility profile: the built-in `sealed` default (THE-419) refuses provider placements.
profile = "standard"
network = "nat"

[env.provider]
placement = "provider"
data = "sync"
[env.provider.provider]
provider = "custom"
id = "fixture"
exec_command = ["fixture-exec", "{id}", "--"]
"#,
        )
        .unwrap();
        let worktree = "/wt/provider-sync-admitted";
        let loc = GitLoc::from_db(worktree, None);
        let result = prepare_sandbox_env(
            &cfg,
            Path::new("/repo"),
            worktree,
            &loc,
            None,
            false,
            Some("provider"),
        );

        assert!(result.is_ok(), "native provider launch should be admitted");
        let attempts = super::provider_sync_attempts_for_test()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            attempts
                .iter()
                .filter(|attempt| attempt.as_str() == worktree)
                .count(),
            1,
            "admitted provider launch should attempt exactly one upload"
        );
    });
}

#[test]
fn automatic_prewarm_rejects_host_specs_but_keeps_contained_specs() {
    let mut host = Ok(vec![(
        7,
        LaunchSpec {
            argv: vec!["fake-shell".into()],
            cwd: None,
            env: Vec::new(),
            secret_env_file: None,
            backend: "host".into(),
            warnings: Vec::new(),
            degraded: false,
            remote: false,
            provider_sandbox: false,
        },
    )]);
    reject_host_prewarm(&mut host);
    assert!(matches!(
        host,
        Err(crate::handlers::provision::SpecError::PrewarmSkipped)
    ));

    let mut contained = Ok(vec![(
        7,
        LaunchSpec {
            argv: vec!["fake-bwrap".into()],
            cwd: None,
            env: Vec::new(),
            secret_env_file: None,
            backend: "bwrap".into(),
            warnings: Vec::new(),
            degraded: false,
            remote: false,
            provider_sandbox: false,
        },
    )]);
    reject_host_prewarm(&mut contained);
    assert!(contained.is_ok(), "contained prewarm remains eligible");
}

#[test]
fn automatic_prewarm_rejects_host_reintroduced_by_remembered_agent_relaunch() {
    with_temp_state("prewarm-relaunch-host", || {
        let mut cfg = cfg_with(&[("remembered", "remembered-agent")], &[]);
        // Host-semantics fixture: a `sealed` profile refuses a host landing.
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
        cfg.sandbox.backend_chain = vec!["host".to_string()];
        // host-semantics fixture: the THE-419 default floor would refuse this chain-host landing
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::Off);
        cfg.sandbox.on_missing = thegn_core::config::OnMissing::Warn;
        let worktree =
            std::env::temp_dir().join(format!("tg-prewarm-relaunch-host-{}", std::process::id()));
        let wt = worktree.to_string_lossy().into_owned();
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree("app/wt", "/x/app", &wt, "tg/wt", None, None)
            .unwrap();
        db.set_worktree_agent(&wt, "remembered").unwrap();
        drop(db);

        // Model the first guard's contained resolution, then the remembered
        // agent fold that can replace its first leaf with a host spec. The
        // second guard must inspect the post-relaunch batch, not only the
        // result that existed before resurrection.
        let (specs, _) = crate::handlers::prewarm::resolve_automatic_with(
            Some(7),
            || {
                Ok(vec![(
                    7,
                    LaunchSpec {
                        argv: vec!["fake-contained-shell".into()],
                        cwd: None,
                        env: Vec::new(),
                        secret_env_file: None,
                        backend: "bwrap".into(),
                        warnings: Vec::new(),
                        degraded: false,
                        remote: false,
                        provider_sandbox: false,
                    },
                )])
            },
            Vec::<crate::handlers::worktree_attach::AttachTarget>::new,
            |specs, first_leaf, attach_is_empty| {
                crate::handlers::worktree_launch::apply_relaunch(
                    specs,
                    &cfg,
                    &wt,
                    first_leaf,
                    attach_is_empty,
                    false,
                );
                assert!(
                    specs.as_ref().expect("resolved launch specs")[0]
                        .1
                        .argv
                        .join(" ")
                        .contains("remembered-agent"),
                    "the real prewarm batch includes the remembered-agent substitution"
                );
                assert_eq!(
                    specs.as_ref().expect("resolved launch specs")[0].1.backend,
                    "host"
                );
            },
        );

        assert!(matches!(
            specs,
            Err(crate::handlers::provision::SpecError::PrewarmSkipped)
        ));
    });
}

/// Positive control: a focused user launch may still choose the host backend;
/// only the automatic prewarm route applies the host rejection policy.
#[test]
fn focused_host_launch_remains_an_explicit_positive_control() {
    with_temp_state("focused-host-positive", || {
        let mut cfg = cfg_with(&[], &[]);
        cfg.sandbox.enabled = false;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::None;
        let worktree =
            std::env::temp_dir().join(format!("tg-focused-host-positive-{}", std::process::id()));
        let spec = crate::direnv_warm::launch_spec_synced_with(
            &cfg,
            &worktree.to_string_lossy(),
            None,
            "shell",
            LaunchExtras::default(),
        )
        .expect("an explicit focused host launch remains available");
        assert_eq!(spec.backend, "host");
    });
}

#[cfg(unix)]
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture: a blocking wait on a fake binary is the positive control"
)]
fn automatic_prewarm_drains_host_result_without_spawning_or_evaluating() {
    use std::os::unix::fs::PermissionsExt;

    with_temp_state("prewarm-executable-drain", || {
        let root = std::env::temp_dir().join(format!(
            "tg-prewarm-executable-drain-{}",
            std::process::id()
        ));
        let worktree = root.join("repo");
        let fake_bin = root.join("bin");
        let shell_ran = root.join("shell-ran");
        let direnv_ran = root.join("direnv-ran");
        let nix_ran = root.join("nix-ran");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(&fake_bin).unwrap();
        std::fs::write(
            worktree.join(".envrc"),
            format!("printf hostile > {}\n", root.join("envrc-ran").display()),
        )
        .unwrap();
        std::fs::write(worktree.join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
        std::fs::write(worktree.join("flake.lock"), "locked\n").unwrap();

        let script = |path: &std::path::Path, marker: &std::path::Path| {
            std::fs::write(
                path,
                format!("#!/bin/sh\nprintf called > {}\n", marker.display()),
            )
            .unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let fake_shell = fake_bin.join("shell");
        script(&fake_shell, &shell_ran);
        script(&fake_bin.join("direnv"), &direnv_ran);
        script(&fake_bin.join("nix"), &nix_ran);
        // Positive controls prove the same executable sentinels can fire.
        for (program, marker) in [
            (&fake_shell, &shell_ran),
            (&fake_bin.join("direnv"), &direnv_ran),
            (&fake_bin.join("nix"), &nix_ran),
        ] {
            assert!(
                std::process::Command::new(program)
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(marker.exists());
            std::fs::remove_file(marker).unwrap();
        }

        let old_shell = std::env::var_os("SHELL");
        let old_path = std::env::var_os("PATH");
        let mut path = fake_bin.as_os_str().to_os_string();
        path.push(":/usr/bin:/bin");
        // SAFETY: with_temp_state holds ENV_LOCK for this whole test.
        unsafe {
            std::env::set_var("SHELL", &fake_shell);
            std::env::set_var("PATH", &path);
        }

        let mut cfg = cfg_with(&[("remembered", "placeholder")], &[]);
        cfg.agents[0].command = fake_bin.join("remembered-agent").display().to_string();
        cfg.sandbox.enabled = false;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::None;
        cfg.sandbox.warm_direnv = thegn_core::config::WarmDirenv::Auto;
        cfg.sandbox.inject_devshell = true;
        let wt = worktree.to_string_lossy().into_owned();
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree("app/wt", "/x/app", &wt, "tg/wt", None, None)
            .unwrap();
        db.set_worktree_agent(&wt, "remembered").unwrap();
        drop(db);

        // Resolve through the same automatic-prewarm helper used by the real
        // worker. The fake evaluator executables and hostile files provide the
        // external evidence; this test does not manufacture a skip with a
        // separate reject call.
        let (specs, _) = crate::handlers::prewarm::resolve_automatic_with(
            Some(7),
            || {
                crate::direnv_warm::launch_spec_synced_with(
                    &cfg,
                    &wt,
                    None,
                    "shell",
                    LaunchExtras {
                        suppress_agent_record: true,
                        ..Default::default()
                    },
                )
                .map(|spec| {
                    assert_eq!(spec.backend, "host", "fixture starts with a host result");
                    vec![(7, spec)]
                })
                .map_err(crate::handlers::provision::spec_err)
            },
            Vec::<crate::handlers::worktree_attach::AttachTarget>::new,
            |specs, first_leaf, attach_is_empty| {
                crate::handlers::worktree_launch::apply_relaunch(
                    specs,
                    &cfg,
                    &wt,
                    first_leaf,
                    attach_is_empty,
                    false,
                );
            },
        );
        assert!(matches!(
            specs,
            Err(crate::handlers::provision::SpecError::PrewarmSkipped)
        ));

        let mut session = crate::session::Session {
            id: "s1".into(),
            worktrees: vec![crate::session::WorktreeGroup::new(
                "app/wt",
                crate::session::GroupKind::Branch,
                wt.clone(),
            )],
            active: 0,
        };
        session.worktrees[0].tabs[0].center = crate::center::CenterTree::Leaf(7);
        session.worktrees[0].tabs[0].focused_pane = 7;
        let (pane_tx, _pane_rx) = tokio::sync::mpsc::channel::<crate::pane::PaneEvent>(1024);
        let mut panes = crate::panes::Panes::new(pane_tx);
        let mut model = crate::chrome::FrameModel::default();
        let mut active_menu: Option<crate::menu::MenuOverlay> = None;
        let mut loading_state = crate::loading::track::LoadingTracker::default();
        let loading_retired = std::collections::HashSet::new();
        let mut loading_remote = std::collections::HashMap::new();
        let mut materialize_inflight = std::collections::HashSet::new();
        let mut prewarm_inflight = std::collections::HashSet::from([("app/wt".into(), 0)]);
        let mut materialize_failed = std::collections::HashSet::new();
        let mut prewarm_failed = std::collections::HashSet::new();
        let mut halt_dismissed = std::collections::HashSet::new();
        let mut last_pool_reconcile = None;
        let mut center_dormant = false;
        let mut need_relayout = false;
        let mut dirty = false;
        let mut loop_perf = crate::perf::LoopPerf::new();
        let (spec_tx, mut spec_rx) = tokio::sync::mpsc::unbounded_channel();
        spec_tx
            .send(crate::handlers::provision::SpecBatch {
                request_id: crate::perf_timing::PaneRequestId::next(),
                request_ids: Vec::new(),
                group: "app/wt".into(),
                worktree: wt,
                tab: 0,
                target_leaves: vec![7],
                origin: crate::loading::SpecOrigin::Prewarm,
                specs,
                relaunch: crate::handlers::worktree_launch::RelaunchOutcome::NotAttempted,
                attach: Vec::new(),
                remote: false,
                provider_routes: Default::default(),
            })
            .unwrap();

        crate::handlers::provision::drain_specs(
            &mut spec_rx,
            &mut crate::handlers::provision::SpecDrainCtx {
                session: &mut session,
                workspace_pool: &crate::workspace_pool::WorkspacePool::default(),
                panes: &mut panes,
                model: &mut model,
                active_menu: &mut active_menu,
                current_config: &cfg,
                center: crate::layout::compute(160, 40, true, true).center,
                loading_state: &mut loading_state,
                loading_retired: &loading_retired,
                loading_remote: &mut loading_remote,
                materialize_inflight: &mut materialize_inflight,
                prewarm_inflight: &mut prewarm_inflight,
                materialize_failed: &mut materialize_failed,
                prewarm_failed: &mut prewarm_failed,
                halt_dismissed: &mut halt_dismissed,
                last_pool_reconcile: &mut last_pool_reconcile,
                center_dormant: &mut center_dormant,
                need_relayout: &mut need_relayout,
                dirty: &mut dirty,
                loop_perf: &mut loop_perf,
            },
        );

        assert!(
            panes.table.is_empty(),
            "prewarm skip must not spawn a host pane"
        );
        assert!(
            prewarm_inflight.is_empty(),
            "the skipped request is settled"
        );
        assert!(prewarm_failed.is_empty(), "a benign skip is not a failure");
        assert!(!dirty, "no pane was spawned or attached");
        assert!(!root.join("envrc-ran").exists());
        assert!(!shell_ran.exists());
        assert!(!direnv_ran.exists());
        assert!(!nix_ran.exists());

        match old_shell {
            Some(value) => unsafe { std::env::set_var("SHELL", value) },
            None => unsafe { std::env::remove_var("SHELL") },
        }
        match old_path {
            Some(value) => unsafe { std::env::set_var("PATH", value) },
            None => unsafe { std::env::remove_var("PATH") },
        }
        std::fs::remove_dir_all(&root).unwrap();
    });
}

#[cfg(unix)]
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture: a blocking wait on a fake binary is the positive control"
)]
fn removed_direnv_warm_is_inert_across_launch_seams_and_cache_leaf_shapes() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt, symlink};
    use std::time::SystemTime;

    with_temp_state("direnv-zero-exec", || {
        let root = std::env::temp_dir().join(format!("tg-direnv-zero-exec-{}", std::process::id()));
        let worktree = root.join("repo");
        let fake_bin = root.join("bin");
        let direnv_calls = root.join("direnv-calls");
        let nix_calls = root.join("nix-calls");
        std::fs::create_dir_all(worktree.join(".direnv")).unwrap();
        std::fs::create_dir_all(&fake_bin).unwrap();
        std::fs::write(
            worktree.join(".envrc"),
            format!("printf hostile > {}\n", root.join("envrc-ran").display()),
        )
        .unwrap();
        std::fs::write(worktree.join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
        std::fs::write(worktree.join("flake.lock"), "locked\n").unwrap();
        for (name, marker) in [("direnv", &direnv_calls), ("nix", &nix_calls)] {
            std::fs::write(
                fake_bin.join(name),
                format!("#!/bin/sh\nprintf called > {}\n", marker.display()),
            )
            .unwrap();
            std::fs::set_permissions(fake_bin.join(name), std::fs::Permissions::from_mode(0o755))
                .unwrap();
            // Positive control: an attempted evaluator call must leave evidence.
            assert!(
                std::process::Command::new(fake_bin.join(name))
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(marker.exists());
            std::fs::remove_file(marker).unwrap();
        }

        let external = root.join("external.rc");
        let hard_target = root.join("hard-target.rc");
        let symlink_leaf = worktree.join(".direnv/symlink.rc");
        let hardlink_leaf = worktree.join(".direnv/hardlink.rc");
        let fifo_leaf = worktree.join(".direnv/fifo.rc");
        let directory_leaf = worktree.join(".direnv/directory.rc");
        std::fs::write(&external, b"external-bytes\n").unwrap();
        std::fs::write(&hard_target, b"hard-bytes\n").unwrap();
        symlink(&external, &symlink_leaf).unwrap();
        std::fs::hard_link(&hard_target, &hardlink_leaf).unwrap();
        let fifo_name = std::ffi::CString::new(fifo_leaf.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_name.as_ptr(), 0o600) }, 0);
        std::fs::create_dir(&directory_leaf).unwrap();
        // Force stale cache targets so the removed blessing path would touch
        // them if accidentally restored. Fresh fixture mtimes would hide it.
        for target in [&external, &hard_target] {
            std::fs::File::options()
                .write(true)
                .open(target)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(60))
                .unwrap();
        }
        let external_bytes = std::fs::read(&external).unwrap();
        let hard_bytes = std::fs::read(&hard_target).unwrap();
        let external_mtime: SystemTime = std::fs::metadata(&external).unwrap().modified().unwrap();
        let hard_mtime: SystemTime = std::fs::metadata(&hard_target).unwrap().modified().unwrap();

        let old_path = std::env::var_os("PATH");
        let mut path = fake_bin.as_os_str().to_os_string();
        path.push(":/usr/bin:/bin");
        // SAFETY: with_temp_state holds ENV_LOCK for this whole test.
        unsafe { std::env::set_var("PATH", &path) };
        let mut cfg = Config::default();
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::None;
        cfg.sandbox.inject_devshell = false;
        // Host-semantics fixture: a `sealed` profile refuses a host landing.
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        let wt = worktree.to_string_lossy().into_owned();
        for mode in [
            thegn_core::config::WarmDirenv::Auto,
            thegn_core::config::WarmDirenv::AllowedOnly,
            thegn_core::config::WarmDirenv::Off,
        ] {
            cfg.sandbox.warm_direnv = mode;
            assert_eq!(thegn_core::direnv::warm_now_plan(mode), None);
            crate::agent::launch_spec_full(
                &cfg,
                &wt,
                None,
                "shell",
                false,
                LaunchExtras::default(),
            )
            .unwrap();
            crate::agent::launch_spec_center_with(
                &cfg,
                &wt,
                None,
                "shell",
                LaunchExtras::default(),
            )
            .unwrap();
            crate::direnv_warm::launch_spec_synced_with(
                &cfg,
                &wt,
                None,
                "shell",
                LaunchExtras::default(),
            )
            .unwrap();
            crate::agent::prewarm_spec(&cfg, &wt).unwrap();
        }
        match old_path {
            Some(path) => unsafe { std::env::set_var("PATH", path) },
            None => unsafe { std::env::remove_var("PATH") },
        }

        assert!(!root.join("envrc-ran").exists());
        assert!(!direnv_calls.exists());
        assert!(!nix_calls.exists());
        assert_eq!(std::fs::read(&external).unwrap(), external_bytes);
        assert_eq!(std::fs::read(&hard_target).unwrap(), hard_bytes);
        assert_eq!(std::fs::read_link(&symlink_leaf).unwrap(), external);
        assert_eq!(std::fs::read(&hardlink_leaf).unwrap(), hard_bytes);
        assert!(
            std::fs::symlink_metadata(&fifo_leaf)
                .unwrap()
                .file_type()
                .is_fifo()
        );
        assert!(directory_leaf.is_dir());
        assert_eq!(
            std::fs::metadata(&external).unwrap().modified().unwrap(),
            external_mtime
        );
        assert_eq!(
            std::fs::metadata(&hard_target).unwrap().modified().unwrap(),
            hard_mtime
        );
        std::fs::remove_dir_all(&root).unwrap();
    });
}

#[test]
fn resolve_personal_dotfiles_drops_nonportable_under_portable() {
    use thegn_core::config::{HomeConfig, ShellStrategy};
    let home_dir = std::env::temp_dir().join(format!("tg-home-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home_dir); // best-effort: test cleanup: scratch removal must never fail the test
    std::fs::create_dir_all(&home_dir).unwrap();
    // A portable file and a home-manager-style rc with absolute store paths.
    std::fs::write(home_dir.join(".gitconfig"), "[user]\n  name = x\n").unwrap();
    std::fs::write(
        home_dir.join(".zshrc"),
        "source /nix/store/abc-zsh-plugin/x.zsh\neval \"$(starship init zsh)\"\n",
    )
    .unwrap();

    let portable = HomeConfig {
        dotfiles: vec![".gitconfig".into(), ".zshrc".into()],
        strategy: ShellStrategy::Portable,
        portable_dotfiles_only: true,
        ..HomeConfig::default()
    };
    let (files, roots) = resolve_personal_dotfiles(&home_dir, &portable, "sprite");
    assert_eq!(
        files,
        vec![".gitconfig".to_string()],
        "non-portable .zshrc dropped"
    );
    assert!(
        roots.is_empty(),
        "portable strategy collects no closure roots"
    );

    // host-parity keeps everything and collects the store roots.
    let parity = HomeConfig {
        strategy: ShellStrategy::HostParity,
        ..portable.clone()
    };
    let (files, roots) = resolve_personal_dotfiles(&home_dir, &parity, "bigbox");
    assert!(
        files.contains(&".zshrc".to_string()),
        "host-parity keeps the rc"
    );
    assert!(
        roots.iter().any(|r| r.contains("zsh-plugin")),
        "roots collected: {roots:?}"
    );

    // clean uploads nothing.
    let clean = HomeConfig {
        strategy: ShellStrategy::Clean,
        ..portable.clone()
    };
    let (files, _) = resolve_personal_dotfiles(&home_dir, &clean, "sprite");
    assert!(files.is_empty(), "clean uploads no dotfiles");

    let _ = std::fs::remove_dir_all(&home_dir); // best-effort: test cleanup: scratch removal must never fail the test
}

#[test]
fn sprite_ssh_argv_wraps_proxycommand_and_remote_shell() {
    let argv = sprite_ssh_argv(
        "/usr/bin/thegn",
        "/home/me/wt",
        std::path::Path::new("/state/sprite_ed25519"),
        "sprite",
        "/workspace",
    );
    let joined = argv.join(" ");
    assert_eq!(argv[0], "ssh");
    assert!(
        joined.contains("ProxyCommand=/usr/bin/thegn sprite-proxy /home/me/wt"),
        "{joined}"
    );
    assert!(joined.contains("IdentityFile=\"/state/sprite_ed25519\""));
    assert!(joined.contains("-F /dev/null"), "{joined}");
    assert!(joined.contains("BatchMode=yes"), "{joined}");
    assert!(joined.contains("IdentitiesOnly=yes"), "{joined}");
    assert!(joined.contains("ControlMaster=no"), "{joined}");
    assert!(joined.contains("ControlPath=none"), "{joined}");
    assert!(joined.contains(&format!("-p {SPRITE_SSHD_PORT}")));
    assert!(argv.iter().any(|a| a == "sprite@sprite"));
    // The remote command cd's into the workdir then execs the user's login
    // shell via the probe chain (zsh first), so the host-parity rc loads.
    let remote = argv.last().unwrap();
    assert!(remote.contains("cd /workspace"), "{remote}");
    assert!(
        remote.contains("command -v zsh") && remote.contains("exec \"$tgsh\" -l"),
        "remote should run the zsh-first login chain: {remote}"
    );
}

#[test]
fn sprite_sshd_setup_script_authorizes_key_and_writes_config() {
    let s = sprite_sshd_setup_script("ssh-ed25519 AAAATESTKEY thegn-sprite").unwrap();
    assert!(s.contains("authorized_keys"));
    assert!(s.contains("ssh-ed25519 AAAATESTKEY")); // the pubkey is embedded (quoted)
    assert!(s.contains(&format!("Port {SPRITE_SSHD_PORT}")));
    assert!(s.contains("sprite_host_ed25519") && s.contains("sprite_sshd_config"));
    assert!(s.contains("mkdir -p \"$HOME/.ssh\""));
    assert!(s.contains("chmod 700 \"$HOME/.ssh\""));
    assert!(s.contains("TG-AUTHKEYS-ERROR"));
    assert!(!s.contains("grep -qF"));
    assert!(
        !s.ends_with("true"),
        "a final true must not mask setup failure"
    );
}

#[test]
fn sprite_sshd_setup_script_refuses_an_unparsable_key() {
    assert!(sprite_sshd_setup_script("not-a-key").is_err());
}

#[test]
fn nix_copy_argv_builds_push_command() {
    let argv = nix_copy_argv(
        "s3://my-cache",
        &["/nix/store/a-foo".into(), "/nix/store/b-bar".into()],
    );
    assert_eq!(
        argv,
        vec![
            "copy".to_string(),
            "--to".to_string(),
            "s3://my-cache".to_string(),
            "/nix/store/a-foo".to_string(),
            "/nix/store/b-bar".to_string(),
        ]
    );
}

#[test]
fn nix_copy_p2p_argv_keeps_signature_checks() {
    let argv = nix_copy_p2p_argv("sprite", &["/nix/store/a-zsh".into()]);
    assert_eq!(&argv[0], "copy");
    assert_eq!(&argv[1], "--to");
    assert_eq!(&argv[2], "ssh-ng://sprite@sprite");
    assert!(!argv.contains(&"--no-check-sigs".to_string()));
    assert!(argv.contains(&"--substitute-on-destination".to_string()));
    assert!(argv.contains(&"/nix/store/a-zsh".to_string()));
}

#[test]
fn store_root_of_truncates_to_top_level_store_path() {
    assert_eq!(
        store_root_of("/nix/store/abc-zsh-5.9.1/bin/zsh"),
        Some("/nix/store/abc-zsh-5.9.1".to_string())
    );
    assert_eq!(
        store_root_of("/nix/store/abc-zsh-5.9.1"),
        Some("/nix/store/abc-zsh-5.9.1".to_string())
    );
    assert_eq!(store_root_of("/etc/profiles/per-user/me/bin/zsh"), None);
    assert_eq!(store_root_of("/nix/store/"), None);
}

#[test]
fn native_exec_health_reports_and_recovers() {
    // Unique provider name so the process-global registry doesn't collide
    // with other tests.
    let p = "sprites-health-test-xyz";
    assert!(native_exec_healthy(p), "unseen provider starts healthy");
    native_exec_report(p, false);
    assert!(!native_exec_healthy(p), "a failure marks it unhealthy");
    native_exec_report(p, true);
    assert!(native_exec_healthy(p), "a success clears it");
}

#[test]
fn env_halt_reason_names_the_providers_own_token_var() {
    // Bug #1: a machine0 env with no explicit api_key_env must report ITS OWN
    // default token var (MACHINE0_API_KEY), not the old hardcoded SPRITES_TOKEN
    // that produced a nonsensical "sprites key" halt modal for machine0 envs.
    with_temp_state("halt-token-var", || {
        let cfg: Config = toml::from_str(
            "[sandbox]\nprofile = \"standard\"\nnetwork = \"nat\"\n[env.m0]\nplacement = \"provider\"\n[env.m0.provider]\nprovider = \"machine0\"\n",
        )
        .unwrap();
        let wt = std::env::temp_dir()
            .join(format!("tg-halt-m0-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree("app/m0", "/x/app", &wt, "tg/m0", None, None)
            .unwrap();
        db.set_worktree_env(&wt, "m0").unwrap();
        // Both candidate vars unset so the check fails on the RIGHT one.
        // SAFETY: guarded by ENV_LOCK inside with_temp_state.
        unsafe {
            std::env::remove_var("MACHINE0_API_KEY");
            std::env::remove_var("SPRITES_TOKEN");
        }
        let halt = env_halt_reason(&cfg, &wt).expect("a tokenless provider env halts");
        assert!(
            halt.reason.contains("MACHINE0_API_KEY"),
            "reason names the machine0 var: {}",
            halt.reason
        );
        assert!(
            !halt.reason.contains("SPRITES_TOKEN"),
            "no nonsensical sprites var: {}",
            halt.reason
        );
    });
}

#[test]
fn sandbox_profile_env_halt_marks_a_sealed_provider_refusal_as_sealed_home() {
    with_temp_state("halt-sealed-provider", || {
        let cfg: Config = toml::from_str(
            "[env.sealed_provider]\nplacement = \"provider\"\n[env.sealed_provider.provider]\nprovider = \"machine0\"\n",
        )
        .unwrap();
        let worktree = std::env::temp_dir()
            .join(format!("tg-halt-sealed-provider-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree(
            "app/sealed-provider",
            "/x/app",
            &worktree,
            "tg/sealed-provider",
            None,
            None,
        )
        .unwrap();
        db.set_worktree_env(&worktree, "sealed_provider").unwrap();
        db.set_worktree_sandbox_profile(
            &worktree,
            Some(thegn_core::config::SandboxProfile::Sealed),
        )
        .unwrap();

        let halt = env_halt_reason(&cfg, &worktree).expect("a sealed provider is refused");
        assert!(halt.sealed_home);
        assert!(
            halt.reason
                .contains("profile `sealed` is a local-sandbox feature")
        );
        assert_eq!(
            halt.reason
                .matches("thegn sandbox profile set standard --worktree")
                .count(),
            1
        );
    });
}

#[test]
fn env_halt_reason_halts_a_failed_provider_env_under_failover_auto() {
    // THE-3352: production config admission refuses invalid enum strings, while
    // tolerant loads retain the fail-closed fallback. A resolved provider with
    // a recent connect failure must halt through the shell launch path under auto.
    {
        let _state = crate::testenv::IsolatedState::with_env_unset(&[], &["TG_TEST_M0A_TOKEN"]);
        let cfg: Config = toml::from_str(
            "[sandbox]\nprofile = \"standard\"\nnetwork = \"nat\"\n[env.m0a]\nplacement = \"provider\"\nfailover = \"auto\"\n[env.m0a.provider]\nprovider = \"machine0\"\napi_key_env = \"TG_TEST_M0A_TOKEN\"\n",
        )
        .unwrap();
        let wt = std::env::temp_dir()
            .join(format!("tg-halt-m0a-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree("app/m0a", "/x/app", &wt, "tg/m0a", None, None)
            .unwrap();
        db.set_worktree_env(&wt, "m0a").unwrap();
        let halt =
            env_halt_reason(&cfg, &wt).expect("a failed provider env halts under failover = auto");
        assert_eq!(halt.env_name, "m0a");
        assert!(!halt.ask, "auto offers no run-on-host choice: {halt:?}");
        assert!(
            halt.reason.contains("TG_TEST_M0A_TOKEN"),
            "reason names the missing token: {}",
            halt.reason
        );
    }

    {
        let _state = crate::testenv::IsolatedState::with_env(&[("TG_TEST_M0A_TOKEN", "present")]);
        struct RestoreProviderHealth {
            provider: &'static str,
            was_healthy: bool,
        }
        impl Drop for RestoreProviderHealth {
            fn drop(&mut self) {
                native_exec_report(self.provider, self.was_healthy);
            }
        }
        let health = RestoreProviderHealth {
            provider: "machine0",
            was_healthy: native_exec_healthy("machine0"),
        };
        let cfg: Config = toml::from_str(
            "[sandbox]\nprofile = \"standard\"\nnetwork = \"nat\"\n[env.m0a]\nplacement = \"provider\"\nfailover = \"auto\"\n[env.m0a.provider]\nprovider = \"machine0\"\napi_key_env = \"TG_TEST_M0A_TOKEN\"\n",
        )
        .unwrap();
        let worktree = tempfile::tempdir().unwrap();
        let wt = worktree.path().to_string_lossy().into_owned();
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree("app/m0a", "/x/app", &wt, "tg/m0a", None, None)
            .unwrap();
        db.set_worktree_env(&wt, "m0a").unwrap();
        native_exec_report("machine0", false);
        let (pane_tx, _pane_rx) = tokio::sync::mpsc::channel::<crate::pane::PaneEvent>(8);
        let mut panes = crate::panes::Panes::new(pane_tx);
        let error = crate::run::spawn_worktree_shell_pane(
            &mut panes,
            &cfg,
            Some(worktree.path()),
            crate::compositor::Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
        )
        .expect_err("resolved provider connection failure halts shell launch under auto");
        let halt = error
            .downcast_ref::<SandboxHalt>()
            .expect("launch returns the typed sandbox halt");
        assert!(!halt.ask, "auto has no host choice: {halt:?}");
        assert!(
            halt.reason.contains("recent connection failure"),
            "the halt reports the provider connection failure: {}",
            halt.reason
        );
        drop(health);
    }
}

#[test]
fn env_halt_reason_resolves_a_file_secret_ref() {
    // A `file:` (or keyring:) SecretRef must resolve like the provider does — NOT
    // be treated as a literal env-var name. Regression: a machine0 env whose token
    // lives at `file:~/.secrets/machine0/personal-key` falsely halted with
    // "$file:… is not set" because the check used std::env::var, not secret::resolve.
    with_temp_state("halt-file-secret", || {
        let tok = std::env::temp_dir().join(format!("tg-m0-token-{}", std::process::id()));
        std::fs::write(&tok, "secret-token-value\n").unwrap();
        thegn_core::fsperm::restrict_to_owner(&tok).unwrap();
        let cfg: Config = toml::from_str(&format!(
            "[sandbox]\nprofile = \"standard\"\nnetwork = \"nat\"\n[env.m0f]\nplacement = \"provider\"\n[env.m0f.provider]\nprovider = \"machine0\"\napi_key_env = \"file:{}\"\n",
            tok.display()
        ))
        .unwrap();
        let wt = std::env::temp_dir()
            .join(format!("tg-halt-m0f-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree("app/m0f", "/x/app", &wt, "tg/m0f", None, None)
            .unwrap();
        db.set_worktree_env(&wt, "m0f").unwrap();
        // Provider healthy so only the token gate is under test.
        native_exec_report("machine0", true);
        assert!(
            env_halt_reason(&cfg, &wt).is_none(),
            "a resolvable file: token must not halt"
        );
        let _ = std::fs::remove_file(&tok); // best-effort: test cleanup: scratch removal must never fail the test
    });
}

#[test]
fn env_halt_reason_halts_ssh_provider_on_connect_failure() {
    // Bug #2: an ssh-reached provider (machine0) with its token SET but a recent
    // connection failure in the health registry raises the halt; recovery drops it.
    with_temp_state("halt-connect", || {
        let cfg: Config = toml::from_str(
            "[sandbox]\nprofile = \"standard\"\nnetwork = \"nat\"\n[env.m0c]\nplacement = \"provider\"\n[env.m0c.provider]\nprovider = \"machine0\"\napi_key_env = \"TG_TEST_M0_TOKEN\"\n",
        )
        .unwrap();
        let wt = std::env::temp_dir()
            .join(format!("tg-halt-m0c-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree("app/m0c", "/x/app", &wt, "tg/m0c", None, None)
            .unwrap();
        db.set_worktree_env(&wt, "m0c").unwrap();
        // SAFETY: guarded by ENV_LOCK inside with_temp_state.
        unsafe { std::env::set_var("TG_TEST_M0_TOKEN", "present") };

        // Token present + provider healthy ⇒ no halt.
        native_exec_report("machine0", true);
        assert!(
            env_halt_reason(&cfg, &wt).is_none(),
            "healthy provider with a token does not halt"
        );
        // A recent connect failure ⇒ halt describing the connection failure.
        native_exec_report("machine0", false);
        let halt = env_halt_reason(&cfg, &wt).expect("an unhealthy ssh provider halts");
        assert!(
            halt.reason.contains("connection failure") || halt.reason.contains("unreachable"),
            "reason describes the connect failure: {}",
            halt.reason
        );
        // Recovery clears it.
        native_exec_report("machine0", true);
        assert!(
            env_halt_reason(&cfg, &wt).is_none(),
            "a recovered provider no longer halts"
        );
        // SAFETY: guarded by ENV_LOCK inside with_temp_state.
        unsafe { std::env::remove_var("TG_TEST_M0_TOKEN") };
    });
}

#[test]
fn env_halt_reason_overlay_parse_halt_honors_run_on_host() {
    // Regression: a malformed repo `.thegn.toml` that selected a non-local env
    // halts (failover ask). Choosing "Run on host" pins the worktree to the
    // host; the respawn must then open a host pane, not re-raise the same halt
    // forever (the other blocking halts already honor the pin).
    with_temp_state("halt-overlay-run-on-host", || {
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(
            repo.path().join(".thegn.toml"),
            "env = \"m0p\"\n[[[not toml\n",
        )
        .unwrap();
        let cfg: Config = toml::from_str(
            "[env.m0p]\nplacement = \"provider\"\nfailover = \"ask\"\n[env.m0p.provider]\nprovider = \"machine0\"\n",
        )
        .unwrap();
        let wt = std::env::temp_dir()
            .join(format!("tg-halt-overlay-host-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let root = repo.path().to_string_lossy().into_owned();
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree("app/m0p", &root, &wt, "tg/m0p", None, None)
            .unwrap();

        let halt = env_halt_reason(&cfg, &wt).expect("a dropped overlay selection halts");
        assert!(halt.reason.contains("failed to parse"), "{}", halt.reason);
        assert_eq!(halt.placement, "provider");
        assert_eq!(
            crate::env_halt::classify_halt(&halt.placement, &halt.reason),
            crate::env_halt::HaltClass::RepoOverlay
        );
        assert!(halt.ask);

        request_force_host(&wt);
        let after = env_halt_reason(&cfg, &wt);
        clear_force_host(&wt);
        assert!(
            after.is_none(),
            "run on host must not re-block: {:?}",
            after.map(|h| h.reason)
        );
    });
}

#[test]
fn env_halt_reason_overlay_parse_keeps_canonical_agent_only_placement_label() {
    // Regression: the parse-error producer lowercased the Debug enum name
    // (`agentonly`) instead of the canonical `agent-only` placement label.
    with_temp_state("halt-overlay-parse-agent-only", || {
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(
            repo.path().join(".thegn.toml"),
            "env = \"worker\"\n[[[not toml\n",
        )
        .unwrap();
        let cfg: Config = toml::from_str("[env.worker]\nplacement = \"agent-only\"\n").unwrap();
        let wt = std::env::temp_dir()
            .join(format!("tg-halt-overlay-worker-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let root = repo.path().to_string_lossy().into_owned();
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree("app/worker", &root, &wt, "tg/worker", None, None)
            .unwrap();

        let halt = env_halt_reason(&cfg, &wt).expect("a dropped overlay selection halts");
        assert_eq!(halt.placement, "agent-only");
        assert_eq!(
            crate::env_halt::classify_halt(&halt.placement, &halt.reason),
            crate::env_halt::HaltClass::RepoOverlay
        );
    });
}

#[test]
fn env_halt_reason_halts_on_a_selected_env_with_no_table() {
    // Regression ("machine0 silently fell back to local bwrap"): a worktree pinned
    // to an env name that has NO `[env.<name>]` table resolves to a Local fallback,
    // which the `is_local()` early return used to swallow. With the default
    // failover ("halt"), the dropped selection must instead raise a halt that names
    // the missing env — never a silent local shell.
    with_temp_state("halt-phantom-env", || {
        // Config with NO [env.ghost] table; global failover defaults to "halt".
        let cfg = Config::default();
        let wt = std::env::temp_dir()
            .join(format!("tg-halt-ghost-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree("app/ghost", "/x/app", &wt, "tg/ghost", None, None)
            .unwrap();
        db.set_worktree_env(&wt, "ghost").unwrap();
        let halt = env_halt_reason(&cfg, &wt).expect("a phantom env selection halts");
        assert_eq!(halt.env_name, "ghost");
        assert!(
            halt.reason.contains("ghost") && halt.reason.contains("not defined"),
            "reason names the missing env: {}",
            halt.reason
        );
    });
}

#[test]
fn env_halt_reason_names_the_missing_setting_for_a_provider_without_a_token_var() {
    // THE-3459: a provider with no built-in default token var and no
    // `api_key_env` used to halt with "API token  could not be resolved" (blank
    // variable name). The reason must name the missing setting instead.
    with_temp_state("halt-no-token-var", || {
        let cfg: Config = toml::from_str(
            "[sandbox]\nprofile = \"standard\"\nnetwork = \"nat\"\n[env.odd]\nplacement = \"provider\"\n[env.odd.provider]\nprovider = \"nonesuch\"\n",
        )
        .unwrap();
        let wt = std::env::temp_dir()
            .join(format!("tg-halt-odd-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree("app/odd", "/x/app", &wt, "tg/odd", None, None)
            .unwrap();
        db.set_worktree_env(&wt, "odd").unwrap();
        let halt = env_halt_reason(&cfg, &wt).expect("a tokenless provider env halts");
        assert!(
            !halt.reason.contains("API token  "),
            "no blank variable name: {}",
            halt.reason
        );
        assert!(
            halt.reason
                .contains("no api_key_env set in [env.odd.provider]")
                && halt
                    .reason
                    .contains("provider 'nonesuch' has no default token variable"),
            "reason names the missing setting: {}",
            halt.reason
        );
    });
}

#[test]
#[expect(clippy::disallowed_methods, reason = "test fixture command")]
fn env_halt_reason_never_spawns_git_for_a_worktree_without_a_repo_root_row() {
    // THE-3459: `env_halt_reason` runs on the event loop (spawn_worktree_shell_pane).
    // With no `repo_root` row it used to fall back to `repo::main_worktree`, which
    // runs `git rev-parse` on a memo miss (and stores the answer). The loop-safe
    // check must only peek at the memo; the off-loop variant may resolve it.
    with_temp_state("halt-no-git-on-loop", || {
        let wt = std::env::temp_dir().join(format!(
            "tg-halt-no-git-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&wt).unwrap();
        let init = thegn_core::util::git_cmd(&wt)
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(init.success());
        let path = wt.to_string_lossy().into_owned();
        let cfg = Config::default();
        assert_eq!(thegn_core::repo::main_worktree_memoised(&wt), None);

        assert!(env_halt_reason(&cfg, &path).is_none());
        assert_eq!(
            thegn_core::repo::main_worktree_memoised(&wt),
            None,
            "the loop-safe check resolved the repo through git"
        );

        assert!(crate::agent::env_halt_reason_off_loop(&cfg, &path).is_none());
        assert!(
            thegn_core::repo::main_worktree_memoised(&wt).is_some(),
            "the off-loop check still resolves the repo root through git"
        );
        let _ = std::fs::remove_dir_all(&wt); // best-effort: test cleanup: scratch removal must never fail the test
    });
}

#[test]
#[expect(clippy::disallowed_methods, reason = "test fixture command")]
fn cold_linked_worktree_halt_uses_the_canonical_repo_overlay_root() {
    with_temp_state("halt-cold-linked-root", || {
        let scratch = std::env::temp_dir().join(format!(
            "tg-halt-linked-root-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let main = scratch.join("main");
        let linked = scratch.join("linked");
        std::fs::create_dir_all(&main).unwrap();
        assert!(
            thegn_core::util::git_cmd(&main)
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        for (key, value) in [("user.name", "Test"), ("user.email", "test@example-host")] {
            assert!(
                thegn_core::util::git_cmd(&main)
                    .args(["config", key, value])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        assert!(
            thegn_core::util::git_cmd(&main)
                .args(["commit", "--allow-empty", "-m", "initial"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            thegn_core::util::git_cmd(&main)
                .args(["worktree", "add", "-b", "feature", linked.to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(main.join(".thegn.toml"), "env = \"remote\"\n[sandbox\n").unwrap();
        let cfg: Config = toml::from_str(
            "[sandbox]\nfailover = \"halt\"\n[env.remote]\nplacement = \"provider\"\n[env.remote.provider]\nprovider = \"sprites\"\n",
        )
        .unwrap();
        let linked_path = linked.to_string_lossy().into_owned();
        assert_eq!(thegn_core::repo::main_worktree_memoised(&linked), None);

        let halt = crate::agent::env_halt_reason_off_loop(&cfg, &linked_path)
            .expect("malformed root overlay selecting a remote env must halt");
        assert_eq!(halt.env_name, "remote");
        assert!(halt.reason.contains("failed to parse"));
        assert_eq!(
            thegn_core::repo::main_worktree_memoised(&linked)
                .flatten()
                .as_deref(),
            Some(main.as_path())
        );
        let _ = std::fs::remove_dir_all(&scratch); // best-effort: test cleanup: scratch removal must never fail the test
    });
}

fn cfg_with(agents: &[(&str, &str)], tools: &[(&str, &str)]) -> Config {
    let mut cfg = Config::default();
    let mk = |(n, c): &(&str, &str)| thegn_core::config::NamedCommand {
        backends: Vec::new(),
        failover: Default::default(),
        params: Default::default(),
        name: n.to_string(),
        command: c.to_string(),
        hints: Vec::new(),
        provider: None,
        harness: None,
        resume: false,
        route_via_proxy: false,
        model: None,
        env: Default::default(),
        permissions: Vec::new(),
        drawer_scope: None,
        drawer_cwd: None,
    };
    cfg.agents = agents.iter().map(mk).collect();
    cfg.tools = tools.iter().map(mk).collect();
    cfg
}

fn sandbox_with_invalid_volume() -> thegn_core::sandbox::SandboxSpec {
    thegn_core::sandbox::SandboxSpec {
        backend: thegn_core::sandbox::Backend::Podman,
        image: Some("img:latest".into()),
        worktree: PathBuf::from("/wt/x"),
        file_access: thegn_core::config::FileAccess::Worktree,
        volumes: vec![("/tmp/state".into(), "/mnt/state".into())],
        name: "tg-wt".into(),
        ..thegn_core::sandbox::SandboxSpec::default()
    }
}

#[test]
fn compose_spec_propagates_volume_refusal_without_host_fallback() {
    let cfg = Config::default();
    let loc = GitLoc::from_db("/wt/x", None);
    let outcome = SandboxOutcome {
        compose_container_id: None,
        spec: Some(sandbox_with_invalid_volume()),
        backend_label: "podman".into(),
        warnings: Vec::new(),
        shell: String::new(),
        is_remote: false,
        cwd_override: None,
        location: None,
        provider_workdir: String::new(),
        degraded_from_provider: false,
        route_ssh_target: None,
        admission: crate::sandbox_admission::Admission::for_test(
            thegn_core::capabilities::IsolationClass::SharedKernel,
        ),
    };
    let error = compose_spec(
        &cfg,
        "/wt/x",
        None,
        "shell",
        &loc,
        &outcome,
        LaunchExtras::default(),
    )
    .expect_err("invalid volume must prevent LaunchSpec construction");
    assert!(error.chain().any(|source| {
        source
            .downcast_ref::<thegn_core::sandbox::EnterError>()
            .is_some_and(|e| matches!(e, thegn_core::sandbox::EnterError::Volume(_)))
    }));
    assert!(!error.to_string().contains("/tmp/state"));
}

#[test]
fn final_composed_volume_gate_blocks_launch_effect_sentinel() {
    // This exercises the same production gate used after Ready/remote spec
    // composition. An invalid source must stop before any effect represented by
    // the sentinel callback (VPN, ensure, OCI argv, or host fallback).
    let mut spec = sandbox_with_invalid_volume();
    let mut effects = 0;
    let result = admit_final_sandbox_spec_then(&mut spec, |_| {
        effects += 1;
        Ok(())
    });
    assert!(result.is_err(), "invalid final spec must be terminal");
    assert_eq!(effects, 0, "no launch effect may follow refusal");
}

#[test]
fn final_systemd_mount_gate_blocks_provider_upload_callback() {
    let mut spec = thegn_core::sandbox::SandboxSpec {
        backend: thegn_core::sandbox::Backend::Systemd,
        read_only_root: true,
        seal_home: Some("/home/test".into()),
        mounts: vec![thegn_core::sandbox::Mount {
            host: "/repo/source%t".into(),
            dest: "/home/test/source".into(),
            ro: true,
            cache: false,
        }],
        ..thegn_core::sandbox::SandboxSpec::default()
    };
    let mut effects = 0;

    let result = admit_final_sandbox_spec_then(&mut spec, |_| {
        // This callback models provider sync, which is now inside the same
        // production gate as projection acquisition and runtime effects.
        effects += 1;
        Ok(())
    });

    assert!(result.is_err(), "systemd specifier paths must be refused");
    assert_eq!(effects, 0, "no launch effect may follow refusal");
}

#[test]
fn final_launch_gate_blocks_control_socket_mount_before_effects() {
    let control_dir = tempfile::tempdir().unwrap();
    let control_path = control_dir.path().to_path_buf();
    thegn_core::sandbox_control_guard::publish_control_socket_dir(control_path.clone());
    let mut spec = thegn_core::sandbox::SandboxSpec {
        backend: thegn_core::sandbox::Backend::Podman,
        placement: thegn_core::placement::Placement::Local,
        mounts: vec![thegn_core::sandbox::Mount {
            host: control_path.to_string_lossy().into_owned(),
            dest: "/run/thegn".into(),
            ro: true,
            cache: false,
        }],
        ..thegn_core::sandbox::SandboxSpec::default()
    };
    let mut effects = 0;

    let result = admit_final_sandbox_spec_then(&mut spec, |_| {
        effects += 1;
        Ok(())
    });

    assert!(result.is_err(), "OCI control socket mounts must be refused");
    assert_eq!(effects, 0, "no launch effect may follow refusal");
}

#[test]
fn unsupported_fail_vpn_plan_is_refused_before_data_effects() {
    let vpn_config = thegn_core::config::VpnConfig {
        provider: thegn_core::config::VpnProviderKind::Tailscale,
        mode: thegn_core::config::VpnMode::Sidecar,
        on_error: thegn_core::config::VpnOnError::Fail,
        ..Default::default()
    };
    let vpn = thegn_core::sandbox::build_vpn_spec(
        &vpn_config,
        "tg-test-wt",
        thegn_core::config::SandboxProfile::Hardened,
    )
    .expect("enabled VPN config resolves");
    let spec = thegn_core::sandbox::SandboxSpec {
        backend: thegn_core::sandbox::Backend::Systemd,
        vpn: Some(vpn),
        ..thegn_core::sandbox::SandboxSpec::default()
    };

    assert!(
        static_vpn_refusal(&spec).is_some(),
        "a fail-closed VPN plan unsupported by this backend must be rejected before sync"
    );
}

#[test]
fn configured_volume_refusal_precedes_agent_host_fallback() {
    with_temp_state("configured-volume-refusal", || {
        let mut cfg = Config::default();
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
        cfg.sandbox.backend_chain = vec!["missing-runtime".into()];
        cfg.sandbox
            .volumes
            .insert("/tmp/state".into(), "/mnt/state".into());
        let loc = GitLoc::from_db("/wt/x", None);
        let error = prepare_sandbox_env(&cfg, Path::new("/repo"), "/wt/x", &loc, None, false, None)
            .expect_err("configured invalid volume must not fall through to host");
        assert!(error.to_string().contains("configured volume admission"));
        assert!(!error.to_string().contains("/tmp/state"));
    });
}

#[test]
fn provisioned_agent_kinds_derive_from_picker() {
    // Mirrors a real picker: managed Agent (provider pi) + claude + hermes +
    // codex + a vanilla-pi npx entry + a shell. Kinds dedup; shell is skipped.
    let mut cfg = cfg_with(
        &[
            ("shell", "__shell__"),
            ("Agent", "PI_CODING_AGENT_DIR=x exec /a/pi"),
            ("claude", "claude"),
            ("hermes", "hermes"),
            ("codex", "codex"),
            ("Vanilla Pi", "npx -y @earendil-works/pi-coding-agent"),
        ],
        &[],
    );
    // Explicit providers (as the real config sets) drive the pi/claude/codex kinds.
    for (name, prov) in [
        ("Agent", "pi"),
        ("claude", "claude"),
        ("codex", "codex"),
        ("Vanilla Pi", "pi"),
    ] {
        if let Some(a) = cfg.agents.iter_mut().find(|a| a.name == name) {
            a.provider = Some(prov.to_string());
        }
    }
    let kinds = provisioned_agent_kinds(&cfg);
    assert_eq!(kinds, vec!["pi", "claude", "hermes", "codex"]); // deduped, shell skipped
    // No picker → empty (the caller then falls back to host detection).
    assert!(provisioned_agent_kinds(&Config::default()).is_empty());
}

#[test]
fn choices_lists_agents_then_tools_then_shell() {
    let cfg = cfg_with(&[("claude", "claude")], &[("lazygit", "lazygit")]);
    assert_eq!(choices(&cfg), vec!["claude", "lazygit", "shell"]);
}

#[test]
fn picker_keeps_only_detected_known_agents_and_custom_entries() {
    let cfg = cfg_with(
        &[
            ("claude", "claude"),
            ("codex", "codex"),
            ("mine", "my-agent --x"),
        ],
        &[("lazygit", "lazygit")],
    );
    let kept = filter_undetected_agents(&cfg, choices(&cfg), &["claude".to_string()]);
    assert_eq!(kept, vec!["claude", "mine", "lazygit", "shell"]);
    assert!(!has_no_agent(&cfg, &kept));
}

#[test]
fn picker_with_no_detected_agent_reports_the_empty_state() {
    let cfg = cfg_with(&[("claude", "claude"), ("shell", "__shell__")], &[]);
    let kept = filter_undetected_agents(&cfg, choices(&cfg), &[]);
    assert_eq!(kept, vec!["shell"]);
    assert!(has_no_agent(&cfg, &kept));
}

#[test]
fn choices_does_not_duplicate_an_explicit_shell() {
    let cfg = cfg_with(&[], &[("shell", "bash")]);
    assert_eq!(choices(&cfg), vec!["shell"]);
}

#[test]
fn resolve_command_maps_agent_tool_and_shell() {
    let mut cfg = cfg_with(&[("claude", "claude --foo")], &[("lazygit", "lazygit")]);
    assert_eq!(resolve_command(&cfg, "claude").unwrap(), "claude --foo");
    assert_eq!(resolve_command(&cfg, "lazygit").unwrap(), "lazygit");
    assert_eq!(resolve_command(&cfg, "shell").unwrap(), shell_inner(false));
    // Unknown label degrades to a shell.
    assert_eq!(resolve_command(&cfg, "nope").unwrap(), shell_inner(false));

    // THE-440: a grantable list rides the picker command too…
    cfg.agents[0].permissions = vec!["Read".into()];
    let granted = resolve_command(&cfg, "claude").unwrap();
    assert!(
        granted.ends_with(r#" --settings '{"permissions":{"allow":["Read"]}}'"#),
        "{granted}"
    );
    // …and a list the harness cannot grant REFUSES this path too, instead of
    // quietly launching the raw command under an unrequested policy.
    cfg.agents.push(thegn_core::config::NamedCommand {
        backends: Vec::new(),
        failover: Default::default(),
        params: Default::default(),
        permissions: vec!["Read".into()],
        ..cfg_with(&[("coder", "pi")], &[]).agents.remove(0)
    });
    let why = resolve_command(&cfg, "coder").expect_err("fail closed");
    assert!(why.contains("permission policy hold"), "{why}");
    assert!(why.contains("coder"), "{why}");
    // A resolver complaint that is NOT about permissions still degrades to the
    // raw command (pinned): a model on a flagless harness.
    cfg.tools[0].model = Some("x".into());
    assert_eq!(resolve_command(&cfg, "lazygit").unwrap(), "lazygit");
}

fn with_temp_state<T>(_name: &str, f: impl FnOnce() -> T) -> T {
    let _state = crate::testenv::IsolatedState::new();
    f()
}

#[test]
fn tool_drawer_launch_is_not_recorded_as_worktree_agent() {
    with_temp_state("tool-not-agent", || {
        // A real agent + a yazi tool; host backend so launch_spec resolves.
        let mut cfg = cfg_with(&[("claude", "claude")], &[("yazi", "yazi")]);
        // Host-semantics fixture: a `sealed` profile refuses a host landing.
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
        cfg.sandbox.backend_chain = vec!["host".to_string()];
        // host-semantics fixture: the THE-419 default floor would refuse this chain-host landing
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::Off);
        cfg.sandbox.on_missing = thegn_core::config::OnMissing::Warn;
        let worktree =
            std::env::temp_dir().join(format!("tg-agent-tool-not-agent-{}", std::process::id()));
        let wt = worktree.to_string_lossy();

        // `set_worktree_agent` is UPDATE-only, so register the worktree row
        // first (as the real create path does) — otherwise every write is a
        // no-op and the test can't tell a skipped write from a matched one.
        thegn_core::db::Db::open()
            .unwrap()
            .put_worktree("app/wt", "/x/app", &wt, "tg/wt", None, None)
            .unwrap();

        // Launching the auto-prewarmed yazi drawer must NOT stamp the worktree.
        launch_spec(&cfg, &wt, None, "yazi").unwrap();
        let db = thegn_core::db::Db::open().unwrap();
        assert_eq!(
            db.worktree_agent(&wt).unwrap(),
            None,
            "tool drawer must not become the worktree's remembered agent"
        );

        // A real agent still records normally.
        launch_spec(&cfg, &wt, None, "claude").unwrap();
        let db = thegn_core::db::Db::open().unwrap();
        assert_eq!(
            db.worktree_agent(&wt).unwrap().as_deref(),
            Some("claude"),
            "real agents are still remembered"
        );

        // And a subsequent yazi prewarm must not clobber the real agent.
        launch_spec(&cfg, &wt, None, "yazi").unwrap();
        let db = thegn_core::db::Db::open().unwrap();
        assert_eq!(
            db.worktree_agent(&wt).unwrap().as_deref(),
            Some("claude"),
            "a later tool drawer must not overwrite the remembered agent"
        );
    });
}

#[test]
fn shell_materialize_with_suppressed_record_leaves_the_worktrees_agent_alone() {
    with_temp_state("shell-suppress", || {
        // Host backend so launch_spec resolves without a runtime.
        let mut cfg = cfg_with(&[("claude", "claude")], &[]);
        // Host-semantics fixture: a `sealed` profile refuses a host landing.
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
        cfg.sandbox.backend_chain = vec!["host".to_string()];
        // host-semantics fixture: the THE-419 default floor would refuse this chain-host landing
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::Off);
        cfg.sandbox.on_missing = thegn_core::config::OnMissing::Warn;
        let worktree =
            std::env::temp_dir().join(format!("tg-agent-shell-suppress-{}", std::process::id()));
        let wt = worktree.to_string_lossy();

        // `set_worktree_agent` is UPDATE-only: register the worktree row
        // first, then record a wizard/`--bind`-style agent choice that the
        // shell materialize paths must not overwrite (THE-85 D4).
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree("app/wt", "/x/app", &wt, "tg/wt", None, None)
            .unwrap();
        db.set_worktree_agent(&wt, "claude").unwrap();
        drop(db);

        // The materialize/prewarm/split shell resolution passes
        // `suppress_agent_record: true`: "shell" must NOT rewrite the row.
        launch_spec_full(
            &cfg,
            &wt,
            None,
            "shell",
            false,
            LaunchExtras {
                suppress_agent_record: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            thegn_core::db::Db::open()
                .unwrap()
                .worktree_agent(&wt)
                .unwrap()
                .as_deref(),
            Some("claude"),
            "a shell materialize must not clobber the remembered agent"
        );

        // Unsuppressed (pinned old behavior): a plain "shell" launch still
        // records — the flag, not the choice, is what changed.
        launch_spec(&cfg, &wt, None, "shell").unwrap();
        assert_eq!(
            thegn_core::db::Db::open()
                .unwrap()
                .worktree_agent(&wt)
                .unwrap()
                .as_deref(),
            Some("shell"),
            "without suppression the record still happens (pinned)"
        );
    });
}

#[test]
fn prewarm_spec_leaves_the_worktrees_agent_alone() {
    with_temp_state("prewarm-no-record", || {
        // Host backend so the Ok path resolves without a runtime.
        let mut cfg = cfg_with(&[("claude", "claude")], &[]);
        // Host-semantics fixture: a `sealed` profile refuses a host landing.
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
        cfg.sandbox.backend_chain = vec!["host".to_string()];
        // host-semantics fixture: the THE-419 default floor would refuse this chain-host landing
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::Off);
        cfg.sandbox.on_missing = thegn_core::config::OnMissing::Warn;
        let worktree =
            std::env::temp_dir().join(format!("tg-agent-prewarm-{}", std::process::id()));
        let wt = worktree.to_string_lossy();

        // `set_worktree_agent` is UPDATE-only: register the worktree row
        // first, then record a wizard/`--bind`-style agent choice that the
        // sandbox-chain pre-warm must not overwrite (THE-84).
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree("app/wt", "/x/app", &wt, "tg/wt", None, None)
            .unwrap();
        db.set_worktree_agent(&wt, "claude").unwrap();
        drop(db);

        // Ok path: the warm resolves (daemon-routed builder) and writes
        // nothing.
        prewarm_spec(&cfg, &wt).unwrap();
        assert_eq!(
            thegn_core::db::Db::open()
                .unwrap()
                .worktree_agent(&wt)
                .unwrap()
                .as_deref(),
            Some("claude"),
            "a sandbox-chain pre-warm must not clobber the remembered agent"
        );

        // Err path: the record write in `launch_spec_full` happens BEFORE the
        // sandbox resolution that fails, so even a failing warm must stay
        // inert (explicit WSL with no fallback, same shape the launch_spec
        // tests pin).
        let mut failing = cfg.clone();
        failing.sandbox.backend = thegn_core::config::SandboxBackend::Wsl;
        failing.sandbox.backend_chain = vec!["host".to_string()];
        assert!(
            prewarm_spec(&failing, &wt).is_err(),
            "explicit WSL sandbox must not degrade to host"
        );
        assert_eq!(
            thegn_core::db::Db::open()
                .unwrap()
                .worktree_agent(&wt)
                .unwrap()
                .as_deref(),
            Some("claude"),
            "even a failed pre-warm must not clobber the remembered agent"
        );
    });
}

#[test]
fn sandbox_argv_resolution_leaves_the_worktrees_agent_alone() {
    with_temp_state("argv-no-record", || {
        // Host backend so the resolution resolves. This is the exact call the
        // `sandbox-argv` verb makes (main.rs): a read-only debug verb must
        // have read-only side effects (THE-84) — the verb itself is a thin
        // CLI shell, not subprocess-tested per the crate's CLI policy.
        let mut cfg = cfg_with(&[("claude", "claude")], &[]);
        // Host-semantics fixture: a `sealed` profile refuses a host landing.
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
        cfg.sandbox.backend_chain = vec!["host".to_string()];
        // host-semantics fixture: the THE-419 default floor would refuse this chain-host landing
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::Off);
        cfg.sandbox.on_missing = thegn_core::config::OnMissing::Warn;
        let worktree = std::env::temp_dir().join(format!("tg-agent-argv-{}", std::process::id()));
        let wt = worktree.to_string_lossy();

        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree("app/wt", "/x/app", &wt, "tg/wt", None, None)
            .unwrap();
        db.set_worktree_agent(&wt, "claude").unwrap();
        drop(db);

        launch_spec_full(
            &cfg,
            &wt,
            None,
            "shell",
            false,
            LaunchExtras {
                suppress_agent_record: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            thegn_core::db::Db::open()
                .unwrap()
                .worktree_agent(&wt)
                .unwrap()
                .as_deref(),
            Some("claude"),
            "the sandbox-argv read must not stamp the remembered agent"
        );
    });
}

#[test]
fn explicit_unavailable_sandbox_does_not_fall_back_to_host() {
    with_temp_state("explicit-no-host", || {
        let mut cfg = cfg_with(&[], &[]);
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Wsl;
        cfg.sandbox.backend_chain = vec!["host".to_string()];
        let worktree =
            std::env::temp_dir().join(format!("tg-agent-wsl-missing-{}", std::process::id()));
        let err = launch_spec(&cfg, &worktree.to_string_lossy(), None, "shell")
            .expect_err("explicit WSL sandbox must not degrade to host");
        let msg = err.to_string();
        assert!(
            msg.contains("explicit sandbox backend")
                || msg.contains("refusing fallback")
                || msg.contains("could not be resolved")
                || msg.contains("sandbox backend 'wsl' is unavailable")
                // THE-3352: failover=auto now halts the env before launch.
                || msg.contains("will not silently fall back to the host"),
            "{msg}"
        );
    });
}

#[test]
fn auto_backend_chain_can_fall_back_to_host() {
    with_temp_state("auto-host", || {
        let mut cfg = cfg_with(&[], &[]);
        // Host-semantics fixture: a `sealed` profile refuses a host landing.
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
        cfg.sandbox.backend_chain = vec!["host".to_string()];
        // host-semantics fixture: the THE-419 default floor would refuse this chain-host landing
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::Off);
        cfg.sandbox.on_missing = thegn_core::config::OnMissing::Warn;
        let worktree =
            std::env::temp_dir().join(format!("tg-agent-auto-host-{}", std::process::id()));
        let spec = launch_spec(&cfg, &worktree.to_string_lossy(), None, "shell").unwrap();
        assert_eq!(spec.backend, "host");
        assert!(spec.argv.join(" ").contains("sh"));
        assert_eq!(
            spec.warning_summary().as_deref(),
            Some("sandbox auto selected host")
        );
    });
}

#[test]
fn auto_backend_fallthrough_carries_visible_warning() {
    with_temp_state("auto-fallthrough-warning", || {
        let mut cfg = cfg_with(&[], &[]);
        // Host-semantics fixture: a `sealed` profile refuses a host landing.
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
        // `apple` is a real (non-reserved) backend whose binary is absent on a
        // Linux box; `wsl` used to play this role but is now a reserved kind,
        // which the chain skips outright rather than probing.
        cfg.sandbox.backend_chain = vec!["apple".to_string(), "host".to_string()];
        // host-semantics fixture: the THE-419 default floor would refuse this chain-host landing
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::Off);
        cfg.sandbox.on_missing = thegn_core::config::OnMissing::Warn;
        let worktree =
            std::env::temp_dir().join(format!("tg-agent-auto-fallthrough-{}", std::process::id()));
        let spec = launch_spec(&cfg, &worktree.to_string_lossy(), None, "shell").unwrap();
        assert_eq!(spec.backend, "host");
        let warning = spec
            .warning_summary()
            .expect("host fallback should be visible");
        assert!(warning.contains("sandbox apple unavailable"), "{warning}");
        assert!(
            warning.contains("running on host after sandbox fallback"),
            "{warning}"
        );
    });
}

#[test]
fn heal_degraded_location_only_fires_for_provider_degrade() {
    // A provider env that fell back to the host this open, with a stale remote
    // blob in the DB row ⇒ heal it to local (else the chip lies "remote" while
    // the pane runs on the host — the reported machine0 bug).
    assert!(should_heal_degraded_location(true, Some("prov:machine0…")));
    // Degraded but the row is already local (empty/None) ⇒ nothing to heal.
    assert!(!should_heal_degraded_location(true, Some("")));
    assert!(!should_heal_degraded_location(true, None));
    // NOT a degrade: a genuine ssh/k8s worktree also carries `location = None`
    // from `prepare_sandbox_env` yet legitimately keeps its remote location —
    // it must never be clobbered here.
    assert!(!should_heal_degraded_location(false, Some("ssh:host…")));
    assert!(!should_heal_degraded_location(false, None));
}

#[test]
fn compose_spec_host_fallback_is_login_shell() {
    let cfg = cfg_with(&[("claude", "claude --foo")], &[]);
    let loc = GitLoc::from_db("/wt/x", None);
    let host = SandboxOutcome {
        compose_container_id: None,
        spec: None,
        backend_label: "host".into(),
        warnings: vec!["sandbox auto selected host".into()],
        shell: String::new(),
        is_remote: false,
        cwd_override: None,
        location: None,
        provider_workdir: String::new(),
        degraded_from_provider: false,
        route_ssh_target: None,
        admission: crate::sandbox_admission::Admission::for_test(
            thegn_core::capabilities::IsolationClass::HostProcess,
        ),
    };
    let spec = compose_spec(
        &cfg,
        "/wt/x",
        Some("tg/x"),
        "claude",
        &loc,
        &host,
        LaunchExtras::default(),
    )
    .expect("valid volume names");
    assert_eq!(
        spec.argv,
        vec![
            thegn_core::util::shell(),
            "-lc".to_string(),
            "claude --foo".to_string()
        ]
    );
    assert_eq!(spec.cwd, Some(PathBuf::from("/wt/x")));
    assert!(
        spec.env
            .contains(&("THEGN_WORKTREE".to_string(), "/wt/x".to_string()))
    );
    assert!(
        spec.env
            .contains(&("THEGN_BRANCH".to_string(), "tg/x".to_string()))
    );
    // The settled backend + warnings ride into the spec.
    assert_eq!(spec.backend, "host");
    assert_eq!(
        spec.warning_summary().as_deref(),
        Some("sandbox auto selected host")
    );
}

#[test]
fn compose_spec_provider_pane_uses_prepared_explicit_workdir_before_shell_setup() {
    with_temp_state("provider-explicit-workdir-compose", || {
        let cfg: Config = toml::from_str(
            r#"
[sandbox]
backend = "none"
profile = "standard"
network = "nat"

[env.cloud]
placement = "provider"
[env.cloud.provider]
provider = "custom"
id = "fixture"
exec_command = ["fixture-exec", "{id}", "--"]
workdir = "/srv/code"
"#,
        )
        .unwrap();
        crate::provider_workdir::cache_home("fixture", "/root");
        let loc = GitLoc::from_db("/local/worktree", None);
        let outcome = prepare_sandbox_env(
            &cfg,
            Path::new("/repo"),
            "/local/worktree",
            &loc,
            None,
            false,
            Some("cloud"),
        )
        .expect("the static provider placement resolves without a provider call");
        assert_eq!(outcome.provider_workdir, "/srv/code");
        let spec = compose_spec(
            &cfg,
            "/local/worktree",
            None,
            "shell",
            &loc,
            &outcome,
            LaunchExtras::default(),
        )
        .unwrap();
        let argv = spec.argv.join(" ");
        // The provider exec wraps the pane command; the workdir cd still runs
        // before the login-shell selection.
        let cd = argv.find("cd /srv/code 2>/dev/null;").expect(&argv);
        assert!(cd < argv.find("sel=").expect(&argv), "{argv}");
        assert!(!argv.contains("/root/workspace"), "{argv}");
    });
}

#[cfg(unix)]
#[test]
fn invalidated_devcontainer_exec_refuses_before_invoking_a_host_shell() {
    use std::os::unix::fs::PermissionsExt;

    with_temp_state("devcontainer-refusal", || {
        let root = std::env::temp_dir().join(format!(
            "tg-devcontainer-refusal-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        std::fs::create_dir_all(&root).unwrap();
        let config_path = root.join("devcontainer.json");
        std::fs::write(&config_path, br#"{"image":"trusted"}"#).unwrap();
        let sentinel = root.join("host-shell-ran");
        let fake_shell = root.join("fake-shell");
        std::fs::write(
            &fake_shell,
            format!("#!/bin/sh\nprintf invoked > {}\n", sentinel.display()),
        )
        .unwrap();
        std::fs::set_permissions(&fake_shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        let old_shell = std::env::var_os("SHELL");
        // SAFETY: with_temp_state holds ENV_LOCK for this whole test.
        unsafe {
            std::env::set_var("SHELL", fake_shell.to_str().expect("fake shell path"));
        }
        let worktree = root.to_string_lossy().into_owned();
        crate::devcontainer_provider::install_failing_test_session(&worktree, &config_path)
            .unwrap();

        let cfg = Config::default();
        let loc = GitLoc::from_db(&worktree, None);
        let outcome = SandboxOutcome {
            compose_container_id: None,
            spec: None,
            backend_label: "devcontainer".into(),
            warnings: Vec::new(),
            shell: String::new(),
            is_remote: false,
            cwd_override: None,
            location: None,
            provider_workdir: String::new(),
            degraded_from_provider: false,
            route_ssh_target: None,
            admission: crate::sandbox_admission::Admission::for_test(
                thegn_core::capabilities::IsolationClass::SharedKernel,
            ),
        };
        let error = compose_spec(
            &cfg,
            &worktree,
            None,
            "shell",
            &loc,
            &outcome,
            LaunchExtras::default(),
        )
        .expect_err("a failed provider exec must refuse the launch");
        assert!(
            error.downcast_ref::<DevcontainerLaunchRefused>().is_some(),
            "typed refusal: {error:#}"
        );
        assert!(
            !sentinel.exists(),
            "the rejected target must not be replaced by a host shell"
        );
        crate::devcontainer_provider::remove_test_session(&worktree);
        let missing = compose_spec(
            &cfg,
            &worktree,
            None,
            "shell",
            &loc,
            &outcome,
            LaunchExtras::default(),
        )
        .expect_err("a vanished provider session must not become a host launch");
        assert!(
            missing
                .downcast_ref::<DevcontainerLaunchRefused>()
                .is_some()
        );
        assert!(!sentinel.exists());
        match old_shell {
            Some(shell) => unsafe { std::env::set_var("SHELL", shell) },
            None => unsafe { std::env::remove_var("SHELL") },
        }
        std::fs::remove_dir_all(&root).unwrap();
    });
}

/// OCI shell panes emit a runtime probe chain so containers that don't have
/// the host shell (e.g. a bare Debian image has bash but not zsh) still get
/// a working login shell instead of "exec: zsh: not found".
#[test]
fn shell_inner_oci_emits_runtime_probe_chain() {
    let oci = shell_inner(true);
    // Must contain a POSIX command -v probe for each candidate shell.
    assert!(
        oci.contains("command -v"),
        "should probe for shell availability"
    );
    // The `$sel` selector execs the probed shell (/bin/sh when nothing matched),
    // and the snippet returns the selected shell's status after the base fallback.
    assert!(
        oci.contains("exec \"$tgsh\" -l'") && oci.contains("${tgsh:=/bin/sh}"),
        "the $sel selector must exec the probed shell (with a /bin/sh last resort)"
    );
    assert!(
        oci.ends_with("exit \"$status\""),
        "must end by running the selector in the base env"
    );
    // bash must always appear in the chain (present in every Debian image).
    assert!(oci.contains("bash"), "bash must be in the probe chain");
    // Enters the flake devShell hook-independently when the workspace has an
    // `.envrc`, so a read-only-`~/.zshrc` image still enters the project
    // toolchain — via `direnv exec` (flavor-proof), never by eval'ing
    // bash-flavored export dumps in this POSIX (dash) wrapper. The login shell
    // is selected FROM INSIDE that env (the reproduced zsh lives in the devShell,
    // not the bare base PATH), so the entry runs the `$sel` selector.
    assert!(
        oci.contains("[ -e .envrc ]") && oci.contains("direnv exec . sh -c \"$sel\""),
        "OCI shell must enter the devShell env when an .envrc is present: {oci}"
    );
    let devshell_at = oci.find("direnv exec").unwrap();
    let shell_at = oci
        .find("sh -c \"$sel\" thegn-shell \"$tg_marker\"; status=$?")
        .unwrap();
    assert!(
        devshell_at < shell_at,
        "devShell entry must come BEFORE the base-env selector"
    );
    // Pure-devenv fallback: no `.envrc` but a `devenv.nix` + the `devenv` CLI ⇒
    // enter `devenv shell` with the probed login shell, guarded so any failure
    // falls through to the bare chain rather than killing the pane.
    assert!(
        oci.contains("[ -e devenv.nix ] && command -v devenv")
            && oci.contains("devenv shell -- sh -c \"$sel\"")
            && oci.contains("thegn-shell \"$tg_marker\""),
        "OCI shell must fall back to `devenv shell` for a pure-devenv repo: {oci}"
    );
    // Non-OCI: a simple "<shell> -l", not a chain.
    let host = shell_inner(false);
    assert!(
        !host.contains("command -v"),
        "host form must not emit a probe chain"
    );
    assert!(host.ends_with(" -l"), "host form must end with -l");
    assert_eq!(host, "${SHELL:-/bin/sh} -l"); // regression: ssh "exit 127"
}

/// Regression: a login profile that assigns PATH (Debian's `/etc/profile`,
/// modelled by `~/.profile`) must not wipe the nix profile dirs before probing.
#[cfg(unix)]
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test-only: runs the generated snippet in isolated state"
)]
fn selector_keeps_the_exported_nix_path_when_the_profile_resets_path() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().expect("temp home");
    let cwd = tempfile::tempdir().expect("empty workdir");
    std::fs::write(
        home.path().join(".profile"),
        "PATH=/usr/bin:/bin; export PATH\n",
    )
    .unwrap();
    let bin = home.path().join(".nix-profile/bin");
    std::fs::create_dir_all(&bin).unwrap();
    // Fake every shell the chain may prefer, so the host `$SHELL` is moot.
    for name in ["zsh", "bash", "fish", "dash", "ksh", "mksh"] {
        let path = bin.join(name);
        std::fs::write(&path, format!("#!/bin/sh\necho NIX_PROFILE_{name}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let out = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(crate::shell_snippet::oci_login_snippet())
        .current_dir(cwd.path())
        .env_clear()
        .envs(thegn_core::testenv::state_env_all(home.path()))
        .env("PATH", "/usr/bin:/bin")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run snippet");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("NIX_PROFILE_"),
        "the probe must find the nix-profile shell: stdout={stdout:?} stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn native_open_spec_does_not_exec_prefix_the_probe_chain() {
    // Regression: `open_spec` must not wrap the self-exec'ing probe chain in
    // another `exec`. `exec command -v zsh …` makes the shell try to exec a
    // binary named `command` (a builtin), failing with 127 and killing the
    // pane before any shell starts — the sprite "shell instantly crashes +
    // flashing splash" bug.
    let n = NativeShell {
        provider: thegn_svc::provider::Provider::Sprites(
            thegn_svc::provider::SpritesProvider::new("", "t", "s"),
        ),
        provider_name: "sprites".into(),
        sandbox_id: "s".into(),
        inner: shell_inner(true),
        workdir: "/workspace".into(),
        env: vec![],
    };
    let spec = n.open_spec(80, 24);
    let script = spec.argv.last().cloned().unwrap_or_default();
    assert!(
        !script.contains("exec command"),
        "must not exec-prefix the probe chain (127 footgun): {script}"
    );
    // The chain itself still self-execs into a shell (probed, /bin/sh last).
    assert!(script.contains("command -v zsh") && script.contains("exec \"$tgsh\" -l"));
    // And it cd's into the workdir first.
    assert!(script.starts_with("cd /workspace"));
}

#[test]
fn native_open_spec_quotes_a_workdir_with_spaces_and_metacharacters() {
    // Regression: the workdir was spliced into `cd <workdir>` unquoted, so a
    // configured `workdir` with a space (or `;`) split the cd and ran the rest.
    let n = NativeShell {
        provider: thegn_svc::provider::Provider::Sprites(
            thegn_svc::provider::SpritesProvider::new("", "t", "s"),
        ),
        provider_name: "sprites".into(),
        sandbox_id: "s".into(),
        inner: "exec sh -l".into(),
        workdir: "/work space/a;b".into(),
        env: vec![],
    };
    for spec in [n.open_spec(80, 24), n.open_spec_clean(80, 24)] {
        let script = spec.argv.last().cloned().unwrap_or_default();
        assert!(
            script.starts_with("cd '/work space/a;b' 2>/dev/null; "),
            "{script}"
        );
    }
}

#[test]
fn clean_shell_inner_is_rc_free_with_sh_fallback() {
    let clean = clean_shell_inner();
    // Plain bash is the requested fallback and must skip every startup file.
    assert!(
        clean.contains("bash --norc --noprofile"),
        "must prefer a no-rc/no-profile bash"
    );
    // The zsh middle option must use -f (NO_RCS) so a broken .zshrc can't hang.
    assert!(
        clean.contains("zsh -f"),
        "zsh fallback must skip startup files"
    );
    // Universal last resort.
    assert!(clean.ends_with("exec /bin/sh"), "must end with /bin/sh");
    // Crucially: it must NEVER run a login shell that sources the user rc.
    assert!(
        !clean.contains("-l") && !clean.contains("zsh -l") && !clean.contains("bash -l"),
        "clean fallback must not be a login shell"
    );
}

#[test]
fn compose_spec_clean_shell_choice_uses_rc_free_shell() {
    // The `clean-shell` choice composes the rc-free chain, ignoring the normal
    // login-shell path and any sandbox shell override.
    let cfg = Config::default();
    let loc = GitLoc::from_db("/wt/x", None);
    let sb = SandboxOutcome {
        compose_container_id: None,
        spec: None, // host fallback → `$SHELL -lc <cmd>`
        backend_label: "host".into(),
        warnings: vec![],
        shell: String::new(),
        is_remote: false,
        cwd_override: None,
        location: None,
        provider_workdir: String::new(),
        degraded_from_provider: false,
        route_ssh_target: None,
        admission: crate::sandbox_admission::Admission::for_test(
            thegn_core::capabilities::IsolationClass::HostProcess,
        ),
    };
    let spec = compose_spec(
        &cfg,
        "/wt/x",
        None,
        "clean-shell",
        &loc,
        &sb,
        LaunchExtras::default(),
    )
    .expect("valid volume names");
    let joined = spec.argv.join(" ");
    assert!(
        joined.contains("bash --norc --noprofile"),
        "clean-shell argv must carry the rc-free chain, got: {joined}"
    );
}

#[test]
fn host_shell_pane_ignores_a_repo_sandbox_shell_override() {
    let cfg = Config::default();
    let loc = GitLoc::from_db("/wt/x", None);
    let mut sb = outcome_for(None, false, None);
    sb.shell = "/bin/zsh; touch /tmp/thegn-shell-injection".into();
    let spec = compose_spec(
        &cfg,
        "/wt/x",
        None,
        "shell",
        &loc,
        &sb,
        LaunchExtras::default(),
    )
    .expect("host shell composes");
    let joined = spec.argv.join(" ");
    assert!(
        !joined.contains("touch"),
        "host shell must ignore the sandbox override: {joined}"
    );
    assert!(
        joined.contains(&shell_inner(false)),
        "host shell uses the host login shell: {joined}"
    );
}

#[test]
fn host_process_launches_ignore_a_repo_sandbox_shell_override() {
    let cfg = Config::default();
    let loc = GitLoc::from_db("/wt/x", None);
    let job_spec = thegn_core::sandbox::SandboxSpec {
        backend: thegn_core::sandbox::Backend::WinJobObject,
        placement: thegn_core::placement::Placement::Local,
        ..thegn_core::sandbox::SandboxSpec::default()
    };
    let ssh_spec = thegn_core::sandbox::SandboxSpec {
        backend: thegn_core::sandbox::Backend::None,
        placement: thegn_core::placement::Placement::Ssh(
            thegn_core::placement::SshPlacement::plain(
                "example-host".into(),
                22,
                false,
                thegn_core::placement::TransportKind::Ssh,
            ),
        ),
        ..thegn_core::sandbox::SandboxSpec::default()
    };
    for (spec, is_remote) in [(job_spec, false), (ssh_spec, true)] {
        let mut sb = outcome_for(Some(spec), is_remote, None);
        sb.shell = "x&whoami&rem".into();
        let composed = compose_spec(
            &cfg,
            "/wt/x",
            None,
            "shell",
            &loc,
            &sb,
            LaunchExtras::default(),
        )
        .expect("host-process launch composes");
        let joined = composed.argv.join(" ");
        assert!(
            !joined.contains("whoami"),
            "host-process launch must ignore the sandbox shell override: {joined}"
        );
    }
}

#[test]
fn contained_placements_honor_a_quoted_sandbox_shell_override() {
    let cfg = Config::default();
    let loc = GitLoc::from_db("/wt/x", None);
    let k8s_spec = thegn_core::sandbox::SandboxSpec {
        backend: thegn_core::sandbox::Backend::None,
        placement: thegn_core::placement::Placement::K8s(thegn_core::placement::K8sPlacement {
            kubectl: "kubectl".into(),
            context: None,
            namespace: None,
            pod: "pod".into(),
            container: None,
            pod_template: None,
            image: None,
        }),
        worktree: PathBuf::from("/wt/x"),
        ..thegn_core::sandbox::SandboxSpec::default()
    };
    for mut sb in [
        outcome_for(Some(provider_spec_with_transport()), true, None),
        outcome_for(Some(k8s_spec), true, None),
    ] {
        sb.shell = "/bin/bash".into();
        let composed = compose_spec(
            &cfg,
            "/wt/x",
            None,
            "shell",
            &loc,
            &sb,
            LaunchExtras::default(),
        )
        .expect("contained placement composes");
        let joined = composed.argv.join(" ");
        assert!(
            joined.contains("exec /bin/bash -l"),
            "contained placement must honor the sandbox shell override: {joined}"
        );
    }
}

#[test]
fn shell_inner_override_quotes_one_program_token() {
    assert_eq!(shell_inner_override("/bin/zsh"), "exec /bin/zsh -l");
    assert_eq!(
        shell_inner_override("/bin/zsh; touch /tmp/x"),
        "exec '/bin/zsh; touch /tmp/x' -l"
    );
}

#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture: re-run the umask-sensitive test as a bounded child under umask 0"
)]
fn run_with_permissive_umask(test_name: &str, child_env: &str, body: impl FnOnce()) {
    if std::env::var_os(child_env).is_some() {
        body();
        return;
    }
    use std::os::unix::process::CommandExt;
    let executable = std::env::current_exe().expect("test executable path");
    let mut command = std::process::Command::new(executable);
    command
        .args(["--exact", test_name, "--nocapture"])
        .env(child_env, "1");
    // SAFETY: the pre-exec closure only invokes umask, which is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            // SAFETY: this changes only the child process's file-creation mask.
            libc::umask(0);
            Ok(())
        });
    }
    let output = command.output().expect("run permissive-umask child");
    assert!(
        output.status.success(),
        "status={} stdout={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn provider_home_dirs_are_created_owner_only() {
    run_with_permissive_umask(
        "agent::tests::provider_home_dirs_are_created_owner_only",
        "THEGN_PROVIDER_HOME_UMASK_CHILD",
        || {
            use std::os::unix::fs::PermissionsExt;
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("fresh-codex-home");
            ensure_credential_home_dirs(&[(
                "CODEX_HOME".into(),
                dir.to_string_lossy().into_owned(),
            )]);
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "credential home mode {mode:o}");
        },
    );
}

#[cfg(unix)]
#[test]
fn launch_creates_a_bundle_credential_home_owner_only() {
    run_with_permissive_umask(
        "agent::tests::launch_creates_a_bundle_credential_home_owner_only",
        "THEGN_BUNDLE_HOME_UMASK_CHILD",
        || {
            use std::os::unix::fs::PermissionsExt;
            use thegn_core::config::{Bundle, SandboxBackend};
            use thegn_core::store::WorkspaceStore;

            with_temp_state("bundle-cred-home-mode", || {
                let root = tempfile::tempdir().unwrap();
                let worktree = root.path().join("wt");
                std::fs::create_dir_all(&worktree).unwrap();
                let home = root.path().join("bundle-home");
                let wt = worktree.to_string_lossy().into_owned();
                let mut cfg = Config::default();
                cfg.sandbox.enabled = false;
                cfg.sandbox.backend = SandboxBackend::None;
                cfg.sandbox.inject_devshell = false;
                let bundle = Bundle {
                    home: home.to_string_lossy().into_owned(),
                    ..Bundle::default()
                };
                cfg.bundle.insert("home-mode".into(), bundle);
                let db = Db::open().unwrap();
                db.put_worktree("app/wt", "/x/app", &wt, "tg/wt", None, None)
                    .unwrap();
                thegn_core::bundle::set_active(
                    &db,
                    thegn_core::bundle::Bind::Worktree,
                    &wt,
                    None,
                    "home-mode",
                )
                .unwrap();
                drop(db);
                launch_spec_full(&cfg, &wt, None, "shell", false, LaunchExtras::default())
                    .expect("host launch with bundle home");
                let mode = std::fs::metadata(&home).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "bundle credential home mode {mode:o}");
            });
        },
    );
}

#[test]
fn prepare_macos_host_launch_warns_once_for_each_unenforceable_resource_limit() {
    let _state = crate::testenv::IsolatedState::new();
    let mut cfg = Config::default();
    // Host-semantics fixture: a `sealed` profile refuses a host landing.
    cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
    cfg.sandbox.backend = thegn_core::config::SandboxBackend::None;
    cfg.sandbox.limits.memory = Some("4g".into());
    // `none` is an intentional host decision, so `on_missing = fail` must not
    // turn the post-resolution notice into a process-fatal diagnostic.
    cfg.sandbox.on_missing = thegn_core::config::OnMissing::Fail;
    cfg.sandbox
        .volumes
        .insert("/tmp/ignored".into(), "/mnt/ignored".into());
    let loc = GitLoc::from_db("/wt/x", None);
    let out = prepare_sandbox_env_with_selection_on_host_os(
        &cfg,
        Path::new("/repo"),
        "/wt/x",
        &loc,
        None,
        false,
        &thegn_core::sandbox_pin::EnvSelection::none(),
        None,
        thegn_core::sandbox_backend::HostOs::MacOs,
        &[],
    )
    .unwrap();
    assert!(out.spec.is_none());
    assert_eq!(out.backend_label, "host");
    assert_eq!(
        out.warnings
            .iter()
            .filter(|warning| warning.contains("memory limit not enforceable"))
            .count(),
        1
    );
    assert_eq!(
        out.warnings
            .iter()
            .filter(|warning| warning.contains("pids limit not enforceable"))
            .count(),
        1
    );
    // An explicit "none" choice behaves the same as the configured backend.
    let out = prepare_sandbox_env_with_selection_on_host_os(
        &cfg,
        Path::new("/repo"),
        "/wt/x",
        &loc,
        Some("none"),
        false,
        &thegn_core::sandbox_pin::EnvSelection::none(),
        None,
        thegn_core::sandbox_backend::HostOs::MacOs,
        &[],
    )
    .unwrap();
    assert!(out.spec.is_none());
    assert_eq!(
        out.warnings
            .iter()
            .filter(|warning| warning.contains("memory limit not enforceable"))
            .count(),
        1
    );
    assert_eq!(
        out.warnings
            .iter()
            .filter(|warning| warning.contains("pids limit not enforceable"))
            .count(),
        1
    );
}

#[test]
fn disabled_sandbox_auto_backend_skips_host_fallback_notice() {
    let mut cfg = Config::default();
    cfg.sandbox.enabled = false;
    cfg.sandbox.on_missing = thegn_core::config::OnMissing::Fail;
    let loc = GitLoc::from_db("/wt/x", None);
    let out = prepare_sandbox_env(&cfg, Path::new("/repo"), "/wt/x", &loc, None, false, None)
        .expect("disabled sandbox is an intentional host decision");
    assert!(out.spec.is_none());
    assert_eq!(out.backend_label, "host");
    assert!(out.warnings.is_empty());
}

#[test]
fn final_host_fallback_honors_fail_closed_floor_without_a_resolved_candidate() {
    with_temp_state("floor-auto-host", || {
        let _memo_guard = crate::sandbox_fallback_memo::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::sandbox_fallback_memo::reset_for_test();
        let mut cfg = Config::default();
        // Host-semantics fixture: a `sealed` profile refuses a host landing.
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
        // No candidate reaches the pre-ensure floor check; final admission must
        // still enforce this explicit floor on the chain-host landing.
        cfg.sandbox.backend_chain = vec!["host".to_string()];
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::SharedKernel);
        cfg.sandbox.on_floor_miss = thegn_core::config::OnFloorMiss::Fail;
        let loc = GitLoc::from_db("/wt/x", None);
        let error = prepare_sandbox_env(&cfg, Path::new("/repo"), "/wt/x", &loc, None, false, None)
            .unwrap_err();
        assert!(error.to_string().contains("isolation floor"), "{error}");
        assert!(error.to_string().contains("host-process"), "{error}");
        assert!(
            crate::sandbox_fallback_memo::is_empty_for_test(),
            "a fail-closed floor refusal must not be memoized"
        );
    });
}

#[test]
fn explicit_host_does_not_override_fail_closed_floor() {
    with_temp_state("floor-explicit-host", || {
        let mut cfg = Config::default();
        // Host-semantics fixture: a `sealed` profile refuses a host landing.
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Bwrap;
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::SharedKernel);
        cfg.sandbox.on_floor_miss = thegn_core::config::OnFloorMiss::Fail;
        let loc = GitLoc::from_db("/wt/x", None);
        let error = prepare_sandbox_env(
            &cfg,
            Path::new("/repo"),
            "/wt/x",
            &loc,
            Some("host"),
            true,
            None,
        )
        .unwrap_err();
        assert!(error.to_string().contains("isolation floor"), "{error}");
    });
}

#[test]
fn final_host_floor_degrade_reports_the_missed_boundary() {
    with_temp_state("floor-degraded-host", || {
        let mut cfg = Config::default();
        // Host-semantics fixture: a `sealed` profile refuses a host landing.
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::None;
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::SharedKernel);
        cfg.sandbox.on_floor_miss = thegn_core::config::OnFloorMiss::Degrade;
        let loc = GitLoc::from_db("/wt/x", None);
        let outcome =
            prepare_sandbox_env(&cfg, Path::new("/repo"), "/wt/x", &loc, None, false, None)
                .unwrap();
        assert!(outcome.spec.is_none());
        assert!(
            outcome
                .warnings
                .iter()
                .any(|w| w.contains("isolation floor") && w.contains("host-process"))
        );
    });
}

#[test]
fn bare_remote_ssh_honors_fail_closed_floor() {
    with_temp_state("floor-remote-host", || {
        let mut cfg = Config::default();
        // Host-semantics fixture: a `sealed` profile refuses a host landing.
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::None;
        cfg.sandbox.isolation_floor = Some(thegn_core::config::IsolationFloor::SharedKernel);
        cfg.sandbox.on_floor_miss = thegn_core::config::OnFloorMiss::Fail;
        let target = SshTarget::plain("example.invalid".into(), 22, false);
        let location = GitLoc::remote_db_string_for(&target, "/remote/worktree");
        let loc = GitLoc::from_db("/host/worktree", Some(&location));
        let error = prepare_sandbox_env(
            &cfg,
            Path::new("/repo"),
            "/host/worktree",
            &loc,
            None,
            false,
            None,
        )
        .unwrap_err();
        assert!(error.to_string().contains("isolation floor"), "{error}");
    });
}

#[test]
fn prepare_remote_ssh_carries_exact_target_for_route_credential() {
    let _state = crate::testenv::IsolatedState::new();
    let mut cfg = Config::default();
    // Host-semantics fixture: a `sealed` profile refuses a host landing.
    cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
    cfg.sandbox.backend = thegn_core::config::SandboxBackend::None;
    let target = SshTarget {
        host: "alice@build.example".into(),
        port: 2222,
        forward_agent: false,
        ssh_config: Some("/host/ssh-config".into()),
        jump_host: Some("bastion".into()),
        identity: Some("/host/key".into()),
        extra_args: vec!["-o".into(), "IdentitiesOnly=yes".into()],
    };
    let location = GitLoc::remote_db_string_for(&target, "/remote/worktree");
    let loc = GitLoc::from_db("/host/worktree", Some(&location));
    let out = prepare_sandbox_env(
        &cfg,
        Path::new("/repo"),
        "/host/worktree",
        &loc,
        None,
        false,
        None,
    )
    .unwrap();
    assert_eq!(out.route_ssh_target, Some(target));
}

// Regression (fc68338 merge dropped `choice_is_explicit`): a fresh wizard
// pick of "host"/"none" must override a NON-"auto" config backend (e.g.
// `backend = "bwrap"`) and drop to the host shell. A non-explicit relaunch
// value must NOT — config still wins — so the two callers stay distinct.
#[test]
fn explicit_host_pick_overrides_nonauto_config() {
    let mut cfg = Config::default();
    // Host-semantics fixture: a `sealed` profile refuses a host landing.
    cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
    cfg.sandbox.backend = thegn_core::config::SandboxBackend::Bwrap;
    let loc = GitLoc::from_db("/wt/x", None);
    // Fresh wizard pick (explicit) → host wins over the bwrap config.
    let out = prepare_sandbox_env(
        &cfg,
        Path::new("/repo"),
        "/wt/x",
        &loc,
        Some("host"),
        true,
        None,
    )
    .unwrap();
    assert!(out.spec.is_none(), "explicit host pick must drop to host");
    assert_eq!(out.backend_label, "host");
    // Non-explicit relaunch value against a non-"auto" config: config wins
    // (historical "explicit config beats stale DB"). bwrap may be unavailable
    // in CI, so only assert it did NOT silently become the host shell.
    let out = prepare_sandbox_env(
        &cfg,
        Path::new("/repo"),
        "/wt/x",
        &loc,
        Some("host"),
        false,
        None,
    );
    if let Ok(o) = out {
        assert_ne!(
            o.backend_label, "host",
            "non-explicit host must not beat bwrap config"
        );
    } // Err (bwrap unavailable) is acceptable — still not a host drop.
}

#[test]
fn selected_env_with_no_table_halts_or_degrades_loudly() {
    // Regression ("machine0 silently fell back to local bwrap"): selecting an env
    // that has no `[env.<name>]` table must NOT open a silent local shell.
    // Any failover mode ⇒ Err(SandboxHalt); only an explicit host policy ⇒ Ok,
    // with `degraded_from_provider` set so the notification/status/sidebar fire.
    with_temp_state("prep-phantom-env", || {
        let loc = GitLoc::from_db("/wt/x", None);

        // Default failover ("halt") ⇒ the dropped selection halts.
        let cfg = Config::default();
        let err = prepare_sandbox_env(
            &cfg,
            Path::new("/repo"),
            "/wt/x",
            &loc,
            None,
            false,
            Some("ghost"),
        )
        .expect_err("a phantom env selection halts when failover is off");
        let halt = err
            .downcast_ref::<crate::agent::SandboxHalt>()
            .expect("the error is a SandboxHalt");
        assert_eq!(halt.env_name, "ghost");

        // failover = auto is not permission to bypass a requested env (THE-418):
        // the dropped selection still halts rather than opening a host shell.
        let mut cfg = Config::default();
        cfg.sandbox.failover = thegn_core::config::FailoverMode::Auto;
        let err = prepare_sandbox_env(
            &cfg,
            Path::new("/repo"),
            "/wt/x",
            &loc,
            None,
            false,
            Some("ghost"),
        )
        .expect_err("auto failover no longer degrades a dropped selection");
        assert!(err.downcast_ref::<crate::agent::SandboxHalt>().is_some());

        // An explicit local host policy is a deliberate host decision: degrade,
        // but LOUDLY (degraded flag set) so the notification fires.
        let mut cfg = Config::default();
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::None;
        // An explicit host policy under the compatibility profile (`sealed` refuses the host).
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        let out = prepare_sandbox_env(
            &cfg,
            Path::new("/repo"),
            "/wt/x",
            &loc,
            None,
            false,
            Some("ghost"),
        )
        .expect("an explicit host policy degrades rather than halting");
        assert!(
            out.degraded_from_provider,
            "the dropped selection is flagged degraded so the notification fires"
        );
    });
}

#[test]
fn sealed_hint_unresolved_env_uses_sealed_refusal_route() {
    with_temp_state("sealed-unresolved-env", || {
        let mut cfg = Config::default();
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Sealed;
        let loc = GitLoc::from_db("/wt/x", None);
        let err = prepare_sandbox_env(
            &cfg,
            Path::new("/repo"),
            "/wt/x",
            &loc,
            None,
            false,
            Some("ghost"),
        )
        .expect_err("a phantom env selection under sealed halts without host escape");
        let halt = err
            .downcast_ref::<crate::agent::SandboxHalt>()
            .expect("the error is a SandboxHalt");
        assert!(
            halt.sealed_home,
            "sealed profile refusals use the sealed route"
        );
        let message = halt.to_string();
        assert!(
            message.contains("thegn sandbox profile set standard"),
            "{message}"
        );
        assert!(!message.contains("run on host"), "{message}");
    });
}

// H1: E2E launch_spec test — backend="none" → host fallback path.
#[test]
fn launch_spec_none_backend_produces_valid_spec() {
    with_temp_state("launch-spec-none", || {
        let mut cfg = cfg_with(&[("claude", "claude --foo")], &[]);
        // Host-semantics fixture: a `sealed` profile refuses a host landing.
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::None;
        let worktree = std::env::temp_dir().join(format!("tg-ls-none-{}", std::process::id()));
        let spec = launch_spec(&cfg, &worktree.to_string_lossy(), None, "shell").unwrap();
        // Host fallback must use the login shell.
        assert!(spec.argv.join(" ").contains("sh"), "argv: {:?}", spec.argv);
        // cwd must point into the worktree.
        assert_eq!(spec.cwd, Some(worktree.clone()));
        // THEGN_WORKTREE must be injected.
        assert!(
            spec.env
                .iter()
                .any(|(k, v)| k == "THEGN_WORKTREE"
                    && v == &worktree.to_string_lossy().to_string()),
            "THEGN_WORKTREE missing from env"
        );
    });
}

#[test]
fn inject_devshell_host_prepends_path_and_merges_vars() {
    let dev = devenv::Devshell {
        path: Some("/nix/store/tools/bin".into()),
        vars: vec![
            ("THEGN_YAZI_BIN".into(), "/nix/store/yz/bin/yazi".into()),
            // A var the user already set on the pane must NOT be clobbered.
            ("KEEP_ME".into(), "from-devshell".into()),
        ],
    };
    let mut spec = LaunchSpec {
        argv: vec!["sh".into()],
        cwd: None,
        env: vec![("KEEP_ME".to_string(), "user-set".to_string())],
        secret_env_file: None,
        backend: "host".into(),
        warnings: vec![],
        degraded: false,
        remote: false,
        provider_sandbox: false,
    };
    // `inject_devshell_host` prepends to the *process* PATH, so set a known
    // base under the env guard. Without restoring it, `/usr/bin:/bin` would
    // leak to every later test, dropping git/the toolchain (under /nix/store
    // in the dev shell) out of PATH and breaking anything that shells out.
    let _env = crate::testenv::EnvVarGuard::set(&[("PATH", "/usr/bin:/bin")]);
    inject_devshell_host(&mut spec, &dev);

    let path = spec.env.iter().find(|(k, _)| k == "PATH").map(|(_, v)| v);
    assert_eq!(
        path.map(String::as_str),
        Some("/nix/store/tools/bin:/usr/bin:/bin"),
        "devShell PATH must be prepended to the existing PATH"
    );
    // Only one PATH entry (any prior was replaced, not duplicated).
    assert_eq!(spec.env.iter().filter(|(k, _)| k == "PATH").count(), 1);
    // New var injected; pre-existing var preserved (not overwritten).
    assert_eq!(
        spec.env
            .iter()
            .find(|(k, _)| k == "THEGN_YAZI_BIN")
            .map(|(_, v)| v.as_str()),
        Some("/nix/store/yz/bin/yazi")
    );
    assert_eq!(
        spec.env
            .iter()
            .find(|(k, _)| k == "KEEP_ME")
            .map(|(_, v)| v.as_str()),
        Some("user-set"),
        "a var the user already set must not be clobbered"
    );
}

/// THE-91: the bundle's legacy per-provider account carve folds a credential
/// home (`CODEX_HOME = ~/.codex`) into the host pane env AFTER `compose_spec`
/// applied `[[agents]].env`. A `pipeline-*` agent that relocates that home to a
/// headless-capable config dir must keep it, or its sandbox/approval settings
/// never load and the worker dies unable to write.
#[test]
fn agent_entry_env_is_not_clobbered_by_the_host_env_fold() {
    let reserved: std::collections::BTreeMap<String, String> =
        [("CODEX_HOME".to_string(), "/pipeline/codex-home".to_string())].into();
    let mut env = vec![
        ("THEGN_WORKTREE".to_string(), "/wt".to_string()),
        // What `compose_spec` applied last from the entry.
        ("CODEX_HOME".to_string(), "/pipeline/codex-home".to_string()),
    ];

    extend_reserving(
        &mut env,
        vec![
            ("CODEX_HOME".to_string(), "/home/u/.codex".to_string()),
            (
                "CLAUDE_CONFIG_DIR".to_string(),
                "/home/u/.claude".to_string(),
            ),
        ],
        Some(&reserved),
    );

    // The reserved key is not re-appended, so the entry's value still wins.
    assert_eq!(
        env.iter().filter(|(k, _)| k == "CODEX_HOME").count(),
        1,
        "the fold must not append over a key the agent entry declares"
    );
    assert_eq!(
        env.iter()
            .find(|(k, _)| k == "CODEX_HOME")
            .map(|(_, v)| v.as_str()),
        Some("/pipeline/codex-home")
    );
    // Everything the entry does NOT claim still rides through.
    assert_eq!(
        env.iter()
            .find(|(k, _)| k == "CLAUDE_CONFIG_DIR")
            .map(|(_, v)| v.as_str()),
        Some("/home/u/.claude")
    );
}

#[test]
fn extend_reserving_without_an_agent_entry_folds_everything() {
    let mut env = vec![("THEGN_WORKTREE".to_string(), "/wt".to_string())];
    extend_reserving(
        &mut env,
        vec![("CODEX_HOME".to_string(), "/home/u/.codex".to_string())],
        None,
    );
    assert_eq!(
        env.iter()
            .find(|(k, _)| k == "CODEX_HOME")
            .map(|(_, v)| v.as_str()),
        Some("/home/u/.codex"),
        "a bare harness launch has no entry env to protect"
    );
}

/// The sandbox half of THE-91: `env_overrides` become `export KEY='…'` lines
/// inside the wrap script, which runs after the pane's process env is set — so
/// they clobber `[[agents]].env` just as the host fold did.
#[test]
fn agent_entry_env_is_not_clobbered_by_sandbox_overrides() {
    let reserved: std::collections::BTreeMap<String, String> =
        [("CODEX_HOME".to_string(), "/pipeline/codex-home".to_string())].into();
    let mut overrides: std::collections::HashMap<String, String> = [
        ("CODEX_HOME".to_string(), "/home/u/.codex".to_string()),
        ("SCCACHE_DIR".to_string(), "/cache/sccache".to_string()),
    ]
    .into();

    reserve_sandbox_overrides(&mut overrides, Some(&reserved));

    assert!(
        !overrides.contains_key("CODEX_HOME"),
        "a key the agent entry declares must not be re-exported inside the sandbox"
    );
    assert_eq!(
        overrides.get("SCCACHE_DIR").map(String::as_str),
        Some("/cache/sccache"),
        "unclaimed overrides still apply"
    );
}

#[test]
fn reserve_sandbox_overrides_without_an_agent_entry_keeps_everything() {
    let mut overrides: std::collections::HashMap<String, String> =
        [("CODEX_HOME".to_string(), "/home/u/.codex".to_string())].into();
    reserve_sandbox_overrides(&mut overrides, None);
    assert_eq!(
        overrides.get("CODEX_HOME").map(String::as_str),
        Some("/home/u/.codex")
    );
}

/// Reserving a credential-home key must redirect the sandbox carve, not remove
/// it: under a read-only $HOME an unmounted home makes the harness die before
/// its first turn.
#[test]
fn reserved_credential_home_is_carved_at_the_entrys_own_path() {
    let mut eff = thegn_core::agent_task::EffectiveAgent {
        name: "pipeline-coder".into(),
        command: "codex".into(),
        harness: "codex".into(),
        model: None,
        params: Default::default(),
        env: Default::default(),
        permissions: vec![],
        route_via_proxy: false,
    };
    eff.env
        .insert("CODEX_HOME".into(), "/home/u/.thegn/codex-pipeline".into());
    // An absolute non-provider path must not become a credential-home mount.
    eff.env.insert("RUST_LOG".into(), "debug".into());
    eff.env
        .insert("XDG_CACHE_HOME".into(), "/tmp/agent-cache".into());

    let mounts = provider_home_mounts(Some(&eff));
    assert_eq!(
        mounts,
        vec![(
            "/home/u/.thegn/codex-pipeline".to_string(),
            "/home/u/.thegn/codex-pipeline".to_string()
        )],
        "only the provider home is carved, path-preserving"
    );
}

#[test]
fn remote_agent_pane_does_not_receive_a_host_provider_home() {
    let host_home = "/home/u/.thegn/codex-pipeline";
    let mut cfg = cfg_with(&[("codex", "codex")], &[]);
    cfg.agents[0]
        .env
        .insert("CODEX_HOME".into(), host_home.into());
    cfg.agents[0].env.insert("RUST_LOG".into(), "debug".into());
    let effective = thegn_core::agent_task::effective_agent_with(&cfg, "codex", None, &[], false)
        .expect("configured agent resolves");
    let agent_env = expand_agent_provider_home_env(effective.expanded_env());
    let mut remote_sandbox = provider_spec_with_transport();
    remote_sandbox
        .env_overrides
        .insert("CODEX_HOME".into(), host_home.into());
    reserve_sandbox_overrides(&mut remote_sandbox.env_overrides, Some(&effective.env));
    apply_agent_provider_home_exports(&mut remote_sandbox, &agent_env);

    assert!(!remote_sandbox.env_overrides.contains_key("CODEX_HOME"));
    assert!(
        remote_sandbox
            .mounts
            .iter()
            .all(|mount| mount.dest != host_home)
    );
    let remote = outcome_for(Some(remote_sandbox), true, None);
    let remote_spec = compose_spec(
        &cfg,
        "/wt/x",
        None,
        "codex",
        &GitLoc::from_db("/wt/x", None),
        &remote,
        LaunchExtras::default(),
    )
    .expect("remote pane composes");
    let remote_argv = remote_spec.argv.join(" ");
    assert!(
        !remote_argv.contains(host_home),
        "remote argv: {remote_argv}"
    );
    assert!(!remote_spec.env.iter().any(|(key, _)| key == "CODEX_HOME"));
    assert!(
        remote_spec
            .env
            .contains(&("RUST_LOG".into(), "debug".into()))
    );

    let mut local_sandbox = provider_spec_without_transport();
    local_sandbox.placement = thegn_core::placement::Placement::Local;
    local_sandbox
        .env_overrides
        .insert("CODEX_HOME".into(), host_home.into());
    reserve_sandbox_overrides(&mut local_sandbox.env_overrides, Some(&effective.env));
    apply_agent_provider_home_exports(&mut local_sandbox, &agent_env);
    assert_eq!(
        local_sandbox
            .env_overrides
            .get("CODEX_HOME")
            .map(String::as_str),
        Some(host_home)
    );
    let local_mounts = provider_home_mounts_from_env(&agent_env);
    for (host, dest) in local_mounts {
        local_sandbox.mounts.push(thegn_core::sandbox::Mount {
            host,
            dest,
            ro: false,
            cache: false,
        });
    }
    let local = outcome_for(Some(local_sandbox), false, None);
    let local_spec = compose_spec(
        &cfg,
        "/wt/x",
        None,
        "codex",
        &GitLoc::from_db("/wt/x", None),
        &local,
        LaunchExtras::default(),
    )
    .expect("local pane composes");
    assert!(
        local_spec
            .env
            .contains(&("CODEX_HOME".into(), host_home.into()))
    );
    assert!(
        local_spec
            .env
            .contains(&("RUST_LOG".into(), "debug".into()))
    );
    assert!(
        local
            .spec
            .as_ref()
            .is_some_and(|spec| spec.mounts.iter().any(|mount| mount.dest == host_home))
    );
}

#[test]
fn provider_home_mounts_ignores_relative_and_absent_entries() {
    assert!(provider_home_mounts(None).is_empty());

    let mut eff = thegn_core::agent_task::EffectiveAgent {
        name: "x".into(),
        command: "codex".into(),
        harness: "codex".into(),
        model: None,
        params: Default::default(),
        env: Default::default(),
        permissions: vec![],
        route_via_proxy: false,
    };
    // A relative value is not a carvable path.
    eff.env.insert("CODEX_HOME".into(), ".codex".into());
    assert!(provider_home_mounts(Some(&eff)).is_empty());
}

#[test]
fn provider_home_mounts_expands_tilde_before_selecting_mounts() {
    let mut eff = thegn_core::agent_task::EffectiveAgent {
        name: "x".into(),
        command: "codex".into(),
        harness: "codex".into(),
        model: None,
        env: Default::default(),
        permissions: vec![],
        route_via_proxy: false,
        params: Default::default(),
    };
    eff.env.insert("CODEX_HOME".into(), "~/.codex-work".into());

    let expanded = thegn_core::util::expand_tilde("~/.codex-work");
    assert_eq!(
        provider_home_mounts(Some(&eff)),
        vec![(expanded.clone(), expanded)]
    );
}

#[test]
fn provider_home_creation_plan_and_agent_export_share_the_expanded_path() {
    let value = thegn_core::util::expand_tilde("~/.codex-work");
    let env = vec![
        ("CODEX_HOME".into(), value.clone()),
        ("XDG_CACHE_HOME".into(), "/tmp/agent-cache".into()),
    ];
    let mut spec = thegn_core::sandbox::SandboxSpec {
        backend: thegn_core::sandbox::Backend::Podman,
        name: "thegn-test".into(),
        worktree: PathBuf::from("/worktree"),
        ..Default::default()
    };

    apply_agent_provider_home_env(&mut spec, &env);

    assert_eq!(
        spec.mounts,
        vec![thegn_core::sandbox::Mount {
            host: value.clone(),
            dest: value.clone(),
            ro: false,
            cache: false,
        }],
        "the provider home is in the OCI creation mount plan"
    );
    assert_eq!(
        spec.env_overrides.get("CODEX_HOME").map(String::as_str),
        Some(value.as_str()),
        "the executed agent receives the same expanded provider home"
    );
    assert!(
        !spec.env_overrides.contains_key("XDG_CACHE_HOME"),
        "unrelated agent env is not exported as a provider-home override"
    );
    let argv = thegn_core::sandbox::enter_argv(&spec, "codex").unwrap();
    let command = argv.join(" ");
    let export = format!("export CODEX_HOME='{value}'");
    let export_at = command
        .find(&export)
        .expect("provider home export in OCI command");
    let agent_at = command
        .find("exec codex")
        .expect("agent exec in OCI command");
    assert!(
        export_at < agent_at,
        "the container shell exports the provider home before executing the agent"
    );
}

#[test]
fn credential_gate_refuses_agents_only_for_unbound_or_ambiguous_overlays() {
    use thegn_core::store::WorkspaceStore;
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open_memory().unwrap();
    let checkout = |name: &str| {
        let path = dir.path().join(name);
        std::fs::create_dir_all(path.join(".git")).unwrap();
        path.to_string_lossy().into_owned()
    };
    let mut cfg = cfg_with(&[("codex", "codex")], &[]);
    assert!(thegn_core::account::provider_for(&cfg, "codex").is_some());
    cfg.workspace
        .entry("foo".into())
        .or_default()
        .accounts
        .insert("codex".into(), "work".into());
    // A stale (deleted) registration holds `foo`; the real repo is `foo-2`.
    let gone = dir.path().join("gone/foo").to_string_lossy().into_owned();
    db.slug_for_repo(&gone, "foo").unwrap();
    let real = checkout("code/foo");
    assert_eq!(db.slug_for_repo(&real, "foo").unwrap(), "foo-2");
    // THE-515: a basename key alone never grants trusted authority.
    let error = credential_overlay_gate(&cfg, &db, "foo-2", "codex").unwrap_err();
    assert!(format!("{error:#}").contains("repo_path"), "{error:#}");
    // Bound to the real checkout, the stale row does not block.
    cfg.workspace.get_mut("foo").unwrap().repo_path = Some(real.clone());
    credential_overlay_gate(&cfg, &db, "foo-2", "codex").expect("stale row must not block");
    // A second LIVE checkout named `foo` does not confuse a bound block.
    let other = checkout("other/foo");
    db.slug_for_repo(&other, "foo").unwrap();
    credential_overlay_gate(&cfg, &db, "foo-2", "codex").expect("a bound block is unambiguous");
    // Shells always launch, even with the block unbound.
    cfg.workspace.get_mut("foo").unwrap().repo_path = None;
    credential_overlay_gate(&cfg, &db, "foo-2", "shell").expect("a shell always launches");
}

#[cfg(unix)]
#[test]
fn credential_gate_refuses_lossy_registry_path_with_symlink_bound_credentials() {
    use std::os::unix::fs::symlink;
    use thegn_core::store::WorkspaceStore;

    let dir = tempfile::tempdir().unwrap();
    let checkout = dir.path().join("repos").join("foo\u{fffd}");
    std::fs::create_dir_all(checkout.join(".git")).unwrap();
    let link = dir.path().join("links").join("work");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    symlink(&checkout, &link).unwrap();

    let db = Db::open_memory().unwrap();
    let registered = checkout.to_string_lossy().into_owned();
    db.slug_for_repo(&registered, "foo").unwrap();
    let mut cfg = cfg_with(&[("codex", "codex")], &[]);
    cfg.workspace
        .entry("work".into())
        .or_default()
        .accounts
        .insert("codex".into(), "work-account".into());
    cfg.workspace.get_mut("work").unwrap().repo_path = Some(link.to_string_lossy().into_owned());
    // THE-3504: the symlinked binding matches only through the identity
    // captured at config admission, so capture it as admission would.
    thegn_core::workspace_overlay::normalize_repo_paths(
        &mut cfg.workspace,
        &thegn_core::config::PathExpansionContext::from_home(dir.path().to_path_buf()),
    );
    thegn_core::workspace_overlay::capture_repo_identities(&mut cfg.workspace);

    let error = credential_overlay_gate(&cfg, &db, "foo", "codex").unwrap_err();
    assert!(
        format!("{error:#}").contains("agent launch refused"),
        "{error:#}"
    );
    assert!(
        format!("{error:#}").contains("replacement character"),
        "{error:#}"
    );
}

/// THE-440: a permissioned launch through the real daemon seam (`command_for`
/// → `launch_spec_full`) never reads or writes the repository tree. The grant
/// rides the process argv as the harness's command-scoped `--settings` layer,
/// so repository-controlled redirects (a final `settings.local.json` symlink
/// to a missing outside target, a symlinked `.claude` directory, a FIFO leaf
/// that would block any read) have nothing to act on; `git status` is
/// byte-identical; concurrent launches with different stage policies each
/// carry only their own grant; and a shell re-parse of the command yields the
/// exact JSON, token for token.
#[cfg(unix)]
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture: blocking git/sh waits build the repo and re-parse the command"
)]
fn permissioned_launch_is_command_scoped_and_never_touches_the_repository() {
    use crate::daemon::agent_open::command_for;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt, symlink};
    use thegn_core::store::WorkspaceStore;

    with_temp_state("the440-perm-seam", || {
        // Initialize the isolated database schema before concurrent launch
        // resolution opens independent handles to read the saved override.
        thegn_core::db::Db::open().expect("initialize isolated launch database");
        let root = std::env::temp_dir().join(format!("tg-the440-perm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root); // best-effort: test cleanup: stale scratch from a prior run
        let outside = root.join("outside");
        std::fs::create_dir_all(outside.join("claude-dir")).unwrap();

        let git = |dir: &Path, args: &[&str]| -> Vec<u8> {
            let out = thegn_core::util::git_cmd(dir)
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.invalid",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            out.stdout
        };
        let repo = |name: &str, setup: &dyn Fn(&Path)| -> PathBuf {
            let wt = root.join(name);
            std::fs::create_dir_all(&wt).unwrap();
            git(&wt, &["init", "-q", "-b", "main"]);
            std::fs::write(wt.join("README"), "x\n").unwrap();
            setup(&wt);
            git(&wt, &["add", "-A"]);
            git(&wt, &["commit", "-q", "-m", "fixture"]);
            wt
        };
        // (a) tracked final-leaf symlink to a MISSING outside target.
        let missing = outside.join("missing.json");
        let wt_leaf = repo("leaf-symlink", &|wt| {
            std::fs::create_dir_all(wt.join(".claude")).unwrap();
            symlink(&missing, wt.join(".claude/settings.local.json")).unwrap();
        });
        // (b) tracked `.claude` directory symlink to an outside directory.
        let wt_dir = repo("dir-symlink", &|wt| {
            symlink(outside.join("claude-dir"), wt.join(".claude")).unwrap();
        });
        // (c) a FIFO leaf (untracked): any read by the launch would block.
        let wt_fifo = repo("fifo-leaf", &|wt| {
            std::fs::create_dir_all(wt.join(".claude")).unwrap();
            std::fs::write(wt.join(".claude/keep"), "").unwrap();
        });
        let fifo = wt_fifo.join(".claude/settings.local.json");
        let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        // (d) the user's own settings: deny rules, hooks, unknown keys.
        let user_bytes = b"{\n  \"permissions\": { \"allow\": [\"Old\"], \"deny\": [\"Bash(rm:*)\"] },\n  \"hooks\": { \"Stop\": [] },\n  \"x-unknown\": 1\n}\n";
        let wt_user = repo("user-settings", &|wt| {
            std::fs::create_dir_all(wt.join(".claude")).unwrap();
            std::fs::write(wt.join(".claude/settings.local.json"), user_bytes).unwrap();
        });
        let worktrees = [&wt_leaf, &wt_dir, &wt_fifo, &wt_user];

        // launch_spec_full reads the saved sandbox override through the state
        // store. Seed this fixture through the same migrated store API used by
        // the other launch tests so the permissioned launch reaches its argv
        // assertions instead of failing on an absent `worktrees` table.
        let db = Db::open().unwrap();
        for (index, worktree) in worktrees.iter().enumerate() {
            let worktree = worktree.to_string_lossy();
            db.put_worktree(
                &format!("app/wt-{index}"),
                "/x/app",
                &worktree,
                "tg/wt",
                None,
                None,
            )
            .unwrap();
        }

        let mut cfg = cfg_with(&[("worker", "claude")], &[]);
        cfg.agents[0].permissions = vec!["Read".into()];
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::None;
        cfg.sandbox.inject_devshell = false;
        // Host-semantics fixture: a `sealed` profile refuses a host landing.
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        for (name, perms, harness) in [
            ("code", vec!["Edit", "Bash(cargo test:*)"], None),
            ("review", vec!["Read", "Bash(echo 'a' \"$(id)\")"], None),
            ("fanout", vec!["Read"], Some("pi")),
        ] {
            cfg.pipeline
                .stages
                .push(thegn_core::config_pipeline::PipelineStage {
                    name: name.into(),
                    agent: "worker".into(),
                    harness: harness.map(str::to_string),
                    permissions: perms.into_iter().map(str::to_string).collect(),
                    prompt: "x".into(),
                    ..Default::default()
                });
        }
        let grant = |stage: &str| -> String {
            let allow = &cfg.pipeline.stage(stage).unwrap().permissions;
            serde_json::json!({ "permissions": { "allow": allow } }).to_string()
        };

        let status = |wt: &Path| git(wt, &["status", "--porcelain=v1", "-z", "--ignored"]);
        let before: Vec<Vec<u8>> = worktrees.iter().map(|wt| status(wt)).collect();
        let outside_listing = |p: &Path| -> Vec<String> {
            let mut v: Vec<String> = walkdir_names(p);
            v.sort();
            v
        };
        let outside_before = outside_listing(&outside);

        let launch = |wt: &Path, stage: &str| -> LaunchSpec {
            let cmd = command_for(&cfg, "worker", "do it", true, None, false, Some(stage))
                .expect("claude grants command-scoped");
            launch_spec_full(
                &cfg,
                &wt.to_string_lossy(),
                None,
                "worker",
                true,
                LaunchExtras {
                    cmd_override: Some(&cmd),
                    prompt: Some("do it"),
                    stage: Some(stage),
                    ..Default::default()
                },
            )
            .expect("launch resolves")
        };

        // Concurrent launches with different policies on every worktree.
        std::thread::scope(|s| {
            let handles: Vec<_> = worktrees
                .iter()
                .flat_map(|wt| {
                    ["code", "review"].map(|stage| {
                        let launch = &launch;
                        s.spawn(move || (stage, launch(wt, stage)))
                    })
                })
                .collect();
            for h in handles {
                let (stage, spec) = h.join().unwrap();
                let other = if stage == "code" { "review" } else { "code" };
                let argv = spec.argv.join("\n");
                assert!(
                    argv.contains(&thegn_core::util::sh_quote(&grant(stage))),
                    "{stage}: its own grant rides the argv: {argv}"
                );
                assert!(
                    !argv.contains(&grant(other)),
                    "{stage}: never another launch's grant"
                );
            }
        });

        // Resume and continue carry the same grant; an unattestable harness
        // (the pi stage) refuses rather than dropping it.
        // A headless resume needs a prompt (THE-3409); it rides inside the
        // template, so the grant still ends the command.
        for (prompt, resume, cont) in [("carry on", Some("abc-123"), false), ("", None, true)] {
            let cmd =
                command_for(&cfg, "worker", prompt, true, resume, cont, Some("code")).unwrap();
            assert!(
                cmd.ends_with(&format!(
                    " --settings {}",
                    thegn_core::util::sh_quote(&grant("code"))
                )),
                "{cmd}"
            );
        }
        let err = command_for(&cfg, "worker", "do it", true, None, false, Some("fanout"))
            .expect_err("pi cannot take a command-scoped grant");
        assert!(err.to_string().contains("permission policy hold"), "{err}");

        // A real shell parses the command back to the exact argv.
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let args_out = root.join("args");
        std::fs::write(
            bin.join("claude"),
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\0' \"$a\"; done > \"$ARGS_OUT\"\n",
        )
        .unwrap();
        std::fs::set_permissions(bin.join("claude"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let cmd = command_for(&cfg, "worker", "do it", true, None, false, Some("review")).unwrap();
        let ok = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&cmd)
            .current_dir(&wt_user)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("ARGS_OUT", &args_out)
            .status()
            .unwrap();
        assert!(ok.success());
        let raw = std::fs::read(&args_out).unwrap();
        let tokens: Vec<String> = raw
            .split(|b| *b == 0)
            .filter(|t| !t.is_empty())
            .map(|t| String::from_utf8(t.to_vec()).unwrap())
            .collect();
        assert_eq!(
            tokens,
            vec![
                "-p".to_string(),
                "do it".into(),
                "--output-format".into(),
                "stream-json".into(),
                "--verbose".into(),
                "--permission-mode".into(),
                "acceptEdits".into(),
                "--setting-sources".into(),
                "user".into(),
                "--settings".into(),
                grant("review"),
            ]
        );

        // Nothing moved: the repository trees, the outside targets, the FIFO,
        // and the user's own settings bytes.
        let after: Vec<Vec<u8>> = worktrees.iter().map(|wt| status(wt)).collect();
        assert_eq!(before, after, "git status must be byte-identical");
        assert!(!missing.exists(), "a dangling redirect was never followed");
        assert_eq!(outside_listing(&outside), outside_before);
        assert!(
            std::fs::symlink_metadata(&fifo)
                .unwrap()
                .file_type()
                .is_fifo()
        );
        assert_eq!(
            std::fs::read(wt_user.join(".claude/settings.local.json")).unwrap(),
            user_bytes
        );
        std::fs::remove_dir_all(&root).unwrap();
    });
}

/// Every path under `dir` (relative), not following symlinks.
#[cfg(unix)]
fn walkdir_names(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            out.push(p.strip_prefix(dir).unwrap().to_string_lossy().into_owned());
            if std::fs::symlink_metadata(&p).unwrap().is_dir() {
                stack.push(p);
            }
        }
    }
    out
}

#[test]
fn default_floor_refuses_runtimeless_auto_host_chain() {
    with_temp_state("default-floor-runtimeless", || {
        let mut cfg = Config::default();
        // Host-semantics fixture: a `sealed` profile refuses a host landing.
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
        cfg.sandbox.backend_chain = vec!["wsl".into(), "host".into()];
        let worktree = std::env::temp_dir().join(format!("tg-floor-refuse-{}", std::process::id()));
        let error = launch_spec(&cfg, &worktree.to_string_lossy(), None, "shell")
            .expect_err("the default floor must refuse chain-host execution");
        assert!(error.to_string().contains("isolation floor"), "{error:#}");
    });
}

#[test]
fn default_floor_skips_deliberate_host_choices() {
    with_temp_state("default-floor-host-choice", || {
        let mut cfg = Config::default();
        // Host-semantics fixture: a `sealed` profile refuses a host landing.
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        // The forced-host stage below prints the no-backend notice; the built-in
        // `fail` policy would turn it into a process exit.
        cfg.sandbox.on_missing = thegn_core::config::OnMissing::Warn;
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::None;
        let none_worktree =
            std::env::temp_dir().join(format!("tg-floor-none-{}", std::process::id()));
        let none = launch_spec(&cfg, &none_worktree.to_string_lossy(), None, "shell").unwrap();
        assert_eq!(none.backend, "host");

        cfg.sandbox.backend = thegn_core::config::SandboxBackend::Auto;
        cfg.sandbox.enabled = false;
        let disabled_worktree =
            std::env::temp_dir().join(format!("tg-floor-disabled-{}", std::process::id()));
        let disabled =
            launch_spec(&cfg, &disabled_worktree.to_string_lossy(), None, "shell").unwrap();
        assert_eq!(disabled.backend, "host");

        cfg.sandbox.enabled = true;
        cfg.sandbox.backend_chain = vec!["wsl".into(), "host".into()];
        let pinned_worktree =
            std::env::temp_dir().join(format!("tg-floor-pinned-{}", std::process::id()));
        let pinned = pinned_worktree.to_string_lossy().into_owned();
        request_force_host(&pinned);
        let result = launch_spec(&cfg, &pinned, None, "shell");
        clear_force_host(&pinned);
        assert_eq!(result.unwrap().backend, "host");
    });
}

#[test]
fn explicit_floor_beats_deliberate_host() {
    with_temp_state("explicit-floor-host-choice", || {
        let cfg = Config {
            sandbox: thegn_core::config::SandboxConfig {
                enabled: false,
                isolation_floor: Some(thegn_core::config::IsolationFloor::SharedKernel),
                on_floor_miss: thegn_core::config::OnFloorMiss::Fail,
                ..Default::default()
            },
            ..Default::default()
        };
        let worktree =
            std::env::temp_dir().join(format!("tg-floor-explicit-{}", std::process::id()));
        let error = launch_spec(&cfg, &worktree.to_string_lossy(), None, "shell")
            .expect_err("an explicit floor must apply to disabled sandbox host execution");
        assert!(error.to_string().contains("isolation floor"), "{error:#}");
    });
}

#[test]
fn compose_guard_protects_host_credentials_sockets_state_runtime_and_extra_paths() {
    let state = crate::testenv::IsolatedState::with_runtime_dir();
    let home = state.root();
    let runtime = state.root();
    let extra = state.root().join("control");
    std::fs::create_dir_all(&extra).unwrap();
    let extra_paths = vec![extra.clone()];
    let guard = thegn_core::sandbox_compose::ComposeGuard::for_host(&extra_paths);
    let expected = [
        home.join(".ssh"),
        home.join(".config/gh"),
        home.join(".git-credentials"),
        std::path::PathBuf::from("/var/run/docker.sock"),
        runtime.join("podman/podman.sock"),
        state.state_home().join("thegn"),
        runtime.join("thegn"),
        extra,
    ];
    for path in expected {
        assert!(
            guard.protected.contains(&path),
            "missing protected path {path:?}"
        );
    }
}

#[test]
fn launch_state_gate_refuses_a_configured_agent() {
    let agent_cfg = cfg_with(&[("codex", "codex")], &[]);
    let error = anyhow::anyhow!("disk I/O error");
    let result = launch_state_gate(
        &agent_cfg,
        "/wt/a",
        "codex",
        "saved override unreadable",
        &error,
    );
    let Err(error) = result else {
        panic!("configured agent must be refused");
    };
    let detail = format!("{error:#}");
    assert!(detail.contains("refusing to launch `codex`"), "{detail}");
    assert!(detail.contains("saved override unreadable"), "{detail}");
    assert!(detail.contains("disk I/O error"), "{detail}");

    let tool_cfg = cfg_with(&[], &[("lazygit", "lazygit")]);
    let error = anyhow::anyhow!("disk I/O error");
    let result = launch_state_gate(
        &tool_cfg,
        "/wt/a",
        "lazygit",
        "saved override unreadable",
        &error,
    );
    let Err(error) = result else {
        panic!("configured tool must be refused");
    };
    let detail = format!("{error:#}");
    assert!(detail.contains("refusing to launch `lazygit`"), "{detail}");
    assert!(detail.contains("saved override unreadable"), "{detail}");
    assert!(detail.contains("disk I/O error"), "{detail}");
}

#[test]
fn launch_state_gate_lets_a_shell_launch_with_a_warning() {
    let cfg = cfg_with(&[("codex", "codex")], &[]);
    let error = anyhow::anyhow!("disk I/O error");
    assert!(launch_state_gate(&cfg, "/wt/a", "shell", "saved override unreadable", &error).is_ok());
}

#[test]
fn launch_state_gate_preserves_the_typed_worktree_isolation_refusal() {
    let cfg = cfg_with(&[("codex", "codex")], &[]);
    let unreadable = anyhow::anyhow!("database locked");
    let typed = worktree_isolation_read_failure("/tmp/work tree", &unreadable);
    let result = launch_state_gate(
        &cfg,
        "/tmp/work tree",
        "codex",
        "selection unreadable",
        &typed,
    );
    let Err(error) = result else {
        panic!("unreadable isolation selection must refuse a configured agent");
    };
    let halt = error.downcast_ref::<SandboxHalt>().unwrap();
    assert!(
        halt.reason
            .contains("sandbox profile clear --worktree '/tmp/work tree'")
    );
    assert!(!halt.reason.contains("the shell launches without it"));
}

#[test]
fn bundle_read_gate_refuses_a_configured_agent() {
    let cfg = cfg_with(&[("codex", "codex")], &[]);
    let unreadable = vec!["read the global env-bundle binding: disk I/O error".to_string()];
    let mut notified = false;
    let result = bundle_read_gate_with(&cfg, "/wt/a", "codex", &unreadable, |_, _| {
        notified = true;
    });
    let Err(error) = result else {
        panic!("configured agent must be refused when state reads fail");
    };
    let detail = format!("{error:#}");
    assert!(detail.contains("refusing to launch `codex`"), "{detail}");
    assert!(
        detail.contains("env-bundle or coding-agent account selection"),
        "{detail}"
    );
    assert!(detail.contains("disk I/O error"), "{detail}");
    assert!(!notified);
}

#[test]
fn bundle_read_gate_lets_a_shell_launch_with_a_notice() {
    let cfg = cfg_with(&[], &[]);
    let unreadable = vec!["read the global env-bundle binding: disk I/O error".to_string()];
    let mut notices = Vec::new();
    assert!(
        bundle_read_gate_with(&cfg, "/wt/a", "shell", &unreadable, |_, text| {
            notices.push(text.to_string());
        })
        .is_ok()
    );
    assert_eq!(notices.len(), 1);
    assert!(notices[0].contains("the shell launches without it"));
}

#[test]
fn bundle_read_gate_passes_when_nothing_is_unreadable() {
    let cfg = cfg_with(&[], &[]);
    let mut notified = false;
    assert!(
        bundle_read_gate_with(&cfg, "/wt/a", "shell", &[], |_, _| {
            notified = true;
        })
        .is_ok()
    );
    assert!(!notified);
}

#[test]
fn repo_slug_checked_is_none_without_a_directory_name() {
    let db = Db::open_memory().unwrap();
    assert_eq!(repo_slug_checked(&db, Path::new("/")).unwrap(), None);
    assert_eq!(
        repo_slug_checked(&db, Path::new("/tmp/x/foo")).unwrap(),
        Some("foo".to_string())
    );
}

#[test]
fn configured_launch_survives_a_held_write_lock() {
    with_temp_state("launch-held-slug-lock", || {
        use std::time::Duration;
        use thegn_core::store::WorkspaceStore;

        let db = thegn_core::db::Db::open().unwrap();
        let worktree = tempfile::tempdir().unwrap();
        let wt = worktree.path().to_string_lossy().into_owned();
        db.put_worktree("app/wt", "/x/app", &wt, "tg/wt", None, None)
            .unwrap();

        let state_db = thegn_core::util::xdg_state_home().join("thegn/thegn.db");
        let writer = rusqlite::Connection::open(state_db).unwrap();
        writer
            .execute_batch(
                "BEGIN IMMEDIATE; INSERT INTO repo_slugs(repo_path, slug) VALUES('/other','o');",
            )
            .unwrap();
        let mut cfg = cfg_with(&[("worker", "claude")], &[]);
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::None;
        cfg.sandbox.inject_devshell = false;
        // Host-semantics fixture: a `sealed` profile refuses a host landing.
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;

        std::thread::scope(|scope| {
            let commit = scope.spawn(move || {
                std::thread::sleep(Duration::from_secs(2));
                writer.execute_batch("COMMIT;").unwrap();
            });
            let result = launch_spec_full(
                &cfg,
                &wt,
                None,
                "worker",
                true,
                LaunchExtras {
                    suppress_agent_record: true,
                    ..Default::default()
                },
            );
            assert!(result.is_ok(), "configured launch refused: {result:#?}");
            commit.join().unwrap();
        });
    });
}

#[test]
fn repo_slug_checked_reads_an_existing_slug_without_writing() {
    use thegn_core::store::WorkspaceStore;

    let db = Db::open_memory().unwrap();
    assert_eq!(db.slug_for_repo("/x/app", "app").unwrap(), "app");

    let existing = db
        .transaction(|db| repo_slug_checked(db, Path::new("/x/app")))
        .unwrap();
    assert_eq!(existing, Some("app".into()));
    assert_eq!(
        db.repo_slug_rows().unwrap(),
        vec![("/x/app".into(), "app".into())]
    );
}

#[test]
fn provision_worktree_refuses_an_unreadable_location_when_a_provider_env_is_configured() {
    use thegn_core::config::{Config, EnvConfig, PlacementMode};
    use thegn_core::store::WorkspaceStore;

    let _state = crate::testenv::IsolatedState::new();
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().to_string_lossy().into_owned();
    let db = Db::open().unwrap();
    db.put_worktree("app/wt", &wt, &wt, "main", Some("garbage"), None)
        .unwrap();
    drop(db);
    let cfg = Config {
        env: [(
            "cloud".into(),
            EnvConfig {
                placement: PlacementMode::Provider,
                ..Default::default()
            },
        )]
        .into(),
        ..Config::default()
    };

    let result = provision_worktree(&cfg, &wt, |_| {});
    assert!(matches!(result, Err(error) if format!("{error:#}").contains("provisioning refused")));
}

#[test]
fn prompt_first_outcome_constructors_name_all_fields() {
    let not_ready = ProvisionOutcome::not_provisioned();
    assert!(!not_ready.provisioned);
    assert!(not_ready.checkpoint.is_none());
    assert!(not_ready.deferred.is_none());

    let ready = ProvisionOutcome::ready(Some("checkpoint-1".into()));
    assert!(ready.provisioned);
    assert_eq!(ready.checkpoint.as_deref(), Some("checkpoint-1"));
    assert!(ready.deferred.is_none());

    let pending = ProvisionOutcome::pending("sandbox-1", None);
    assert!(pending.provisioned);
    assert!(pending.checkpoint.is_none());
    assert_eq!(
        pending
            .deferred
            .as_ref()
            .map(|handoff| handoff.sandbox.as_str()),
        Some("sandbox-1")
    );
    assert!(
        pending
            .deferred
            .as_ref()
            .is_some_and(|handoff| handoff.lease.is_none())
    );
}

#[test]
fn prompt_first_provision_modes_map_to_journal_phases() {
    use thegn_core::provision_journal::{self, LeaseWait, Phase};

    assert_eq!(ProvisionMode::All.phase(), Phase::All);
    assert_eq!(ProvisionMode::Foreground.phase(), Phase::Foreground);
    let _state = thegn_core::testenv::IsolatedState::new();
    let lease = provision_journal::run_lease("sandbox-1", LeaseWait::Try)
        .unwrap()
        .expect("test lease");
    assert_eq!(ProvisionMode::Deferred(lease).phase(), Phase::Deferred);
}

#[test]
fn auto_provision_sandbox_refuses_an_unreadable_provider_location() {
    use thegn_core::config::{Config, EnvConfig, EnvProviderConfig, PlacementMode};
    use thegn_core::store::WorkspaceStore;

    let _state = crate::testenv::IsolatedState::new();
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().to_string_lossy().into_owned();
    let db = Db::open().unwrap();
    db.put_worktree("app/wt", &wt, &wt, "main", Some("garbage"), None)
        .unwrap();
    drop(db);
    let cfg = Config {
        env: [(
            "cloud".into(),
            EnvConfig {
                placement: PlacementMode::Provider,
                provider: EnvProviderConfig {
                    api_version: None,
                    auto_provision: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        )]
        .into(),
        ..Config::default()
    };

    let result = auto_provision_sandbox(&cfg, "cloud", &wt);
    assert!(
        matches!(&result, Err(error) if format!("{error:#}").contains("provider sandbox resolution refused")),
        "{:?}",
        result.as_ref().err()
    );
}

#[test]
fn auto_provision_sandbox_reads_location_and_pool_through_one_handle() {
    // THE-3822: the pool check and the location read used to open the state DB
    // separately. They now share the handle the location read opens, so the
    // whole pre-provider stretch costs the sandbox-name and owner resolutions'
    // opens plus exactly one.
    use thegn_core::config::{Config, EnvConfig, EnvProviderConfig, PlacementMode};
    use thegn_core::store::WorkspaceStore;

    let _state = crate::testenv::IsolatedState::new();
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().to_string_lossy().into_owned();
    let db = Db::open().unwrap();
    db.put_worktree("app/wt", &wt, &wt, "main", None, None)
        .unwrap();
    drop(db);
    let cfg = Config {
        env: [(
            "cloud".into(),
            EnvConfig {
                placement: PlacementMode::Provider,
                provider: EnvProviderConfig {
                    api_version: None,
                    auto_provision: true,
                    id: "sbx-test".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )]
        .into(),
        ..Config::default()
    };

    let before = thegn_core::db_open_stats::total_opens();
    let name = crate::provider_factory::provider_sandbox_name_checked(&cfg, &wt, "cloud")
        .expect("the sandbox name resolves");
    assert_eq!(name.as_deref(), Some("sbx-test"));
    let name_opens = thegn_core::db_open_stats::total_opens() - before;
    let before = thegn_core::db_open_stats::total_opens();
    let _ = crate::provider_factory::provider_sandbox_owner(&cfg, &wt, "cloud");
    let owner_opens = thegn_core::db_open_stats::total_opens() - before;

    let before = thegn_core::db_open_stats::total_opens();
    let result = auto_provision_sandbox(&cfg, "cloud", &wt);
    let opens = thegn_core::db_open_stats::total_opens() - before;
    assert!(
        matches!(&result, Err(error) if format!("{error:#}").contains("could not be built")),
        "an unbuildable provider stops right after the shared reads: {:?}",
        result.as_ref().err()
    );
    assert_eq!(
        opens,
        name_opens + owner_opens + 1,
        "the location read and the pool check share one open"
    );
}

#[test]
fn late_sandbox_selection_reads_repo_root_and_profile_through_one_handle() {
    // THE-3822: after ensure_exists_with_object, the repo-root lookup and the
    // sandbox profile selection used to open the state DB separately. They now
    // share one handle, released before the egress API calls.
    use thegn_core::config::SandboxProfile;
    use thegn_core::store::WorkspaceStore;

    let _state = crate::testenv::IsolatedState::new();
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let wt = dir.path().join("wt");
    let repo_text = repo.to_string_lossy().into_owned();
    let wt_text = wt.to_string_lossy().into_owned();
    let db = Db::open().unwrap();
    db.put_worktree("app/wt", &repo_text, &wt_text, "main", None, None)
        .unwrap();
    db.set_worktree_sandbox_profile(&wt_text, Some(SandboxProfile::Sealed))
        .unwrap();
    drop(db);

    let before = thegn_core::db_open_stats::total_opens();
    let (repo_root, selection) = late_sandbox_selection(&wt_text, "cloud");
    let opens = thegn_core::db_open_stats::total_opens() - before;

    assert_eq!(opens, 1, "the repo root and profile share one open");
    assert_eq!(repo_root, PathBuf::from(&repo_text));
    let selection = selection.expect("the stored profile selection resolves");
    assert_eq!(selection.name.as_deref(), Some("cloud"));
    assert_eq!(selection.profile, Some(SandboxProfile::Sealed));
}

#[test]
fn provision_provider_env_named_refuses_an_unreadable_provider_location() {
    use thegn_core::config::{Config, EnvConfig, EnvProviderConfig, PlacementMode};
    use thegn_core::store::WorkspaceStore;

    let _state = crate::testenv::IsolatedState::new();
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().to_string_lossy().into_owned();
    let db = Db::open().unwrap();
    db.put_worktree("app/wt", &wt, &wt, "main", Some("garbage"), None)
        .unwrap();
    drop(db);
    let cfg = Config {
        env: [(
            "cloud".into(),
            EnvConfig {
                placement: PlacementMode::Provider,
                provider: EnvProviderConfig::default(),
                ..Default::default()
            },
        )]
        .into(),
        ..Config::default()
    };

    let result =
        provision_provider_env_named(&cfg, &wt, "cloud", None, &mut |_: &[ProvisionStepView]| {});
    assert!(matches!(
        &result,
        Err(error) if format!("{error:#}").contains("provider sandbox resolution refused")
    ));
}

#[test]
fn provision_worktree_keeps_a_local_worktree_local_without_provider_envs() {
    use thegn_core::config::Config;
    use thegn_core::store::WorkspaceStore;

    let _state = crate::testenv::IsolatedState::new();
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().to_string_lossy().into_owned();
    let db = Db::open().unwrap();
    db.put_worktree("app/wt", &wt, &wt, "main", Some("garbage"), None)
        .unwrap();
    drop(db);

    assert!(matches!(
        provision_worktree(&Config::default(), &wt, |_| {}),
        Ok(false)
    ));
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test initializes an isolated temporary git repository"
)]
fn provision_worktree_refuses_a_sealed_provider_pin_before_provider_side_effects() {
    use thegn_core::config::{Config, EnvConfig, PlacementMode, SandboxProfile};
    use thegn_core::store::WorkspaceStore;

    let _state = crate::testenv::IsolatedState::new();
    let dir = tempfile::tempdir().unwrap();
    let init = thegn_core::util::git_cmd(dir.path())
        .args(["init", "-q"])
        .output()
        .unwrap();
    assert!(init.status.success(), "temporary git init: {init:?}");
    let wt = dir.path().to_string_lossy().into_owned();
    let db = Db::open().unwrap();
    db.put_worktree("app/wt", &wt, &wt, "main", None, None)
        .unwrap();
    db.set_worktree_env(&wt, "cloud").unwrap();
    db.set_worktree_sandbox_profile(&wt, Some(SandboxProfile::Sealed))
        .unwrap();
    drop(db);
    let cfg = Config {
        env: [(
            "cloud".into(),
            EnvConfig {
                placement: PlacementMode::Provider,
                ..Default::default()
            },
        )]
        .into(),
        ..Config::default()
    };
    let mut progress_calls = 0;
    let result = provision_worktree(&cfg, &wt, |_| progress_calls += 1);
    assert!(matches!(
        result,
        Err(ref error) if error.downcast_ref::<thegn_core::sandbox_floor::ProviderRefusal>().is_some()
    ));
    assert_eq!(
        progress_calls, 0,
        "provider work must stop before side effects"
    );
}

#[test]
fn remote_placement_configured_matches_the_remote_placement_gates() {
    use thegn_core::config::{Config, EnvConfig, PlacementMode, RemoteConfig, SandboxConfig};

    assert!(!remote_placement_configured(&Config::default()));
    assert!(!remote_placement_configured(&Config {
        env: [("local".into(), EnvConfig::default())].into(),
        ..Config::default()
    }));
    for placement in [PlacementMode::Provider, PlacementMode::Ssh] {
        assert!(remote_placement_configured(&Config {
            env: [(
                "remote".into(),
                EnvConfig {
                    placement,
                    ..Default::default()
                }
            )]
            .into(),
            ..Config::default()
        }));
    }
    assert!(remote_placement_configured(&Config {
        env: [(
            "pinned".into(),
            EnvConfig {
                host: "h1".into(),
                ..Default::default()
            }
        )]
        .into(),
        ..Config::default()
    }));
    assert!(remote_placement_configured(&Config {
        placement: thegn_core::config::PlacementConfig {
            enabled: true,
            ..Default::default()
        },
        ..Config::default()
    }));
    assert!(remote_placement_configured(&Config {
        sandbox: SandboxConfig {
            remote: RemoteConfig {
                host: "box".into(),
                ..Default::default()
            },
            ..SandboxConfig::default()
        },
        ..Config::default()
    }));
}

#[test]
fn provider_pane_loc_is_none_for_an_unrecognised_location() {
    use thegn_core::store::WorkspaceStore;

    let _state = crate::testenv::IsolatedState::new();
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().to_string_lossy().into_owned();
    let db = Db::open().unwrap();
    db.put_worktree("app/wt", &wt, &wt, "main", Some("garbage"), None)
        .unwrap();
    drop(db);

    assert!(provider_pane_loc(&wt, "native exec").is_none());
}

#[test]
fn provider_pane_loc_resolves_a_recorded_provider_location() {
    use thegn_core::remote::GitLoc;
    use thegn_core::store::WorkspaceStore;

    let _state = crate::testenv::IsolatedState::new();
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().to_string_lossy().into_owned();
    let location = GitLoc::provider_db_string(&["env".into()], "/workspace");
    let db = Db::open().unwrap();
    db.put_worktree("app/wt", &wt, &wt, "main", Some(&location), None)
        .unwrap();
    drop(db);

    assert!(matches!(
        provider_pane_loc(&wt, "native exec"),
        Some(GitLoc::Provider { .. })
    ));
}

#[test]
fn provider_pane_loc_is_local_without_a_state_db() {
    let state = crate::testenv::IsolatedState::new();
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().to_string_lossy().into_owned();

    assert!(matches!(
        provider_pane_loc(&wt, "native exec"),
        Some(GitLoc::Local(_))
    ));
    assert!(!state.state_home().join("thegn/thegn.db").exists());
}

fn env_with_placement(
    placement: thegn_core::config::PlacementMode,
) -> thegn_core::config::EnvConfig {
    thegn_core::config::EnvConfig {
        placement,
        ..Default::default()
    }
}

fn cfg_with_envs(envs: &[(&str, thegn_core::config::PlacementMode)]) -> Config {
    Config {
        env: envs
            .iter()
            .map(|(name, placement)| ((*name).to_string(), env_with_placement(*placement)))
            .collect(),
        ..Config::default()
    }
}

#[test]
fn provider_envs_configured_is_true_only_for_a_provider_placement() {
    use thegn_core::config::PlacementMode;

    let cases: &[(&[(&str, PlacementMode)], bool)] = &[
        (&[], false),
        (&[("home", PlacementMode::Local)], false),
        (&[("box", PlacementMode::Ssh)], false),
        (&[("kube", PlacementMode::K8s)], false),
        (
            &[("box", PlacementMode::Ssh), ("kube", PlacementMode::K8s)],
            false,
        ),
        (&[("cloud", PlacementMode::Provider)], true),
        (
            &[
                ("box", PlacementMode::Ssh),
                ("cloud", PlacementMode::Provider),
            ],
            true,
        ),
    ];
    for (envs, expected) in cases {
        assert_eq!(
            provider_envs_configured(&cfg_with_envs(envs)),
            *expected,
            "{envs:?}"
        );
    }
}

/// Write a worktree row whose recorded location is a provider sandbox.
fn record_provider_worktree() -> (tempfile::TempDir, String) {
    use thegn_core::store::WorkspaceStore;

    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().to_string_lossy().into_owned();
    let location = GitLoc::provider_db_string(&["sprite".into(), "exec".into()], "/workspace");
    let db = Db::open().unwrap();
    db.put_worktree("app/wt", &wt, &wt, "main", Some(&location), None)
        .unwrap();
    drop(db);
    (dir, wt)
}

use crate::provider_route::{ProviderPaneRoute, ProviderPaneRoutes};

const ROUTE_TOKEN_ENV: &str = "TG_TEST_PROVIDER_ROUTE_TOKEN";

/// A Sprites provider env named `cloud`, its token read from [`ROUTE_TOKEN_ENV`].
fn sprites_route_cfg() -> Config {
    let mut env = thegn_core::config::EnvConfig {
        placement: thegn_core::config::PlacementMode::Provider,
        ..Default::default()
    };
    env.provider.provider = "sprites".into();
    env.provider.api_key_env = ROUTE_TOKEN_ENV.into();
    Config {
        env: [("cloud".to_string(), env)].into_iter().collect(),
        ..Config::default()
    }
}

/// [`record_provider_worktree`] with the `cloud` env selected.
fn record_cloud_worktree() -> (tempfile::TempDir, String) {
    use thegn_core::store::WorkspaceStore;

    let (dir, wt) = record_provider_worktree();
    Db::open().unwrap().set_worktree_env(&wt, "cloud").unwrap();
    (dir, wt)
}

fn native_sandbox(route: ProviderPaneRoute) -> String {
    match route {
        ProviderPaneRoute::Native { shell, program } => {
            assert_eq!(program, "sh", "no remembered agent ⇒ the login shell");
            shell.sandbox_id
        }
        ProviderPaneRoute::NativeSavedOnly { .. } => {
            panic!("expected a native route, got the cooldown route")
        }
        ProviderPaneRoute::Bridge => panic!("expected a native route, got the bridge"),
        ProviderPaneRoute::Ssh { .. } => panic!("expected a native route, got ssh"),
        ProviderPaneRoute::PlainShell { reason } => {
            panic!("expected a native route, got a plain shell: {reason}")
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_saved_native_session_reattaches_during_the_provider_cooldown() {
    use crate::session::{GroupKind, ProviderSession, WorktreeGroup};

    let _state = crate::testenv::IsolatedState::with_env(&[(ROUTE_TOKEN_ENV, "tok")]);
    let (_dir, wt) = record_cloud_worktree();
    let cfg = sprites_route_cfg();
    native_exec_report("sprites", true);
    let sandbox = native_sandbox(ProviderPaneRoutes::resolve(&cfg, &wt, &[1], None).take(1));

    // Another pane's failed open starts the provider-wide cooldown.
    native_exec_report("sprites", false);
    let fresh_shell = native_shell_exec(&cfg, &wt);
    let mut group = WorktreeGroup::new("app/wt", GroupKind::Branch, &wt);
    let tab = &mut group.tabs[0];
    let leaf = tab.center.pane_ids()[0];
    let routes = ProviderPaneRoutes::resolve(&cfg, &wt, &[leaf], None);
    native_exec_report("sprites", true);
    assert!(fresh_shell.is_none(), "a fresh pane still backs off");

    let saved = ProviderSession {
        provider: "sprites".into(),
        id: sandbox,
        session: "sess-1".into(),
    };
    tab.pane_sessions.insert(leaf, saved.clone());
    let spec = LaunchSpec {
        argv: vec!["/bin/sh".into()],
        cwd: None,
        env: Vec::new(),
        secret_env_file: None,
        backend: "host".into(),
        warnings: Vec::new(),
        degraded: false,
        remote: false,
        provider_sandbox: false,
    };
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let mut panes = crate::panes::Panes::new(tx);
    panes
        .materialize_with_specs(
            &cfg,
            tab,
            &wt,
            &[(leaf, spec)],
            crate::layout::compute(160, 40, true, true).center,
            &[],
            routes,
        )
        .unwrap();
    // An attach seeds the pane's session at spawn; the bridge and a fresh open
    // have none.
    assert_eq!(panes.table[&leaf].provider_session(), Some(saved));
}

#[test]
fn without_a_provider_env_nothing_resolves_and_no_database_opens() {
    let _state = crate::testenv::IsolatedState::new();
    let (_dir, wt) = record_cloud_worktree();
    let mut cfg = sprites_route_cfg();
    cfg.env.get_mut("cloud").unwrap().placement = thegn_core::config::PlacementMode::Ssh;

    let before = thegn_core::db_open_stats::total_opens();
    let mut routes = ProviderPaneRoutes::resolve(&cfg, &wt, &[1, 2], Some("claude"));
    assert_eq!(thegn_core::db_open_stats::total_opens() - before, 0);
    assert_eq!(routes.len(), 0);
    assert!(matches!(routes.take(1), ProviderPaneRoute::Bridge));
}

#[test]
fn a_missing_provider_token_routes_every_leaf_to_the_bridge() {
    // No token in the environment or any store: the worker decides the
    // launch-spec route for each leaf, so the loop has nothing to wait on.
    let cfg = sprites_route_cfg();
    {
        let _state = crate::testenv::IsolatedState::new();
        let (_dir, wt) = record_cloud_worktree();
        let mut routes = ProviderPaneRoutes::resolve(&cfg, &wt, &[4, 9], None);
        assert_eq!(routes.len(), 2, "every leaf carries a decision");
        for leaf in [4, 9] {
            assert!(
                matches!(routes.take(leaf), ProviderPaneRoute::Bridge),
                "leaf {leaf} must open through its launch spec"
            );
        }
    }

    // Positive control: the same fixture with the token present resolves
    // native exec, so the bridge above is the missing credential's doing.
    let _state = crate::testenv::IsolatedState::with_env(&[(ROUTE_TOKEN_ENV, "tok")]);
    let (_dir, wt) = record_cloud_worktree();
    let mut routes = ProviderPaneRoutes::resolve(&cfg, &wt, &[4], None);
    native_sandbox(routes.take(4));
}

#[test]
fn a_changed_sandbox_binding_is_seen_by_the_next_resolution() {
    // The first pane opens against the derived sandbox. The worktree is
    // then bound to a warm-pool spare; the split that follows must target
    // the spare. Each batch resolves its own decision, nothing is cached.
    let _state = crate::testenv::IsolatedState::with_env(&[(ROUTE_TOKEN_ENV, "tok")]);
    let (_dir, wt) = record_cloud_worktree();
    let cfg = sprites_route_cfg();

    let mut first = ProviderPaneRoutes::resolve(&cfg, &wt, &[1], None);
    let derived = native_sandbox(first.take(1));

    use thegn_core::store::PoolStore;

    let db = Db::open().unwrap();
    db.insert_pool_spare("repo-pool-1", &wt, "cloud").unwrap();
    db.set_pool_spare_ready("repo-pool-1", None, "lock-a")
        .unwrap();
    let claimed = db.claim_pool_spare(&wt, "cloud", &wt).unwrap();
    assert_eq!(
        claimed.map(|(name, _)| name).as_deref(),
        Some("repo-pool-1")
    );
    drop(db);

    let mut split = ProviderPaneRoutes::resolve(&cfg, &wt, &[2], None);
    let bound = native_sandbox(split.take(2));
    assert_eq!(bound, "repo-pool-1");
    assert_ne!(bound, derived, "the split must not reuse the old sandbox");
}

#[test]
fn a_failed_spec_batch_resolves_no_routes() {
    let _state = crate::testenv::IsolatedState::with_env(&[(ROUTE_TOKEN_ENV, "tok")]);
    let (_dir, wt) = record_cloud_worktree();
    let cfg = sprites_route_cfg();

    let before = thegn_core::db_open_stats::total_opens();
    let failed: Result<Vec<(u32, crate::agent::LaunchSpec)>, String> = Err("halt".into());
    let routes = ProviderPaneRoutes::resolve_for_specs(&cfg, &wt, &failed, None);
    assert_eq!(routes.len(), 0);
    assert_eq!(thegn_core::db_open_stats::total_opens() - before, 0);
}

#[test]
fn recorded_provider_launch_keeps_bundle_values_and_drops_host_provider_home() {
    use thegn_core::config::{Bundle, Config};

    let _state = crate::testenv::IsolatedState::new();
    let (_dir, wt) = record_provider_worktree();
    let db = Db::open().unwrap();
    let mut bundle = Bundle::default();
    bundle
        .env
        .insert("API_BASE".into(), "https://proxy.internal".into());
    bundle
        .env
        .insert("CODEX_HOME".into(), "/home/example/.codex".into());
    let mut cfg = Config::default();
    cfg.bundle.insert("remote-agent".into(), bundle);
    thegn_core::bundle::set_active(
        &db,
        thegn_core::bundle::Bind::Worktree,
        &wt,
        None,
        "remote-agent",
    )
    .unwrap();
    let loc = provider_pane_loc_in(&db, &wt, "agent launch").expect("recorded remote location");
    assert!(loc.is_remote());

    let resolved = compose_launch_bundle(&cfg, Some(&db), &loc, &wt, Path::new(&wt), "codex");
    let mut remote_spec = provider_spec_without_transport();
    resolved.merge_into_spec(&mut remote_spec);
    remote_spec.placement =
        thegn_core::placement::Placement::Provider(thegn_core::placement::ProviderPlacement {
            provider: "sprites".into(),
            id: "dev".into(),
            interactive_prefix: vec!["sprite".into(), "exec".into()],
            control_prefix: vec!["sprite".into(), "exec".into()],
            up_command: Vec::new(),
            down_command: Vec::new(),
        });
    assert_eq!(
        remote_spec
            .env_overrides
            .get("API_BASE")
            .map(String::as_str),
        Some("https://proxy.internal")
    );
    assert!(!remote_spec.env_overrides.contains_key("CODEX_HOME"));
    let outcome = outcome_for(Some(remote_spec), true, None);
    let launch = compose_spec(
        &cfg,
        &wt,
        None,
        "shell",
        &loc,
        &outcome,
        LaunchExtras::default(),
    )
    .expect("recorded remote bundle composes into a provider command");
    let remote_command = launch.argv.join(" ");
    assert!(remote_command.contains("API_BASE"), "{remote_command}");
    assert!(!remote_command.contains("CODEX_HOME"), "{remote_command}");
}

#[test]
fn native_exec_without_a_provider_env_is_unavailable_like_the_full_resolution() {
    use thegn_core::config::PlacementMode;

    let _state = crate::testenv::IsolatedState::new();
    let (_dir, wt) = record_provider_worktree();
    let cfg = cfg_with_envs(&[("box", PlacementMode::Ssh), ("home", PlacementMode::Local)]);
    assert!(!provider_envs_configured(&cfg));

    // The fast path.
    assert!(matches!(
        native_shell_exec_for_pane(&cfg, &wt),
        PaneNativeExec::Unavailable
    ));
    assert!(provider_proxy_target(&cfg, &wt).is_none());
    assert!(sprite_ssh_connect(&cfg, &wt).is_none());

    // The old resolution path, run in full: even with the DB recording a
    // provider location, no selection (none, each configured env, an
    // undefined one) resolves a provider placement, so the old code returned
    // `Unavailable` at its placement check too.
    let loc = provider_pane_loc(&wt, "native exec").expect("location readable");
    assert!(matches!(loc, GitLoc::Provider { .. }));
    let repo_root = std::path::PathBuf::from(&wt);
    for selected in [None, Some("box"), Some("home"), Some("cloud")] {
        let selection = selection_with_profile(&wt, &repo_root, selected.map(str::to_string))
            .expect("selection readable");
        let environment = cfg.resolve_env(&repo_root, &loc, Path::new(&wt), &selection);
        assert!(
            !environment.placement.is_provider(),
            "{selected:?} resolved a provider placement without a provider env"
        );
    }
}

#[test]
fn native_exec_opens_the_database_once_with_a_provider_env_and_never_without() {
    use thegn_core::config::PlacementMode;

    let _state = crate::testenv::IsolatedState::new();
    let (_dir, wt) = record_provider_worktree();

    // A provider-configured fixture: location, repo root, env selection and
    // profile all read through ONE handle (was four to five opens).
    let provider_cfg = cfg_with_envs(&[("cloud", PlacementMode::Provider)]);
    let before = thegn_core::db_open_stats::total_opens();
    let _ = native_exec_for(&provider_cfg, &wt, None, None);
    assert_eq!(thegn_core::db_open_stats::total_opens() - before, 1);

    // No provider env: the config-only fast path opens nothing.
    let plain_cfg = cfg_with_envs(&[("box", PlacementMode::Ssh)]);
    let before = thegn_core::db_open_stats::total_opens();
    let _ = native_exec_for(&plain_cfg, &wt, None, None);
    let _ = provider_proxy_target(&plain_cfg, &wt);
    let _ = sprite_ssh_connect(&plain_cfg, &wt);
    assert_eq!(thegn_core::db_open_stats::total_opens() - before, 0);
}

#[test]
fn provision_check_opens_the_state_database_once() {
    use thegn_core::config::PlacementMode;

    let _state = crate::testenv::IsolatedState::new();
    let (_dir, wt) = record_provider_worktree();
    let cfg = cfg_with_envs(&[("cloud", PlacementMode::Provider)]);

    let before = thegn_core::db_open_stats::total_opens();
    let _ = provision_check(&cfg, &wt);
    assert_eq!(
        thegn_core::db_open_stats::total_opens() - before,
        1,
        "provision check's initial resolution must read location, repo root, selection and profile over one handle"
    );
}

#[test]
fn clear_native_exec_cooldown_opens_the_state_database_once() {
    use thegn_core::config::{Config, EnvConfig, EnvProviderConfig, PlacementMode};
    use thegn_core::store::WorkspaceStore;

    let _state = crate::testenv::IsolatedState::new();
    let (_dir, wt) = record_provider_worktree();
    let db = Db::open().unwrap();
    db.set_worktree_env(&wt, "cloud").unwrap();
    drop(db);
    let cfg = Config {
        env: [(
            "cloud".into(),
            EnvConfig {
                placement: PlacementMode::Provider,
                provider: EnvProviderConfig {
                    provider: "cooldown-clear-test".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )]
        .into(),
        ..Config::default()
    };
    native_exec_report("cooldown-clear-test", false);
    assert!(!native_exec_healthy("cooldown-clear-test"));

    let before = thegn_core::db_open_stats::total_opens();
    clear_native_exec_cooldown(&cfg, &wt);
    assert_eq!(
        thegn_core::db_open_stats::total_opens() - before,
        1,
        "clearing the cooldown must resolve the location, repo root, selection and profile over one handle"
    );
    assert!(
        native_exec_healthy("cooldown-clear-test"),
        "clearing the cooldown must report the selected provider healthy"
    );
}

#[test]
fn remote_provider_exec_env_drops_host_provider_homes_but_keeps_other_passthrough() {
    let _env = crate::testenv::EnvVarGuard::set(&[
        ("CODEX_HOME", "/home/example/.codex"),
        ("ANTHROPIC_API_KEY", "secret-value"),
    ]);
    let sandbox = thegn_core::config::SandboxConfig {
        env_passthrough: vec!["CODEX_HOME".into(), "ANTHROPIC_API_KEY".into()],
        ..Default::default()
    };
    let env = remote_provider_exec_env(sandbox.passthrough_env_remote());

    assert!(!env.iter().any(|(key, _)| key == "CODEX_HOME"));
    assert_eq!(
        env.as_slice(),
        &[("ANTHROPIC_API_KEY".to_string(), "secret-value".to_string())]
    );
}

#[test]
fn provider_pane_loc_in_matches_provider_pane_loc() {
    use thegn_core::store::WorkspaceStore;

    let _state = crate::testenv::IsolatedState::new();
    let (_dir, wt) = record_provider_worktree();
    let db = Db::open().unwrap();
    assert!(matches!(
        provider_pane_loc_in(&db, &wt, "native exec"),
        Some(GitLoc::Provider { .. })
    ));
    db.put_worktree("app/wt", &wt, &wt, "main", Some("garbage"), None)
        .unwrap();
    assert!(provider_pane_loc_in(&db, &wt, "native exec").is_none());
    assert!(provider_pane_loc(&wt, "native exec").is_none());
}

#[test]
fn provider_proxy_refusal_names_an_unreadable_location() {
    use thegn_core::store::WorkspaceStore;

    let _state = crate::testenv::IsolatedState::new();
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().to_string_lossy().into_owned();
    let db = Db::open().unwrap();
    db.put_worktree("app/wt", &wt, &wt, "main", Some("garbage"), None)
        .unwrap();
    drop(db);

    let refusal = provider_proxy_refusal(&wt);
    assert!(
        refusal.contains("provider proxy target refused"),
        "{refusal}"
    );
    assert!(
        refusal.contains("unrecognised worktree location"),
        "{refusal}"
    );
}

#[test]
fn provider_proxy_refusal_reuses_the_location_handle() {
    let _state = crate::testenv::IsolatedState::new();
    let (_dir, wt) = record_provider_worktree();

    let before = thegn_core::db_open_stats::total_opens();
    let _ = provider_proxy_refusal(&wt);
    assert_eq!(
        thegn_core::db_open_stats::total_opens() - before,
        1,
        "the location error and selection reads must share one handle"
    );
}

#[test]
fn launch_spec_full_refuses_a_shell_on_an_unrecognised_location_when_a_provider_env_is_configured()
{
    use thegn_core::config::{Config, EnvConfig, PlacementMode, SandboxBackend, SandboxConfig};
    use thegn_core::store::WorkspaceStore;

    let _state = crate::testenv::IsolatedState::new();
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().to_string_lossy().into_owned();
    let db = Db::open().unwrap();
    db.put_worktree("app/wt", &wt, &wt, "main", Some("garbage"), None)
        .unwrap();
    drop(db);
    let cfg = Config {
        env: [(
            "cloud".into(),
            EnvConfig {
                placement: PlacementMode::Provider,
                ..Default::default()
            },
        )]
        .into(),
        sandbox: SandboxConfig {
            backend: SandboxBackend::None,
            inject_devshell: false,
            // Host-semantics fixture: a `sealed` profile refuses a host landing.
            profile: thegn_core::config::SandboxProfile::Hardened,
            ..SandboxConfig::default()
        },
        ..Config::default()
    };

    let result = launch_spec_full(
        &cfg,
        &wt,
        None,
        "shell",
        true,
        LaunchExtras {
            suppress_agent_record: true,
            ..Default::default()
        },
    );
    assert!(matches!(result, Err(error) if {
        let message = format!("{error:#}");
        message.contains("pane launch refused") && message.contains("unrecognised worktree location")
    }));
}

#[test]
fn launch_spec_full_refuses_on_an_unopenable_state_db_when_a_host_is_pinned() {
    use thegn_core::config::{Config, EnvConfig, SandboxBackend, SandboxConfig};

    let state = crate::testenv::IsolatedState::new();
    std::fs::create_dir_all(state.state_home().join("thegn/thegn.db")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().to_string_lossy().into_owned();
    let cfg = Config {
        env: [(
            "pinned".into(),
            EnvConfig {
                host: "h1".into(),
                ..Default::default()
            },
        )]
        .into(),
        sandbox: SandboxConfig {
            backend: SandboxBackend::None,
            inject_devshell: false,
            // Host-semantics fixture: a `sealed` profile refuses a host landing.
            profile: thegn_core::config::SandboxProfile::Hardened,
            ..SandboxConfig::default()
        },
        ..Config::default()
    };

    let result = launch_spec_full(
        &cfg,
        &wt,
        None,
        "shell",
        true,
        LaunchExtras {
            suppress_agent_record: true,
            ..Default::default()
        },
    );
    assert!(matches!(result, Err(error) if format!("{error:#}").contains("pane launch refused")));
}

#[test]
fn launch_spec_full_opens_the_state_database_once() {
    use thegn_core::config::{Config, SandboxBackend, SandboxConfig};

    let _state = crate::testenv::IsolatedState::new();
    // The state DB must already exist: with none, the location read reports
    // local without opening at all, and the double open this pins never
    // happens. An install that has recorded anything is the real shape.
    drop(thegn_core::db::Db::open().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().to_string_lossy().into_owned();
    let cfg = Config {
        sandbox: SandboxConfig {
            backend: SandboxBackend::None,
            inject_devshell: false,
            // Host-semantics fixture: a `sealed` profile refuses a host landing.
            profile: thegn_core::config::SandboxProfile::Hardened,
            ..SandboxConfig::default()
        },
        ..Config::default()
    };

    let before = thegn_core::db_open_stats::total_opens();
    let spec = launch_spec_full(
        &cfg,
        &wt,
        None,
        "shell",
        false,
        LaunchExtras {
            suppress_agent_record: true,
            ..Default::default()
        },
    )
    .expect("a plain shell on a local worktree resolves");
    let opens = thegn_core::db_open_stats::total_opens() - before;

    assert_eq!(spec.backend, "host");
    assert_eq!(
        opens, 1,
        "the location read, the state reads and the sandbox trust resolution must share one handle"
    );
}

#[test]
fn launch_spec_full_keeps_a_local_only_config_local_on_an_unrecognised_location() {
    use thegn_core::config::{Config, SandboxBackend, SandboxConfig};
    use thegn_core::store::WorkspaceStore;

    let _state = crate::testenv::IsolatedState::new();
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().to_string_lossy().into_owned();
    let db = Db::open().unwrap();
    db.put_worktree("app/wt", &wt, &wt, "main", Some("garbage"), None)
        .unwrap();
    drop(db);
    let cfg = Config {
        sandbox: SandboxConfig {
            backend: SandboxBackend::None,
            inject_devshell: false,
            // Host-semantics fixture: a `sealed` profile refuses a host landing.
            profile: thegn_core::config::SandboxProfile::Hardened,
            ..SandboxConfig::default()
        },
        ..cfg_with(&[("worker", "claude")], &[])
    };

    assert!(
        launch_spec_full(
            &cfg,
            &wt,
            None,
            "worker",
            true,
            LaunchExtras {
                suppress_agent_record: true,
                ..Default::default()
            },
        )
        .is_ok()
    );
}

#[test]
fn degraded_provider_fallback_uses_the_local_worktree_cwd() {
    use thegn_core::config::{Config, SandboxBackend, SandboxConfig};
    use thegn_core::store::WorkspaceStore;

    let _state = crate::testenv::IsolatedState::new();
    let (_dir, wt) = record_provider_worktree();
    let db = Db::open().unwrap();
    db.set_worktree_env(&wt, "ghost").unwrap();
    drop(db);
    let cfg = Config {
        sandbox: SandboxConfig {
            backend: SandboxBackend::None,
            inject_devshell: false,
            // Host-semantics fixture: a `sealed` profile refuses a host landing.
            profile: thegn_core::config::SandboxProfile::Hardened,
            ..SandboxConfig::default()
        },
        ..Config::default()
    };

    let spec = launch_spec_full(
        &cfg,
        &wt,
        None,
        "shell",
        true,
        LaunchExtras {
            suppress_agent_record: true,
            ..Default::default()
        },
    )
    .expect("a dropped provider selection degrades to a local shell");
    assert!(!spec.remote);
    assert_eq!(spec.cwd, Some(PathBuf::from(&wt)));
}

#[test]
fn spawn_failure_message_names_the_missing_program() {
    let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
    let text = spawn_failure_message(
        "provider repo provision",
        std::ffi::OsStr::new("sprite"),
        &missing,
    );
    assert!(text.contains("`sprite` not found"), "{text}");
    assert!(text.contains("PATH"), "{text}");

    let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    let text = spawn_failure_message("x", std::ffi::OsStr::new("fly"), &denied);
    assert!(text.contains("could not run `fly`"), "{text}");
}

fn empty_provider_placement() -> thegn_core::placement::Placement {
    thegn_core::placement::Placement::Provider(thegn_core::placement::ProviderPlacement {
        provider: "daytona".into(),
        id: "dev".into(),
        interactive_prefix: Vec::new(),
        control_prefix: Vec::new(),
        up_command: Vec::new(),
        down_command: Vec::new(),
    })
}

fn outcome_for(
    spec: Option<thegn_core::sandbox::SandboxSpec>,
    is_remote: bool,
    location: Option<String>,
) -> SandboxOutcome {
    SandboxOutcome {
        compose_container_id: None,
        spec,
        backend_label: "none".into(),
        warnings: Vec::new(),
        shell: String::new(),
        is_remote,
        cwd_override: None,
        location,
        provider_workdir: String::new(),
        degraded_from_provider: false,
        route_ssh_target: None,
        admission: crate::sandbox_admission::Admission::for_test(
            thegn_core::capabilities::IsolationClass::HostProcess,
        ),
    }
}

fn provider_spec_without_transport() -> thegn_core::sandbox::SandboxSpec {
    let mut spec = sandbox_with_invalid_volume();
    spec.backend = thegn_core::sandbox::Backend::None;
    spec.placement = empty_provider_placement();
    spec.volumes = Vec::new();
    spec
}

fn provider_spec_with_transport() -> thegn_core::sandbox::SandboxSpec {
    let mut spec = provider_spec_without_transport();
    let bridge = vec![
        thegn_core::util::self_exe_str(),
        "sprite-exec".into(),
        "build-host-1".into(),
        "--".into(),
    ];
    spec.placement =
        thegn_core::placement::Placement::Provider(thegn_core::placement::ProviderPlacement {
            provider: "sprites".into(),
            id: "build-host-1".into(),
            interactive_prefix: bridge.clone(),
            control_prefix: bridge,
            up_command: Vec::new(),
            down_command: Vec::new(),
        });
    spec
}

#[test]
fn provider_codex_command_sandbox_override_is_placement_scoped() {
    use thegn_core::config::{AgentBackend, NamedCommand};
    let mut cfg = cfg_with(&[("codex", "codex"), ("claude", "claude")], &[]);
    cfg.agents.push(NamedCommand {
        name: "coder".into(),
        command: "codex exec --json {prompt}".into(),
        backends: vec![AgentBackend {
            name: "claude".into(),
            harness: "claude".into(),
            model: None,
            env: Default::default(),
            account: None,
            params: Default::default(),
            headroom: Default::default(),
            timeout_secs: None,
            cost_class: Default::default(),
            allow_metered: false,
        }],
        hints: Vec::new(),
        provider: Some("codex".into()),
        harness: Some("codex".into()),
        resume: false,
        route_via_proxy: false,
        model: None,
        env: Default::default(),
        permissions: Vec::new(),
        drawer_scope: None,
        drawer_cwd: None,
        failover: Default::default(),
        params: Default::default(),
    });
    let loc = GitLoc::from_db("/wt/x", None);
    let provider = outcome_for(Some(provider_spec_with_transport()), true, None);
    let explicit = LaunchExtras {
        cmd_override: Some("codex exec \"--sandbox\" read-only --json pwd"),
        ..Default::default()
    };
    let spec = compose_spec(&cfg, "/wt/x", None, "codex", &loc, &provider, explicit)
        .expect("provider command composes");
    let joined = spec.argv.join(" ");
    assert!(
        joined.contains("sandbox_mode=\"danger-full-access\""),
        "{joined}"
    );
    assert!(
        !joined.contains("--sandbox"),
        "superseded sandbox flag remains: {joined}"
    );
    assert!(spec.provider_sandbox, "launch policy must match final argv");
    assert!(
        joined.contains("--json pwd"),
        "unrelated arguments were lost: {joined}"
    );

    let local = outcome_for(None, false, None);
    let spec = compose_spec(&cfg, "/wt/x", None, "codex", &loc, &local, explicit)
        .expect("local command composes");
    assert!(spec.argv.join(" ").contains("--sandbox"));
    assert!(!spec.provider_sandbox);

    // A custom bridge has a transport but is not proof of a VM boundary.
    let mut custom_bridge = provider_spec_with_transport();
    if let thegn_core::placement::Placement::Provider(p) = &mut custom_bridge.placement {
        p.control_prefix = vec!["custom-bridge".into(), "build-host-1".into()];
        p.interactive_prefix = p.control_prefix.clone();
    }
    let custom = outcome_for(Some(custom_bridge), true, None);
    let spec = compose_spec(&cfg, "/wt/x", None, "codex", &loc, &custom, explicit)
        .expect("unconfirmed custom bridge keeps Codex settings");
    assert!(spec.argv.join(" ").contains("--sandbox"));
    assert!(!spec.provider_sandbox);

    let mut agent_only_spec = provider_spec_without_transport();
    agent_only_spec.placement = thegn_core::placement::Placement::AgentOnly {
        provider: "sprites".into(),
        environment: "agent-only".into(),
    };
    let agent_only = outcome_for(Some(agent_only_spec), true, None);
    assert!(compose_spec(&cfg, "/wt/x", None, "codex", &loc, &agent_only, explicit).is_err());

    let mut fallback = outcome_for(None, false, None);
    fallback.degraded_from_provider = true;
    let local_fallback = compose_spec(&cfg, "/wt/x", None, "codex", &loc, &fallback, explicit)
        .expect("local fallback composes");
    assert!(local_fallback.argv.join(" ").contains("--sandbox"));
    assert!(!local_fallback.provider_sandbox);

    let claude = compose_spec(
        &cfg,
        "/wt/x",
        None,
        "coder",
        &loc,
        &provider,
        LaunchExtras {
            cmd_override: Some("claude -p pwd"),
            ..Default::default()
        },
    )
    .expect("named Claude backend on a Codex role composes");
    assert!(!claude.argv.join(" ").contains("sandbox_mode"));
    assert!(!claude.provider_sandbox);
}

#[test]
fn remote_split_composition_applies_target_overrides_and_unique_identity() {
    use thegn_core::config::Config;

    let cfg = Config::default();
    let loc = GitLoc::from_db("/wt/x", None);
    let provider = outcome_for(Some(provider_spec_with_transport()), true, None);
    let env = vec![("SPLIT_TEST".to_string(), "target value".to_string())];
    let compose = |identity, command| {
        compose_spec(
            &cfg,
            "/wt/x",
            None,
            "shell",
            &loc,
            &provider,
            LaunchExtras {
                cmd_override: command,
                interactive_session_identity: Some(identity),
                working_directory: Some("/remote/worktree/subdir"),
                env: &env,
                ..Default::default()
            },
        )
        .expect("remote split command composes")
    };

    let first = compose("thegn-split-first", Some("exec bash"));
    let second = compose("thegn-split-second", Some("exec bash"));
    let bare = compose("thegn-split-bare", None);
    let first_argv = first.argv.join(" ");
    let second_argv = second.argv.join(" ");
    let bare_argv = bare.argv.join(" ");

    assert!(first.remote);
    assert!(first_argv.contains("thegn-split-first"), "{first_argv}");
    assert!(
        first_argv.contains("/remote/worktree/subdir"),
        "{first_argv}"
    );
    assert!(
        first_argv.contains("SPLIT_TEST=target value"),
        "{first_argv}"
    );
    assert_ne!(
        first_argv, second_argv,
        "split identities must not share dtach"
    );
    assert!(bare.remote);
    assert!(bare_argv.contains("thegn-split-bare"), "{bare_argv}");
    assert_ne!(
        bare_argv, first_argv,
        "bare split must keep shell resolution distinct"
    );
}

/// THE-2044: no settled outcome that claims a remote/provider env may compose
/// a host argv, and a provider spec with no transport is refused.
#[test]
fn host_argv_refusal_blocks_remote_host_shells() {
    // `(None, None)` while the outcome claims a remote env → refused.
    let r = host_argv_refusal(&outcome_for(None, true, None)).expect("is_remote host shell");
    assert!(r.contains("on the host"), "{r}");
    // …or a persisted provider location → refused.
    let blob = GitLoc::provider_db_string(&["x".to_string(), "--".to_string()], "/workspace");
    assert!(host_argv_refusal(&outcome_for(None, false, Some(blob))).is_some());
    // A provider spec with empty prefixes → refused.
    let r = host_argv_refusal(&outcome_for(
        Some(provider_spec_without_transport()),
        true,
        None,
    ))
    .expect("provider spec with no transport");
    assert!(r.contains("no remote exec transport"), "{r}");
    // A genuinely local outcome (host or local spec) → allowed.
    assert!(host_argv_refusal(&outcome_for(None, false, None)).is_none());
    assert!(
        host_argv_refusal(&outcome_for(
            Some(sandbox_with_invalid_volume()),
            false,
            None
        ))
        .is_none()
    );
}

#[test]
fn compose_spec_refuses_provider_spec_without_transport() {
    let _state = crate::testenv::IsolatedState::new();
    let cfg = Config::default();
    let loc = GitLoc::from_db("/wt/x", None);
    let outcome = outcome_for(Some(provider_spec_without_transport()), true, None);
    let error = compose_spec(
        &cfg,
        "/wt/x",
        None,
        "shell",
        &loc,
        &outcome,
        LaunchExtras::default(),
    )
    .expect_err("a provider spec with no transport must never compose a host argv");
    let halt = error
        .downcast_ref::<SandboxHalt>()
        .expect("refusal is a SandboxHalt");
    assert!(
        halt.reason.contains("no remote exec transport"),
        "{}",
        halt.reason
    );
    assert_eq!(halt.placement, "daytona:dev");

    // The spec-less remote outcome is refused the same way.
    let error = compose_spec(
        &cfg,
        "/wt/x",
        None,
        "shell",
        &loc,
        &outcome_for(None, true, None),
        LaunchExtras::default(),
    )
    .expect_err("a remote env must never fall back to a host shell here");
    assert!(error.downcast_ref::<SandboxHalt>().is_some());
}

#[test]
fn unset_sprites_asks_once_and_withholds_headless() {
    use thegn_core::config::{EnvProviderConfig, ModelCredentials};
    use thegn_core::model_credential_consent::Launch;

    let mut pc = EnvProviderConfig {
        api_version: None,
        provider: "sprites".into(),
        ..Default::default()
    };
    assert_eq!(sprites_credential_launch(&pc, None, true), Launch::Ask);
    assert_eq!(
        sprites_credential_launch(&pc, None, false),
        Launch::Withhold
    );
    assert_eq!(
        sprites_credential_launch(
            &pc,
            Some(thegn_core::model_credential_consent::Consent::Never),
            true
        ),
        Launch::Withhold
    );
    assert_eq!(
        sprites_credential_launch(
            &pc,
            Some(thegn_core::model_credential_consent::Consent::Forward),
            true
        ),
        Launch::Forward
    );
    assert_eq!(
        sprites_credential_mode(Some(thegn_core::model_credential_consent::Consent::Forward)),
        ModelCredentials::Upload
    );
    assert_eq!(sprites_credential_mode(None), ModelCredentials::None);
    assert_eq!(
        sprites_credential_mode(Some(thegn_core::model_credential_consent::Consent::Never)),
        ModelCredentials::None
    );

    pc.model_credentials = ModelCredentials::Upload;
    pc.mark_model_credentials_explicit();
    assert_eq!(sprites_credential_launch(&pc, None, true), Launch::Forward);
}

#[test]
fn model_credential_not_now_is_consumed_once() {
    let provider = "sprites-test-not-now";
    let worktree = "/tmp/thegn-not-now-wt";
    assert!(!take_model_credentials_not_now(provider, worktree));
    withhold_model_credentials_once(provider, worktree);
    assert!(take_model_credentials_not_now(provider, worktree));
    assert!(!take_model_credentials_not_now(provider, worktree));
}

#[test]
fn model_credential_memo_is_scoped_by_provider_and_worktree() {
    let provider = "sprites-test-memo";
    memo_model_credential_consent(
        provider,
        "/tmp/thegn-memo-a",
        thegn_core::model_credential_consent::Consent::Forward,
    );
    assert_eq!(
        memo_model_credential_consent_get(provider, "/tmp/thegn-memo-a"),
        Some(thegn_core::model_credential_consent::Consent::Forward)
    );
    assert_eq!(
        memo_model_credential_consent_get(provider, "/tmp/thegn-memo-b"),
        None
    );
}

#[test]
fn unset_sprites_headless_withholds_and_names_the_config_key() {
    use thegn_core::config::EnvProviderKind;
    use thegn_core::config::ModelCredentials;

    let grant = thegn_core::provider_credentials::model_grant(
        EnvProviderKind::Sprites,
        ModelCredentials::None,
        false,
    );
    assert!(!grant.env_keys && !grant.login_files);
    let notice = sprites_withheld_notice(
        "remote",
        &["ANTHROPIC_API_KEY".into(), "agent logins".into()],
    )
    .expect("withheld names produce a hint");
    assert!(notice.contains("model_credentials"));
    assert!(notice.contains("ANTHROPIC_API_KEY"));
    assert!(notice.contains("agent logins"));
}

/// THE-3823: a provisioning run handed the caller's state-DB handle reads the
/// repo root from it and never opens a second DB.
#[test]
fn provision_repo_root_uses_the_supplied_db_without_reopening() {
    use thegn_core::store::WorkspaceStore;

    let db = Db::open_memory().unwrap();
    let worktree = "/x/app/.thegn/wt";
    db.put_worktree("app/wt", "/x/app", worktree, "tg/wt", None, None)
        .unwrap();
    let opened = std::cell::Cell::new(false);
    let root = provision_repo_root(Some(&db), worktree, || {
        opened.set(true);
        Db::open_memory()
    });
    assert_eq!(root, PathBuf::from("/x/app"));
    assert!(!opened.get(), "a supplied DB must not be reopened");
}

/// Without a supplied handle the run still opens one to find the repo root.
#[test]
fn provision_repo_root_opens_a_db_only_when_none_is_supplied() {
    use thegn_core::store::WorkspaceStore;

    let worktree = "/x/app/.thegn/wt";
    let opened = std::cell::Cell::new(false);
    let root = provision_repo_root(None, worktree, || {
        opened.set(true);
        let db = Db::open_memory()?;
        db.put_worktree("app/wt", "/x/app", worktree, "tg/wt", None, None)?;
        Ok::<_, anyhow::Error>(db)
    });
    assert_eq!(root, PathBuf::from("/x/app"));
    assert!(opened.get());
}

/// THE-3821: a launch resolves the agent entry's `[[agents]].env` once — the
/// `file:` secret read and any "did not resolve" warning happen in
/// `launch_spec_full_with_db_impl`, and the composition reuses that result
/// instead of reading the secret file from disk a second time.
#[test]
fn compose_spec_resolved_reuses_the_callers_expanded_agent_env() {
    let dir = tempfile::tempdir().expect("secret dir");
    let secret = dir.path().join("token");
    let write_secret = |value: &str| {
        thegn_core::fsperm::open_rooted_dir(dir.path())
            .and_then(|root| root.publish_owner_only_file("token".as_ref(), value.as_bytes()))
            .expect("owner-only secret");
    };
    write_secret("first-read");

    let mut cfg = cfg_with(&[("codex", "codex")], &[]);
    cfg.agents[0].env.insert(
        "API_TOKEN".into(),
        format!("file:{}", secret.to_string_lossy()),
    );
    let agent_env = resolved_agent_env(&cfg, "codex", LaunchExtras::default())
        .expect("configured agent resolves");
    assert!(agent_env.contains(&("API_TOKEN".into(), "first-read".into())));

    // A second read of the secret file would now observe a different value.
    write_secret("second-read");
    let host = outcome_for(None, false, None);
    let loc = GitLoc::from_db("/wt/x", None);
    let spec = compose_spec_resolved(
        &cfg,
        "/wt/x",
        None,
        "codex",
        &loc,
        &host,
        LaunchExtras::default(),
        CommandAgent::Unresolved,
        Some(agent_env.as_slice()),
    )
    .expect("host pane composes");
    assert!(
        spec.env
            .contains(&("API_TOKEN".into(), "first-read".into())),
        "composition re-read the secret file: {:?}",
        spec.env
    );
    assert!(
        !spec
            .env
            .contains(&("API_TOKEN".into(), "second-read".into()))
    );

    let contract: Vec<_> = spec
        .env
        .iter()
        .filter(|(key, _)| key == "THEGN_CONTRACT")
        .collect();
    assert_eq!(contract, [&("THEGN_CONTRACT".into(), "1".into())]);

    // The public entry point still resolves the env itself for callers that
    // have not (the wizard, tests).
    let standalone = compose_spec(
        &cfg,
        "/wt/x",
        None,
        "codex",
        &loc,
        &host,
        LaunchExtras::default(),
    )
    .expect("host pane composes");
    assert!(
        standalone
            .env
            .contains(&("API_TOKEN".into(), "second-read".into()))
    );
}

/// Run `f` under a WARN fmt subscriber and return its result with everything it
/// logged. Used to count secret-expansion attempts without touching the file.
fn capture_warn_log<T>(f: impl FnOnce() -> T) -> (T, String) {
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex};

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

    let capture = Capture(Arc::new(Mutex::new(Vec::new())));
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .without_time()
        .with_ansi(false)
        .with_writer(capture.clone())
        .finish();
    let result = tracing::subscriber::with_default(subscriber, f);
    let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    (result, log)
}

/// THE-3821: standalone composition expands `[[agents]].env` secrets only at
/// the original eligibility point — after command selection succeeds. A
/// permission-refused command must not read the secret file.
#[test]
fn compose_spec_skips_agent_env_expansion_when_the_command_is_refused() {
    let dir = tempfile::tempdir().expect("secret dir");
    let mut cfg = cfg_with(&[("coder", "pi")], &[]);
    cfg.agents[0].permissions = vec!["Read".into()];
    cfg.agents[0].env.insert(
        "API_TOKEN".into(),
        format!("file:{}", dir.path().to_string_lossy()),
    );
    let host = outcome_for(None, false, None);
    let loc = GitLoc::from_db("/wt/x", None);
    let (result, log) = capture_warn_log(|| {
        compose_spec(
            &cfg,
            "/wt/x",
            None,
            "coder",
            &loc,
            &host,
            LaunchExtras::default(),
        )
    });
    let error = result.expect_err("permission policy hold refuses the launch");
    assert!(
        format!("{error:#}").contains("permission policy hold"),
        "{error:#}"
    );
    assert!(
        !log.contains("file secret refused"),
        "a refused command must not expand agent env secrets: {log}"
    );
}

/// THE-3821: a full host launch expands the agent entry's `file:` secret once
/// (the provider-home env reads it) and hands the result to composition,
/// instead of calling the public `compose_spec` wrapper and expanding it a
/// second time.
#[test]
fn launch_spec_full_expands_agent_env_secrets_once() {
    use thegn_core::config::{Config, SandboxBackend, SandboxConfig};
    use thegn_core::store::WorkspaceStore;

    let _state = crate::testenv::IsolatedState::new();
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().to_string_lossy().into_owned();
    let db = Db::open().unwrap();
    db.put_worktree("app/wt", &wt, &wt, "main", Some("garbage"), None)
        .unwrap();
    drop(db);
    // An existing directory is refused as a secret file on every platform, so
    // each expansion attempt emits one "file secret refused" warning.
    let mut cfg = Config {
        sandbox: SandboxConfig {
            backend: SandboxBackend::None,
            inject_devshell: false,
            // Host-semantics fixture: a `sealed` profile refuses a host landing.
            profile: thegn_core::config::SandboxProfile::Hardened,
            ..SandboxConfig::default()
        },
        ..cfg_with(&[("worker", "codex")], &[])
    };
    cfg.agents[0].env.insert(
        "API_TOKEN".into(),
        format!("file:{}", dir.path().to_string_lossy()),
    );

    let (result, log) = capture_warn_log(|| {
        launch_spec_full(
            &cfg,
            &wt,
            None,
            "worker",
            false,
            LaunchExtras {
                suppress_agent_record: true,
                ..Default::default()
            },
        )
    });
    let spec = result.expect("a host launch resolves");
    assert_eq!(spec.backend, "host");
    assert_eq!(
        log.matches("file secret refused").count(),
        1,
        "expected exactly one secret expansion attempt: {log}"
    );
}

/// THE-5440: an open of an already provisioned sprite skips the plan, so the
/// short-circuit itself must reach the retry of a failed local copy.
#[test]
fn opening_a_provisioned_sprite_checks_a_failed_local_copy() {
    use std::io::{Read, Write};
    use thegn_core::store::WorkspaceStore as _;

    let _state =
        thegn_core::testenv::IsolatedState::with_env(&[("TG_TEST_PARITY_RETRY_TOKEN", "t")]);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = std::sync::Arc::clone(&requests);
    // Detached: it serves until the test process ends.
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut request = Vec::new();
            let mut chunk = [0_u8; 4096];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                match stream.read(&mut chunk) {
                    Ok(count) if count > 0 => request.extend_from_slice(&chunk[..count]),
                    _ => break,
                }
            }
            let line = String::from_utf8_lossy(&request)
                .lines()
                .next()
                .unwrap_or_default()
                .to_string();
            let (status, body) = if line.contains("/exec") {
                ("404 Not Found", "")
            } else if line.contains("/fs/read") {
                ("200 OK", "ok\n")
            } else {
                (
                    "200 OK",
                    r#"{"name":"sb-parity","status":"running","sprites":[{"name":"sb-parity"}],"has_more":false}"#,
                )
            };
            seen.lock().unwrap().push(line);
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
        }
    });

    let mut cfg = Config::default();
    cfg.env.insert(
        "sprites".into(),
        thegn_core::config::EnvConfig {
            placement: thegn_core::config::PlacementMode::Provider,
            provider: thegn_core::config::EnvProviderConfig {
                provider: "sprites".into(),
                id: "sb-parity".into(),
                api_base: format!("http://{address}/v1"),
                api_key_env: "TG_TEST_PARITY_RETRY_TOKEN".into(),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let worktree = tempfile::tempdir().unwrap();
    let wt = worktree.path().to_string_lossy().into_owned();
    let id = crate::provider_factory::provider_sandbox_name(&cfg, &wt, "sprites").unwrap();
    // The ownership check refuses a sprite this instance has no record of.
    let provider = provider_for_named(&cfg.env["sprites"].provider, &id).unwrap();
    let thegn_svc::provider::Provider::Sprites(sprites) = &provider else {
        panic!("a sprites env builds a Sprites provider");
    };
    thegn_svc::sprites::ledger::adopt(sprites.scope().expect("owner scope"), &id, 0).unwrap();
    crate::provider_workdir::cache_home(&id, "/home/sprite");
    crate::provider_workdir::mark_provisioned(&id);
    let db = Db::open().unwrap();
    db.set_ui_state("parity_degraded", &wt, "upload failed")
        .unwrap();
    db.set_ui_state(
        "parity_retry",
        &wt,
        &format!(r#"{{"sandbox":"{id}","checkout":{{"head":null,"branch":"refs/heads/main"}}}}"#),
    )
    .unwrap();

    let outcome = provision_provider_env_inner(
        &cfg,
        &wt,
        "sprites",
        None,
        ProvisionMode::Foreground,
        Some(&db),
        &mut |_: &[ProvisionStepView]| {},
    );
    let requests = requests.lock().unwrap();
    assert!(
        requests.iter().any(|line| line.contains("TG-STATE-OK")),
        "no checkout check was sent: {requests:#?}; outcome {:?}",
        outcome.err()
    );
    // The check could not run, so nothing was spent or cleared.
    assert!(db.get_ui_state("parity_retry", &wt).unwrap().is_some());
    assert!(db.get_ui_state("parity_degraded", &wt).unwrap().is_some());
}
