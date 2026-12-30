use super::*;

#[test]
fn remote_split_spec_keeps_transport_environment_and_remote_metadata() {
    let sibling = thegn_svc::control::split_spec(
        OpenSpec::default(),
        SessionInfo {
            id: "target".into(),
            worktree: Some("/remote/worktree".into()),
            cwd: Some("/home/build/worktree".into()),
            rows: 40,
            cols: 120,
            ..Default::default()
        },
    );
    let launch = crate::agent::LaunchSpec {
        secret_env_file: None,
        argv: vec!["ssh".into(), "remote-shell-command".into()],
        cwd: None,
        env: vec![("REMOTE_ENV".into(), "yes".into())],
        backend: "host".into(),
        warnings: Vec::new(),
        degraded: false,
        remote: true,
        provider_sandbox: false,
    };

    let split = remote_split_spec(sibling, launch);

    assert_eq!(
        split.argv,
        vec!["ssh".to_string(), "remote-shell-command".to_string()]
    );
    assert_eq!(split.cwd, None);
    assert_eq!(split.worktree.as_deref(), Some("/remote/worktree"));
    assert_eq!((split.rows, split.cols), (40, 120));
    assert_eq!(split.env, vec![("REMOTE_ENV".into(), "yes".into())]);
    assert!(split.already_capped);
}

#[test]
fn split_launch_seam_preserves_bare_shell_overrides_and_fresh_remote_identity() {
    let requested = OpenSpec {
        argv: vec!["bash".into()],
        cwd: Some("/remote/worktree/subdir".into()),
        env: vec![("SPLIT_TEST".into(), "1".into())],
        ..Default::default()
    };
    let command = Some(format!("exec {}", thegn_core::util::sh_quote("bash")));
    let requested_cwd = requested.cwd.clone();
    let requested_env = requested.env.clone();
    let launch_for = |identity: &str| {
        resolve_split_launch(
            command.as_deref(),
            requested_cwd.as_deref(),
            &requested_env,
            identity,
            |extras| {
                assert_eq!(extras.cmd_override, command.as_deref());
                assert_eq!(extras.working_directory, requested_cwd.as_deref());
                assert_eq!(extras.env, requested_env.as_slice());
                assert_eq!(extras.interactive_session_identity, Some(identity));
                Ok(crate::agent::LaunchSpec {
                    secret_env_file: None,
                    argv: vec!["ssh".into(), format!("dtach:{identity}")],
                    cwd: None,
                    env: vec![("TRANSPORT".into(), "set".into())],
                    backend: "host".into(),
                    warnings: Vec::new(),
                    degraded: false,
                    remote: true,
                    provider_sandbox: false,
                })
            },
        )
        .expect("fake remote launch resolves")
    };
    let target = SessionInfo {
        id: "parent".into(),
        worktree: Some("/remote/worktree".into()),
        cwd: Some("/remote/worktree".into()),
        rows: 24,
        cols: 80,
        ..Default::default()
    };
    let first = remote_split_spec(
        thegn_svc::control::split_spec(requested.clone(), target.clone()),
        launch_for("fresh-one"),
    );
    let second = remote_split_spec(
        thegn_svc::control::split_spec(requested, target),
        launch_for("fresh-two"),
    );

    assert_eq!(
        first.argv,
        vec!["ssh".to_string(), "dtach:fresh-one".to_string()]
    );
    assert_eq!(
        second.argv,
        vec!["ssh".to_string(), "dtach:fresh-two".to_string()]
    );
    assert_eq!(first.cwd, None, "remote cwd stays in target-side command");
    assert_eq!(first.env, vec![("TRANSPORT".into(), "set".into())]);

    let bare = resolve_split_launch(None, None, &[], "bare-one", |extras| {
        assert_eq!(extras.cmd_override, None);
        assert_eq!(extras.working_directory, None);
        assert!(extras.env.is_empty());
        assert_eq!(extras.interactive_session_identity, Some("bare-one"));
        Ok(crate::agent::LaunchSpec {
            secret_env_file: None,
            argv: vec!["ssh".into(), "resolved-target-shell".into()],
            cwd: None,
            env: Vec::new(),
            backend: "host".into(),
            warnings: Vec::new(),
            degraded: false,
            remote: true,
            provider_sandbox: false,
        })
    })
    .expect("bare split leaves shell selection to placement resolver");
    assert_eq!(
        bare.argv,
        vec!["ssh".to_string(), "resolved-target-shell".to_string()]
    );
}

#[test]
fn launch_resolution_errors_are_internal_and_redacted() {
    let error = map_launch_resolution_error(anyhow::anyhow!(
        "could not open /private/state/thegn.db: SQL detail"
    ));
    assert_eq!(error.code(), thegn_svc::control::ControlErrorCode::Internal);
    assert!(matches!(error, ControlError::Internal(_)));
    assert!(!error.to_string().contains("/private/state/thegn.db"));
    assert!(!error.to_string().contains("SQL detail"));
    assert!(
        error
            .to_string()
            .contains("check daemon health with `thegn doctor` and retry")
    );
}

#[test]
fn configured_tool_name_is_a_typed_agent_launch_refusal() {
    let error = map_launch_resolution_error(anyhow::Error::new(
        crate::daemon::agent_open::AgentNameError::ConfiguredTool("lazygit".into()),
    ));
    assert_eq!(
        error.code(),
        thegn_svc::control::ControlErrorCode::BadRequest
    );
    assert!(matches!(error, ControlError::InvalidArgument(_)));
    assert!(error.to_string().contains("configured as a tool"));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn daemon_agent_open_reads_the_service_database() {
    let _state = crate::daemon::support::IsolatedState::new();
    let worktree = tempfile::tempdir().expect("isolated worktree");
    let mut config = thegn_core::config::Config::default();
    config.sandbox.enabled = false;
    config.agents.push(thegn_core::config::NamedCommand {
        backends: Vec::new(),
        drawer_scope: Default::default(),
        drawer_cwd: Default::default(),
        name: "worker".into(),
        command: "sh".into(),
        hints: Vec::new(),
        provider: None,
        harness: None,
        resume: false,
        route_via_proxy: false,
        model: None,
        env: Default::default(),
        permissions: Vec::new(),
        failover: Default::default(),
        params: Default::default(),
    });
    let (svc, _events) = service_with_config(0, config);
    let path = worktree.path().to_string_lossy().into_owned();
    svc.with_db(move |db| {
        thegn_core::store::WorkspaceStore::set_ui_state(db, "parity_degraded", &path, "x")?;
        Ok(())
    })
    .await
    .expect("mark service store degraded");

    let opened = svc
        .open(OpenSpec {
            cwd: Some(worktree.path().to_string_lossy().into_owned()),
            worktree: Some(worktree.path().to_string_lossy().into_owned()),
            rows: 24,
            cols: 80,
            agent: Some(thegn_svc::control::AgentLaunch {
                agent: "worker".into(),
                backend: None,
                prompt: "do it".into(),
                headless: Some(true),
                bind_worktree: false,
                resume: None,
                continue_last: false,
                stage: None,
                permissions: Vec::new(),
                widen_permissions: false,
                fork: false,
                native_session_id: None,
            }),
            ..Default::default()
        })
        .await;
    match opened {
        Err(error) => {
            assert_eq!(error.code(), thegn_svc::control::ControlErrorCode::Internal);
            assert!(
                !error
                    .to_string()
                    .contains(&worktree.path().display().to_string())
            );
        }
        Ok(session) => {
            let _ = svc.kill(&session.id).await;
            panic!("service-store parity marker must refuse autonomous launch");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_open_agent_preparation_does_not_hold_shared_db_lock() {
    struct ReleaseOnDrop(Option<std::sync::mpsc::Sender<()>>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(()); // best-effort: test release: the preparation hook may already have returned
            }
        }
    }

    let (svc, _) = service(0);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = std::sync::Mutex::new(release_rx);
    svc.launch_preparations
        .set_preparation_hook(Arc::new(move || {
            entered_tx
                .send(())
                .expect("signal actual agent preparation");
            release_rx
                .lock()
                .expect("preparation release mutex")
                .recv()
                .expect("release actual agent preparation");
            true
        }));
    let release = ReleaseOnDrop(Some(release_tx));
    let svc = Arc::new(svc);
    let opening_service = Arc::clone(&svc);
    let opening = tokio::spawn(async move {
        opening_service
            .open_with(
                OpenSpec {
                    worktree: Some("/tmp/thegn-agent-open-preparation-test".into()),
                    agent: Some(thegn_svc::control::AgentLaunch {
                        agent: "codex".into(),
                        backend: None,
                        prompt: String::new(),
                        headless: Some(false),
                        bind_worktree: false,
                        resume: None,
                        continue_last: false,
                        stage: None,
                        permissions: Vec::new(),
                        widen_permissions: false,
                        fork: false,
                        native_session_id: None,
                    }),
                    ..OpenSpec::default()
                },
                None,
            )
            .await
    });

    tokio::task::spawn_blocking(move || entered_rx.recv_timeout(std::time::Duration::from_secs(5)))
        .await
        .expect("preparation barrier waiter")
        .expect("sessions.open reached actual agent preparation");
    tokio::time::timeout(
        std::time::Duration::from_millis(500),
        svc.with_db(|_| Ok(())),
    )
    .await
    .expect("shared DB call finishes while real agent preparation is held")
    .expect("shared DB call succeeds");
    drop(release);
    assert!(
        opening
            .await
            .expect("sessions.open joins")
            .expect_err("test hook stops before launching a child")
            .to_string()
            .contains("preparation barrier")
    );
}

#[tokio::test]
async fn launch_preparation_locks_serialize_same_target_and_allow_distinct_targets() {
    let locks = LaunchPreparationLocks::new();
    let first = locks.enter("same-worktree".into()).await;
    let distinct = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        locks.enter("other-worktree".into()),
    )
    .await
    .expect("a separate target can prepare concurrently");
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            locks.enter("same-worktree".into()),
        )
        .await
        .is_err()
    );
    drop((first, distinct));
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            locks.enter("same-worktree".into()),
        )
        .await
        .is_ok()
    );
}

