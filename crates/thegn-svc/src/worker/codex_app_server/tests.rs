use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use thegn_core::worker::{BillingClass, WorkerCaps, WorkerSpec, WorkerState};

use super::super::conformance::{self, Subject};
use super::super::ledger::WorkerLedger;
use super::super::{
    EventKind, ProviderError, ProviderRef, SpawnRequest, WorkerOpError, WorkerProvider,
    WorkerRuntime,
};
use super::fake::{AppServerSubject, FakeAppServer, FakeTransport, serve_lines};
use super::launch::{self, LaunchConfigError, PlanProviderConfig};
use super::protocol::{self, PLAN_LIMIT_BACKOFF, PLAN_LIMIT_CODE};
use super::transport::{JsonLineTransport, RpcError, Transport};
use super::{CodexAppServerProvider, PROVIDER, THREAD_TAG_PREFIX, ThreadSettings};

fn spec(prompt: &str) -> WorkerSpec {
    WorkerSpec {
        env: "build-host-1".into(),
        prompt: prompt.into(),
        model: Some("gpt-test".into()),
        effort: Some("high".into()),
        budget_usd: None,
        bundle_ref: None,
        output_branch: None,
        billing: BillingClass::Included,
    }
}

fn request(id: &str) -> SpawnRequest {
    SpawnRequest {
        worker_id: id.into(),
        spec: spec("fix the flaky test"),
        worktree: "wt/one".into(),
        base_sha: "0123abc".into(),
    }
}

fn provider(server: &FakeAppServer) -> CodexAppServerProvider {
    CodexAppServerProvider::new(
        Arc::new(FakeTransport::new(server.clone())),
        ThreadSettings::default(),
    )
}

