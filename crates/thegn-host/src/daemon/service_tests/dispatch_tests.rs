use super::*;

#[tokio::test]
async fn dispatch_put_rejects_unsafe_agent_name_before_storage() {
    let (svc, _rx) = service(0);
    for agent_name in ["../agent", " -agent"] {
        let result = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                agent_name: agent_name.into(),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(result, Err(ControlError::InvalidArgument(message)) if message.contains("agent name"))
        );
    }
}

fn dispatch_open_spec(row: i64) -> OpenSpec {
    let sh = thegn_core::util::which_path("sh").unwrap_or_else(|| "/bin/sh".into());
    OpenSpec {
        argv: vec![sh, "-c".into(), "sleep 30".into()],
        env: vec![(thegn_core::issue::DISPATCH_ROW_ENV.into(), row.to_string())],
        worktree: None,
        rows: 24,
        cols: 80,
        ..Default::default()
    }
}

fn staged_dispatch(db: &Db, stage: Option<&str>) -> i64 {
    db.put_agent_dispatch(thegn_core::issue::NewDispatch {
        stage,
        ..thegn_core::issue::NewDispatch::new(
            "linear:THE-272",
            "/tmp/thegn-stage-launch-idem",
            "sh",
        )
    })
    .expect("insert dispatch")
}

#[test]
fn dispatch_bind_failure_action_table() {
    for (stage_launch, outcome, expected) in [
        (false, Ok(false), None),
        (
            false,
            Ok(true),
            Some("dispatch row 12 is no longer launchable"),
        ),
        (false, Err("db unavailable".to_string()), None),
        (true, Ok(false), None),
        (
            true,
            Ok(true),
            Some("dispatch row 12 is no longer launchable"),
        ),
        (
            true,
            Err("db unavailable".to_string()),
            Some("could not bind dispatch row 12 to the new worker: db unavailable"),
        ),
    ] {
        match (bind_failure_action(12, stage_launch, outcome), expected) {
            (BindAction::Proceed, None) => {}
            (BindAction::Refuse(actual), Some(expected)) => assert_eq!(actual, expected),
            (BindAction::Proceed, Some(expected)) => {
                panic!("expected refusal {expected:?}, got Proceed")
            }
            (BindAction::Refuse(actual), None) => {
                panic!("expected Proceed, got refusal {actual:?}")
            }
        }
    }
}

#[test]
fn dispatch_bind_row_env_parsing() {
    let make_spec = |env: Vec<(String, String)>| OpenSpec {
        env,
        ..Default::default()
    };
    let absent = make_spec(Vec::new());
    assert_eq!(dispatch_row_of(&absent), None);

    let valid = make_spec(vec![(
        thegn_core::issue::DISPATCH_ROW_ENV.into(),
        "12".into(),
    )]);
    assert_eq!(dispatch_row_of(&valid), Some(Ok(12)));

    let invalid = make_spec(vec![(
        thegn_core::issue::DISPATCH_ROW_ENV.into(),
        "x".into(),
    )]);
    assert!(matches!(dispatch_row_of(&invalid), Some(Err(_))));
}