#[test]
fn session_search_scope_filters_worktree() {
    assert!(session_search_scope_matches(None, Some("/one")));
    assert!(session_search_scope_matches(Some("/one"), Some("/one")));
    assert!(session_search_scope_matches(
        Some("/one"),
        Some("/one/subdir")
    ));
    assert!(!session_search_scope_matches(Some("/two"), Some("/one")));
    assert!(!session_search_scope_matches(
        Some("/one"),
        Some("/one-other")
    ));
    assert!(!session_search_scope_matches(Some("/one"), None));
}

/// One wedged actor must not hang `sessions.search` (THE-3426): it is
/// skipped after a bounded wait, the reply says it is truncated, and the
/// sessions that did answer are still searched.
#[tokio::test(start_paused = true)]
async fn session_search_skips_a_wedged_actor_and_reports_truncation() {
    let (svc, _) = service(0);
    // Accepts the request into its mailbox and never answers.
    let (wedged_tx, _wedged_rx) = mpsc::channel(1);
    svc.sessions
        .lock()
        .await
        .insert("wedged".into(), shutdown_test_entry(wedged_tx));
    let (live_tx, mut live_rx) = mpsc::channel(1);
    let mut answering = shutdown_test_entry(live_tx);
    answering.meta.id = "answering".into();
    svc.sessions
        .lock()
        .await
        .insert("answering".into(), answering);
    tokio::spawn(async move {
        while let Some(msg) = live_rx.recv().await {
            if let SessionMsg::SearchHistory { reply } = msg {
                let mut history = thegn_core::history::HistoryBuffer::new(4);
                history.push_line_at("needle-42", std::time::SystemTime::now());
                let _ = reply.send(history);
            }
        }
    });

    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        svc.search_sessions("needle-42", None, false),
    )
    .await
    .expect("a wedged actor must not hang the search")
    .expect("search");
    assert!(reply.truncated, "a skipped actor marks the reply truncated");
    assert_eq!(reply.hits.len(), 1, "{:?}", reply.hits);
    assert_eq!(reply.hits[0].session_id, "answering");
}

#[test]
fn session_search_redacts_secret_shaped_text() {
    let line = redact_session_search_line("Authorization: Bearer ghp_123456789012345678901234");
    assert!(line.contains(thegn_core::log_redact::REDACTED));
    assert!(!line.contains("ghp_123456789012345678901234"));
}

#[test]
fn session_search_output_is_bounded_and_reports_truncation() {
    let mut hits = Vec::new();
    let mut bytes = 0;
    let mut truncated = false;
    for index in 0..SESSION_SEARCH_MAX_RESULTS + 1 {
        let hit = SessionSearchHit {
            session_id: "s".into(),
            worktree: None,
            pane: "s".into(),
            line: format!("line {index}"),
            captured_at_ms: Some(1),
            closed_at_ms: None,
        };
        if !admit_session_search_hit(&mut hits, &mut bytes, hit).unwrap() {
            truncated = true;
            assert_eq!(hits.len(), SESSION_SEARCH_MAX_RESULTS);
            break;
        }
    }
    assert_eq!(hits.len(), SESSION_SEARCH_MAX_RESULTS);
    assert!(bytes <= SESSION_SEARCH_MAX_BYTES);
    assert!(truncated);
    let reply = SessionSearchReply {
        hits: hits.clone(),
        truncated,
    };
    let json = serde_json::to_value(reply).unwrap();
    assert_eq!(json["truncated"], true);
    assert_eq!(json["hits"][0]["session_id"], "s");
    assert!(json["hits"][0].get("worktree").is_some());
    assert!(json["hits"][0].get("pane").is_some());
    assert!(json["hits"][0].get("line").is_some());
    assert!(json["hits"][0].get("captured_at_ms").is_some());

    assert!(
        !admit_session_search_hit(
            &mut hits,
            &mut bytes,
            SessionSearchHit {
                session_id: "s".into(),
                worktree: None,
                pane: "s".into(),
                line: "overflow".into(),
                captured_at_ms: None,
                closed_at_ms: None,
            },
        )
        .unwrap()
    );
}

#[test]
fn session_search_byte_limit_cuts_a_large_line() {
    let mut hits = Vec::new();
    let mut bytes = 0;
    let admitted = admit_session_search_hit(
        &mut hits,
        &mut bytes,
        SessionSearchHit {
            session_id: "s".into(),
            worktree: None,
            pane: "s".into(),
            line: "x".repeat(SESSION_SEARCH_MAX_BYTES),
            captured_at_ms: None,
            closed_at_ms: None,
        },
    )
    .unwrap();
    assert!(!admitted);
    assert!(hits.is_empty());
    assert_eq!(bytes, 0);
}

#[tokio::test]
async fn typed_attach_input_opens_and_enter_clears_the_daemon_draft() {
    let (svc, _rx) = service(0);
    let (msg_tx, _msg_rx) = mpsc::channel(4);
    svc.sessions
        .lock()
        .await
        .insert("s1".into(), shutdown_test_entry(msg_tx));

    svc.send_typed_input("s1", b"draft".to_vec()).await.unwrap();
    assert!(svc.sessions.lock().await["s1"].draft.draft_open());

    svc.send_typed_input("s1", b"\r".to_vec()).await.unwrap();
    assert!(!svc.sessions.lock().await["s1"].draft.draft_open());
}

#[tokio::test]
async fn direct_injected_send_waits_for_draft_quiet() {
    let mut config = thegn_core::config::Config::default();
    config.daemon.input_hold_quiet_secs = 1;
    let (svc, _rx) = service_with_config(0, config);
    let (msg_tx, mut msg_rx) = mpsc::channel(4);
    svc.sessions
        .lock()
        .await
        .insert("s1".into(), shutdown_test_entry(msg_tx));

    svc.send_typed_input("s1", b"draft".to_vec()).await.unwrap();
    assert!(matches!(msg_rx.recv().await, Some(SessionMsg::Stdin(bytes)) if bytes == b"draft"));

    let send = tokio::spawn(async move { svc.send_input("s1", b"injected".to_vec()).await });
    assert!(matches!(
        msg_rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(2), msg_rx.recv())
            .await
            .unwrap(),
        Some(SessionMsg::Stdin(bytes)) if bytes == b"injected"
    ));
    send.await.unwrap().unwrap();
}

/// Regression: the hold config preserves the quiet setting's own schema
/// range while bounding the send-relative cap to its documented maximum.
#[test]
fn input_hold_config_clamps_each_setting_to_its_schema_maximum() {
    let cap_max = std::time::Duration::from_secs(thegn_core::input_hold::MAX_CAP_SECS);
    let quiet_max = std::time::Duration::from_secs(thegn_core::time_policy::MAX_DURATION_SECS);
    let mut daemon = thegn_core::config::DaemonConfig {
        input_hold_quiet_secs: u64::MAX,
        input_hold_cap_secs: u64::MAX,
        ..Default::default()
    };
    let hold = input_hold_config(&daemon);
    assert_eq!(hold.cap, cap_max);
    assert_eq!(hold.quiet, quiet_max);

    let mut draft = thegn_core::input_hold::DraftTracker::default();
    let now = std::time::Instant::now();
    draft.note_keys(b"unfinished", now);
    let wait = draft
        .hold_remaining(now, now, &hold)
        .expect("an open draft holds the send");
    assert!(wait <= cap_max, "held {wait:?}, past the documented cap");

    // In-range values are untouched.
    daemon.input_hold_quiet_secs = 3;
    daemon.input_hold_cap_secs = 60;
    let hold = input_hold_config(&daemon);
    assert_eq!(hold.quiet, std::time::Duration::from_secs(3));
    assert_eq!(hold.cap, std::time::Duration::from_secs(60));
}

