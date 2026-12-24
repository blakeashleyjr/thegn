use super::*;
use std::path::Path;

const TOKEN_VAR: &str = "THEGN_TEST_JOBS_TOKEN";
const MISSING_VAR: &str = "THEGN_TEST_JOBS_TOKEN_NEVER_SET";

fn pc(provider: &str) -> EnvProviderConfig {
    EnvProviderConfig {
        api_version: None,
        provider: provider.into(),
        ..Default::default()
    }
}

fn sprites(id: &str, token_var: &str) -> EnvProviderConfig {
    EnvProviderConfig {
        api_version: None,
        id: id.into(),
        api_key_env: token_var.into(),
        ..pc("sprites")
    }
}

fn vercel(team: &str, project: &str, token_var: &str) -> EnvProviderConfig {
    EnvProviderConfig {
        api_version: None,
        team_id: team.into(),
        project_id: project.into(),
        api_key_env: token_var.into(),
        ..pc("vercel")
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap()
}

fn try_build(pc: &EnvProviderConfig, rt: &tokio::runtime::Runtime) -> Result<Runner, RunnerError> {
    build_from(
        "ci",
        pc,
        &JobsConfig::default(),
        "demo",
        Path::new("."),
        rt.handle().clone(),
    )
}

#[test]
fn an_explicit_request_beats_the_configured_runner() {
    let mut cfg = Config::default();
    assert_eq!(select_env(&cfg, None), Err(RunnerError::NotSelected));
    assert_eq!(select_env(&cfg, Some("  ")), Err(RunnerError::NotSelected));
    cfg.jobs.runner = " configured ".into();
    assert_eq!(select_env(&cfg, None), Ok("configured"));
    assert_eq!(select_env(&cfg, Some("asked")), Ok("asked"));
    assert_eq!(select_env(&cfg, Some("")), Ok("configured"));
}

#[test]
fn the_project_key_is_alias_safe() {
    assert_eq!(
        project_key(Path::new("/r/My_Repo.git")).as_deref(),
        Some("my-repo")
    );
    assert_eq!(
        project_key(Path::new("/r/--a  b--")).as_deref(),
        Some("a-b")
    );
    assert_eq!(project_key(Path::new("/r/___")), None);
    let long = format!("/r/{}", "x".repeat(200));
    assert_eq!(project_key(Path::new(&long)).map(|key| key.len()), Some(48));
}

#[test]
fn an_unknown_env_and_an_unsupported_provider_are_named() {
    let rt = runtime();
    let cfg = Config::default();
    let error = build(&cfg, "ghost", "demo", Path::new("."), rt.handle().clone())
        .err()
        .unwrap();
    assert_eq!(error, RunnerError::UnknownEnv("ghost".into()));
    assert!(error.to_string().contains("[env.ghost]"), "{error}");

    let error = try_build(&pc("fly"), &rt).err().unwrap();
    assert_eq!(
        error,
        RunnerError::UnsupportedProvider {
            env: "ci".into(),
            provider: "fly".into()
        }
    );
    assert!(
        error.to_string().contains("only sprites and vercel"),
        "{error}"
    );
}

#[test]
fn a_sprites_env_needs_one_fixed_sprite_before_any_token_is_resolved() {
    let rt = runtime();
    let error = try_build(&sprites("", MISSING_VAR), &rt).err().unwrap();
    assert_eq!(
        error,
        RunnerError::MissingBinding {
            env: "ci".into(),
            field: "id",
            what: "the one Sprite this project is bound to"
        }
    );
    assert!(
        error.to_string().contains("set id in [env.ci.provider]"),
        "{error}"
    );

    let error = try_build(&sprites("wt-{worktree}", MISSING_VAR), &rt)
        .err()
        .unwrap();
    assert!(
        matches!(error, RunnerError::InvalidBinding { .. }),
        "{error}"
    );
    assert!(error.to_string().contains("template"), "{error}");
}

#[test]
fn a_vercel_env_needs_a_team_and_a_project_before_any_token_is_resolved() {
    let rt = runtime();
    let error = try_build(&vercel("", "prj_abc", MISSING_VAR), &rt)
        .err()
        .unwrap();
    assert!(
        matches!(
            error,
            RunnerError::MissingBinding {
                field: "team_id",
                ..
            }
        ),
        "{error}"
    );
    let error = try_build(&vercel("team_abc", " ", MISSING_VAR), &rt)
        .err()
        .unwrap();
    assert!(
        matches!(
            error,
            RunnerError::MissingBinding {
                field: "project_id",
                ..
            }
        ),
        "{error}"
    );
}

#[test]
fn a_missing_token_is_a_typed_error_that_names_the_reference_only() {
    let _state = crate::testenv::IsolatedState::new();
    let rt = runtime();
    for env in [
        sprites("ci-sprite", MISSING_VAR),
        vercel("team_abc", "prj_abc", MISSING_VAR),
    ] {
        let error = try_build(&env, &rt).err().unwrap();
        match &error {
            RunnerError::NoToken { env, detail } => {
                assert_eq!(env, "ci");
                assert!(detail.contains(MISSING_VAR), "{detail}");
            }
            other => panic!("expected NoToken, got {other:?}"),
        }
    }
}

#[test]
fn a_bound_sprites_env_builds_a_runner_with_the_sprite_alias() {
    let _state = crate::testenv::IsolatedState::with_env(&[(TOKEN_VAR, "sprites-secret")]);
    let rt = runtime();
    let runner = try_build(&sprites("ci-sprite", TOKEN_VAR), &rt)
        .ok()
        .unwrap();
    assert_eq!(runner.alias(), "sprites-ci-sprite");
    assert!(matches!(runner, Runner::Sprites(_)));
}

#[test]
fn a_bound_vercel_env_builds_a_runner_with_the_project_alias() {
    let _state = crate::testenv::IsolatedState::with_env(&[(TOKEN_VAR, "vercel-secret")]);
    let rt = runtime();
    let runner = try_build(&vercel("team_abc", "prj_abc", TOKEN_VAR), &rt)
        .ok()
        .unwrap();
    assert_eq!(runner.alias(), "vercel-demo");
    assert!(matches!(runner, Runner::Vercel(_)));
}

#[test]
fn a_built_runner_carries_the_configured_attempt_budgets() {
    let _state = crate::testenv::IsolatedState::with_env(&[(TOKEN_VAR, "org/123/tid/value")]);
    let rt = runtime();
    let mut cfg = Config::default();
    cfg.jobs.attempt_deadline_secs = 1200;
    cfg.jobs.transfer_budget_secs = 300;
    for (name, mut provider) in [
        ("sp", sprites("ci-sprite", TOKEN_VAR)),
        ("vx", vercel("team_abc", "prj_abc", TOKEN_VAR)),
    ] {
        for (own, want) in [(0, 1200), (600, 600)] {
            provider.job_attempt_deadline_secs = own;
            cfg.env.insert(
                name.into(),
                EnvConfig {
                    provider: provider.clone(),
                    ..Default::default()
                },
            );
            let runner = build(&cfg, name, "demo", Path::new("."), rt.handle().clone())
                .ok()
                .unwrap();
            let budgets = match &runner {
                Runner::Sprites(r) => (r.options().deadline, r.options().transfer_budget),
                Runner::Vercel(r) => (r.options().deadline, r.options().transfer_budget),
                Runner::Ssh(_) => panic!("{name} is a provider env"),
            };
            assert_eq!(
                budgets,
                (Duration::from_secs(want), Duration::from_secs(300)),
                "{name} with override {own}"
            );
        }
    }
}

#[test]
fn an_ssh_placement_is_selected_by_the_factory_and_needs_no_provider_token() {
    let rt = runtime();
    let mut cfg = Config::default();
    let mut env = EnvConfig {
        placement: thegn_core::config::PlacementMode::Ssh,
        ..Default::default()
    };
    env.ssh.host = "build-host-1".into();
    env.builder = Some(thegn_core::config::EnvBuilderConfig {
        min_free_ram_mib: 2048,
        ..Default::default()
    });
    cfg.env.insert("builder".into(), env);

    let runner = build(&cfg, "builder", "demo", Path::new("."), rt.handle().clone())
        .ok()
        .unwrap();
    assert!(matches!(runner, Runner::Ssh(_)));
    assert_eq!(runner.alias(), "ssh-builder");
}

#[test]
fn a_named_ssh_host_overrides_conflicting_inline_target_settings() {
    let rt = runtime();
    let mut cfg = Config::default();
    let mut ssh_env = EnvConfig {
        placement: thegn_core::config::PlacementMode::Ssh,
        host: "named-builder".into(),
        ..Default::default()
    };
    ssh_env.ssh.host = "stale-inline@wrong-host".into();
    ssh_env.ssh.jump_host = "wrong-jump".into();
    cfg.env.insert("builder".into(), ssh_env);
    cfg.host.insert(
        "named-builder".into(),
        thegn_core::host_config::HostConfig {
            ssh: thegn_core::config::EnvSshConfig {
                host: "build-host-1".into(),
                jump_host: "jump.example.test".into(),
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let runner = build(&cfg, "builder", "demo", Path::new("."), rt.handle().clone())
        .ok()
        .unwrap();
    let Runner::Ssh(runner) = runner else {
        panic!("expected an SSH selected runner");
    };
    let argv = runner.remote_argv("exit 0", &[]);
    assert!(argv.contains(&"build-host-1".to_owned()), "{argv:?}");
    assert!(!argv.contains(&"wrong-host".to_owned()), "{argv:?}");
    let jump = argv
        .iter()
        .position(|arg| arg == "-J")
        .expect("jump option");
    assert_eq!(argv[jump + 1], "jump.example.test");
}

#[test]
fn no_error_message_carries_the_token_value() {
    let _state = crate::testenv::IsolatedState::with_env(&[(TOKEN_VAR, "super-secret-value")]);
    let rt = runtime();
    let error = try_build(&sprites("Not Valid", TOKEN_VAR), &rt)
        .err()
        .unwrap();
    assert!(!error.to_string().contains("super-secret-value"), "{error}");
}

#[test]
fn an_idle_ledger_has_no_pending_work_and_no_projects() {
    let _state = crate::testenv::IsolatedState::new();
    for kind in [EnvProviderKind::Sprites, EnvProviderKind::Vercel] {
        assert!(ledger_projects(kind).is_empty());
        assert!(!has_pending_work(kind, "demo"));
    }
    assert!(ledger_projects(EnvProviderKind::Fly).is_empty());
    assert!(!has_pending_work(EnvProviderKind::Fly, "demo"));
}

#[test]
fn an_unconfigured_runner_starts_no_reconcile() {
    // No runtime is entered: the early return must happen before
    // `Handle::current()`, which would panic here.
    spawn_startup_reconcile(&Config::default());
    let mut cfg = Config::default();
    cfg.jobs.runner = "ghost".into();
    spawn_startup_reconcile(&cfg);
}

#[test]
fn startup_reconcile_covers_every_job_env_with_the_configured_runner_first() {
    let mut cfg = Config::default();
    for (name, provider) in [
        ("alpha", sprites("a", TOKEN_VAR)),
        ("beta", vercel("team_1", "prj_1", TOKEN_VAR)),
        ("gamma", sprites("g", TOKEN_VAR)),
        ("local", pc("local")),
    ] {
        cfg.env.insert(
            name.into(),
            thegn_core::config::EnvConfig {
                provider,
                ..Default::default()
            },
        );
    }
    let names = |cfg: &Config| -> Vec<String> {
        reconcile_targets(cfg)
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    };
    // No configured runner: every Sprites/Vercel env, by name; others are left out.
    assert_eq!(names(&cfg), ["alpha", "beta", "gamma"]);
    // The configured runner leads; the rest keep name order.
    cfg.jobs.runner = "gamma".into();
    assert_eq!(names(&cfg), ["gamma", "alpha", "beta"]);
    // A runner naming a missing env does not hide the other envs.
    cfg.jobs.runner = "ghost".into();
    assert_eq!(names(&cfg), ["alpha", "beta", "gamma"]);
}

#[test]
fn an_unresolvable_env_is_skipped_without_failing_the_pass() {
    let _state = crate::testenv::IsolatedState::new();
    let rt = runtime();
    // Neither env can resolve a token or a binding, and no ledger has pending
    // work: the pass must complete without building a runner or panicking.
    let targets = vec![
        ("broken".to_owned(), sprites("", MISSING_VAR)),
        ("gone".to_owned(), vercel("", "", MISSING_VAR)),
    ];
    reconcile_all(&targets, &JobsConfig::default(), rt.handle());
}

#[test]
fn startup_reattach_skips_live_leases_and_rows_without_a_session() {
    use sprites_job::{AttemptState, OwnerLease};
    let now = thegn_core::util::now_ms();
    let live = OwnerLease::current(now);
    let mut dead = OwnerLease::current(now);
    dead.heartbeat_ms = now - 3_600_000;
    dead.boot_id = Some("some-other-boot".to_owned());
    let orphan = |state, session, lease: Option<&OwnerLease>| {
        is_orphaned_running(state, session, lease, now)
    };
    // A live owner (fresh heartbeat) is never touched.
    assert!(!orphan(AttemptState::Running, Some("s"), Some(&live)));
    // A dead owner, or a row with no lease at all, is reattached.
    assert!(orphan(AttemptState::Running, Some("s"), Some(&dead)));
    assert!(orphan(AttemptState::Running, Some("s"), None));
    // Nothing to follow without a session handle, and only `Running` rows count.
    assert!(!orphan(AttemptState::Running, None, None));
    assert!(!orphan(AttemptState::Dispatching, Some("s"), None));
    assert!(!orphan(AttemptState::Finished, Some("s"), None));
    assert!(orphaned_running(&[], now).is_empty());
}