#[test]
fn confined_native_launch_requires_a_matching_roster_owner() {
    let db = Db::open_memory().unwrap();
    let row = db
        .put_agent_dispatch(thegn_core::issue::NewDispatch {
            stage: Some("build"),
            ..thegn_core::issue::NewDispatch::new(
                "linear:THE-2584",
                "/tmp/confined-roster",
                "coder",
            )
        })
        .unwrap();
    let mut spec = OpenSpec {
        worktree: Some("/tmp/confined-roster".into()),
        env: vec![(thegn_core::issue::DISPATCH_ROW_ENV.into(), row.to_string())],
        agent: Some(thegn_svc::control::AgentLaunch {
            agent: "coder".into(),
            backend: None,
            prompt: "task".into(),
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
        ..OpenSpec::default()
    };
    spec.automation_origin = Some(thegn_svc::control::AutomationOrigin {
        // Initial Lead pipeline stages retain the triggering event as
        // their origin until a later retry/relaunch uses dispatch:<row>.
        root_event_id: "event-1".into(),
        rule_id: "lead:nightly".into(),
        run_id: "run-1".into(),
    });
    validate_confined_agent_roster(&db, &spec).expect("matching daemon roster row");

    spec.agent.as_mut().unwrap().agent = "other-agent".into();
    assert!(
        validate_confined_agent_roster(&db, &spec)
            .unwrap_err()
            .to_string()
            .contains("does not own this agent and worktree")
    );
    spec.agent.as_mut().unwrap().agent = "coder".into();
    db.set_dispatch_automation(row, "review", "lead:other")
        .unwrap();
    assert!(
        validate_confined_agent_roster(&db, &spec)
            .unwrap_err()
            .to_string()
            .contains("does not match its roster rule")
    );
    spec.env.clear();
    assert!(
        validate_confined_agent_roster(&db, &spec)
            .unwrap_err()
            .to_string()
            .contains("no daemon roster binding")
    );
}

#[test]
fn dispatch_bind_row_kind_effective_stage_table() {
    for (client_stage, kind, expected) in [
        (false, BoundRowKind::Stage, true),
        (false, BoundRowKind::Missing, true),
        (false, BoundRowKind::Tracker, false),
        (false, BoundRowKind::Unknown, false),
        (true, BoundRowKind::Stage, true),
        (true, BoundRowKind::Missing, true),
        (true, BoundRowKind::Tracker, true),
        (true, BoundRowKind::Unknown, true),
    ] {
        assert_eq!(
            effective_stage_launch(client_stage, kind),
            expected,
            "client_stage={client_stage}, kind={kind:?}"
        );
    }
}

#[test]
fn dispatch_bind_row_kind_classifies_rows() {
    let db = Db::open_memory().unwrap();
    let stage_id = staged_dispatch(&db, Some("code"));
    let tracker_id = staged_dispatch(&db, None);

    assert_eq!(
        classify_bound_row(db.get_dispatch(stage_id)),
        BoundRowKind::Stage
    );
    assert_eq!(
        classify_bound_row(db.get_dispatch(tracker_id)),
        BoundRowKind::Tracker
    );
    assert_eq!(classify_bound_row(Ok(None)), BoundRowKind::Missing);
    assert_eq!(
        classify_bound_row(Err(anyhow::anyhow!("db down"))),
        BoundRowKind::Unknown
    );
}

async fn wait_for_live_sessions(
    svc: &DaemonService,
    expected: impl Fn(&[SessionInfo]) -> bool,
) -> Vec<SessionInfo> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let sessions = svc.list_sessions().await.expect("list sessions");
        let live: Vec<_> = sessions
            .into_iter()
            .filter(|session| session.exited_at_ms.is_none())
            .collect();
        if expected(&live) {
            return live;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "live session set did not reach the expected state: {:?}",
            live.iter().map(|session| &session.id).collect::<Vec<_>>()
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn terminal_pipeline_row_refuses_and_stops_a_late_open() {
    let _state = isolated_state();
    let (svc, _) = service(0);
    let row = svc
        .with_db(move |db| {
            let row = staged_dispatch(db, Some("code"));
            db.update_dispatch_status(row, thegn_core::issue::AgentDispatchStatus::Failed)?;
            Ok(row)
        })
        .await
        .expect("prepare terminal pipeline row");

    let error = svc
        .open(dispatch_open_spec(row))
        .await
        .expect_err("terminal pipeline row must refuse launch");
    assert!(matches!(&error, ControlError::Conflict(_)), "{error}");
    let live = wait_for_live_sessions(&svc, |sessions| sessions.is_empty()).await;
    assert!(live.is_empty(), "the refused worker has stopped");
}

#[tokio::test(flavor = "multi_thread")]
async fn already_bound_pipeline_row_refuses_a_second_live_worker() {
    let _state = isolated_state();
    let (svc, _) = service(0);
    let row = svc
        .with_db(|db| Ok(staged_dispatch(db, Some("code"))))
        .await
        .expect("prepare pipeline row");
    let first = svc
        .open(dispatch_open_spec(row))
        .await
        .expect("first launch");

    let error = svc
        .open(dispatch_open_spec(row))
        .await
        .expect_err("duplicate row launch must refuse");
    assert!(matches!(&error, ControlError::Conflict(_)), "{error}");
    let sessions = wait_for_live_sessions(&svc, |sessions| {
        sessions.len() == 1 && sessions[0].id == first.id
    })
    .await;
    assert_eq!(sessions.len(), 1, "only the original worker remains live");
    let epoch = svc
        .with_db(move |db| db.dispatch_daemon_epoch(row))
        .await
        .expect("read the recorded epoch");
    assert_eq!(
        epoch.as_deref(),
        Some(svc.daemon_id.as_str()),
        "the hosting daemon signs the run it binds (THE-4042)"
    );
    assert_eq!(sessions[0].id, first.id);
    svc.kill(&first.id).await.expect("stop first worker");
}

#[tokio::test(flavor = "multi_thread")]
async fn tracked_open_publication_records_epoch_before_any_reap_pass() {
    let _state = isolated_state();
    let (svc, _) = service(0);
    let row = svc
        .with_db(|db| {
            let row = staged_dispatch(db, None);
            db.set_dispatch_status_checked(
                row,
                thegn_core::issue::AgentDispatchStatus::Queued,
                thegn_core::issue::AgentDispatchStatus::Spawning,
                None,
            )?;
            Ok(row)
        })
        .await
        .expect("reserve tracked row");
    let opened = svc
        .open(dispatch_open_spec(row))
        .await
        .expect("daemon publishes the tracked session");
    let epoch = svc
        .with_db(move |db| db.dispatch_daemon_epoch(row))
        .await
        .expect("read the epoch before the periodic reaper");
    assert_eq!(epoch.as_deref(), Some(svc.daemon_id.as_str()));

    svc.kill(&opened.id)
        .await
        .expect("stop worker before restart");
    let old_epoch = svc.daemon_id.clone();
    let result = svc
        .with_db(move |db| {
            use thegn_core::store::ControlStore as _;

            db.set_dispatch_status_checked(
                row,
                thegn_core::issue::AgentDispatchStatus::Spawning,
                thegn_core::issue::AgentDispatchStatus::Running,
                None,
            )?;
            db.del_daemon(&old_epoch)?;
            db.reconcile_dispatch_epochs(
                "next-daemon",
                &std::collections::HashSet::new(),
                &std::collections::HashSet::new(),
            )
        })
        .await
        .expect("reconcile after daemon loss");
    assert_eq!(result.orphaned, vec![row]);
}

#[tokio::test(flavor = "multi_thread")]
async fn terminal_tracker_row_keeps_its_best_effort_open_behavior() {
    let _state = isolated_state();
    let (svc, _) = service(0);
    let row = svc
        .with_db(move |db| {
            let row = staged_dispatch(db, None);
            db.update_dispatch_status(row, thegn_core::issue::AgentDispatchStatus::Failed)?;
            Ok(row)
        })
        .await
        .expect("prepare terminal tracker row");

    let opened = svc
        .open(dispatch_open_spec(row))
        .await
        .expect("tracker row retains best-effort open behavior");
    assert_eq!(svc.list_sessions().await.expect("list sessions").len(), 1);
    svc.kill(&opened.id).await.expect("stop tracker worker");
}

#[tokio::test(flavor = "multi_thread")]
async fn stage_launch_retry_after_lost_response_returns_the_same_session() {
    let _state = isolated_state();
    let (svc, _) = service(0);
    let row = svc
        .with_db(|db| Ok(staged_dispatch(db, Some("code"))))
        .await
        .expect("prepare pipeline row");
    let mut spec = dispatch_open_spec(row);
    spec.env.push((
        crate::daemon::stage_launch::STAGE_LAUNCH_ENV.into(),
        "a".repeat(32),
    ));

    let first = svc.open(spec.clone()).await.expect("first launch");
    let first_id = first.id.clone();
    drop(first);
    let retry = svc.open(spec).await.expect("idempotent retry");
    assert_eq!(retry.id, first_id);
    let live = wait_for_live_sessions(&svc, |sessions| sessions.len() == 1).await;
    assert_eq!(live[0].id, first_id);
    svc.kill(&first_id).await.expect("stop worker");
}

#[tokio::test(flavor = "multi_thread")]
async fn stage_launch_refusal_is_replayed_without_a_second_spawn() {
    let _state = isolated_state();
    let (svc, _) = service(0);
    let row = svc
        .with_db(move |db| {
            let row = staged_dispatch(db, Some("code"));
            db.update_dispatch_status(row, thegn_core::issue::AgentDispatchStatus::Failed)?;
            Ok(row)
        })
        .await
        .expect("prepare failed stage row");
    let mut spec = dispatch_open_spec(row);
    spec.env.push((
        crate::daemon::stage_launch::STAGE_LAUNCH_ENV.into(),
        "b".repeat(32),
    ));

    for _ in 0..2 {
        assert!(matches!(
            svc.open(spec.clone()).await,
            Err(ControlError::Conflict(_))
        ));
    }
    let sessions = svc.list_sessions().await.expect("list sessions");
    assert_eq!(
        sessions.len(),
        1,
        "the refusal replay must not spawn a second worker"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stage_launch_id_reused_for_another_row_is_refused() {
    let _state = isolated_state();
    let (svc, _) = service(0);
    let (first_row, second_row) = svc
        .with_db(|db| {
            Ok((
                staged_dispatch(db, Some("code")),
                staged_dispatch(db, Some("code")),
            ))
        })
        .await
        .expect("prepare pipeline rows");
    let mut first_spec = dispatch_open_spec(first_row);
    first_spec.env.push((
        crate::daemon::stage_launch::STAGE_LAUNCH_ENV.into(),
        "c".repeat(32),
    ));
    let first = svc.open(first_spec).await.expect("first launch");
    let mut second_spec = dispatch_open_spec(second_row);
    second_spec.env.push((
        crate::daemon::stage_launch::STAGE_LAUNCH_ENV.into(),
        "c".repeat(32),
    ));
    assert!(matches!(
        svc.open(second_spec).await,
        Err(ControlError::Conflict(_))
    ));
    assert_eq!(
        svc.list_sessions().await.expect("list sessions").len(),
        1,
        "reused launch id must not spawn another worker"
    );
    svc.kill(&first.id).await.expect("stop worker");
}

#[tokio::test(flavor = "multi_thread")]
async fn stage_launch_replay_of_a_vanished_session_is_refused() {
    let _state = isolated_state();
    let (svc, _) = service(0);
    let row = svc
        .with_db(|db| Ok(staged_dispatch(db, Some("code"))))
        .await
        .expect("prepare pipeline row");
    let mut spec = dispatch_open_spec(row);
    spec.env.push((
        crate::daemon::stage_launch::STAGE_LAUNCH_ENV.into(),
        "d".repeat(32),
    ));

    let first = svc.open(spec.clone()).await.expect("first launch");
    svc.kill(&first.id).await.expect("stop worker");
    for _ in 0..200 {
        if matches!(svc.lookup(&first.id).await, Lookup::Dead(_)) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        matches!(svc.lookup(&first.id).await, Lookup::Dead(_)),
        "killed session must reach the graveyard before eviction"
    );

    for i in 0..crate::daemon::tombstone::MAX_TOMBSTONES {
        let id = format!("fresh-{i}");
        svc.tombs.lock().await.insert(
            id.clone(),
            crate::daemon::tombstone::tests::tomb(&id, Some(0)),
            now_ms(),
        );
    }
    assert!(
        matches!(svc.lookup(&first.id).await, Lookup::Unknown),
        "the original tombstone must be evicted"
    );

    let error = svc
        .open(spec)
        .await
        .expect_err("a replay of an unknown session must be refused");
    match error {
        ControlError::Conflict(message) => assert!(message.contains("no longer knows")),
        other => panic!("expected a conflict, got {other:?}"),
    }
    assert!(
        svc.list_sessions()
            .await
            .expect("list sessions")
            .iter()
            .all(|session| session.exited_at_ms.is_some()),
        "a vanished replay must not create a live session"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stage_launch_replay_of_a_graveyard_session_succeeds() {
    let _state = isolated_state();
    let (svc, _) = service(0);
    let row = svc
        .with_db(|db| Ok(staged_dispatch(db, Some("code"))))
        .await
        .expect("prepare pipeline row");
    let mut spec = dispatch_open_spec(row);
    spec.env.push((
        crate::daemon::stage_launch::STAGE_LAUNCH_ENV.into(),
        "e".repeat(32),
    ));

    let first = svc.open(spec.clone()).await.expect("first launch");
    svc.kill(&first.id).await.expect("stop worker");
    for _ in 0..200 {
        if matches!(svc.lookup(&first.id).await, Lookup::Dead(_)) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        matches!(svc.lookup(&first.id).await, Lookup::Dead(_)),
        "killed session must remain in the graveyard"
    );

    let replay = svc.open(spec).await.expect("graveyard replay");
    assert_eq!(replay.id, first.id);
}

#[tokio::test(flavor = "multi_thread")]
async fn stage_launch_malformed_id_is_refused_before_spawn() {
    let _state = isolated_state();
    let (svc, _) = service(0);
    let row = svc
        .with_db(|db| Ok(staged_dispatch(db, Some("code"))))
        .await
        .expect("prepare pipeline row");
    let mut spec = dispatch_open_spec(row);
    spec.env.push((
        crate::daemon::stage_launch::STAGE_LAUNCH_ENV.into(),
        "not-hex".into(),
    ));

    assert!(matches!(
        svc.open(spec).await,
        Err(ControlError::InvalidArgument(_))
    ));
    assert!(svc.list_sessions().await.expect("list sessions").is_empty());
}

/// The dispatch roster round-trips through the control plane: put appends a
/// typed row, set_status advances it (and 404s an unknown id), list reads
/// it back newest-first — the ledger a supervisor resumes from.
#[tokio::test]
async fn dispatch_roster_put_list_and_set_status_round_trip() {
    use thegn_core::issue::AgentDispatchStatus as St;
    let (svc, _rx) = service(0);
    let (_dir, wt) = git_worktree();
    assert!(
        svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
            .await
            .unwrap()
            .dispatches
            .is_empty()
    );
    let row = svc
        .dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: "linear:A-1".into(),
            worktree_path: wt.to_string_lossy().into_owned(),
            agent_name: "claude".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(row.status, St::Queued, "a fresh dispatch starts queued");
    assert_eq!(
        (row.stage.as_deref(), row.parent_id),
        (None, None),
        "a plain dispatch carries no pipeline columns"
    );

    // The v56 pipeline columns ride `put` (no second verb) and come back on
    // the row.
    let child = svc
        .dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: "linear:A-1".into(),
            worktree_path: wt.to_string_lossy().into_owned(),
            agent_name: "claude".into(),
            stage: Some("code".into()),
            parent_id: Some(row.id),
            session_id: Some("sess-code-1".into()),
            artifact_path: Some(".thegn/pipeline/architect/1.md".into()),
            lead: None,
        })
        .await
        .unwrap();
    assert_eq!(child.stage.as_deref(), Some("code"));
    assert_eq!(child.parent_id, Some(row.id));
    assert_eq!(child.session_id.as_deref(), Some("sess-code-1"));
    assert_eq!(
        child.artifact_path.as_deref(),
        Some(".thegn/pipeline/architect/1.md")
    );
    svc.dispatch_set_status(child.id, St::Running)
        .await
        .unwrap();
    svc.dispatch_set_status(child.id, St::Failed).await.unwrap();
    assert!(matches!(
        svc.dispatch_set_status(child.id, St::Running).await,
        Err(ControlError::FailedPrecondition(_))
    ));
    assert_eq!(
        svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
            .await
            .unwrap()
            .dispatches
            .into_iter()
            .find(|dispatch| dispatch.id == child.id)
            .unwrap()
            .status,
        St::Failed,
        "a rejected terminal resurrection leaves the row unchanged"
    );
    assert!(matches!(
        svc.dispatch_set_status(row.id, St::Unknown).await,
        Err(ControlError::InvalidArgument(_))
    ));
    assert_eq!(
        svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
            .await
            .unwrap()
            .dispatches
            .into_iter()
            .find(|dispatch| dispatch.id == row.id)
            .unwrap()
            .status,
        St::Queued,
        "unknown is rejected without modifying the row"
    );
    svc.dispatch_set_status(row.id, St::Running).await.unwrap();
    let rows = svc
        .dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
        .await
        .unwrap()
        .dispatches;
    assert_eq!(rows.len(), 2);
    // Newest first (id DESC breaks the same-millisecond tie).
    assert_eq!(rows[0].id, child.id);
    assert_eq!(rows[0].status, St::Failed);
    assert_eq!(rows[1].status, St::Running);
    // Advancing a non-existent row is a clean error, not a silent no-op.
    assert!(matches!(
        svc.dispatch_set_status(9999, St::Done).await,
        Err(ControlError::NotFound(_))
    ));
}

#[tokio::test]
async fn dispatch_set_status_bound_row_maps_lease_refusal_to_failed_precondition() {
    use thegn_core::db::LeadProof;
    use thegn_core::issue::{AgentDispatchStatus as St, NewDispatch};

    let (svc, _rx) = service(0);
    let row_id = svc
        .with_db(|db| {
            db.acquire_pipeline_lease("repo:linear:A-1", "lead-a", 300)?
                .map_err(anyhow::Error::msg)?;
            db.claim_dispatch_admitted_led(
                NewDispatch::new("linear:A-1", "/wt/a", "coder"),
                20,
                None,
                None,
                None,
                LeadProof::Lease {
                    name: "repo:linear:A-1",
                    owner: "lead-a",
                },
            )?
            .map_err(|decision| anyhow::anyhow!("unexpected admission refusal: {decision:?}"))
        })
        .await
        .unwrap();

    assert!(matches!(
        svc.dispatch_set_status(row_id, St::Running).await,
        Err(ControlError::FailedPrecondition(_))
    ));
}

#[tokio::test]
async fn dispatch_set_status_done_checks_the_lease_before_the_gate() {
    use thegn_core::db::LeadProof;
    use thegn_core::issue::{AgentDispatchStatus as St, NewDispatch};
    use thegn_core::store::NotificationStore;

    let (svc, _rx) = service(0);
    let row_id = svc
        .with_db(|db| {
            db.acquire_pipeline_lease("repo:linear:A-1", "lead-a", 300)?
                .map_err(anyhow::Error::msg)?;
            let row_id = db
                .claim_dispatch_admitted_led(
                    NewDispatch::new("linear:A-1", "/wt/a", "coder"),
                    20,
                    None,
                    None,
                    None,
                    LeadProof::Lease {
                        name: "repo:linear:A-1",
                        owner: "lead-a",
                    },
                )?
                .map_err(|decision| {
                    anyhow::anyhow!("unexpected admission refusal: {decision:?}")
                })?;
            db.update_dispatch_status(row_id, St::Spawning)?;
            Ok(row_id)
        })
        .await
        .unwrap();

    assert!(matches!(
        svc.dispatch_set_status(row_id, St::Done).await,
        Err(ControlError::FailedPrecondition(message))
            if !message.starts_with("missing_evidence")
    ));
    let stored = svc
        .dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
        .await
        .unwrap()
        .dispatches
        .into_iter()
        .find(|dispatch| dispatch.id == row_id)
        .unwrap();
    assert_eq!(stored.status, St::Spawning);
}

async fn leased_issue(svc: &DaemonService) -> thegn_svc::control::DispatchLeadReq {
    let generation = svc
        .with_db(|db| {
            db.acquire_pipeline_lease_fenced("repo:linear:A-1", "lead-a", 300)?
                .map_err(anyhow::Error::msg)
        })
        .await
        .unwrap();
    thegn_svc::control::DispatchLeadReq {
        lease: "repo:linear:A-1".into(),
        owner: "lead-a".into(),
        lease_gen: Some(generation),
    }
}

#[tokio::test]
async fn dispatch_control_lead_put_binds_the_row_to_the_held_lease() {
    let (svc, _rx) = service(0);
    let (_dir, wt) = git_worktree();
    let lead = leased_issue(&svc).await;
    let row = svc
        .dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: "linear:A-1".into(),
            worktree_path: wt.to_string_lossy().into_owned(),
            agent_name: "claude".into(),
            lead: Some(lead),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(row.status, thegn_core::issue::AgentDispatchStatus::Queued);
    assert!(matches!(
        svc.dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: "linear:A-1".into(),
            worktree_path: wt.to_string_lossy().into_owned(),
            agent_name: "claude".into(),
            ..Default::default()
        })
        .await,
        Err(ControlError::FailedPrecondition(_))
    ));
    assert_eq!(
        svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
            .await
            .unwrap()
            .dispatches
            .len(),
        1
    );
}

#[tokio::test]
async fn dispatch_control_lead_put_stale_generation_is_failed_precondition() {
    let (svc, _rx) = service(0);
    let (_dir, wt) = git_worktree();
    let mut lead = leased_issue(&svc).await;
    lead.lease_gen = lead.lease_gen.map(|generation| generation + 1000);
    let result = svc
        .dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: "linear:A-1".into(),
            worktree_path: wt.to_string_lossy().into_owned(),
            agent_name: "claude".into(),
            lead: Some(lead),
            ..Default::default()
        })
        .await;
    assert!(matches!(
        result,
        Err(ControlError::FailedPrecondition(message)) if message.contains("stale")
    ));
    assert!(
        svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
            .await
            .unwrap()
            .dispatches
            .is_empty()
    );
}

#[tokio::test]
async fn dispatch_control_lead_put_by_a_non_holder_is_failed_precondition() {
    let (svc, _rx) = service(0);
    let (_dir, wt) = git_worktree();
    let mut lead = leased_issue(&svc).await;
    lead.owner = "lead-b".into();
    let result = svc
        .dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: "linear:A-1".into(),
            worktree_path: wt.to_string_lossy().into_owned(),
            agent_name: "claude".into(),
            lead: Some(lead),
            ..Default::default()
        })
        .await;
    assert!(matches!(result, Err(ControlError::FailedPrecondition(_))));
    assert!(
        svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
            .await
            .unwrap()
            .dispatches
            .is_empty()
    );
}