#[tokio::test]
async fn send_input_preserves_aged_draft_quiet_and_bounds_oversized_settings() {
    let mut config = thegn_core::config::Config::default();
    config.daemon.input_hold_quiet_secs = 600;
    config.daemon.input_hold_cap_secs = 60;
    let (svc, _rx) = service_with_config(0, config);
    let (msg_tx, mut msg_rx) = mpsc::channel(4);
    let mut entry = shutdown_test_entry(msg_tx);
    entry.draft.note_keys(
        b"unfinished",
        std::time::Instant::now() - std::time::Duration::from_secs(300),
    );
    svc.sessions.lock().await.insert("s1".into(), entry);

    let mut send = tokio::spawn(async move { svc.send_input("s1", b"injected".to_vec()).await });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), &mut send)
            .await
            .is_err()
    );
    assert!(matches!(
        msg_rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    send.abort();

    let mut config = thegn_core::config::Config::default();
    config.daemon.input_hold_quiet_secs = u64::MAX;
    config.daemon.input_hold_cap_secs = u64::MAX;
    let (svc, _rx) = service_with_config(0, config);
    let (msg_tx, mut msg_rx) = mpsc::channel(4);
    let mut entry = shutdown_test_entry(msg_tx);
    entry
        .draft
        .note_keys(b"unfinished", std::time::Instant::now());
    svc.sessions.lock().await.insert("s1".into(), entry);

    let mut send = tokio::spawn(async move { svc.send_input("s1", b"injected".to_vec()).await });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), &mut send)
            .await
            .is_err()
    );
    assert!(matches!(
        msg_rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    send.abort();
}

/// Regression: two retry tasks can guard one row at once (an old run whose
/// fenced CAS loses, and the newer run that wins). The guards shared one
/// set entry, so the loser's drop removed the winner's protection and the
/// stale-spawning reaper could park a row that was still being opened.
#[test]
fn spawning_relaunch_guard_protects_a_row_until_its_last_guard_drops() {
    let (svc, _rx) = service(0);
    let winner = svc.track_spawning_relaunch(7);
    let loser = svc.track_spawning_relaunch(7);
    let other = svc.track_spawning_relaunch(8);
    drop(loser);
    assert_eq!(
        svc.spawning_relaunches.lock().unwrap().len(),
        2,
        "both distinct rows must remain protected"
    );
    drop(winner);
    assert_eq!(svc.spawning_relaunches.lock().unwrap().len(), 1);
    drop(other);
    assert!(svc.spawning_relaunches.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn daemon_pty_owns_secret_through_child_exit_and_pre_exec_failure() {
    use std::os::unix::fs::PermissionsExt;

    let state = crate::daemon::support::IsolatedState::new();
    let secret_dir = state.state_home().join("thegn/run/sandbox-env");
    std::fs::create_dir_all(&secret_dir).expect("create secret directory");
    std::fs::set_permissions(&secret_dir, std::fs::Permissions::from_mode(0o700))
        .expect("restrict secret directory");
    let secret_file = |name: &str, value: &str| {
        let path = secret_dir.join(name);
        std::fs::write(&path, format!("API_KEY={value}\n")).expect("write sentinel");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("restrict sentinel");
        path
    };
    let path = secret_file("daemon-success.env", "daemon-child-sentinel");
    let observed = state.root().join("observed-secret.txt");
    let argv = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        format!("cat '{}' > '{}'", path.display(), observed.display()),
        format!("EnvironmentFile={}", path.display()),
    ];
    assert!(
        argv.iter()
            .all(|arg| !arg.contains("daemon-child-sentinel"))
    );
    let (svc, _events) = service(0);
    let opened = svc
        .open(OpenSpec {
            argv,
            rows: 24,
            cols: 80,
            secret_env_file_path: Some(path.to_string_lossy().into_owned()),
            already_capped: true,
            ..Default::default()
        })
        .await
        .expect("spawn daemon-backed child");
    assert_eq!(opened.honoured, vec!["secret_env_file_path"]);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    // The shell creates the file for `>` before `cat` writes into it, so
    // wait for the whole line rather than for the file to exist.
    while !std::fs::read_to_string(&observed).is_ok_and(|text| text.ends_with('\n'))
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(
        std::fs::read_to_string(&observed).expect("child read secret input"),
        "API_KEY=daemon-child-sentinel\n"
    );
    while path.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(!path.exists(), "daemon child exit releases secret input");

    let failed_path = secret_file("daemon-failed.env", "daemon-failed-sentinel");
    let error = svc
        .open(OpenSpec {
            argv: vec![
                "/no/such/thegn-test-program".into(),
                format!("EnvironmentFile={}", failed_path.display()),
            ],
            rows: 24,
            cols: 80,
            secret_env_file_path: Some(failed_path.to_string_lossy().into_owned()),
            already_capped: true,
            ..Default::default()
        })
        .await
        .expect_err("missing executable fails before exec");
    assert!(!error.to_string().contains("daemon-failed-sentinel"));
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while failed_path.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        !failed_path.exists(),
        "failed daemon spawn releases secret input"
    );
    svc.shutdown_sessions().await;
}

/// THE-4789: an argv written on another machine can name one of this server's
/// private env files. Neither the open nor a fork of that session may take the
/// file over and delete it; the same argv composed here still hands it over.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_remote_argv_cannot_hand_over_a_private_env_file() {
    use std::os::unix::fs::PermissionsExt;

    let state = crate::testenv::IsolatedState::new();
    let secret_dir = state.state_home().join("thegn/run/sandbox-env");
    std::fs::create_dir_all(&secret_dir).expect("create secret directory");
    std::fs::set_permissions(&secret_dir, std::fs::Permissions::from_mode(0o700))
        .expect("restrict secret directory");
    let path = secret_dir.join("other-pane.env");
    std::fs::write(&path, "API_KEY=sentinel\n").expect("write sentinel");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("restrict sentinel");
    let open = |remote_composed| OpenSpec {
        argv: vec![
            "/bin/sh".into(),
            "-c".into(),
            "while :; do sleep 1; done".into(),
            format!("EnvironmentFile={}", path.display()),
        ],
        rows: 24,
        cols: 80,
        remote_composed,
        ..Default::default()
    };

    let (svc, _events) = service(0);
    let source = svc.open(open(true)).await.expect("open the remote argv");
    svc.fork(ForkSpec {
        session: source.id,
        ..Default::default()
    })
    .await
    .expect("fork the remote argv");
    svc.shutdown_sessions().await;
    // An adopted file goes when the PTY reader ends, just after the session.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(path.exists(), "a remote argv took over the server's file");

    let (svc, _events) = service(0);
    svc.open(open(false)).await.expect("open the local argv");
    svc.shutdown_sessions().await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while path.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(!path.exists(), "a local argv still hands its file over");
}

/// THE-4789: with a cap configured, the argv the daemon hands to the PTY for a
/// remote raw open carries this server's cap even when it is written to look
/// already capped. Any mechanism counts: which one applies depends on the host.
///
/// Publishing the policy is process-wide; nextest gives each test a process.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_remote_argv_that_looks_capped_still_gets_the_servers_cap() {
    assert!(
        thegn_core::util::have("nice"),
        "the fixture needs at least the soft cap"
    );
    thegn_core::sandbox_cpucap::publish_background_limits(
        thegn_core::sandbox::SandboxLimits::default(),
    );
    let _state = crate::testenv::IsolatedState::new();
    let (svc, _events) = service(0);
    // Reads as thegn's own scope wrapper, but only runs a shell.
    let look_alike: Vec<String> = [
        "env",
        "XDG_RUNTIME_DIR=/nonexistent",
        "sh",
        "-c",
        "while :; do sleep 1; done",
        "systemd-run",
        "--scope",
    ]
    .map(String::from)
    .to_vec();
    let mut prepared = Vec::new();
    for remote_composed in [true, false] {
        let opened = svc
            .open(OpenSpec {
                argv: look_alike.clone(),
                rows: 24,
                cols: 80,
                remote_composed,
                ..Default::default()
            })
            .await
            .expect("open");
        prepared.push(crate::daemon::fork::spawned_argv(&opened.id).expect("argv recorded"));
        if remote_composed {
            let forked = svc
                .fork(ForkSpec {
                    session: opened.id,
                    ..Default::default()
                })
                .await
                .expect("fork");
            prepared.push(crate::daemon::fork::spawned_argv(&forked.id).expect("argv recorded"));
        }
    }
    svc.shutdown_sessions().await;
    let [remote, forked, local] = prepared.as_slice() else {
        panic!("three launches: {prepared:?}");
    };
    for capped in [remote, forked] {
        assert!(
            capped.len() > look_alike.len() && capped.ends_with(&look_alike),
            "{capped:?}"
        );
    }
    assert_eq!(
        local, &look_alike,
        "a launch composed here is not wrapped twice"
    );
}

