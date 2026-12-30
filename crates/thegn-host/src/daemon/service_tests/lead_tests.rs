use super::*;

fn lead_caller() -> LeadCaller {
    LeadCaller {
        pairing_id: "p1".into(),
        label: "lead:g/0".into(),
    }
}

fn lead_agent_spec(worktree: &str) -> OpenSpec {
    OpenSpec {
        rows: 24,
        cols: 80,
        worktree: Some(worktree.into()),
        agent: Some(thegn_svc::control::AgentLaunch {
            agent: "coder".into(),
            backend: None,
            prompt: "review".into(),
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
    }
}

fn expect_lead_refusal(result: ControlResult<SessionInfo>, needle: &str) {
    match result {
        Err(ControlError::FailedPrecondition(m)) => {
            assert!(
                m.starts_with(thegn_core::lead_confine::REFUSAL_PREFIX) && m.contains(needle),
                "{m}"
            );
        }
        other => panic!("expected a Lead refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn lead_confined_open_refuses_an_unregistered_worktree_before_any_launch() {
    let (svc, _rx) = service(0);
    expect_lead_refusal(
        svc.open_confined(lead_agent_spec("/not/registered"), lead_caller())
            .await,
        "/not/registered",
    );
    assert!(svc.list_sessions().await.unwrap().is_empty());
}

#[tokio::test]
async fn lead_confined_dispatch_cannot_rebind_a_synthetic_worktree() {
    use thegn_core::store::WorkspaceStore;

    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let worktree = repo.join("feature");
    let svc = service_with_registered(&repo, &worktree).await;
    let worktree = worktree.to_string_lossy().into_owned();
    svc.with_db({
        let worktree = worktree.clone();
        move |db| db.set_worktree_agent(&worktree, "existing-owner")
    })
    .await
    .unwrap();

    let mut dispatch = lead_agent_spec(&worktree);
    dispatch.agent.as_mut().unwrap().bind_worktree = true;
    expect_lead_refusal(
        svc.open_confined(dispatch, lead_caller()).await,
        "bind_worktree",
    );

    assert!(svc.list_sessions().await.unwrap().is_empty());
    let bound = svc
        .with_db(move |db| db.worktree_agent(&worktree))
        .await
        .unwrap();
    assert_eq!(bound.as_deref(), Some("existing-owner"));
}

#[tokio::test]
async fn lead_confined_open_rechecks_the_shape_in_the_daemon() {
    let (svc, _rx) = service(0);
    let mut raw = lead_agent_spec("/w");
    raw.argv = vec!["/bin/sh".into()];
    expect_lead_refusal(svc.open_confined(raw, lead_caller()).await, "raw argv");
    let mut env = lead_agent_spec("/w");
    env.env = vec![("K".into(), "V".into())];
    expect_lead_refusal(svc.open_confined(env, lead_caller()).await, "env");
    assert!(svc.list_sessions().await.unwrap().is_empty());
}

/// b155 (6f): while automations are paused the Lead can read but not
/// spawn: a confined open and a confined `dispatches.put` are refused
/// before any registry or launch work.
#[tokio::test]
async fn lead_confined_spawns_are_refused_while_paused() {
    let (svc, _rx) = service(0);
    svc.with_db(|db| thegn_core::automation_control::set_paused(db, true))
        .await
        .unwrap();
    match svc
        .open_confined(lead_agent_spec("/not/registered"), lead_caller())
        .await
    {
        Err(ControlError::FailedPrecondition(m)) => assert_eq!(m, PAUSED_SPAWN_REFUSAL),
        other => panic!("expected the paused refusal, got {other:?}"),
    }
    let put = thegn_svc::control::DispatchPutReq {
        issue_id: "linear:THE-1".into(),
        worktree_path: "/w".into(),
        agent_name: "coder".into(),
        ..Default::default()
    };
    match svc.dispatch_put_confined(put, lead_caller()).await {
        Err(ControlError::FailedPrecondition(m)) => assert_eq!(m, PAUSED_SPAWN_REFUSAL),
        other => panic!("expected the paused refusal, got {other:?}"),
    }
    assert!(svc.list_sessions().await.unwrap().is_empty());
    // Resumed, the confined open reaches its ordinary Lead checks again.
    svc.with_db(|db| thegn_core::automation_control::set_paused(db, false))
        .await
        .unwrap();
    expect_lead_refusal(
        svc.open_confined(lead_agent_spec("/not/registered"), lead_caller())
            .await,
        "/not/registered",
    );
}

/// A live-looking session whose stub actor records every byte written to
/// it, so a test can prove input did (or did not) reach the PTY.
async fn insert_input_probe(svc: &DaemonService, id: &str) -> Arc<Mutex<Vec<u8>>> {
    let (msg_tx, mut msg_rx) = mpsc::channel(8);
    let written = Arc::new(Mutex::new(Vec::new()));
    let sink = written.clone();
    svc.sessions
        .lock()
        .await
        .insert(id.to_string(), shutdown_test_entry(msg_tx));
    tokio::spawn(async move {
        while let Some(msg) = msg_rx.recv().await {
            if let SessionMsg::Stdin(bytes) = msg {
                sink.lock().expect("probe lock").extend_from_slice(&bytes);
            }
        }
    });
    written
}

/// Let the probe actor drain its mailbox.
async fn settle() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

mod lead_audit_capture {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use tracing::field::{Field, Visit};
    use tracing::span;
    use tracing::{Event, Metadata, Subscriber};

    #[derive(Default, Clone)]
    pub(super) struct Captured(Arc<Mutex<Vec<BTreeMap<String, String>>>>);

    impl Captured {
        pub(super) fn records(&self) -> Vec<BTreeMap<String, String>> {
            self.0.lock().expect("capture lock").clone()
        }
    }

    struct FieldVisitor(BTreeMap<String, String>);
    impl Visit for FieldVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0
                .insert(field.name().to_string(), format!("{value:?}"));
        }
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().to_string(), value.to_string());
        }
    }

    pub(super) struct AuditSubscriber(pub(super) Captured);
    impl Subscriber for AuditSubscriber {
        fn enabled(&self, meta: &Metadata<'_>) -> bool {
            meta.target() == "thegn::control::audit"
        }
        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }
        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
        fn event(&self, event: &Event<'_>) {
            if event.metadata().target() != "thegn::control::audit" {
                return;
            }
            let mut v = FieldVisitor(BTreeMap::new());
            event.record(&mut v);
            self.0.0.lock().expect("capture lock").push(v.0);
        }
        fn enter(&self, _: &span::Id) {}
        fn exit(&self, _: &span::Id) {}
    }
}