#[tokio::test]
async fn dispatch_control_lead_put_with_an_empty_lease_is_invalid_argument() {
    let (svc, _rx) = service(0);
    let (_dir, wt) = git_worktree();
    let mut lead = leased_issue(&svc).await;
    lead.lease.clear();
    let result = svc
        .dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: "linear:A-1".into(),
            worktree_path: wt.to_string_lossy().into_owned(),
            agent_name: "claude".into(),
            lead: Some(lead),
            ..Default::default()
        })
        .await;
    assert!(matches!(result, Err(ControlError::InvalidArgument(_))));
    assert!(
        svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
            .await
            .unwrap()
            .dispatches
            .is_empty()
    );
}

#[tokio::test]
async fn dispatch_control_lead_set_status_presents_the_proof() {
    use thegn_core::issue::AgentDispatchStatus as St;

    let (svc, _rx) = service(0);
    let (_dir, wt) = git_worktree();
    let lead = leased_issue(&svc).await;
    let row = svc
        .dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: "linear:A-1".into(),
            worktree_path: wt.to_string_lossy().into_owned(),
            agent_name: "claude".into(),
            lead: Some(lead.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(matches!(
        svc.dispatch_set_status(row.id, St::Running).await,
        Err(ControlError::FailedPrecondition(_))
    ));
    let mut stale = lead.clone();
    stale.lease_gen = stale.lease_gen.map(|generation| generation + 1000);
    assert!(matches!(
        svc.dispatch_set_status_led(row.id, St::Running, stale)
            .await,
        Err(ControlError::FailedPrecondition(_))
    ));
    let mut other_holder = lead.clone();
    other_holder.owner = "lead-b".into();
    assert!(matches!(
        svc.dispatch_set_status_led(row.id, St::Running, other_holder)
            .await,
        Err(ControlError::FailedPrecondition(_))
    ));
    svc.dispatch_set_status_led(row.id, St::Running, lead)
        .await
        .unwrap();
    let row_id = row.id;
    let updated = svc
        .with_db(move |db| {
            use thegn_core::store::NotificationStore;
            db.get_dispatch(row_id)?
                .ok_or_else(|| anyhow::anyhow!("dispatch vanished"))
        })
        .await
        .unwrap();
    assert_eq!(updated.status, St::Running);
}

/// An envelope executed by the push inbox is an ADMITTED caller (one
/// capability at its scope), never the local owner; the owner's own
/// in-process handle (`dispatch_owner`) still is.
#[tokio::test]
async fn an_envelope_executed_by_the_inbox_is_admitted_not_the_owner() {
    use thegn_core::control::Scope;
    let (svc, _rx) = service(0);
    let state = dispatch_put_http_state(Arc::new(svc));
    let acc = thegn_core::push_inbox::Accepted {
        id: "1".into(),
        cap: "me".into(),
        params: serde_json::json!({}),
        scope: Scope::Read,
    };
    let (status, body) = crate::daemon::inbox::execute_admitted(&state, &acc)
        .await
        .unwrap();
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(body["scopes"], "read", "{body}");
    assert!(
        body["label"].as_str().unwrap().starts_with("push inbox"),
        "{body}"
    );
    let (status, owner) =
        thegn_svc::control::http::dispatch_owner(state.clone(), "me", "GET", "/v1/me", None).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{owner}");
    assert!(
        owner["scopes"].as_str().unwrap().contains("admin"),
        "the owner's handle is local admin: {owner}"
    );
    // An unknown capability is a build error, never a dispatch.
    let unknown = thegn_core::push_inbox::Accepted {
        cap: "no.such.capability".into(),
        ..acc
    };
    assert!(
        crate::daemon::inbox::execute_admitted(&state, &unknown)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn dispatch_control_lead_http_status_body_accepts_the_lead_object() {
    let (svc, _rx) = service(0);
    let svc = Arc::new(svc);
    let (_dir, wt) = git_worktree();
    let lead = leased_issue(&svc).await;
    let (put_status, put_body) = thegn_svc::control::http::dispatch_local(
        dispatch_put_http_state(svc.clone()),
        "dispatches.put",
        "POST",
        "/v1/dispatches",
        Some(serde_json::json!({
            "issue_id": "linear:A-1",
            "worktree_path": wt.to_string_lossy(),
            "agent_name": "claude",
            "lead": {
                "lease": lead.lease,
                "owner": lead.owner,
                "lease_gen": lead.lease_gen
            }
        })),
    )
    .await;
    assert_eq!(put_status, axum::http::StatusCode::OK, "{put_body}");
    let id = put_body["id"].as_i64().unwrap();
    let (without_proof, _) = thegn_svc::control::http::dispatch_local(
        dispatch_put_http_state(svc.clone()),
        "dispatches.set_status",
        "POST",
        &format!("/v1/dispatches/{id}/status"),
        Some(serde_json::json!({"status": "running"})),
    )
    .await;
    assert_eq!(without_proof, axum::http::StatusCode::PRECONDITION_FAILED);
    let (with_proof, body) = thegn_svc::control::http::dispatch_local(
        dispatch_put_http_state(svc),
        "dispatches.set_status",
        "POST",
        &format!("/v1/dispatches/{id}/status"),
        Some(serde_json::json!({
            "status": "running",
            "lead": {
                "lease": lead.lease,
                "owner": lead.owner,
                "lease_gen": lead.lease_gen
            }
        })),
    )
    .await;
    assert_eq!(with_proof, axum::http::StatusCode::OK, "{body}");
}

#[test]
fn dispatch_control_lead_wire_shape_is_additive() {
    use thegn_core::db::LeadProof;
    use thegn_svc::control::{DispatchLeadReq, DispatchPutReq};

    let legacy: DispatchPutReq = serde_json::from_value(serde_json::json!({
        "issue_id": "i",
        "worktree_path": "w",
        "agent_name": "a"
    }))
    .unwrap();
    assert!(legacy.lead.is_none());
    assert!(
        serde_json::to_value(DispatchPutReq::default())
            .unwrap()
            .get("lead")
            .is_none()
    );
    let unfenced = DispatchLeadReq {
        lease: "repo:issue".into(),
        owner: "lead".into(),
        lease_gen: None,
    };
    assert!(
        serde_json::to_value(&unfenced)
            .unwrap()
            .get("lease_gen")
            .is_none()
    );
    assert!(matches!(unfenced.proof(), LeadProof::Lease { .. }));
    let fenced = DispatchLeadReq {
        lease_gen: Some(3),
        ..unfenced
    };
    assert!(matches!(
        fenced.proof(),
        LeadProof::Fenced { generation: 3, .. }
    ));
}

#[tokio::test]
async fn dispatch_set_status_door_matches_the_transition_table_for_every_pair() {
    use thegn_core::issue::AgentDispatchStatus as St;

    let (mut svc, _rx) = service(0);
    let db_dir = tempfile::tempdir().unwrap();
    let db_path = db_dir.path().join("dispatch-door.sqlite");
    svc.db = Arc::new(Mutex::new(Db::open_at(&db_path).unwrap()));
    let stored = [
        St::Queued,
        St::Spawning,
        St::Running,
        St::WaitingHuman,
        St::PrOpen,
        St::Merged,
        St::Abandoned,
        St::Done,
        St::Failed,
        St::Unknown,
    ];
    let targets = stored;
    let mut pair: usize = 0;

    for (index, from) in stored.iter().copied().enumerate() {
        for to in targets {
            let pair_index = pair;
            pair += 1;
            let db_path = db_path.clone();
            let id = svc
                .with_db(move |db| {
                    use thegn_core::store::NotificationStore;

                    let issue_id = format!("linear:DOOR-{index}-{pair_index}");
                    let worktree_path = format!("/wt/door-{index}-{pair_index}");
                    let id = db.put_agent_dispatch(thegn_core::issue::NewDispatch::new(
                        &issue_id,
                        &worktree_path,
                        "claude",
                    ))?;
                    if from == St::Unknown {
                        rusqlite::Connection::open(db_path)?.execute(
                            "UPDATE agent_dispatches SET status='zombie' WHERE id=?1",
                            [id],
                        )?;
                    } else {
                        db.update_dispatch_status(id, from)?;
                    }
                    Ok(id)
                })
                .await
                .unwrap();

            let result = svc.dispatch_set_status(id, to).await;
            let allowed = thegn_core::db::set_status_transition_allowed(from, to);
            let outcome_matches = if to == St::Unknown {
                matches!(&result, Err(ControlError::InvalidArgument(_)))
            } else if allowed && !(from == St::Spawning && to == St::Done) {
                result.is_ok()
            } else {
                matches!(&result, Err(ControlError::FailedPrecondition(_)))
            };
            assert!(
                outcome_matches,
                "{} -> {}: {result:?}",
                from.as_str(),
                to.as_str()
            );

            let actual_status = svc
                .dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
                .await
                .unwrap()
                .dispatches
                .into_iter()
                .find(|row| row.id == id)
                .unwrap()
                .status;
            let expected_status = if result.is_ok() { to } else { from };
            assert_eq!(
                actual_status,
                expected_status,
                "{} -> {}: refusal must leave the stored row unchanged",
                from.as_str(),
                to.as_str()
            );
        }
    }

    assert!(matches!(
        svc.dispatch_set_status(9_999_999, St::Running).await,
        Err(ControlError::NotFound(_))
    ));

    let codes = [
        ControlError::NotFound(String::new()).code(),
        ControlError::InvalidArgument(String::new()).code(),
        ControlError::FailedPrecondition(String::new()).code(),
        ControlError::Conflict(String::new()).code(),
    ];
    assert!(
        codes
            .iter()
            .enumerate()
            .all(|(index, code)| !codes[..index].contains(code))
    );
}

#[tokio::test]
async fn dispatch_put_refuses_a_missing_parent_without_a_row() {
    let (svc, _rx) = service(0);
    let (_dir, wt) = git_worktree();
    let result = svc
        .dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: "linear:A-1".into(),
            worktree_path: wt.to_string_lossy().into_owned(),
            agent_name: "claude".into(),
            parent_id: Some(4242),
            ..Default::default()
        })
        .await;
    assert!(matches!(
        result,
        Err(ControlError::FailedPrecondition(message)) if message.contains("4242")
    ));
    assert!(
        svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
            .await
            .unwrap()
            .dispatches
            .is_empty()
    );
}

#[tokio::test]
async fn dispatch_put_refuses_a_cross_issue_parent() {
    let (svc, _rx) = service(0);
    let (_dir_a, wt_a) = git_worktree();
    let (_dir_b, wt_b) = git_worktree();
    let parent = svc
        .dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: "linear:A-1".into(),
            worktree_path: wt_a.to_string_lossy().into_owned(),
            agent_name: "claude".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let result = svc
        .dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: "linear:B-2".into(),
            worktree_path: wt_b.to_string_lossy().into_owned(),
            agent_name: "claude".into(),
            parent_id: Some(parent.id),
            ..Default::default()
        })
        .await;
    assert!(matches!(
        result,
        Err(ControlError::FailedPrecondition(message)) if message.contains("another issue")
    ));
    assert_eq!(
        svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
            .await
            .unwrap()
            .dispatches
            .len(),
        1
    );
}