#[tokio::test]
async fn migration_fence_refuses_matching_open_after_initial_listing() {
    let (svc, _events) = service(0);
    let paths = thegn_core::profile::ProfilePaths {
        name: "default".into(),
        root: svc.profile_root.clone(),
    };
    let migration = thegn_core::profile::acquire_session_migration(&paths, "/worktree")
        .expect("migration takes the cold source fence");
    assert!(svc.list_sessions().await.unwrap().is_empty());

    let error = svc
        .open(OpenSpec {
            argv: vec!["must-not-spawn".into()],
            worktree: Some("/worktree".into()),
            rows: 24,
            cols: 80,
            ..Default::default()
        })
        .await
        .expect_err("open after migration listing must be refused");
    assert!(error.to_string().contains("being migrated"));
    drop(migration);
    let _ = std::fs::remove_dir_all(&paths.root); // best-effort: test cleanup
}

/// The roster answers "which of my workers are done?" in one call. A
/// worker that exited moments ago must still be listed — dropping the row
/// the instant the child dies is what would make a supervisor re-dispatch
/// finished work — and it must be distinguishable from a live one.
#[tokio::test]
async fn the_roster_lists_finished_sessions_marked_as_such() {
    let (svc, _rx) = service(0);
    svc.tombs.lock().await.insert(
        "dead1".into(),
        crate::daemon::tombstone::tests::tomb("dead1", Some(7)),
        now_ms(),
    );

    let rows = svc.list_sessions().await.expect("roster");
    let row = rows
        .iter()
        .find(|r| r.id == "dead1")
        .expect("a finished session stays on the roster");
    assert_eq!(row.exit_code, Some(7), "with its outcome");
    assert_eq!(row.final_state.as_deref(), Some("done"));
    assert!(
        row.exited_at_ms.is_some(),
        "and marked finished, so a caller can tell it from a live session"
    );
}

#[tokio::test]
#[cfg(unix)]
async fn list_sessions_reports_live_blocked_state() {
    let (svc, mut events) = service(0);
    crate::daemon::fork::spawn_session(
        &svc,
        crate::daemon::fork::SpawnRequest {
            id: "a1".into(),
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf '\\033]9;pick a branch\\007'; exec cat".into(),
            ],
            cwd: None,
            env: Vec::new(),
            rows: 24,
            cols: 80,
            worktree: None,
            program: "claude".into(),
            agent_launch: false,
            recipe: None,
            forked_from: None,
            parent_session: None,
            handoff: None,
            prompt_file: None,
            secret_env_file: None,
        },
    )
    .await
    .expect("spawn agent session");

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            match events.recv().await {
                Ok(frame) => {
                    if let EventFrame::Activity { json } = &*frame
                        && let Ok(event) = serde_json::from_str::<SessionActivityEvent>(json)
                        && event.session == "a1"
                        && event.state == "blocked"
                    {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => panic!("activity feed closed"),
            }
        }
    })
    .await
    .expect("actor publishes blocked activity");

    let rows = svc.list_sessions().await.expect("roster");
    let row = rows.iter().find(|row| row.id == "a1").expect("live row");
    assert!(row.agent);
    assert_eq!(row.state.as_deref(), Some("blocked"));
    assert_eq!(row.final_state, None);
    let json = serde_json::to_value(row).expect("serialize row");
    assert_eq!(json["state"], "blocked");
    assert_eq!(json["agent"], true);
    svc.shutdown_sessions().await;
}

#[tokio::test]
#[cfg(unix)]
async fn list_sessions_omits_agent_fields_for_ordinary_command() {
    let mut config = thegn_core::config::Config::default();
    config.agents.push(thegn_core::config::NamedCommand {
        name: "cat".into(),
        command: "claude --model opus".into(),
        backends: Vec::new(),
        failover: Default::default(),
        params: Default::default(),
        hints: Vec::new(),
        provider: None,
        harness: None,
        model: None,
        env: Default::default(),
        permissions: Vec::new(),
        resume: false,
        route_via_proxy: false,
        drawer_scope: None,
        drawer_cwd: None,
    });
    let (svc, _events) = service_with_config(0, config);
    crate::daemon::fork::spawn_session(
        &svc,
        crate::daemon::fork::SpawnRequest {
            id: "cat1".into(),
            argv: vec!["/bin/cat".into()],
            cwd: None,
            env: Vec::new(),
            rows: 24,
            cols: 80,
            worktree: None,
            program: "cat".into(),
            agent_launch: false,
            recipe: None,
            forked_from: None,
            parent_session: None,
            handoff: None,
            prompt_file: None,
            secret_env_file: None,
        },
    )
    .await
    .expect("spawn ordinary command");

    let rows = svc.list_sessions().await.expect("roster");
    let row = rows.iter().find(|row| row.id == "cat1").expect("live row");
    assert!(!row.agent);
    assert!(row.state.is_none());
    let json = serde_json::to_value(row).expect("serialize row");
    assert!(json.get("agent").is_none());
    assert!(json.get("state").is_none());
    let facts = svc.session_facts("cat1").await.expect("raw session facts");
    assert!(!facts.is_agent_pane);
    svc.shutdown_sessions().await;
}

#[tokio::test]
async fn list_sessions_omits_state_for_shell_pane() {
    let (svc, _rx) = service(0);
    insert_stub_session(&svc, "shell1").await;

    let rows = svc.list_sessions().await.expect("roster");
    let row = rows
        .iter()
        .find(|row| row.id == "shell1")
        .expect("shell row");
    assert!(!row.agent);
    assert!(row.state.is_none());
    let json = serde_json::to_value(row).expect("serialize row");
    assert!(json.get("state").is_none());
    assert!(json.get("agent").is_none());
}

#[tokio::test]
async fn open_editor_only_queues_a_safe_target_intent() {
    let (svc, _rx) = service(0);
    let target =
        EditorTarget::file("/w/project", "src/lib.rs", Some(12), Some(4)).expect("valid target");

    svc.open_editor(target).await.expect("queue editor intent");

    let rows = svc.db.lock().unwrap().take_intents("open_editor").unwrap();
    assert_eq!(rows.len(), 1);
    let payload: serde_json::Value = serde_json::from_str(&rows[0].payload).unwrap();
    assert_eq!(payload["worktree"], "/w/project");
    assert_eq!(payload["path"], "src/lib.rs");
    assert_eq!(payload["line"], 12);
    assert_eq!(payload["col"], 4);
    assert_eq!(payload["source"], "control_api");
    for forbidden in ["argv", "executable", "provider", "environment", "env"] {
        assert!(payload.get(forbidden).is_none(), "leaked {forbidden}");
    }
}

/// During actor teardown a session is in the live table and the graveyard
/// at once; the roster must list it once, as live, not twice.
#[tokio::test]
async fn list_sessions_lists_a_session_in_teardown_once_as_live() {
    let (svc, _rx) = service(0);
    let (msg_tx, _msg_rx) = mpsc::channel(4);
    svc.sessions
        .lock()
        .await
        .insert("s1".into(), fake_live_entry(msg_tx, "s1"));
    svc.tombs.lock().await.insert(
        "s1".into(),
        crate::daemon::tombstone::tests::tomb("s1", Some(0)),
        now_ms(),
    );
    svc.tombs.lock().await.insert(
        "s2".into(),
        crate::daemon::tombstone::tests::tomb("s2", Some(0)),
        now_ms(),
    );
    let listed = svc.list_sessions().await.expect("list sessions");
    let s1: Vec<_> = listed.iter().filter(|info| info.id == "s1").collect();
    assert_eq!(s1.len(), 1, "one row per session id: {listed:?}");
    assert_eq!(s1[0].exited_at_ms, None, "the live row wins");
    assert!(
        listed
            .iter()
            .any(|info| info.id == "s2" && info.exited_at_ms.is_some()),
        "an exited session is still listed"
    );
}