fn outputs(events: &[super::super::ProviderEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Output(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn app_server_provider_passes_the_conformance_suite() {
    conformance::run_all(&|| Arc::new(AppServerSubject::new()) as Arc<dyn Subject>).await;
}

#[test]
fn caps_are_interactive_and_billing_is_included() {
    let p = provider(&FakeAppServer::default());
    let caps = p.caps();
    for cap in [
        WorkerCaps::SPAWN,
        WorkerCaps::STATUS,
        WorkerCaps::CANCEL,
        WorkerCaps::RESULTS,
        WorkerCaps::SEND_MESSAGE,
        WorkerCaps::EVENTS,
        WorkerCaps::INTERRUPT,
        WorkerCaps::APPROVE,
        WorkerCaps::INVENTORY,
        WorkerCaps::ARCHIVE,
    ] {
        assert!(caps.contains(cap), "{cap:?}");
    }
    for cap in [
        WorkerCaps::BUNDLE_INPUT,
        WorkerCaps::BRANCH_OUTPUT,
        WorkerCaps::EGRESS_CONTROL,
    ] {
        assert!(!caps.contains(cap), "{cap:?} belongs to the box substrate");
    }
    assert_eq!(p.billing_class(), BillingClass::Included);
    assert_eq!(p.provider(), PROVIDER);
}

#[tokio::test]
async fn preflight_refuses_a_metered_spec_and_an_empty_prompt() {
    let p = provider(&FakeAppServer::default());
    let mut metered = spec("go");
    metered.billing = BillingClass::Metered;
    assert!(matches!(
        p.preflight(&metered).await,
        Err(ProviderError::Refused(_))
    ));
    assert!(matches!(
        p.preflight(&spec("  ")).await,
        Err(ProviderError::Refused(_))
    ));
    p.preflight(&spec("go")).await.unwrap();
}

#[tokio::test]
async fn spawn_starts_a_tagged_thread_on_the_plan_provider_and_a_first_turn() {
    let server = FakeAppServer::default();
    let p = provider(&server);
    p.connect().await.unwrap();
    let worker = p.spawn(&request("wk-1")).await.unwrap();
    {
        let s = server.lock();
        assert!(s.initialized, "initialize + initialized handshake ran");
        assert_eq!(
            s.calls,
            [
                "initialize",
                "initialized",
                "thread/start",
                "thread/name/set",
                "turn/start"
            ]
        );
        let thread = &s.threads[&worker.0];
        assert_eq!(
            thread.name.as_deref(),
            Some(&*format!("{THREAD_TAG_PREFIX}wk-1"))
        );
        assert_eq!(thread.turns.len(), 1);
    }
    let status = p.status(&worker).await.unwrap();
    assert_eq!(status.state, WorkerState::Running);
    let events = p.events(&worker, None).await.unwrap();
    assert_eq!(outputs(&events), ["> fix the flaky test"]);
}

#[tokio::test]
async fn send_steers_the_active_turn_and_starts_a_new_turn_after_interrupt() {
    let server = FakeAppServer::default();
    let p = provider(&server);
    let worker = p.spawn(&request("wk-1")).await.unwrap();

    p.send(&worker, "also check windows").await.unwrap();
    assert_eq!(
        server.lock().threads[&worker.0].steers,
        ["also check windows"],
        "a message during a turn is turn/steer with expectedTurnId"
    );
    assert_eq!(server.lock().threads[&worker.0].turns.len(), 1);

    p.interrupt(&worker).await.unwrap();
    assert_eq!(
        server.lock().threads[&worker.0].turns[0].status,
        "interrupted"
    );
    assert_eq!(
        p.status(&worker).await.unwrap().state,
        WorkerState::Running,
        "an interrupted turn leaves the worker waiting for input"
    );
    // Nothing to interrupt: a no-op, not an error.
    p.interrupt(&worker).await.unwrap();

    p.send(&worker, "try another approach").await.unwrap();
    {
        let s = server.lock();
        let thread = &s.threads[&worker.0];
        assert_eq!(
            thread.turns.len(),
            2,
            "after an interrupt, send starts a turn"
        );
        assert_eq!(thread.steers.len(), 1);
    }
    let text = outputs(&p.events(&worker, None).await.unwrap());
    assert!(text.contains(&"turn interrupted".to_string()), "{text:?}");
    assert!(
        text.contains(&"> try another approach".to_string()),
        "{text:?}"
    );

    server.lock().end_turn(&worker.0, "completed", None);
    assert_eq!(
        p.status(&worker).await.unwrap().state,
        WorkerState::Completed
    );
    assert!(matches!(
        p.send(&worker, "more?").await,
        Err(ProviderError::Refused(_))
    ));
    let result = p.collect(&worker).await.unwrap();
    assert_eq!(result.artifacts[0].media_type, "application/json");
    assert!(
        result.artifacts[0]
            .uri
            .starts_with("data:application/json,")
    );
    assert!(result.artifacts[0].uri.contains("done"));
    assert!(result.bundle.is_none());
}

#[tokio::test]
async fn rejected_steer_does_not_start_a_turn_after_the_worker_finishes() {
    let server = FakeAppServer::default();
    let p = Arc::new(provider(&server));
    let worker = p.spawn(&request("wk-1")).await.unwrap();
    let (release, started) = server.defer_next_steer();
    let sending = {
        let p = p.clone();
        let worker = worker.clone();
        tokio::spawn(async move { p.send(&worker, "during turn").await })
    };
    started.await.unwrap();
    server.lock().end_turn(&worker.0, "completed", None);
    p.pump().await;
    release.send(()).unwrap();
    assert!(matches!(
        sending.await.unwrap(),
        Err(ProviderError::Refused(_))
    ));
    assert_eq!(server.lock().threads[&worker.0].turns.len(), 1);
}

#[tokio::test]
async fn approvals_round_trip_accept_and_decline() {
    let server = FakeAppServer::default();
    let p = provider(&server);
    let worker = p.spawn(&request("wk-1")).await.unwrap();
    server.lock().request_approval(&worker.0, json!(7));
    server.lock().request_approval(&worker.0, json!("s-2"));
    let events = p.events(&worker, None).await.unwrap();
    let requested: Vec<(String, String)> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ApprovalRequested {
                request_id,
                command,
            } => Some((request_id.clone(), command.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(requested.len(), 2);
    assert!(requested[0].0.ends_with(":7"));
    assert!(requested[1].0.ends_with(":s-2"));
    assert_eq!(requested[0].1, "run `cargo test` (needs network)");
    assert_eq!(requested[1].1, "run `cargo test` (needs network)");

    let numeric_request = requested[0].0.clone();
    let string_request = requested[1].0.clone();
    p.approve(&worker, &numeric_request, true).await.unwrap();
    p.approve(&worker, &string_request, false).await.unwrap();
    {
        let s = server.lock();
        let reply = |id: &str| s.server_requests[id].1.clone().expect("answered");
        assert_eq!(
            reply("7")["id"],
            json!(7),
            "the numeric id is echoed exactly"
        );
        assert_eq!(reply("7")["result"]["decision"], "accept");
        assert_eq!(reply("s-2")["id"], json!("s-2"));
        assert_eq!(reply("s-2")["result"]["decision"], "decline");
    }
    // Resolved once in the log even though both the reply and the server's
    // `serverRequest/resolved` notification report it.
    let events = p.events(&worker, None).await.unwrap();
    let resolved = events
        .iter()
        .filter(|e| matches!(e.kind, EventKind::ApprovalResolved { .. }))
        .count();
    assert_eq!(resolved, 2);
    assert!(matches!(
        p.approve(&worker, &numeric_request, true).await,
        Err(ProviderError::NotFound)
    ));
    let other = p.spawn(&request("wk-2")).await.unwrap();
    server.lock().request_approval(&worker.0, json!(9));
    let other_request = p
        .events(&worker, None)
        .await
        .unwrap()
        .into_iter()
        .find_map(|event| match event.kind {
            EventKind::ApprovalRequested { request_id, .. } if request_id.ends_with(":9") => {
                Some(request_id)
            }
            _ => None,
        })
        .unwrap();
    assert!(
        matches!(
            p.approve(&other, &other_request, true).await,
            Err(ProviderError::NotFound)
        ),
        "an approval is answered only through its own worker"
    );
}

#[tokio::test]
async fn unhandled_server_requests_are_refused_so_the_turn_is_not_stuck() {
    let server = FakeAppServer::default();
    let p = provider(&server);
    let worker = p.spawn(&request("wk-1")).await.unwrap();
    server
        .lock()
        .request(&worker.0, json!(11), "item/tool/requestUserInput");
    server
        .lock()
        .request(&worker.0, json!(12), "account/chatgptAuthTokens/refresh");
    p.status(&worker).await.unwrap();
    let s = server.lock();
    for id in ["11", "12"] {
        let reply = s.server_requests[id].1.clone().expect("answered");
        assert_eq!(reply["error"]["code"], json!(-32601), "{id}: {reply}");
    }
}

#[tokio::test]
async fn cancel_declines_open_approvals_interrupts_and_is_idempotent() {
    let server = FakeAppServer::default();
    let p = provider(&server);
    let worker = p.spawn(&request("wk-1")).await.unwrap();
    server.lock().request_approval(&worker.0, json!(3));
    p.cancel(&worker).await.unwrap();
    p.cancel(&worker).await.unwrap();
    {
        let s = server.lock();
        assert_eq!(
            s.server_requests["3"].1.as_ref().unwrap()["result"]["decision"],
            "decline"
        );
        assert_eq!(s.threads[&worker.0].turns[0].status, "interrupted");
    }
    assert_eq!(
        p.status(&worker).await.unwrap().state,
        WorkerState::Cancelled
    );
    assert!(matches!(
        p.cancel(&ProviderRef("thr-gone".into())).await,
        Err(ProviderError::NotFound)
    ));
}

#[tokio::test]
async fn plan_limit_429_is_rate_limited_with_the_servers_retry_time() {
    let server = FakeAppServer::default();
    let p = provider(&server);
    let worker = p.spawn(&request("wk-1")).await.unwrap();
    p.interrupt(&worker).await.unwrap();
    server.lock().plan_limit_next_turn = true;
    assert_eq!(
        p.send(&worker, "next").await,
        Err(ProviderError::RateLimited {
            retry_after: Duration::from_secs(600)
        })
    );
}

#[tokio::test]
async fn a_turn_failed_on_the_plan_limit_fails_the_worker_with_a_note() {
    let server = FakeAppServer::default();
    let p = provider(&server);
    let worker = p.spawn(&request("wk-1")).await.unwrap();
    server.lock().end_turn(
        &worker.0,
        "failed",
        Some(json!({ "message": "limit", "codexErrorInfo": "usageLimitExceeded" })),
    );
    assert_eq!(p.status(&worker).await.unwrap().state, WorkerState::Failed);
    let text = outputs(&p.events(&worker, None).await.unwrap());
    assert!(text.iter().any(|t| t.contains(PLAN_LIMIT_CODE)), "{text:?}");
}

#[test]
fn errors_map_to_the_provider_taxonomy() {
    assert!(matches!(
        protocol::classify(RpcError::Transport("reset".into())),
        ProviderError::Transient(_)
    ));
    let remote = |code, message: &str, data: Option<Value>| RpcError::Remote {
        code,
        message: message.into(),
        data,
    };
    assert_eq!(
        protocol::classify(remote(429, "slow down", None)),
        ProviderError::RateLimited {
            retry_after: PLAN_LIMIT_BACKOFF
        }
    );
    assert_eq!(
        protocol::classify(remote(
            -32000,
            "refused",
            Some(json!({ "code": PLAN_LIMIT_CODE }))
        )),
        ProviderError::RateLimited {
            retry_after: PLAN_LIMIT_BACKOFF
        }
    );
    assert_eq!(
        protocol::classify(remote(-32600, "thread not found: thr-1", None)),
        ProviderError::NotFound
    );
    assert!(matches!(
        protocol::classify(remote(401, "Unauthorized", None)),
        ProviderError::Refused(_)
    ));
}

#[tokio::test]
async fn a_restarted_thegn_resumes_the_thread_and_rebuilds_the_same_event_ids() {
    let server = FakeAppServer::default();
    let first = provider(&server);
    let worker = first.spawn(&request("wk-1")).await.unwrap();
    first.send(&worker, "steer").await.unwrap();
    let before = first.events(&worker, None).await.unwrap();

    let second = provider(&server);
    assert_eq!(
        second.status(&worker).await.unwrap().state,
        WorkerState::Running
    );
    let after = second.events(&worker, None).await.unwrap();
    let ids = |events: &[super::super::ProviderEvent]| -> Vec<String> {
        events
            .iter()
            .filter(|e| e.id.starts_with("item:"))
            .map(|e| e.id.clone())
            .collect()
    };
    assert_eq!(
        ids(&after),
        ids(&before),
        "replay produces the same item ids"
    );
    assert!(server.lock().calls.contains(&"thread/resume".to_string()));
    assert!(
        server
            .lock()
            .calls
            .contains(&"thread/items/list".to_string())
    );
    // The resumed active turn is still steerable.
    second.send(&worker, "again").await.unwrap();
    assert_eq!(server.lock().threads[&worker.0].steers, ["steer", "again"]);
}

#[tokio::test]
async fn token_renewal_reconnects_and_resumes_live_threads() {
    let server = FakeAppServer::default();
    let p = provider(&server);
    p.connect().await.unwrap();
    let live = p.spawn(&request("wk-1")).await.unwrap();
    let done = p.spawn(&request("wk-2")).await.unwrap();
    server.lock().end_turn(&done.0, "completed", None);
    server.lock().request_approval(&live.0, json!(5));
    p.status(&live).await.unwrap();
    p.status(&done).await.unwrap();
    let old_approval = p
        .events(&live, None)
        .await
        .unwrap()
        .into_iter()
        .find_map(|event| match event.kind {
            EventKind::ApprovalRequested { request_id, .. } => Some(request_id),
            _ => None,
        })
        .unwrap();

    // The old process dies with its pending request; a new one starts with
    // the renewed token.
    server.crash();
    server.lock().calls.clear();
    p.reconnect(Arc::new(FakeTransport::new(server.clone())))
        .await
        .unwrap();
    let calls = server.lock().calls.clone();
    assert_eq!(calls[..2], ["initialize", "initialized"]);
    assert_eq!(
        calls.iter().filter(|c| *c == "thread/resume").count(),
        1,
        "only the live thread is resumed: {calls:?}"
    );
    let events = p.events(&live, None).await.unwrap();
    assert!(
        events.iter().any(|e| matches!(
            &e.kind,
        EventKind::ApprovalResolved { request_id } if request_id == &old_approval
        )),
        "the dead process's approval is closed in the log"
    );
    p.send(&live, "continue").await.unwrap();
    assert_eq!(server.lock().threads[&live.0].steers, ["continue"]);
    assert!(matches!(
        p.approve(&live, &old_approval, true).await,
        Err(ProviderError::NotFound)
    ));
    server.lock().request_approval(&live.0, json!(5));
    let renewed_events = p.events(&live, None).await.unwrap();
    let new_approval = renewed_events
        .iter()
        .find_map(|event| match &event.kind {
            EventKind::ApprovalRequested { request_id, .. } if request_id.ends_with(":5") => {
                Some(request_id.clone())
            }
            _ => None,
        })
        .unwrap();
    assert_ne!(new_approval, old_approval);
    p.approve(&live, &new_approval, true).await.unwrap();
}

#[tokio::test]
async fn lost_spawn_acknowledgments_do_not_adopt_empty_tagged_threads() {
    let server = FakeAppServer::default();
    let p = provider(&server);
    server.lose_next_thread_start_ack();
    assert!(matches!(
        p.spawn(&request("wk-start-lost")).await,
        Err(ProviderError::Transient(_))
    ));
    assert!(p.inventory().await.unwrap().entries.is_empty());
    assert!(
        server
            .lock()
            .threads
            .values()
            .all(|thread| thread.name.is_none())
    );

    server.lose_next_name_set_ack();
    let worker = p.spawn(&request("wk-name-lost")).await.unwrap();
    let s = server.lock();
    let thread = &s.threads[&worker.0];
    assert_eq!(thread.name.as_deref(), Some("thegn-worker:wk-name-lost"));
    assert_eq!(
        thread.turns.len(),
        1,
        "verified tagging is followed by the first turn"
    );
}

#[tokio::test]
async fn live_agent_message_deltas_are_visible_before_turn_completion() {
    let server = FakeAppServer::default();
    let p = provider(&server);
    let worker = p.spawn(&request("wk-1")).await.unwrap();
    server
        .lock()
        .agent_delta(&worker.0, "msg-1", "partial reply");
    let events = p.events(&worker, None).await.unwrap();
    assert!(outputs(&events).iter().any(|text| text == "partial reply"));
    assert_eq!(
        server.lock().threads[&worker.0].turns[0].status,
        "inProgress"
    );
}

#[tokio::test]
async fn collect_after_reconnect_returns_readable_transcript_and_truncation_status() {
    let server = FakeAppServer::default();
    let p = provider(&server);
    let worker = p.spawn(&request("wk-1")).await.unwrap();
    server.lock().end_turn(&worker.0, "completed", None);
    p.reconnect(Arc::new(FakeTransport::new(server.clone())))
        .await
        .unwrap();
    let artifact = p.collect(&worker).await.unwrap().artifacts.remove(0);
    assert_eq!(artifact.media_type, "application/json");
    assert!(artifact.uri.starts_with("data:application/json,"));
    assert!(artifact.uri.contains("done"));
    assert!(artifact.uri.contains("truncated%22%3Afalse"));

    let another = p.spawn(&request("wk-2")).await.unwrap();
    server.lock().end_turn(&another.0, "completed", None);
    server.repeat_item_cursor();
    let truncated = p.collect(&another).await.unwrap().artifacts.remove(0);
    assert!(truncated.uri.contains("truncated%22%3Atrue"));
}

#[tokio::test]
async fn missing_rollout_is_not_found_for_cancel_and_polling() {
    let server = FakeAppServer::default();
    let ledger = WorkerLedger::in_memory().unwrap();
    let first = Arc::new(provider(&server));
    let runtime = WorkerRuntime::new(ledger.clone(), first.clone());
    let id = runtime
        .spawn("build-host-1", spec("go"), "wt/one", "0123abc", "THE-2899")
        .await
        .unwrap();
    let reference = ProviderRef(
        ledger
            .get(&id)
            .await
            .unwrap()
            .unwrap()
            .provider_ref
            .unwrap(),
    );
    server.lock().threads.remove(&reference.0);

    let fresh = Arc::new(provider(&server));
    assert!(matches!(
        fresh.cancel(&reference).await,
        Err(ProviderError::NotFound)
    ));
    let recovering = WorkerRuntime::new(ledger.clone(), fresh);
    recovering.poll_once(&id).await.unwrap();
    assert_eq!(
        ledger.get(&id).await.unwrap().unwrap().state,
        WorkerState::Failed
    );
}

#[tokio::test]
async fn renewal_keeps_the_new_connection_when_one_thread_cannot_resume() {
    let server = FakeAppServer::default();
    let p = provider(&server);
    let lost = p.spawn(&request("wk-1")).await.unwrap();
    let live = p.spawn(&request("wk-2")).await.unwrap();
    server.fail_resume(&lost.0);

    let result = p
        .reconnect(Arc::new(FakeTransport::new(server.clone())))
        .await;
    assert!(matches!(result, Err(ProviderError::NotFound)));
    assert_eq!(
        server
            .lock()
            .calls
            .iter()
            .filter(|call| *call == "thread/resume")
            .count(),
        2,
        "a failed resume does not prevent later threads from resuming"
    );
    assert!(matches!(
        p.status(&lost).await,
        Err(ProviderError::NotFound)
    ));
    assert_eq!(p.status(&live).await.unwrap().state, WorkerState::Running);
}

#[tokio::test]
async fn failed_reconnect_handshake_keeps_the_previous_connection() {
    let old_server = FakeAppServer::default();
    let p = provider(&old_server);
    let worker = p.spawn(&request("wk-1")).await.unwrap();
    let rejected = FakeAppServer::default();
    rejected.fail_next_initialize();

    assert!(matches!(
        p.reconnect(Arc::new(FakeTransport::new(rejected))).await,
        Err(ProviderError::Refused(_))
    ));
    p.send(&worker, "still connected").await.unwrap();
    assert_eq!(
        old_server.lock().threads[&worker.0].steers,
        ["still connected"]
    );
}

#[tokio::test]
async fn approval_identity_is_scoped_to_the_connection_generation() {
    let server = FakeAppServer::default();
    let p = provider(&server);
    let worker = p.spawn(&request("wk-1")).await.unwrap();
    server.lock().request_approval(&worker.0, json!(0));
    let original = p
        .events(&worker, None)
        .await
        .unwrap()
        .into_iter()
        .find_map(|event| match event.kind {
            EventKind::ApprovalRequested { request_id, .. } => Some(request_id),
            _ => None,
        })
        .unwrap();
    p.reconnect(Arc::new(FakeTransport::new(server.clone())))
        .await
        .unwrap();
    server.lock().request_approval(&worker.0, json!(0));
    let renewed = p
        .events(&worker, None)
        .await
        .unwrap()
        .into_iter()
        .find_map(|event| match event.kind {
            EventKind::ApprovalRequested { request_id, .. } if request_id != original => {
                Some(request_id)
            }
            _ => None,
        })
        .unwrap();
    assert!(matches!(
        p.approve(&worker, &original, true).await,
        Err(ProviderError::NotFound)
    ));
    p.approve(&worker, &renewed, true).await.unwrap();
}

#[tokio::test]
async fn runtime_drives_a_worker_end_to_end() {
    let subject = AppServerSubject::new();
    let rt = WorkerRuntime::new(WorkerLedger::in_memory().unwrap(), subject.handle());
    let id = rt
        .spawn("build-host-1", spec("go"), "wt/one", "0123abc", "THE-2899")
        .await
        .unwrap();
    let reference = ProviderRef(
        rt.ledger()
            .get(&id)
            .await
            .unwrap()
            .unwrap()
            .provider_ref
            .unwrap(),
    );
    rt.poll_once(&id).await.unwrap();
    assert_eq!(
        rt.ledger().get(&id).await.unwrap().unwrap().state,
        WorkerState::Running
    );
    rt.send(&id, "steer").await.unwrap();
    subject.script_approval(&reference, "r-1");
    rt.poll_once(&id).await.unwrap();
    let open = rt.ledger().open_approvals(&id).await.unwrap();
    assert_eq!(open.len(), 1);
    assert!(open[0].0.ends_with(":r-1"));
    rt.approve(&id, &open[0].0, true).await.unwrap();
    subject.finish(&reference);
    rt.poll_once(&id).await.unwrap();
    let row = rt.ledger().get(&id).await.unwrap().unwrap();
    assert_eq!(row.state, WorkerState::Completed);
    assert!(rt.ledger().open_approvals(&id).await.unwrap().is_empty());
    assert!(matches!(
        rt.archive(&id).await,
        Err(WorkerOpError::CollectFirst(_))
    ));
    rt.collect(&id).await.unwrap();
    rt.archive(&id).await.unwrap();
    assert!(subject.server.lock().threads[&reference.0].archived);
}

#[tokio::test]
async fn json_line_transport_speaks_to_an_app_server_over_bytes() {
    let server = FakeAppServer::default();
    let (client, remote) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client);
    let (remote_read, remote_write) = tokio::io::split(remote);
    let serving = tokio::spawn(serve_lines(server.clone(), remote_read, remote_write));
    let transport = Arc::new(JsonLineTransport::new(
        client_read,
        client_write,
        Duration::from_secs(5),
    ));
    let p = CodexAppServerProvider::new(transport.clone(), ThreadSettings::default());
    p.connect().await.unwrap();
    let worker = p.spawn(&request("wk-1")).await.unwrap();
    server.lock().request_approval(&worker.0, json!(21));
    // The fake only writes in answer to a client line: any call flushes it,
    // and the reader has queued every line before that call's response.
    p.inventory().await.unwrap();
    let events = p.events(&worker, None).await.unwrap();
    let approval_id = events
        .iter()
        .find_map(|event| match &event.kind {
            EventKind::ApprovalRequested { request_id, .. } if request_id.ends_with(":21") => {
                Some(request_id.clone())
            }
            _ => None,
        })
        .unwrap();
    p.approve(&worker, &approval_id, true).await.unwrap();
    // Lines are handled in order, so the reply landed before this call.
    p.inventory().await.unwrap();
    assert_eq!(
        server.lock().server_requests["21"].1.as_ref().unwrap()["result"]["decision"],
        "accept"
    );
    assert!(matches!(
        p.call("thread/archive", json!({ "threadId": "thr-none" }))
            .await,
        Err(ProviderError::NotFound)
    ));

    serving.abort();
    assert!(serving.await.is_err_and(|e| e.is_cancelled()));
    let closed = transport.call("thread/list", json!({})).await;
    assert!(matches!(closed, Err(RpcError::Transport(_))), "{closed:?}");
    assert!(matches!(
        p.status(&worker).await,
        Err(ProviderError::Transient(_))
    ));
}

#[tokio::test]
async fn json_line_write_deadline_and_cancellation_retire_partial_frames() {
    let (client, _peer) = tokio::io::duplex(1);
    let (read, write) = tokio::io::split(client);
    let transport = Arc::new(JsonLineTransport::new(
        read,
        write,
        Duration::from_millis(20),
    ));
    let error = transport
        .call("test/large", json!({ "payload": "x".repeat(64 * 1024) }))
        .await
        .unwrap_err();
    assert!(matches!(error, RpcError::Transport(_)));
    assert!(
        !transport.is_healthy(),
        "a timed out partial frame retires the connection"
    );

    let (client, mut peer) = tokio::io::duplex(1);
    let (read, write) = tokio::io::split(client);
    let transport = Arc::new(JsonLineTransport::new(read, write, Duration::from_secs(5)));
    let (written, first_byte) = tokio::sync::oneshot::channel();
    let reader = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut byte = [0];
        peer.read_exact(&mut byte).await.unwrap();
        written.send(()).unwrap();
    });
    let call = {
        let transport = transport.clone();
        tokio::spawn(async move {
            transport
                .call("test/large", json!({ "payload": "x".repeat(64 * 1024) }))
                .await
        })
    };
    first_byte.await.unwrap();
    call.abort();
    assert!(call.await.is_err_and(|error| error.is_cancelled()));
    reader.abort();
    assert!(
        !transport.is_healthy(),
        "cancellation during a partial frame retires the connection"
    );
}

#[test]
fn server_lines_decode_responses_notifications_and_requests() {
    use super::transport::{Incoming, ServerLine, parse_server_line};
    assert_eq!(
        parse_server_line(r#"{"id":3,"result":{"ok":true}}"#),
        Some(ServerLine::Response {
            id: json!(3),
            outcome: Ok(json!({ "ok": true }))
        })
    );
    assert_eq!(
        parse_server_line(r#"{"id":4,"error":{"code":-32600,"message":"bad"}}"#),
        Some(ServerLine::Response {
            id: json!(4),
            outcome: Err(RpcError::Remote {
                code: -32600,
                message: "bad".into(),
                data: None
            })
        })
    );
    assert_eq!(
        parse_server_line(r#"{"method":"turn/started","params":{"threadId":"t"}}"#),
        Some(ServerLine::Incoming(Incoming::Notification {
            method: "turn/started".into(),
            params: json!({ "threadId": "t" })
        }))
    );
    assert!(matches!(
        parse_server_line(r#"{"id":"x","method":"item/fileChange/requestApproval","params":{}}"#),
        Some(ServerLine::Incoming(Incoming::Request { .. }))
    ));
    assert_eq!(parse_server_line("not json"), None);
}

#[test]
fn box_config_names_the_plan_provider_and_reads_the_token_from_env() {
    let config = PlanProviderConfig {
        base_url: launch::PLAN_BASE_URL.into(),
        name: "ChatGPT plan".into(),
    };
    let toml = launch::box_config_toml(&config).unwrap();
    assert_eq!(
        toml,
        "model_provider = \"openai_chatgpt_plan\"\n\
         \n\
         [model_providers.openai_chatgpt_plan]\n\
         name = \"ChatGPT plan\"\n\
         base_url = \"https://api.openai.com/v1\"\n\
         env_key = \"ACCESS_TOKEN\"\n\
         wire_api = \"responses\"\n\
         requires_openai_auth = false\n\
         supports_websockets = false\n"
    );
    let http = PlanProviderConfig {
        base_url: "http://plan.example.test".into(),
        ..config.clone()
    };
    assert_eq!(
        launch::box_config_toml(&http),
        Err(LaunchConfigError::UnsupportedBaseUrl)
    );
    let alternate = PlanProviderConfig {
        base_url: "https://plan.example.test/v1".into(),
        ..config.clone()
    };
    assert_eq!(
        launch::box_config_toml(&alternate),
        Err(LaunchConfigError::UnsupportedBaseUrl)
    );
    let injected = PlanProviderConfig {
        name: "x\"\nenv_key = \"OTHER".into(),
        ..config
    };
    assert_eq!(
        launch::box_config_toml(&injected),
        Err(LaunchConfigError::UnsafeValue("name"))
    );
    assert_eq!(launch::app_server_argv(), ["codex", "app-server"]);
    assert!(
        !launch::app_server_argv()
            .iter()
            .any(|a| a.contains(launch::ACCESS_TOKEN_ENV)),
        "the token never rides on argv"
    );
}