#[tokio::test]
async fn dispatch_put_refuses_a_later_stage_parent() {
    let mut config = thegn_core::config::Config::default();
    config.pipeline.stages = vec![
        thegn_core::config_pipeline::PipelineStage {
            name: "code".into(),
            ..Default::default()
        },
        thegn_core::config_pipeline::PipelineStage {
            name: "review".into(),
            ..Default::default()
        },
    ];
    let (svc, _rx) = service_with_config(0, config);
    let (_dir_parent, parent_wt) = git_worktree();
    let (_dir_child, child_wt) = git_worktree();
    let parent = svc
        .dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: "linear:A-1".into(),
            worktree_path: parent_wt.to_string_lossy().into_owned(),
            agent_name: "claude".into(),
            stage: Some("review".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let result = svc
        .dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: "linear:A-1".into(),
            worktree_path: child_wt.to_string_lossy().into_owned(),
            agent_name: "claude".into(),
            stage: Some("code".into()),
            parent_id: Some(parent.id),
            ..Default::default()
        })
        .await;
    assert!(matches!(
        result,
        Err(ControlError::FailedPrecondition(message))
            if message == format!(
                "parent dispatch {} is from stage review, later than stage code",
                parent.id
            )
    ));
    assert_eq!(
        svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
            .await
            .unwrap()
            .dispatches
            .len(),
        1
    );
}