#[tokio::test]
async fn session_facts_reports_worktree_and_agent_for_live_agent_session() {
    let (svc, _rx) = service(0);
    let (msg_tx, _msg_rx) = mpsc::channel(4);
    let mut entry = shutdown_test_entry(msg_tx);
    entry.meta.worktree = Some("/wt/a".into());
    entry.meta.program = "claude".into();
    svc.sessions.lock().await.insert("s1".into(), entry);

    let facts = svc.session_facts("s1").await.unwrap();
    assert_eq!(
        facts,
        SessionFacts {
            worktree: Some("/wt/a".into()),
            is_agent_pane: true,
            live: true,
        }
    );
}

#[tokio::test]
async fn session_facts_reports_non_agent_for_shell() {
    let (svc, _rx) = service(0);
    let (msg_tx, _msg_rx) = mpsc::channel(4);
    let mut entry = shutdown_test_entry(msg_tx);
    entry.meta.worktree = Some("/wt/shell".into());
    entry.meta.program = "bash".into();
    svc.sessions.lock().await.insert("s1".into(), entry);

    let facts = svc.session_facts("s1").await.unwrap();
    assert_eq!(facts.worktree.as_deref(), Some("/wt/shell"));
    assert!(!facts.is_agent_pane);
    assert!(facts.live);
}

#[tokio::test]
async fn session_facts_reads_tombstone_after_exit() {
    let (svc, _rx) = service(0);
    let mut tomb = crate::daemon::tombstone::tests::tomb("t1", Some(0));
    tomb.exited_at_ms = now_ms();
    svc.tombs.lock().await.insert("t1".into(), tomb, now_ms());

    let facts = svc.session_facts("t1").await.unwrap();
    assert_eq!(facts.worktree.as_deref(), Some("/wt/a"));
    assert!(facts.is_agent_pane);
    assert!(!facts.live);
}

#[tokio::test]
async fn session_facts_unknown_session_is_not_found() {
    let (svc, _rx) = service(0);
    let facts_error = svc.session_facts("nope").await.unwrap_err();
    let snapshot_error = svc.snapshot("nope").await.unwrap_err();
    assert!(matches!(&facts_error, ControlError::NotFound(_)));
    assert_eq!(facts_error.to_string(), snapshot_error.to_string());
}

/// Insert a live-looking session entry backed by a stub actor task that
/// answers `Attach` with an empty snapshot — enough to exercise the
/// service-level attach path (lease bookkeeping included) without a PTY.
async fn insert_stub_session(svc: &DaemonService, id: &str) {
    let (msg_tx, mut msg_rx) = mpsc::channel(8);
    let meta = SessionMeta {
        id: id.into(),
        worktree: None,
        program: "sh".into(),
        agent_launch: false,
        cwd: None,
        created_at_ms: 0,
        pid: None,
        forked_from: None,
        parent_session: None,
    };
    let live = Arc::new(Mutex::new(LiveMeta {
        rows: 24,
        cols: 80,
        attached: 0,
        ..Default::default()
    }));
    svc.sessions.lock().await.insert(
        id.to_string(),
        SessionEntry {
            msg_tx,
            exit_result: Arc::new(std::sync::Mutex::new(None)),
            meta,
            live,
            recipe: None,
            process: None,
            lead_opener: None,
            draft: Default::default(),
        },
    );
    tokio::spawn(async move {
        while let Some(msg) = msg_rx.recv().await {
            if let SessionMsg::Attach { reply, .. } = msg {
                let (_tx, rx) = mpsc::channel(1);
                // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                let _ = reply.send(Ok(AttachReply {
                    attachment_id: 0,
                    snapshot: EventFrame::PaneSnapshot {
                        session: "stub".into(),
                        seq: 0,
                        cols: 80,
                        rows: 24,
                        bytes: vec![],
                    },
                    frames: rx,
                    subscription: None,
                }));
            }
        }
    });
}

/// The Observer contract at the service seam: an observer attach must NOT
/// release (cancel) the relay lease keeping a detached session in grace;
/// an interactive attach must.
#[tokio::test]
async fn observer_attach_leaves_the_relay_lease_open() {
    let (svc, _rx) = service(60_000);
    insert_stub_session(&svc, "s1").await;
    svc.on_session_idle("s1").await;
    assert_eq!(leases(&svc).len(), 1, "detached session holds its lease");

    svc.attach("obs", "s1", AttachKind::Observer, 24, 80, true)
        .await
        .expect("observer attach");
    assert_eq!(
        leases(&svc).len(),
        1,
        "an Observer must not cancel the relay grace"
    );

    svc.attach("int", "s1", AttachKind::Interactive, 24, 80, true)
        .await
        .expect("interactive attach");
    assert!(
        leases(&svc).is_empty(),
        "an interactive attach cancels the relay grace"
    );
}

fn tui_spec() -> OpenSpec {
    OpenSpec {
        program: Some(thegn_svc::control::SessionProgram::Tui),
        env: vec![("TERM".into(), "xterm-256color".into())],
        rows: 24,
        cols: 80,
        ..Default::default()
    }
}

/// The daemon picks the binary: a `Tui` program becomes a raw launch of the
/// daemon's own executable, with the caller's terminal-identity env intact.
#[test]
fn a_tui_program_resolves_to_the_daemons_own_executable() {
    let exe = std::path::PathBuf::from("/opt/thegn/bin/thegn");
    let resolved = resolve_program(tui_spec(), Some(exe.clone())).unwrap();
    assert_eq!(resolved.argv, vec!["/opt/thegn/bin/thegn".to_string()]);
    assert_eq!(resolved.program, None, "downstream sees an ordinary launch");
    assert_eq!(resolved.env, tui_spec().env);
    // No program: the spec is untouched, whatever the executable.
    let raw = OpenSpec {
        argv: vec!["sh".into()],
        ..Default::default()
    };
    assert_eq!(resolve_program(raw.clone(), None).unwrap(), raw);
}

/// The refusals: ambiguity with `argv`/`agent`, any environment key beyond
/// the terminal-identity allowlist (refused, not silently dropped), and a
/// daemon that cannot find itself.
#[test]
fn a_daemon_chosen_program_refuses_what_is_not_the_clients_to_set() {
    let exe = Some(std::path::PathBuf::from("/opt/thegn/bin/thegn"));
    let with_argv = OpenSpec {
        argv: vec!["thegn".into()],
        ..tui_spec()
    };
    let with_agent = OpenSpec {
        agent: Some(thegn_svc::control::AgentLaunch {
            agent: "claude".into(),
            backend: None,
            prompt: String::new(),
            headless: None,
            bind_worktree: false,
            resume: None,
            continue_last: false,
            stage: None,
            permissions: Vec::new(),
            widen_permissions: false,
            fork: false,
            native_session_id: None,
        }),
        ..tui_spec()
    };
    for spec in [with_argv, with_agent] {
        assert!(
            matches!(
                resolve_program(spec, exe.clone()),
                Err(ControlError::InvalidArgument(_))
            ),
            "program is exclusive of argv and agent"
        );
    }
    for key in [
        "PATH",
        "LD_PRELOAD",
        "THEGN_CONTROL_SOCKET",
        "HOME",
        "XDG_RUNTIME_DIR",
    ] {
        let spec = OpenSpec {
            env: vec![("TERM".into(), "xterm".into()), (key.into(), "x".into())],
            ..tui_spec()
        };
        match resolve_program(spec, exe.clone()) {
            Err(ControlError::InvalidArgument(message)) => {
                assert!(message.contains(key), "{message}");
            }
            other => panic!("{key} must be refused, got {other:?}"),
        }
    }
    for key in thegn_svc::control::SESSION_PROGRAM_ENV_ALLOWLIST {
        let spec = OpenSpec {
            env: vec![((*key).into(), "x".into())],
            ..tui_spec()
        };
        assert!(resolve_program(spec, exe.clone()).is_ok(), "{key}");
    }
    assert!(matches!(
        resolve_program(tui_spec(), None),
        Err(ControlError::Unavailable(_))
    ));
}