fn input_audits(
    captured: &lead_audit_capture::Captured,
) -> Vec<std::collections::BTreeMap<String, String>> {
    captured
        .records()
        .into_iter()
        .filter(|m| m.get("capability").map(String::as_str) == Some("sessions.input"))
        .collect()
}

fn expect_input_refusal(result: ControlResult<()>, needle: &str) {
    match result {
        Err(ControlError::FailedPrecondition(m)) => {
            assert!(
                m.starts_with(thegn_core::lead_confine::REFUSAL_PREFIX) && m.contains(needle),
                "{m}"
            );
        }
        other => panic!("expected a Lead input refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn lead_input_reaches_a_session_the_lead_opened_and_is_audited() {
    let captured = lead_audit_capture::Captured::default();
    let _guard =
        tracing::subscriber::set_default(lead_audit_capture::AuditSubscriber(captured.clone()));
    let (svc, _rx) = service(0);
    let written = insert_input_probe(&svc, "w1").await;
    svc.mark_lead_opened("w1", "lead:g/0").await;
    svc.send_input_confined("w1", b"use option 2\r".to_vec(), lead_caller())
        .await
        .expect("a Lead may answer its own worker");
    settle().await;
    assert_eq!(*written.lock().unwrap(), b"use option 2\r".to_vec());
    let recs = input_audits(&captured);
    assert_eq!(recs.len(), 1, "{recs:?}");
    assert_eq!(recs[0].get("outcome").map(String::as_str), Some("ok"));
    assert_eq!(recs[0].get("label").map(String::as_str), Some("lead:g/0"));
    assert_eq!(recs[0].get("resource").map(String::as_str), Some("w1"));
    assert!(
        recs[0].values().all(|v| !v.contains("option 2")),
        "the audit never carries the input: {recs:?}"
    );
}

#[tokio::test]
async fn lead_input_precheck_authorizes_and_audits_without_writing() {
    let captured = lead_audit_capture::Captured::default();
    let _guard =
        tracing::subscriber::set_default(lead_audit_capture::AuditSubscriber(captured.clone()));
    let (svc, _rx) = service(0);
    let written = insert_input_probe(&svc, "w1").await;
    svc.mark_lead_opened("w1", "lead:g/0").await;
    ControlApi::lead_input_precheck(&svc, "w1", lead_caller())
        .await
        .expect("a Lead may validate its own worker");
    settle().await;
    assert!(written.lock().unwrap().is_empty());
    let recs = input_audits(&captured);
    assert_eq!(recs.len(), 1, "{recs:?}");
    assert_eq!(recs[0].get("outcome").map(String::as_str), Some("ok"));
    assert_eq!(recs[0].get("label").map(String::as_str), Some("lead:g/0"));
    assert_eq!(recs[0].get("resource").map(String::as_str), Some("w1"));
}

#[tokio::test]
async fn lead_input_to_a_session_the_user_opened_is_refused_and_audited() {
    let captured = lead_audit_capture::Captured::default();
    let _guard =
        tracing::subscriber::set_default(lead_audit_capture::AuditSubscriber(captured.clone()));
    let (svc, _rx) = service(0);
    let written = insert_input_probe(&svc, "mine").await;
    expect_input_refusal(
        svc.send_input_confined("mine", b"rm -rf ~\r".to_vec(), lead_caller())
            .await,
        "opened itself",
    );
    settle().await;
    assert!(
        written.lock().unwrap().is_empty(),
        "no byte reached the PTY"
    );
    let recs = input_audits(&captured);
    assert_eq!(recs.len(), 1, "{recs:?}");
    assert_eq!(
        recs[0].get("outcome").map(String::as_str),
        Some("lead_confined")
    );
    assert_eq!(recs[0].get("label").map(String::as_str), Some("lead:g/0"));
    assert_eq!(recs[0].get("resource").map(String::as_str), Some("mine"));
    assert!(recs[0].values().all(|v| !v.contains("rm -rf")), "{recs:?}");
}

#[tokio::test]
async fn lead_input_to_an_unknown_or_tombstoned_session_is_refused() {
    let (svc, _rx) = service(0);
    expect_input_refusal(
        svc.send_input_confined("ghost", b"hi".to_vec(), lead_caller())
            .await,
        "ghost",
    );
    // A Lead worker that exited: its tombstone is readable but never
    // inputtable.
    svc.tombs.lock().await.insert(
        "dead".into(),
        crate::daemon::tombstone::tests::tomb("dead", Some(0)),
        now_ms(),
    );
    expect_input_refusal(
        svc.send_input_confined("dead", b"hi".to_vec(), lead_caller())
            .await,
        "dead",
    );
}

#[tokio::test]
async fn a_reused_session_id_is_not_lead_opened() {
    let (svc, _rx) = service(0);
    insert_input_probe(&svc, "w2").await;
    svc.mark_lead_opened("w2", "lead:g/0").await;
    // The worker ends and a later, user-opened launch lands on the same id.
    svc.sessions.lock().await.remove("w2");
    let written = insert_input_probe(&svc, "w2").await;
    expect_input_refusal(
        svc.send_input_confined("w2", b"hi".to_vec(), lead_caller())
            .await,
        "opened itself",
    );
    settle().await;
    assert!(written.lock().unwrap().is_empty());
}

#[tokio::test]
async fn lead_input_rechecks_the_bytes_in_the_daemon() {
    let (svc, _rx) = service(0);
    let written = insert_input_probe(&svc, "w3").await;
    svc.mark_lead_opened("w3", "lead:g/0").await;
    for bytes in [&b"\x1b[201~"[..], b"\x03", b"\x1b]52;c;eA==\x07", b"a\0"] {
        expect_input_refusal(
            svc.send_input_confined("w3", bytes.to_vec(), lead_caller())
                .await,
            "sessions.input",
        );
    }
    settle().await;
    assert!(written.lock().unwrap().is_empty());
}

#[tokio::test]
async fn plain_send_input_ignores_lead_provenance() {
    let (svc, _rx) = service(0);
    let written = insert_input_probe(&svc, "u1").await;
    svc.send_input("u1", b"\x1b[A\x03".to_vec())
        .await
        .expect("a non-Lead caller is unaffected");
    settle().await;
    assert_eq!(*written.lock().unwrap(), b"\x1b[A\x03".to_vec());
}

#[tokio::test]
async fn user_input_ends_the_leads_input_right() {
    let (svc, _rx) = service(0);
    let written = insert_input_probe(&svc, "w4").await;
    svc.mark_lead_opened("w4", "lead:g/0").await;
    svc.send_input("w4", b"x".to_vec()).await.unwrap();
    expect_input_refusal(
        svc.send_input_confined("w4", b"hi".to_vec(), lead_caller())
            .await,
        "opened itself",
    );
    settle().await;
    assert_eq!(*written.lock().unwrap(), b"x".to_vec());
}

#[tokio::test]
async fn lead_authored_rule_opens_are_confined_on_the_plain_path() {
    let (svc, _rx) = service(0);
    let mut spec = lead_agent_spec("/not/registered");
    spec.automation_origin = Some(thegn_svc::control::AutomationOrigin {
        root_event_id: "e1".into(),
        rule_id: "lead:nightly".into(),
        run_id: "7".into(),
    });
    expect_lead_refusal(svc.open(spec).await, "/not/registered");
    assert!(svc.list_sessions().await.unwrap().is_empty());
}

#[tokio::test]
async fn lead_authored_native_open_without_roster_is_refused_before_spawn() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let worktree = repo.join("feature");
    let svc = service_with_registered(&repo, &worktree).await;
    let worktree = worktree.to_string_lossy().into_owned();
    let mut spec = lead_agent_spec(&worktree);
    spec.automation_origin = Some(thegn_svc::control::AutomationOrigin {
        root_event_id: "event-1".into(),
        rule_id: "lead:nightly".into(),
        run_id: "run-1".into(),
    });

    let error = svc.open(spec).await.expect_err("roster is mandatory");
    assert!(matches!(&error, ControlError::Conflict(_)), "{error:?}");
    // The public conflict response is deliberately generic; the typed
    // conflict plus the empty session list proves refusal happened before
    // spawn without exposing roster/database details.
    assert!(format!("{error:#}").contains("could not complete"));
    assert!(svc.list_sessions().await.unwrap().is_empty());
}

#[test]
fn lead_rule_caller_keys_off_the_lead_rule_prefix_only() {
    let mut spec = lead_agent_spec("/w");
    assert!(lead_rule_caller(&spec).is_none());
    spec.automation_origin = Some(thegn_svc::control::AutomationOrigin {
        root_event_id: "e1".into(),
        rule_id: "nightly".into(),
        run_id: "7".into(),
    });
    assert!(lead_rule_caller(&spec).is_none());
    if let Some(origin) = spec.automation_origin.as_mut() {
        origin.rule_id = "lead:nightly".into();
    }
    let caller = lead_rule_caller(&spec).expect("a Lead rule is confined");
    assert_eq!(caller.label, "lead:nightly");
}

#[test]
fn lead_postcheck_refuses_an_unsandboxed_resolution_naming_the_worktree() {
    let spec = lead_agent_spec("/w/feature");
    match lead_open_postcheck(&spec, Some("host"), &lead_caller()) {
        Err(ControlError::FailedPrecondition(m)) => {
            assert!(m.contains("/w/feature") && m.contains("`host`"), "{m}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(lead_open_postcheck(&spec, None, &lead_caller()).is_err());
    assert!(lead_open_postcheck(&spec, Some("bwrap"), &lead_caller()).is_ok());
}

#[test]
fn lead_open_budget_refuses_over_budget_and_unreadable_usage() {
    use crate::automation_budget::decide;
    use thegn_core::automation_budget::{BudgetRefusal, BudgetUsage, Budgets, SpawnKind};
    let budgets = Budgets {
        max_concurrent_lanes: 2,
        max_spawns_per_day: 3,
    };
    let usage = |active_lanes, spawns_24h| {
        Ok(BudgetUsage {
            active_lanes,
            all_lanes: active_lanes,
            spawns_24h,
        })
    };
    assert_eq!(decide(&budgets, usage(0, 2), SpawnKind::NewLane), Ok(()));
    // A session needs no lane slot, only a spawn.
    assert_eq!(decide(&budgets, usage(2, 0), SpawnKind::Session), Ok(()));
    assert_eq!(
        decide(&budgets, usage(0, 3), SpawnKind::NewLane),
        Err(BudgetRefusal::SpawnsPerDay { limit: 3, used: 3 })
    );
    assert!(matches!(
        decide(&budgets, Err(anyhow::anyhow!("locked")), SpawnKind::NewLane),
        Err(BudgetRefusal::Unreadable { .. })
    ));
}

#[test]
fn a_leads_review_and_fix_opens_draw_no_daily_spawn() {
    use thegn_core::automation_budget::{BudgetRefusal, Budgets};
    use thegn_core::issue::{AgentDispatchStatus, NewDispatch};
    use thegn_core::store::AutomationStore;
    let db = Db::open_memory().unwrap();
    let now_ms = thegn_core::util::now_ms();
    let budgets = Budgets {
        max_concurrent_lanes: 1,
        max_spawns_per_day: 1,
    };
    let put = |issue: &str, worktree: &str| {
        db.put_agent_dispatch(NewDispatch::new(issue, worktree, "coder"))
            .unwrap()
    };
    // One Lead open: recorded, admitted, spawned, bound, finished.
    let run_stage = |session: &str| {
        let row = put("linear:THE-1", "/wt/1");
        let run = admit_lead_open(&db, &budgets, Some(row), session, now_ms)
            .unwrap()
            .unwrap_or_else(|refusal| panic!("{session}: {refusal}"));
        db.finish_automation_run(run, "succeeded", None, None, now_ms / 1000)
            .unwrap();
        assert!(db.bind_dispatch_session(row, session).unwrap());
        row
    };
    for session in ["coder", "review", "fix"] {
        let row = run_stage(session);
        assert_eq!(db.automation_budget_usage(now_ms).unwrap().spawns_24h, 1);
        db.update_dispatch_status(row, AgentDispatchStatus::Done)
            .unwrap();
    }
    // The lane is finished, so only the daily limit refuses a second one.
    let other = put("linear:THE-2", "/wt/2");
    assert_eq!(
        admit_lead_open(&db, &budgets, Some(other), "other", now_ms).unwrap(),
        Err(BudgetRefusal::SpawnsPerDay { limit: 1, used: 1 })
    );
}

#[test]
fn a_leads_new_lane_shares_the_cap_with_manual_launches() {
    use thegn_core::automation_budget::{BudgetRefusal, Budgets};
    use thegn_core::issue::{AgentDispatchStatus, NewDispatch};
    let db = Db::open_memory().unwrap();
    let now_ms = thegn_core::util::now_ms();
    let manual = db
        .put_agent_dispatch(NewDispatch::new("linear:THE-1", "/wt/1", "coder"))
        .unwrap();
    db.update_dispatch_status(manual, AgentDispatchStatus::Running)
        .unwrap();
    let budgets = Budgets {
        max_concurrent_lanes: 1,
        max_spawns_per_day: 9,
    };
    let refusal = admit_lead_open(&db, &budgets, None, "s", now_ms)
        .unwrap()
        .unwrap_err();
    assert_eq!(
        refusal,
        BudgetRefusal::ConcurrentLanes {
            limit: 1,
            active: 1
        }
    );
    assert!(refusal.to_string().contains("max_concurrent_lanes"));
}

#[test]
fn lead_manual_open_is_budgeted_after_the_postcheck_and_before_the_launch() {
    let source = include_str!("../service.rs");
    // Split at the test module: test-only impls sit above it.
    let production = source
        .split_once("\n#[cfg(test)]\n#[path = \"service_tests/tests.rs\"]\npub(crate) mod tests;")
        .unwrap()
        .0;
    let start = production.find("    fn open_with(").unwrap();
    let body = &production[start..];
    let body = &body[..body.find("\n    }\n").unwrap()];
    let postcheck = body.find("lead_open_postcheck(&spec").unwrap();
    let budget = body.find("admit_lead_open(").unwrap();
    let admission = production.split_once("fn admit_lead_open(").unwrap().1;
    let admission = admission.split_once("\n}").unwrap().0;
    let check = admission.find("automation_budget::admit_at(").unwrap();
    let row = admission
        .find("start_automation_run(&lead_manual_run(")
        .unwrap();
    assert!(check < row);
    let launch = body.find("spawn_session(").unwrap();
    assert!(postcheck < budget && budget < launch);
    // Only a Lead's own transport call is counted here; a Lead rule's
    // open was budgeted by the automation runtime.
    assert!(body.contains("(Some(caller), true) =>"));
}

#[test]
fn lead_manual_open_row_is_counted_by_spawns_24h() {
    use thegn_core::store::AutomationStore;
    let db = thegn_core::db::Db::open_memory().unwrap();
    let now_ms = thegn_core::util::now_ms();
    let run = lead_manual_run("s-1", now_ms, false);
    assert_eq!(run.rule_id, "lead:manual");
    assert_eq!(run.trigger_kind, "lead");
    assert_eq!(run.action_cap, "sessions.open");
    assert_eq!(run.autonomy.as_deref(), Some("review"));
    let id = db.start_automation_run(&run).unwrap();
    db.finish_automation_run(id, "succeeded", None, None, now_ms / 1000)
        .unwrap();
    assert_eq!(db.automation_budget_usage(now_ms).unwrap().spawns_24h, 1);
}

/// A human paste into a Lead-opened worker takes the session over, the same
/// as typing does: the Lead's right to type into it is revoked.
#[tokio::test]
async fn a_paste_takes_a_lead_opened_session_over() {
    let (svc, _rx) = service(0);
    let (msg_tx, mut msg_rx) = mpsc::channel(4);
    svc.sessions.lock().await.insert(
        "s1".into(),
        SessionEntry {
            msg_tx,
            exit_result: Arc::new(std::sync::Mutex::new(None)),
            meta: SessionMeta {
                id: "s1".into(),
                worktree: None,
                program: "claude".into(),
                agent_launch: false,
                cwd: None,
                created_at_ms: 0,
                pid: None,
                forked_from: None,
                parent_session: None,
            },
            live: Arc::new(Mutex::new(LiveMeta {
                rows: 24,
                cols: 80,
                attached: 0,
                ..Default::default()
            })),
            recipe: None,
            process: None,
            lead_opener: Some("lead:g/0".into()),
            draft: Default::default(),
        },
    );
    svc.paste("s1", "echo hi".into())
        .await
        .expect("paste is delivered");
    assert!(
        matches!(msg_rx.recv().await, Some(SessionMsg::Paste { .. })),
        "the paste reaches the session"
    );
    assert_eq!(
        svc.sessions.lock().await.get("s1").unwrap().lead_opener,
        None,
        "the Lead no longer owns the session's input"
    );
}