#[tokio::test]
async fn dispatch_put_refuses_terminal_controls_as_invalid_argument() {
    let (svc, _rx) = service(0);
    let result = svc
        .dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: "linear:A-1\x1b[2J".into(),
            worktree_path: "/wt/a".into(),
            agent_name: "claude".into(),
            ..Default::default()
        })
        .await;
    assert!(matches!(result, Err(ControlError::InvalidArgument(_))));
    let path_result = svc
        .dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: "linear:A-1".into(),
            worktree_path: "/wt/a\x1b[2J".into(),
            agent_name: "claude".into(),
            ..Default::default()
        })
        .await;
    assert!(matches!(
        path_result,
        Err(ControlError::InvalidArgument(message)) if !message.contains('\x1b')
    ));
    assert!(
        svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
            .await
            .unwrap()
            .dispatches
            .is_empty()
    );
}

#[tokio::test]
async fn dispatches_list_pages_the_roster_newest_first() {
    use std::collections::HashSet;

    let (svc, _rx) = service(0);
    let (_dir, wt) = git_worktree();
    let mut inserted = Vec::new();
    for index in 1..=5 {
        inserted.push(
            svc.dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: format!("linear:P-{index}"),
                worktree_path: wt.to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                ..Default::default()
            })
            .await
            .unwrap(),
        );
    }

    let first = svc.dispatches_list(None, 2).await.unwrap();
    assert_eq!(first.dispatches.len(), 2);
    assert_eq!(first.dispatches[0].id, inserted[4].id);
    assert_eq!(first.dispatches[1].id, inserted[3].id);
    assert!(first.truncated);
    assert_eq!(first.next_before, Some(first.dispatches[1].id));

    let second = svc.dispatches_list(first.next_before, 2).await.unwrap();
    assert_eq!(second.dispatches.len(), 2);
    assert!(second.truncated);
    assert_eq!(second.next_before, Some(second.dispatches[1].id));

    let third = svc.dispatches_list(second.next_before, 2).await.unwrap();
    assert_eq!(third.dispatches.len(), 1);
    assert!(!third.truncated);
    assert_eq!(third.next_before, None);

    let walked_ids: Vec<_> = first
        .dispatches
        .iter()
        .chain(&second.dispatches)
        .chain(&third.dispatches)
        .map(|row| row.id)
        .collect();
    let complete = svc
        .dispatches_list(None, Db::ROSTER_ACTIVE_LIMIT)
        .await
        .unwrap();
    let complete_ids: Vec<_> = complete.dispatches.iter().map(|row| row.id).collect();
    assert_eq!(walked_ids, complete_ids);
    assert_eq!(walked_ids.iter().copied().collect::<HashSet<_>>().len(), 5);
}