/// Closing a session closes the sessions it opened (a hosted TUI's panes)
/// and only those; a sibling that merely shares no parent is untouched.
#[tokio::test]
async fn killing_a_session_kills_the_sessions_it_opened() {
    let (svc, _rx) = service(0);
    let mut receivers = HashMap::new();
    for (id, parent) in [
        ("tui", None),
        ("pane1", Some("tui")),
        ("pane2", Some("tui")),
        ("grandchild", Some("pane1")),
        ("other", None),
    ] {
        let (msg_tx, msg_rx) = mpsc::channel(4);
        let mut entry = shutdown_test_entry(msg_tx);
        entry.meta.id = id.into();
        entry.meta.parent_session = parent.map(str::to_string);
        svc.sessions.lock().await.insert(id.into(), entry);
        receivers.insert(id, msg_rx);
    }
    svc.kill("tui").await.unwrap();
    for id in ["tui", "pane1", "pane2", "grandchild"] {
        assert!(
            matches!(
                receivers.get_mut(id).unwrap().try_recv(),
                Ok(SessionMsg::Kill)
            ),
            "{id} must be killed with its ancestor"
        );
    }
    assert!(
        receivers.get_mut("other").unwrap().try_recv().is_err(),
        "an unrelated session is untouched"
    );
}

/// An oversized geometry is refused at the service seam: `resize` and
/// `attach` never reach the actor and leave the recorded size alone.
#[tokio::test]
async fn oversized_resize_and_attach_are_refused_before_the_actor() {
    let (svc, _rx) = service(0);
    let (msg_tx, mut msg_rx) = mpsc::channel(8);
    let entry = shutdown_test_entry(msg_tx);
    let live = Arc::clone(&entry.live);
    svc.sessions.lock().await.insert("s1".into(), entry);

    match svc.resize("s1", 24, 65535).await {
        Err(ControlError::InvalidArgument(msg)) => assert!(msg.contains("limit"), "{msg}"),
        other => panic!("oversized resize gave {other:?}"),
    }
    match svc
        .attach("c1", "s1", AttachKind::Interactive, 24, 65535, false)
        .await
    {
        Err(ControlError::InvalidArgument(msg)) => assert!(msg.contains("limit"), "{msg}"),
        Err(other) => panic!("oversized attach gave {other:?}"),
        Ok(_) => panic!("oversized attach was accepted"),
    }
    assert!(
        msg_rx.try_recv().is_err(),
        "no message reached the session actor"
    );
    let size = {
        let guard = live.lock().unwrap();
        (guard.rows, guard.cols)
    };
    assert_eq!(size, (24, 80), "recorded geometry unchanged");
}

/// `open` refuses an oversized geometry before registering anything.
#[tokio::test]
async fn oversized_open_is_refused_before_registration() {
    let _state = crate::daemon::support::IsolatedState::new();
    let (svc, _rx) = service(0);
    let result = svc
        .open(OpenSpec {
            argv: vec!["sh".into()],
            rows: 2000,
            cols: 80,
            ..Default::default()
        })
        .await;
    match result {
        Err(ControlError::InvalidArgument(msg)) => assert!(msg.contains("limit"), "{msg}"),
        other => panic!("oversized open gave {other:?}"),
    }
    assert!(svc.sessions.lock().await.is_empty(), "nothing registered");
}

/// The daemon WS warm-attach pipeline, end to end and in process: a real
/// `DaemonService` behind the real axum router on a real unix socket,
/// attached through the real `ControlClient` WS path. Locks the seq
/// contract (first frame after `Hello` is the snapshot; the first delta is
/// `snapshot.seq + 1`), input echo, and the exit frame on kill.
#[tokio::test(flavor = "multi_thread")]
async fn ws_warm_attach_pipeline_over_a_real_socket() {
    use thegn_svc::control::client::{AttachControl, ControlAddr, ControlClient};

    async fn next_frame(rx: &mut mpsc::Receiver<EventFrame>) -> EventFrame {
        tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .expect("frame within 10s")
            .expect("stream open")
    }

    let dir = std::env::temp_dir().join(format!("thegn-daemon-ws-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("d.sock");
    let ep = thegn_svc::ipc::IpcEndpoint::for_socket_path(&sock);
    let listener = match thegn_svc::ipc::IpcListener::bind_exclusive(&ep)
        .await
        .unwrap()
    {
        thegn_svc::ipc::BindOutcome::Bound(l) => l,
        thegn_svc::ipc::BindOutcome::AlreadyRunning => panic!("fresh socket must bind"),
    };

    let (svc, _events) = service(0);
    let svc = Arc::new(svc);
    let state = thegn_svc::control::http::ControlState {
        api: svc.clone(),
        store: svc.db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
        shutdown: svc.shutdown.clone(),
        local_admin: true,
        daemon_euid: thegn_svc::ipc::effective_uid(),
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
    let server = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<thegn_svc::ipc::IpcConnectInfo>(),
        )
        .await; // best-effort: test scaffolding: a dead server fails the client assertions below
    });

    let client = ControlClient::new(ControlAddr::Unix(sock.clone()));
    // A panicking executor worker must not take the daemon's control
    // listener down; the request below is sent to this same service.
    let failed_worker = tokio::spawn(async {
        panic!("injected daemon worker panic");
    });
    assert!(failed_worker.await.is_err());
    // Resolve `cat` via PATH — `/bin/cat` doesn't exist on NixOS (no FHS
    // /bin except /bin/sh); this keeps the test portable across distros/CI.
    let cat = thegn_core::util::which_path("cat").unwrap_or_else(|| "/bin/cat".into());
    let info = client
        .open(&OpenSpec {
            argv: vec![cat],
            cwd: None,
            env: vec![],
            rows: 24,
            cols: 80,
            worktree: None,
            ..Default::default()
        })
        .await
        .expect("open a session over the socket");

    let mut stream = client
        .attach(&info.id, "itest", 24, 80, false)
        .await
        .expect("warm-attach over WS");

    // (a) Greeting, then the snapshot; the next delta continues its seq.
    match next_frame(&mut stream.frames).await {
        EventFrame::Hello(h) => {
            assert_eq!(h.proto, thegn_core::control_wire::PROTO_VERSION);
        }
        other => panic!("first frame must be Hello, got {other:?}"),
    }
    let snap_seq = match next_frame(&mut stream.frames).await {
        EventFrame::PaneSnapshot { seq, session, .. } => {
            assert_eq!(session, info.id);
            seq
        }
        other => panic!("second frame must be the warm snapshot, got {other:?}"),
    };

    // (b) Input echoes back through `cat`; the first delta is seq + 1.
    stream
        .control
        .send(AttachControl::Input(b"marker\n".to_vec()))
        .await
        .expect("control channel open");
    let mut echoed: Vec<u8> = Vec::new();
    let mut first_delta_seq = None;
    while !String::from_utf8_lossy(&echoed).contains("marker") {
        match next_frame(&mut stream.frames).await {
            EventFrame::PaneDelta { seq, bytes, .. } => {
                if first_delta_seq.is_none() {
                    first_delta_seq = Some(seq);
                }
                echoed.extend_from_slice(&bytes);
            }
            other => panic!("expected deltas, got {other:?}"),
        }
    }
    assert_eq!(
        first_delta_seq,
        Some(snap_seq + 1),
        "the first live delta continues the snapshot's sequence"
    );

    // (c) Kill ends the session; the attach stream reports the exit.
    client.kill(&info.id).await.expect("kill over the socket");
    loop {
        match next_frame(&mut stream.frames).await {
            EventFrame::SessionExit { session, .. } => {
                assert_eq!(session, info.id);
                break;
            }
            EventFrame::PaneDelta { .. } | EventFrame::PaneSnapshot { .. } => continue,
            other => panic!("unexpected frame while awaiting exit: {other:?}"),
        }
    }

    server.abort();
    let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
}

/// Detach a live client and reconnect over the real WS route. The first
/// connection's echoed output must remain in the pane snapshot, and the
/// second connection's first live delta must continue its sequence.
#[tokio::test(flavor = "multi_thread")]
async fn ws_detach_then_reattach_keeps_the_session_and_its_screen() {
    use thegn_svc::control::client::{AttachControl, ControlAddr, ControlClient};

    async fn next_frame(rx: &mut mpsc::Receiver<EventFrame>) -> EventFrame {
        tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .expect("frame within 10s")
            .expect("stream open")
    }

    let root = tempfile::tempdir_in("/tmp").unwrap();
    let dir = root
        .path()
        .join(format!("thegn-daemon-reattach-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let sock = dir.join("d.sock");
    let ep = thegn_svc::ipc::IpcEndpoint::for_socket_path(&sock);
    let listener = match thegn_svc::ipc::IpcListener::bind_exclusive(&ep)
        .await
        .unwrap()
    {
        thegn_svc::ipc::BindOutcome::Bound(listener) => listener,
        thegn_svc::ipc::BindOutcome::AlreadyRunning => panic!("fresh socket must bind"),
    };

    let (svc, _events) = service(0);
    let svc = Arc::new(svc);
    let state = thegn_svc::control::http::ControlState {
        api: svc.clone(),
        store: svc.db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
        shutdown: svc.shutdown.clone(),
        local_admin: true,
        daemon_euid: thegn_svc::ipc::effective_uid(),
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
    let server = tokio::spawn(
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<thegn_svc::ipc::IpcConnectInfo>(),
        )
        .into_future(),
    );

    let client = ControlClient::new(ControlAddr::Unix(sock.clone()));
    let cat = thegn_core::util::which_path("cat").unwrap_or_else(|| "/bin/cat".into());
    let info = client
        .open(&OpenSpec {
            argv: vec![cat],
            cwd: None,
            env: vec![],
            rows: 24,
            cols: 80,
            worktree: None,
            ..Default::default()
        })
        .await
        .expect("open session");

    let mut first = client
        .attach(&info.id, "first", 24, 80, false)
        .await
        .expect("first attach");
    assert!(matches!(
        next_frame(&mut first.frames).await,
        EventFrame::Hello(_)
    ));
    assert!(matches!(
        next_frame(&mut first.frames).await,
        EventFrame::PaneSnapshot { .. }
    ));
    first
        .control
        .send(AttachControl::Input(b"marker-one\n".to_vec()))
        .await
        .expect("first input channel is open");
    let mut first_echo = Vec::new();
    while !String::from_utf8_lossy(&first_echo).contains("marker-one") {
        match next_frame(&mut first.frames).await {
            EventFrame::PaneDelta { bytes, .. } => first_echo.extend_from_slice(&bytes),
            other => panic!("expected first client's pane delta, got {other:?}"),
        }
    }

    first
        .control
        .send(AttachControl::Close)
        .await
        .expect("close first attach");
    drop(first);
    client
        .detach(&info.id, "first")
        .await
        .expect("detach is idempotent after the closed subscriber");
    assert!(
        client
            .sessions()
            .await
            .unwrap()
            .iter()
            .any(|session| session.id == info.id)
    );

    let mut second = client
        .attach(&info.id, "second", 24, 80, false)
        .await
        .expect("reattach kept session alive");
    assert!(matches!(
        next_frame(&mut second.frames).await,
        EventFrame::Hello(_)
    ));
    let snap_seq = match next_frame(&mut second.frames).await {
        EventFrame::PaneSnapshot { seq, .. } => seq,
        other => panic!("second frame is the reattach snapshot, got {other:?}"),
    };
    let (_, rows, cols, ansi) = client.snapshot(&info.id).await.expect("snapshot retained");
    let screen = crate::cmd::session::snapshot_text(rows, cols, &ansi);
    assert!(
        screen.contains("marker-one"),
        "reattach snapshot retained first output: {screen:?}"
    );

    second
        .control
        .send(AttachControl::Input(b"marker-two\n".to_vec()))
        .await
        .expect("second input channel is open");
    let mut second_echo = Vec::new();
    let mut first_delta_seq = None;
    while !String::from_utf8_lossy(&second_echo).contains("marker-two") {
        match next_frame(&mut second.frames).await {
            EventFrame::PaneDelta { seq, bytes, .. } => {
                if first_delta_seq.is_none() {
                    first_delta_seq = Some(seq);
                }
                second_echo.extend_from_slice(&bytes);
            }
            other => panic!("expected second client's pane delta, got {other:?}"),
        }
    }
    assert_eq!(first_delta_seq, Some(snap_seq + 1));

    client
        .kill(&info.id)
        .await
        .expect("kill reattached session");
    loop {
        match next_frame(&mut second.frames).await {
            EventFrame::SessionExit { session, .. } => {
                assert_eq!(session, info.id);
                break;
            }
            EventFrame::PaneDelta { .. } | EventFrame::PaneSnapshot { .. } => continue,
            other => panic!("unexpected frame while awaiting exit: {other:?}"),
        }
    }
    server.abort();
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), server)
            .await
            .expect("test server task stops promptly")
            .is_err(),
        "aborted server task reports cancellation"
    );
    drop(root); // owns and removes the private socket directory
}

/// A session opened by a session is marked with it (only when the claimed
/// parent really is a live session), the marker reaches the roster, and an
/// explicit kill of the parent closes the child.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn sessions_opened_by_a_session_carry_and_follow_their_parent() {
    let _state = crate::daemon::support::IsolatedState::new();
    let (svc, _events) = service(0);
    let sh = thegn_core::util::which_path("sh").unwrap_or_else(|| "/bin/sh".into());
    let spec = |parent: Option<&str>| OpenSpec {
        argv: vec![sh.clone(), "-c".into(), "while :; do sleep 1; done".into()],
        rows: 24,
        cols: 80,
        parent_session: parent.map(str::to_string),
        ..Default::default()
    };
    let tui = svc.open(spec(None)).await.expect("open the parent");
    assert_eq!(tui.parent_session, None);
    let pane = svc.open(spec(Some(&tui.id))).await.expect("open a child");
    assert_eq!(pane.parent_session.as_deref(), Some(tui.id.as_str()));
    let forged = svc
        .open(spec(Some("not-a-session")))
        .await
        .expect("an unknown parent is ignored, not an error");
    assert_eq!(
        forged.parent_session, None,
        "only a live session can be a parent"
    );

    let rows = svc.list_sessions().await.unwrap();
    let listed = rows.iter().find(|r| r.id == pane.id).expect("child listed");
    assert_eq!(listed.parent_session.as_deref(), Some(tui.id.as_str()));

    svc.kill(&tui.id).await.unwrap();
    let outcome = svc
        .wait(
            &pane.id,
            thegn_svc::control::WaitCondition::Exited,
            Some(10_000),
        )
        .await
        .expect("the child is closed with its parent");
    assert!(outcome.matched, "the child exited");
    svc.kill(&forged.id).await.unwrap();
}