#[tokio::test]
async fn dispatches_list_refuses_an_unknown_cursor_and_a_bad_limit() {
    let (svc, _rx) = service(0);
    assert!(matches!(
        svc.dispatches_list(Some(9_999), 2).await,
        Err(ControlError::NotFound(_))
    ));
    assert!(matches!(
        svc.dispatches_list(None, 0).await,
        Err(ControlError::InvalidArgument(_))
    ));
    assert!(matches!(
        svc.dispatches_list(None, 4097).await,
        Err(ControlError::InvalidArgument(_))
    ));
}

#[tokio::test]
async fn dispatch_put_assigns_the_canonical_artifact_to_a_stage_row() {
    let (svc, _rx) = service(0);
    let (_dir, wt) = git_worktree();
    let row = svc
        .dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: "linear:A-1".into(),
            worktree_path: wt.to_string_lossy().into_owned(),
            agent_name: "claude".into(),
            stage: Some("code".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        row.artifact_path.as_deref(),
        Some(thegn_core::pipeline_run::artifact_path("linear:A-1", "code", row.id).as_str())
    );
}

#[tokio::test]
async fn dispatch_set_status_done_refuses_a_stage_row_without_a_published_artifact() {
    use thegn_core::issue::AgentDispatchStatus as St;

    let _state = isolated_state();
    let (svc, _rx) = service(0);
    let (_dir, wt) = git_worktree();
    let row = svc
        .dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: "linear:A-1".into(),
            worktree_path: wt.to_string_lossy().into_owned(),
            agent_name: "claude".into(),
            stage: Some("code".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    svc.with_db(move |db| {
        use thegn_core::store::NotificationStore;
        db.update_dispatch_status(row.id, St::Spawning)
    })
    .await
    .unwrap();

    let result = svc.dispatch_set_status(row.id, St::Done).await;
    assert!(matches!(
        result,
        Err(ControlError::FailedPrecondition(message))
            if message.contains("missing_evidence")
                && message.contains("unpublished reservation")
    ));
    let stored = svc
        .dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
        .await
        .unwrap()
        .dispatches
        .into_iter()
        .find(|dispatch| dispatch.id == row.id)
        .unwrap();
    assert_eq!(stored.status, St::Spawning);
}

#[tokio::test]
async fn dispatch_set_status_done_refuses_a_bound_stage_row_with_no_report_or_attestation() {
    use thegn_core::issue::AgentDispatchStatus as St;

    let _state = isolated_state();
    let (svc, _rx) = service(0);
    let (_dir, wt) = git_worktree();
    let row = svc
        .dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: "linear:A-1".into(),
            worktree_path: wt.to_string_lossy().into_owned(),
            agent_name: "claude".into(),
            stage: Some("code".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    svc.with_db(move |db| {
        use thegn_core::store::NotificationStore;
        assert!(db.bind_dispatch_session(row.id, "sess-x")?);
        db.update_dispatch_status(row.id, St::Running)
    })
    .await
    .unwrap();

    let result = svc.dispatch_set_status(row.id, St::Done).await;
    assert!(matches!(
        result,
        Err(ControlError::FailedPrecondition(message))
            if message.contains("missing_evidence")
    ));
    let stored = svc
        .dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
        .await
        .unwrap()
        .dispatches
        .into_iter()
        .find(|dispatch| dispatch.id == row.id)
        .unwrap();
    assert_eq!(stored.status, St::Running);
}

#[tokio::test]
async fn dispatch_set_status_done_still_completes_a_plain_dispatch() {
    use thegn_core::issue::AgentDispatchStatus as St;

    let _state = isolated_state();
    let (svc, _rx) = service(0);
    let (_dir, wt) = git_worktree();
    let row = svc
        .dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: "linear:A-1".into(),
            worktree_path: wt.to_string_lossy().into_owned(),
            agent_name: "claude".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    svc.dispatch_set_status(row.id, St::Running).await.unwrap();
    svc.dispatch_set_status(row.id, St::Done).await.unwrap();
    let stored = svc
        .dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
        .await
        .unwrap()
        .dispatches
        .into_iter()
        .find(|dispatch| dispatch.id == row.id)
        .unwrap();
    assert_eq!(stored.status, St::Done);
}

#[test]
fn dispatch_status_error_maps_done_gate_refusal_to_failed_precondition() {
    let error = anyhow::Error::new(crate::cmd::dispatch::DoneGateRefused {
        id: 7,
        reasons: vec!["x".into()],
        evidence: vec![thegn_core::pipeline_run::VerifyRefusal::TrustedGateUnproven],
    });
    assert!(matches!(
        map_dispatch_status_error(error),
        ControlError::FailedPrecondition(message)
            if message.starts_with("missing_evidence:")
                && message.contains("no force option")
    ));
}

#[tokio::test]
async fn dispatch_put_identity_canonicalizes_issue_and_worktree_spelling() {
    let (svc, _rx) = service(0);
    let (_dir, wt) = git_worktree();
    std::fs::create_dir_all(wt.join("sub")).unwrap();
    let row = svc
        .dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: " LINEAR:THE-74".into(),
            worktree_path: wt.join("sub").join("..").to_string_lossy().into_owned(),
            agent_name: "claude".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(row.issue_id, "linear:THE-74");
    assert_eq!(row.worktree_path, wt.to_string_lossy());
}

#[tokio::test]
async fn dispatch_put_identity_refuses_unusable_worktrees_without_a_row() {
    let (svc, _rx) = service(0);
    let (_dir, wt) = git_worktree();
    std::fs::create_dir_all(wt.join("sub")).unwrap();
    for path in [
        wt.join("missing"),
        wt.join("sub"),
        std::path::PathBuf::from("/wt/a"),
    ] {
        let path_text = path.to_string_lossy().into_owned();
        let result = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:A-1".into(),
                worktree_path: path_text.clone(),
                agent_name: "claude".into(),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(result, Err(ControlError::InvalidArgument(message)) if message.contains(&path_text))
        );
    }
    assert!(
        svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
            .await
            .unwrap()
            .dispatches
            .is_empty()
    );
}

#[tokio::test]
async fn dispatch_put_identity_refuses_a_malformed_issue_id() {
    let (svc, _rx) = service(0);
    let (_dir, wt) = git_worktree();
    for issue_id in ["linear:", "two words"] {
        let result = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: issue_id.into(),
                worktree_path: wt.to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                ..Default::default()
            })
            .await;
        assert!(matches!(result, Err(ControlError::InvalidArgument(_))));
    }
    assert!(
        svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
            .await
            .unwrap()
            .dispatches
            .is_empty()
    );
}