/// A daemon keeps its boot config as a fallback, but an agent open uses the
/// current per-request config. The retained recipe must use that same
/// provider or a later live fork can select a different native command
/// than the provider that actually launched.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn agent_open_retains_the_provider_used_by_fresh_resolution() {
    let state = crate::daemon::support::IsolatedState::new();
    let worktree = tempfile::tempdir().expect("isolated worktree");
    let config_dir = state.config_home().join("thegn");
    std::fs::create_dir_all(&config_dir).expect("config directory");
    std::fs::write(
            config_dir.join("config.toml"),
            "[sandbox]\nenabled = false\n\n[[agents]]\nname = \"worker\"\ncommand = \"sh\"\nprovider = \"codex\"\n",
        )
        .expect("fresh config");

    let mut boot = thegn_core::config::Config::default();
    boot.sandbox.enabled = false;
    boot.agents.push(thegn_core::config::NamedCommand {
        backends: Vec::new(),
        failover: Default::default(),
        params: Default::default(),
        drawer_scope: Default::default(),
        drawer_cwd: Default::default(),
        name: "worker".into(),
        command: "sh".into(),
        hints: Vec::new(),
        provider: Some("claude".into()),
        harness: None,
        resume: false,
        route_via_proxy: false,
        model: None,
        env: Default::default(),
        permissions: Vec::new(),
    });
    let (svc, _events) = service_with_config(0, boot);
    // Model a config change after service construction: the daemon starts
    // with the Claude snapshot, then the request reloads the Codex entry.
    crate::config_source::install(Vec::new(), None);

    let source = svc
        .open(OpenSpec {
            cwd: Some(worktree.path().to_string_lossy().into_owned()),
            worktree: Some(worktree.path().to_string_lossy().into_owned()),
            rows: 24,
            cols: 80,
            agent: Some(thegn_svc::control::AgentLaunch {
                agent: "worker".into(),
                backend: None,
                prompt: String::new(),
                headless: Some(false),
                bind_worktree: false,
                resume: None,
                continue_last: false,
                stage: None,
                permissions: Vec::new(),
                widen_permissions: false,
                fork: false,
                native_session_id: Some("native-codex".into()),
            }),
            ..Default::default()
        })
        .await
        .expect("open configured agent");

    let recipe = svc
        .sessions
        .lock()
        .await
        .get(&source.id)
        .and_then(|entry| entry.recipe.clone())
        .expect("agent recipe retained");
    assert!(matches!(
        &recipe,
        thegn_core::session_fork::DaemonRecipe::Agent { harness, .. }
            if harness == "codex"
    ));

    // The later fork plan must be built from that retained recipe, so a
    // provider change cannot make the launched Codex session look like a
    // Claude source (or vice versa).
    let source_id = source.id.clone();
    let source = svc
        .sessions
        .lock()
        .await
        .get(&source_id)
        .and_then(crate::daemon::fork::source)
        .expect("fork source");
    let plan = thegn_core::session_fork::ForkRequest {
        source,
        options: Default::default(),
    }
    .plan()
    .expect("fork plan");
    match plan {
        thegn_core::session_fork::ForkPlan::Harness {
            harness, command, ..
        } => {
            assert_eq!(harness, "codex");
            assert!(command.starts_with("codex fork "), "got {command}");
        }
        other => panic!("fresh configured agent must retain a harness plan: {other:?}"),
    }
    svc.kill(&source_id).await.expect("kill source");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn sessions_open_preserves_identity_from_fresh_named_agent_config() {
    let state = crate::daemon::support::IsolatedState::new();
    let worktree = tempfile::tempdir().expect("isolated worktree");
    let config_dir = state.config_home().join("thegn");
    std::fs::create_dir_all(&config_dir).expect("config directory");
    std::fs::write(
            config_dir.join("config.toml"),
            "[sandbox]\nenabled = false\n\n[[agents]]\nname = \"claude-opus\"\ncommand = \"sh -c 'sleep 30'\"\n",
        )
        .expect("fresh config");
    crate::config_source::install(Vec::new(), None);

    let mut boot = thegn_core::config::Config::default();
    boot.sandbox.enabled = false;
    let (svc, _events) = service_with_config(0, boot);
    let opened = svc
        .open(OpenSpec {
            cwd: Some(worktree.path().to_string_lossy().into_owned()),
            worktree: Some(worktree.path().to_string_lossy().into_owned()),
            rows: 24,
            cols: 80,
            agent: Some(thegn_svc::control::AgentLaunch {
                agent: "claude-opus".into(),
                backend: None,
                prompt: String::new(),
                headless: Some(true),
                bind_worktree: false,
                resume: None,
                continue_last: false,
                stage: None,
                permissions: Vec::new(),
                widen_permissions: false,
                fork: false,
                native_session_id: None,
            }),
            ..Default::default()
        })
        .await
        .expect("open agent from fresh config");

    let rows = svc.list_sessions().await.expect("list sessions");
    let row = rows
        .iter()
        .find(|row| row.id == opened.id)
        .expect("live row");
    assert!(row.agent);
    assert_eq!(row.state.as_deref(), Some("idle"));

    svc.kill(&opened.id).await.expect("kill agent session");
    svc.shutdown_sessions().await;
    drop(state);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous Git fixture in a test"
)]
async fn sessions_open_holds_prompt_file_through_prepare_until_actor_teardown() {
    use std::os::unix::fs::PermissionsExt;

    let worktree = tempfile::Builder::new()
        .prefix("thegn-prompt-session-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .expect("private worktree");
    let state = crate::daemon::support::IsolatedState::new();
    let config_dir = state.config_home().join("thegn");
    std::fs::create_dir_all(&config_dir).expect("config directory");
    std::fs::write(
            config_dir.join("config.toml"),
            "[sandbox]\nenabled = false\n\n[[agents]]\nname = \"filer\"\ncommand = \"sh -c 'cat {prompt_file} >/dev/null; sleep 30'\"\n",
        )
        .expect("fresh config");
    crate::config_source::install(Vec::new(), None);
    let status = thegn_core::util::git_cmd(worktree.path())
        .args(["init", "-q"])
        .status()
        .expect("initialize worktree repository");
    assert!(status.success(), "git init succeeds");

    let mut cfg = thegn_core::config::Config::default();
    cfg.sandbox.enabled = false;
    cfg.agents.push(thegn_core::config::NamedCommand {
        backends: Vec::new(),
        drawer_scope: Default::default(),
        drawer_cwd: Default::default(),
        name: "filer".into(),
        command: "sh -c 'cat {prompt_file} >/dev/null; sleep 30'".into(),
        hints: Vec::new(),
        provider: None,
        harness: None,
        resume: false,
        route_via_proxy: false,
        model: None,
        env: Default::default(),
        permissions: Vec::new(),
        failover: Default::default(),
        params: Default::default(),
    });
    let (svc, _events) = service_with_config(0, cfg);
    let open = || OpenSpec {
        rows: 24,
        cols: 80,
        worktree: Some(worktree.path().to_string_lossy().into_owned()),
        agent: Some(thegn_svc::control::AgentLaunch {
            agent: "filer".into(),
            backend: None,
            prompt: "service-held-prompt".into(),
            headless: Some(true),
            bind_worktree: false,
            resume: None,
            continue_last: false,
            stage: None,
            permissions: Vec::new(),
            widen_permissions: false,
            fork: false,
            native_session_id: None,
        }),
        ..OpenSpec::default()
    };

    let first = svc.open(open()).await.expect("open first session");
    let prompt_dir = worktree.path().join(".git/thegn-task");
    let first_prompt = std::fs::read_dir(&prompt_dir)
        .expect("prompt directory")
        .map(|entry| entry.expect("prompt entry").path())
        .next()
        .expect("first prompt file");
    std::fs::OpenOptions::new()
        .write(true)
        .open(&first_prompt)
        .expect("open prompt metadata handle")
        .set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(60))
        .expect("age prompt file");

    let second = svc.open(open()).await.expect("second prepare session");
    assert!(
        first_prompt.exists(),
        "the live session prompt survives sweep"
    );

    svc.kill(&first.id).await.expect("kill first session");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while first_prompt.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "teardown removes prompt file"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    svc.kill(&second.id).await.expect("kill second session");
    svc.shutdown_sessions().await;
    drop(state);
}

#[tokio::test]
async fn spawn_refuses_a_session_id_the_wire_cannot_carry() {
    // THE-3357: pane frame headers carry the session id behind a u16 length
    // prefix, so ids are bounded at creation; an oversized id is refused
    // before any PTY is opened or session registered.
    let (svc, _events) = service(0);
    let spawn = |id: String| {
        crate::daemon::fork::spawn_session(
            &svc,
            crate::daemon::fork::SpawnRequest {
                id,
                argv: vec!["true".into()],
                cwd: None,
                env: Vec::new(),
                rows: 24,
                cols: 80,
                worktree: None,
                program: "true".into(),
                agent_launch: false,
                recipe: None,
                forked_from: None,
                parent_session: None,
                handoff: None,
                prompt_file: None,
                secret_env_file: None,
            },
        )
    };
    let long = "s".repeat(thegn_core::control_wire::MAX_FEED_SESSION_LEN + 1);
    assert!(matches!(
        spawn(long).await,
        Err(ControlError::InvalidArgument(_))
    ));
    assert!(matches!(
        spawn(String::new()).await,
        Err(ControlError::InvalidArgument(_))
    ));
    assert!(svc.sessions.lock().await.is_empty());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn spawn_refused_after_open_reaps_the_child() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::Builder::new()
        .prefix("thegn-refused-spawn-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .expect("private spawn fixture directory");
    let sh = thegn_core::util::which_path("sh").unwrap_or_else(|| "/bin/sh".into());
    let (svc, _events) = service(0);
    let sessions = svc.sessions.lock().await;
    let spawn = crate::daemon::fork::spawn_session(
        &svc,
        crate::daemon::fork::SpawnRequest {
            id: "refused".into(),
            argv: vec![
                sh,
                "-c".into(),
                "trap '' TERM HUP; echo $$ > c.pid; exec sleep 30".into(),
            ],
            cwd: Some(temp.path().to_string_lossy().into_owned()),
            env: Vec::new(),
            rows: 24,
            cols: 80,
            worktree: None,
            program: "sh".into(),
            agent_launch: false,
            recipe: None,
            forked_from: None,
            parent_session: None,
            handoff: None,
            prompt_file: None,
            secret_env_file: None,
        },
    );
    let child_pid_file = temp.path().join("c.pid");
    let wait_for_child = async {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if let Ok(contents) = std::fs::read_to_string(&child_pid_file)
                && let Ok(pid) = contents.trim().parse::<i64>()
            {
                svc.accepting
                    .store(false, std::sync::atomic::Ordering::Release);
                drop(sessions);
                return pid;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "spawned child did not publish its pid"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    let (spawn_result, child_pid) = tokio::join!(spawn, wait_for_child);
    assert!(matches!(spawn_result, Err(ControlError::Conflict(_))));
    assert!(svc.sessions.lock().await.is_empty());
    assert!(
        awaited_process_death(child_pid).await,
        "refused PTY child {child_pid} survived the spawn refusal"
    );
}