#[tokio::test]
async fn dispatch_put_identity_keeps_a_canonical_request_unchanged() {
    use thegn_core::issue::AgentDispatchStatus;

    let (svc, _rx) = service(0);
    let (_dir, wt) = git_worktree();
    let row = svc
        .dispatch_put(thegn_svc::control::DispatchPutReq {
            issue_id: "linear:A-1".into(),
            worktree_path: wt.to_string_lossy().into_owned(),
            agent_name: "claude".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(row.issue_id, "linear:A-1");
    assert_eq!(row.worktree_path, wt.to_string_lossy());
    assert_eq!(row.status, AgentDispatchStatus::Queued);
}

fn dispatch_put_http_state(svc: Arc<DaemonService>) -> thegn_svc::control::http::ControlState {
    thegn_svc::control::http::ControlState {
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
    }
}

#[tokio::test]
async fn dispatch_put_http_route_canonicalizes_every_alias_spelling() {
    let (svc, _rx) = service(0);
    let svc = Arc::new(svc);
    let (_dir, wt) = git_worktree();
    std::fs::create_dir_all(wt.join("sub")).unwrap();

    let issue_spellings = ["linear:THE-74", " LINEAR:THE-74"];
    let worktree_spellings = [
        wt.to_string_lossy().into_owned(),
        wt.join("sub").join("..").to_string_lossy().into_owned(),
        wt.join(".").to_string_lossy().into_owned(),
    ];
    for issue_id in issue_spellings {
        for worktree_path in &worktree_spellings {
            let (status, body) = thegn_svc::control::http::dispatch_local(
                dispatch_put_http_state(svc.clone()),
                "dispatches.put",
                "POST",
                "/v1/dispatches",
                Some(serde_json::json!({
                    "issue_id": issue_id,
                    "worktree_path": worktree_path,
                    "agent_name": "claude"
                })),
            )
            .await;

            assert_eq!(status, axum::http::StatusCode::OK, "{body}");
            assert_eq!(body["issue_id"], "linear:THE-74");
            let canonical_worktree = wt.to_string_lossy();
            assert_eq!(body["worktree_path"].as_str(), Some(&*canonical_worktree));
        }
    }

    let rows = svc
        .dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
        .await
        .unwrap()
        .dispatches;
    assert_eq!(rows.len(), 6);
    assert!(rows.iter().all(|row| {
        row.issue_id == "linear:THE-74" && row.worktree_path == wt.to_string_lossy()
    }));
}

#[tokio::test]
async fn dispatch_put_http_route_refuses_unusable_identities_with_a_typed_400_and_no_row() {
    let (svc, _rx) = service(0);
    let svc = Arc::new(svc);
    let (_dir, wt) = git_worktree();
    std::fs::create_dir_all(wt.join("sub")).unwrap();

    for path in [
        wt.join("missing"),
        wt.join("sub"),
        std::path::PathBuf::from("/wt/a"),
    ] {
        let path_text = path.to_string_lossy().into_owned();
        let (status, body) = thegn_svc::control::http::dispatch_local(
            dispatch_put_http_state(svc.clone()),
            "dispatches.put",
            "POST",
            "/v1/dispatches",
            Some(serde_json::json!({
                "issue_id": "linear:A-1",
                "worktree_path": path_text,
                "agent_name": "claude"
            })),
        )
        .await;

        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "bad_request");
        assert!(body["error"].as_str().unwrap().contains(&path_text));
    }

    let (status, body) = thegn_svc::control::http::dispatch_local(
        dispatch_put_http_state(svc.clone()),
        "dispatches.put",
        "POST",
        "/v1/dispatches",
        Some(serde_json::json!({
            "issue_id": "two words",
            "worktree_path": wt.to_string_lossy(),
            "agent_name": "claude"
        })),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "bad_request");

    let (status, _) = thegn_svc::control::http::dispatch_local(
        dispatch_put_http_state(svc.clone()),
        "dispatches.list",
        "POST",
        "/v1/dispatches",
        Some(serde_json::json!({
            "issue_id": "linear:A-1",
            "worktree_path": wt.to_string_lossy(),
            "agent_name": "claude"
        })),
    )
    .await;
    assert_ne!(status, axum::http::StatusCode::OK);

    assert!(
        svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
            .await
            .unwrap()
            .dispatches
            .is_empty()
    );
}

#[test]
fn dispatch_status_error_maps_checked_transition_conflicts() {
    use thegn_core::db::DispatchTransitionConflict;
    use thegn_core::issue::AgentDispatchStatus as St;

    assert!(matches!(
        map_dispatch_status_error(anyhow::Error::new(DispatchTransitionConflict::Stale {
            id: 7,
            expected: St::Queued,
            actual: St::Running,
        })),
        ControlError::Conflict(_)
    ));
    assert!(matches!(
        map_dispatch_status_error(anyhow::Error::new(DispatchTransitionConflict::Illegal {
            id: 7,
            from: St::Done,
            to: St::Running,
        })),
        ControlError::FailedPrecondition(_)
    ));
}

#[test]
fn done_fence_missing_row_is_not_found_not_an_unfenced_write() {
    let db = Db::open_memory().unwrap();
    let err = dispatch_set_status_with_proof(
        &db,
        9_999,
        thegn_core::issue::AgentDispatchStatus::Done,
        thegn_core::db::LeadProof::Unbound,
    )
    .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<DispatchStatusError>(),
        Some(DispatchStatusError::NotFound(9_999))
    ));
}

#[test]
fn done_fence_evidence_change_maps_to_conflict() {
    assert!(matches!(
        map_dispatch_status_error(anyhow::Error::new(thegn_core::db::DoneEvidenceChanged {
            id: 7,
            field: "report",
        })),
        ControlError::Conflict(_)
    ));
}

#[test]
fn report_fence_run_change_maps_to_failed_precondition() {
    assert!(matches!(
        map_with_db_error(anyhow::Error::new(thegn_core::db::ReportRunChanged {
            id: 7
        })),
        ControlError::FailedPrecondition(_)
    ));
    assert!(matches!(
        map_with_db_error(anyhow::anyhow!("boom")),
        ControlError::Internal(_)
    ));
}

async fn worker_capability_fixture(svc: &DaemonService) -> (i64, String) {
    svc.with_db(|db| {
        let row = staged_dispatch(db, Some("code"));
        assert!(db.bind_dispatch_session(row, "sess-a")?);
        let secret = [7_u8; 32];
        let verbs = [
            thegn_core::CapabilityVerb::Report,
            thegn_core::CapabilityVerb::Note,
        ];
        let grant = db
            .mint_dispatch_capability(
                &secret,
                &thegn_core::CapabilityMint {
                    dispatch_id: row,
                    verbs: &verbs,
                    ttl_ms: 60_000,
                    now_ms: thegn_core::util::now_ms(),
                },
            )?
            .map_err(anyhow::Error::new)?;
        assert_eq!(grant.dispatch_id, row);
        Ok((row, "07".repeat(32)))
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn worker_capability_report_writes_with_a_valid_token() {
    let _state = isolated_state();
    let (svc, _rx) = service(0);
    let (row, token) = worker_capability_fixture(&svc).await;
    let reply = svc
        .dispatch_report(
            row,
            thegn_svc::control::DispatchWorkerWriteReq {
                text: "findings: none".into(),
                token,
            },
        )
        .await
        .unwrap();
    assert_eq!(reply.id, row);
    assert_eq!(reply.bytes, "findings: none".len());
    let stored = svc
        .with_db(move |db| Ok(db.get_dispatch(row)?.unwrap().report))
        .await
        .unwrap();
    assert_eq!(stored.as_deref(), Some("findings: none"));
}

#[tokio::test]
async fn worker_capability_note_writes_with_a_valid_token() {
    let _state = isolated_state();
    let (svc, _rx) = service(0);
    let (row, token) = worker_capability_fixture(&svc).await;
    let reply = svc
        .dispatch_note(
            row,
            thegn_svc::control::DispatchWorkerWriteReq {
                text: "progress update".into(),
                token,
            },
        )
        .await
        .unwrap();
    let notes = svc
        .with_db(move |db| db.dispatch_notes(row, None, 20))
        .await
        .unwrap();
    assert_eq!(reply.id, row);
    assert_eq!(reply.note_id, notes[0].id);
    assert_eq!(notes[0].text, "progress update");
}

#[tokio::test]
async fn worker_capability_token_for_another_row_is_refused_and_writes_nothing() {
    let _state = isolated_state();
    let (svc, _rx) = service(0);
    let (row, token) = worker_capability_fixture(&svc).await;
    let other = svc
        .with_db(|db| Ok(staged_dispatch(db, Some("code"))))
        .await
        .unwrap();
    let result = svc
        .dispatch_report(
            other,
            thegn_svc::control::DispatchWorkerWriteReq {
                text: "findings: none".into(),
                token,
            },
        )
        .await;
    assert!(
        matches!(result, Err(ControlError::FailedPrecondition(ref message)) if message.contains("wrong_row"))
    );
    let report = svc
        .with_db(move |db| Ok(db.get_dispatch(row)?.unwrap().report))
        .await
        .unwrap();
    assert!(report.is_none());
}

#[tokio::test]
async fn worker_capability_unknown_and_malformed_tokens_are_refused() {
    let _state = isolated_state();
    let (svc, _rx) = service(0);
    let (row, _) = worker_capability_fixture(&svc).await;
    for (token, expected) in [
        ("00".repeat(32), "unknown_token"),
        ("not-hex".into(), "malformed"),
    ] {
        let result = svc
            .dispatch_note(
                row,
                thegn_svc::control::DispatchWorkerWriteReq {
                    text: "progress".into(),
                    token,
                },
            )
            .await;
        assert!(
            matches!(result, Err(ControlError::FailedPrecondition(ref message)) if message.contains(expected))
        );
    }
    let notes = svc
        .with_db(move |db| db.dispatch_notes(row, None, 20))
        .await
        .unwrap();
    assert!(notes.is_empty());
}

#[tokio::test]
async fn worker_capability_revoked_and_expired_tokens_are_refused() {
    let _state = isolated_state();
    let (svc, _rx) = service(0);
    let (revoked_row, revoked_token) = worker_capability_fixture(&svc).await;
    svc.with_db(move |db| {
        let count = db.revoke_dispatch_capabilities(revoked_row, thegn_core::util::now_ms())?;
        assert!(count > 0);
        Ok(())
    })
    .await
    .unwrap();
    let revoked = svc
        .dispatch_note(
            revoked_row,
            thegn_svc::control::DispatchWorkerWriteReq {
                text: "progress".into(),
                token: revoked_token,
            },
        )
        .await;
    assert!(
        matches!(revoked, Err(ControlError::FailedPrecondition(ref message)) if message.contains("revoked"))
    );
    let revoked_notes = svc
        .with_db(move |db| db.dispatch_notes(revoked_row, None, 20))
        .await
        .unwrap();
    assert!(revoked_notes.is_empty());

    let (expired_row, expired_token) = svc
        .with_db(|db| {
            let row = staged_dispatch(db, Some("code"));
            assert!(db.bind_dispatch_session(row, "sess-expired")?);
            let secret = [8_u8; 32];
            let verbs = [thegn_core::CapabilityVerb::Note];
            let grant = db
                .mint_dispatch_capability(
                    &secret,
                    &thegn_core::CapabilityMint {
                        dispatch_id: row,
                        verbs: &verbs,
                        ttl_ms: 1,
                        now_ms: 0,
                    },
                )?
                .map_err(anyhow::Error::new)?;
            assert_eq!(grant.dispatch_id, row);
            Ok((row, "08".repeat(32)))
        })
        .await
        .unwrap();
    let expired = svc
        .dispatch_note(
            expired_row,
            thegn_svc::control::DispatchWorkerWriteReq {
                text: "progress".into(),
                token: expired_token,
            },
        )
        .await;
    assert!(
        matches!(expired, Err(ControlError::FailedPrecondition(ref message)) if message.contains("expired"))
    );
    let expired_notes = svc
        .with_db(move |db| db.dispatch_notes(expired_row, None, 20))
        .await
        .unwrap();
    assert!(expired_notes.is_empty());
}

#[tokio::test]
async fn worker_capability_stale_run_gen_is_refused() {
    let _state = isolated_state();
    let (svc, _rx) = service(0);
    let (row, token) = worker_capability_fixture(&svc).await;
    svc.with_db(move |db| {
        let outcome = db.publish_dispatch_run(row, "sess-b", "a.md")?;
        assert!(matches!(
            outcome,
            thegn_core::issue::DispatchRunPublishOutcome::Published
        ));
        Ok(())
    })
    .await
    .unwrap();
    let result = svc
        .dispatch_report(
            row,
            thegn_svc::control::DispatchWorkerWriteReq {
                text: "findings: none".into(),
                token,
            },
        )
        .await;
    assert!(matches!(
        result,
        Err(ControlError::FailedPrecondition(ref message))
            if message.contains("session_changed") || message.contains("stale_run_gen")
    ));
    let report = svc
        .with_db(move |db| Ok(db.get_dispatch(row)?.unwrap().report))
        .await
        .unwrap();
    assert!(report.is_none());
}

fn door_fixture(secret: [u8; 32]) -> (Db, i64) {
    let db = Db::open_memory().unwrap();
    let row = staged_dispatch(&db, Some("code"));
    assert!(db.bind_dispatch_session(row, "sess-a").unwrap());
    let verbs = [thegn_core::CapabilityVerb::Report];
    db.mint_dispatch_capability(
        &secret,
        &thegn_core::CapabilityMint {
            dispatch_id: row,
            verbs: &verbs,
            ttl_ms: 60_000,
            now_ms: thegn_core::util::now_ms(),
        },
    )
    .unwrap()
    .map_err(anyhow::Error::new)
    .unwrap();
    (db, row)
}

#[test]
fn worker_report_door_loses_to_a_republish_inside_the_window() {
    let secret = [9_u8; 32];
    let (db, row) = door_fixture(secret);
    let result = worker_report_in_db(&db, row, &secret, "findings: none", &mut || {
        let outcome = db.publish_dispatch_run(row, "sess-b", "a.md").unwrap();
        assert!(matches!(
            outcome,
            thegn_core::issue::DispatchRunPublishOutcome::Published
        ));
    });
    match result {
        Err(error) => {
            assert!(
                error
                    .downcast_ref::<thegn_core::db::ReportRunChanged>()
                    .is_some(),
                "expected the run fence, got {error:#}"
            );
            assert!(matches!(
                map_with_db_error(error),
                ControlError::FailedPrecondition(_)
            ));
        }
        Ok(_) => panic!("the stale report was not refused"),
    }
    assert!(db.get_dispatch(row).unwrap().unwrap().report.is_none());
}

#[test]
fn worker_report_door_without_a_race_stores_the_report() {
    let secret = [9_u8; 32];
    let (db, row) = door_fixture(secret);
    match worker_report_in_db(&db, row, &secret, "findings: none", &mut || {}) {
        Ok(Ok(reply)) => {
            assert_eq!(reply.id, row);
            assert_eq!(reply.bytes, "findings: none".len());
        }
        _ => panic!("the report was not stored"),
    }
    assert_eq!(
        db.get_dispatch(row).unwrap().unwrap().report.as_deref(),
        Some("findings: none")
    );
}

#[test]
fn worker_report_door_refused_capability_never_runs_the_hook() {
    let (db, row) = door_fixture([9_u8; 32]);
    let mut hook_ran = false;
    let result = worker_report_in_db(&db, row, &[1_u8; 32], "findings: none", &mut || {
        hook_ran = true;
    });
    match result {
        Ok(Err(refusal)) => assert_eq!(refusal.kind(), "unknown_token"),
        _ => panic!("an unminted token was not refused"),
    }
    assert!(!hook_ran);
    assert!(db.get_dispatch(row).unwrap().unwrap().report.is_none());
}
