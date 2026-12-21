use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{Value, json};

use super::*;
use crate::claude_managed::events::{EventKind, StopReason};
use crate::claude_managed::fake::{Failure, FakeApi, StreamStep};
use crate::claude_managed::{Credential, ManagedError};

const KEY: &str = "sk-ant-api03-TESTKEYTESTKEYTESTKEY";

fn shape(req: &ApiRequest) -> Value {
    json!({
        "method": format!("{:?}", req.method),
        "path": req.path_string(),
        "query": req.query,
        "body": req.body,
        "beta": format!("{:?}", req.beta),
    })
}

/// Golden request shapes, one per endpoint.
#[test]
fn golden_request_shapes() {
    let mut meta = BTreeMap::new();
    meta.insert("thegn.worktree".to_string(), "wt-1".to_string());
    let cases: Vec<(ApiRequest, Value)> = vec![
        (
            environment_create(&EnvironmentCreate {
                name: "thegn".into(),
                description: None,
                config: json!({"type": "cloud", "networking": {"type": "unrestricted"}}),
                metadata: BTreeMap::new(),
            }),
            json!({"method":"Post","path":"/v1/environments","query":[],"beta":"ManagedAgents",
                "body":{"name":"thegn","config":{"type":"cloud","networking":{"type":"unrestricted"}}}}),
        ),
        (
            environment_get("env_1").unwrap(),
            json!({"method":"Get","path":"/v1/environments/env_1","query":[],"body":null,"beta":"ManagedAgents"}),
        ),
        (
            environment_update(
                "env_1",
                &EnvironmentUpdate {
                    description: Some("d".into()),
                    ..Default::default()
                },
            )
            .unwrap(),
            json!({"method":"Post","path":"/v1/environments/env_1","query":[],"body":{"description":"d"},"beta":"ManagedAgents"}),
        ),
        (
            environment_list(&ListQuery {
                limit: Some(5),
                page: Some("cur".into()),
            }),
            json!({"method":"Get","path":"/v1/environments","query":[["limit","5"],["page","cur"]],"body":null,"beta":"ManagedAgents"}),
        ),
        (
            agent_create(&AgentCreate {
                name: "worker".into(),
                model: json!("claude-opus-5-5"),
                description: None,
                system: Some("be brief".into()),
                tools: vec![json!({"type": "agent_toolset_20260401"})],
                mcp_servers: vec![],
                skills: vec![],
                metadata: BTreeMap::new(),
            }),
            json!({"method":"Post","path":"/v1/agents","query":[],"beta":"ManagedAgents",
                "body":{"name":"worker","model":"claude-opus-5-5","system":"be brief","tools":[{"type":"agent_toolset_20260401"}]}}),
        ),
        (
            agent_get("agent_1", Some(3)).unwrap(),
            json!({"method":"Get","path":"/v1/agents/agent_1","query":[["version","3"]],"body":null,"beta":"ManagedAgents"}),
        ),
        (
            agent_update(
                "agent_1",
                &AgentUpdate {
                    version: Some(3),
                    system: Some("s".into()),
                    ..Default::default()
                },
            )
            .unwrap(),
            json!({"method":"Post","path":"/v1/agents/agent_1","query":[],"body":{"version":3,"system":"s"},"beta":"ManagedAgents"}),
        ),
        (
            session_create(&SessionCreate {
                title: Some("t".into()),
                metadata: meta.clone(),
                budget: Some(Budget {
                    max_list_cost_cents: 2500,
                }),
                resources: vec![json!({"type": "file", "file_id": "file_1"})],
                initial_events: vec![
                    json!({"type": "user.message", "content": [{"type": "text", "text": "go"}]}),
                ],
                vault_ids: vec![],
                ..SessionCreate::new(
                    AgentRef::Pinned {
                        id: "agent_1".into(),
                        version: 2,
                    },
                    "env_1",
                )
            }),
            json!({"method":"Post","path":"/v1/sessions","query":[],"beta":"ManagedAgents","body":{
                "agent":{"type":"agent","id":"agent_1","version":2},
                "environment_id":"env_1","title":"t",
                "metadata":{"thegn.worktree":"wt-1"},
                "budget":{"type":"limit","max_list_cost":{"amount":"2500","currency":"USD"}},
                "resources":[{"type":"file","file_id":"file_1"}],
                "initial_events":[{"type":"user.message","content":[{"type":"text","text":"go"}]}]}}),
        ),
        (
            session_create(&SessionCreate::new(
                AgentRef::Latest("agent_1".into()),
                "env_1",
            )),
            json!({"method":"Post","path":"/v1/sessions","query":[],"beta":"ManagedAgents",
                "body":{"agent":"agent_1","environment_id":"env_1"}}),
        ),
        (
            session_get("sesn_1").unwrap(),
            json!({"method":"Get","path":"/v1/sessions/sesn_1","query":[],"body":null,"beta":"ManagedAgents"}),
        ),
        (
            session_list(&SessionListQuery {
                agent_id: Some("agent_1".into()),
                page: ListQuery {
                    limit: Some(2),
                    page: None,
                },
            }),
            json!({"method":"Get","path":"/v1/sessions","query":[["limit","2"],["agent_id","agent_1"]],"body":null,"beta":"ManagedAgents"}),
        ),
        (
            session_update(
                "sesn_1",
                &SessionUpdate {
                    budget: Some(BudgetUpdate::Set(Budget {
                        max_list_cost_cents: 5000,
                    })),
                    ..Default::default()
                },
            )
            .unwrap(),
            json!({"method":"Post","path":"/v1/sessions/sesn_1","query":[],"beta":"ManagedAgents",
                "body":{"budget":{"type":"limit","max_list_cost":{"amount":"5000","currency":"USD"}}}}),
        ),
        (
            session_update(
                "sesn_1",
                &SessionUpdate {
                    budget: Some(BudgetUpdate::Remove),
                    ..Default::default()
                },
            )
            .unwrap(),
            json!({"method":"Post","path":"/v1/sessions/sesn_1","query":[],"body":{"budget":null},"beta":"ManagedAgents"}),
        ),
        (
            session_archive("sesn_1").unwrap(),
            json!({"method":"Post","path":"/v1/sessions/sesn_1/archive","query":[],"body":null,"beta":"ManagedAgents"}),
        ),
        (
            session_delete("sesn_1").unwrap(),
            json!({"method":"Delete","path":"/v1/sessions/sesn_1","query":[],"body":null,"beta":"ManagedAgents"}),
        ),
        (
            events_send("sesn_1", &[json!({"type": "user.interrupt"})]).unwrap(),
            json!({"method":"Post","path":"/v1/sessions/sesn_1/events","query":[],"body":{"events":[{"type":"user.interrupt"}]},"beta":"ManagedAgents"}),
        ),
        (
            events_list(
                "sesn_1",
                &ListQuery {
                    limit: Some(1000),
                    page: Some("p".into()),
                },
            )
            .unwrap(),
            json!({"method":"Get","path":"/v1/sessions/sesn_1/events","query":[["limit","1000"],["page","p"]],"body":null,"beta":"ManagedAgents"}),
        ),
        (
            events_stream("sesn_1").unwrap(),
            json!({"method":"Get","path":"/v1/sessions/sesn_1/events/stream","query":[],"body":null,"beta":"ManagedAgents"}),
        ),
        (
            crate::claude_managed::files::files_list("sesn_1", Some("file_9")).unwrap(),
            json!({"method":"Get","path":"/v1/files","query":[["scope_id","sesn_1"],["page","file_9"]],"body":null,"beta":"ManagedAgents"}),
        ),
        (
            crate::claude_managed::files::file_download("file_1").unwrap(),
            json!({"method":"Get","path":"/v1/files/file_1/content","query":[],"body":null,"beta":"None"}),
        ),
    ];
    for (req, want) in cases {
        assert_eq!(shape(&req), want, "{}", req.operation);
    }
}

#[test]
fn ids_cannot_escape_their_path_segment() {
    for bad in ["", "../x", "a/b", "a?b", "a b", &"x".repeat(129)] {
        assert!(session_get(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn headers_per_credential_kind() {
    let api = request_headers(&Credential::api_key(KEY), Beta::ManagedAgents).unwrap();
    assert_eq!(api["anthropic-version"], "2026-10-21");
    assert_eq!(api["x-api-key"], KEY);
    assert!(api["x-api-key"].is_sensitive());
    assert_eq!(api["anthropic-beta"], "managed-agents-2026-04-01");
    assert!(!format!("{api:?}").contains(KEY));

    let oauth = request_headers(&Credential::oauth_bearer("tok"), Beta::ManagedAgents).unwrap();
    assert_eq!(oauth["authorization"], "Bearer tok");
    assert!(oauth["authorization"].is_sensitive());
    assert_eq!(
        oauth["anthropic-beta"],
        "managed-agents-2026-04-01,oauth-2025-04-20"
    );
    assert!(!format!("{oauth:?}").contains("tok"));

    let files = request_headers(&Credential::api_key(KEY), Beta::None).unwrap();
    assert!(!files.contains_key("anthropic-beta"));
    let files_oauth = request_headers(&Credential::oauth_bearer("tok"), Beta::None).unwrap();
    assert_eq!(files_oauth["anthropic-beta"], "oauth-2025-04-20");
}

#[test]
fn client_debug_never_shows_the_key() {
    let client = ManagedClient::new("https://api.anthropic.com", Credential::api_key(KEY)).unwrap();
    let text = format!("{client:?}");
    assert!(!text.contains(KEY), "{text}");
    assert!(text.contains("redacted"));
}

#[test]
fn response_fixtures_parse_leniently_and_strictly() {
    let session = parse_session(
        "get session",
        json!({"id":"sesn_1","status":"idle","agent":{"type":"agent","id":"agent_1","version":2},
            "environment_id":"env_1","metadata":{"k":"v"},"budget":null,"brand_new_field":{"x":1}}),
    )
    .unwrap();
    assert_eq!(session.agent_id.as_deref(), Some("agent_1"));
    assert_eq!(session.metadata.get("k").map(String::as_str), Some("v"));
    assert_eq!(session.budget, None);
    let err = parse_session("get session", json!({"id":"sesn_1"})).unwrap_err();
    assert_eq!(
        err,
        ManagedError::BetaShape {
            operation: "get session".into(),
            field: "status".into()
        }
    );
    let err = parse_agent("get agent", json!({"id":"a","version":1,"name":"n"})).unwrap_err();
    assert!(matches!(err, ManagedError::BetaShape { field, .. } if field == "model"));
    let page = parse_page(
        "list environments",
        json!({"data":[{"id":"env_1","name":"a","config":{}}],"next_page":"2"}),
        parse_environment,
    )
    .unwrap();
    assert_eq!(page.next_page.as_deref(), Some("2"));
    let err = parse_page("list", json!({"items": []}), parse_environment).unwrap_err();
    assert!(matches!(err, ManagedError::BetaShape { field, .. } if field == "data"));
    let err = parse_page(
        "list",
        json!({"data": [], "next_page": 7}),
        parse_environment,
    )
    .unwrap_err();
    assert!(matches!(err, ManagedError::BetaShape { field, .. } if field == "next_page"));
}

#[test]
fn retry_policy_honours_retry_after_within_the_cap() {
    let rl = |s: Option<u64>| ManagedError::RateLimited {
        operation: "x".into(),
        retry_after: s.map(Duration::from_secs),
    };
    assert_eq!(
        ManagedClient::retry_delay(Method::Post, &rl(Some(3)), 1),
        Some(Duration::from_secs(3))
    );
    assert_eq!(
        ManagedClient::retry_delay(Method::Get, &rl(Some(120)), 1),
        None
    );
    assert_eq!(
        ManagedClient::retry_delay(Method::Get, &rl(Some(1)), ATTEMPTS),
        None
    );
    let five = ManagedError::Api {
        operation: "x".into(),
        status: 503,
        kind: "api_error".into(),
        message: String::new(),
    };
    assert!(ManagedClient::retry_delay(Method::Get, &five, 1).is_some());
    assert_eq!(ManagedClient::retry_delay(Method::Post, &five, 1), None);
}

// ------------------------------------------------------------ against the fake

async fn seeded(fake: &FakeApi) -> (ManagedClient, Environment, Agent) {
    let client = fake.client(Credential::api_key(KEY));
    let env = client
        .create_environment(&EnvironmentCreate {
            name: "thegn".into(),
            description: None,
            config: json!({"type": "cloud"}),
            metadata: BTreeMap::new(),
        })
        .await
        .unwrap();
    let agent = client
        .create_agent(&AgentCreate {
            name: "worker".into(),
            model: json!("claude-opus-5-5"),
            description: None,
            system: None,
            tools: vec![],
            mcp_servers: vec![],
            skills: vec![],
            metadata: BTreeMap::new(),
        })
        .await
        .unwrap();
    (client, env, agent)
}

#[tokio::test]
async fn control_plane_round_trip_against_the_fake() {
    let fake = FakeApi::start().await;
    let (client, env, agent) = seeded(&fake).await;

    let got = client.get_environment(&env.id).await.unwrap();
    assert_eq!(got.name, "thegn");
    let upd = client
        .update_environment(
            &env.id,
            &EnvironmentUpdate {
                name: Some("renamed".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(upd.name, "renamed");
    assert_eq!(
        client
            .list_environments(&ListQuery::default())
            .await
            .unwrap()
            .data
            .len(),
        1
    );

    // Agents are versioned; a stale version is a typed conflict.
    assert_eq!(agent.version, 1);
    let v2 = client
        .update_agent(
            &agent.id,
            &AgentUpdate {
                version: Some(1),
                system: Some("v2".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(v2.version, 2);
    let stale = client
        .update_agent(
            &agent.id,
            &AgentUpdate {
                version: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        stale.downcast_ref::<ManagedError>(),
        Some(ManagedError::Conflict { .. })
    ));
    assert_eq!(
        client.get_agent(&agent.id, Some(1)).await.unwrap().version,
        1
    );
    assert_eq!(client.get_agent(&agent.id, None).await.unwrap().version, 2);

    // Sessions: create with metadata/budget/resources/initial_events.
    let mut metadata = BTreeMap::new();
    metadata.insert("thegn.lane".to_string(), "l1".to_string());
    let mut sessions = Vec::new();
    for _ in 0..3 {
        let s = client
            .create_session(&SessionCreate {
                metadata: metadata.clone(),
                budget: Some(Budget {
                    max_list_cost_cents: 1000,
                }),
                resources: vec![json!({"type": "file", "file_id": "file_x"})],
                initial_events: vec![
                    json!({"type": "user.message", "content": [{"type": "text", "text": "hi"}]}),
                ],
                ..SessionCreate::new(AgentRef::Latest(agent.id.clone()), env.id.clone())
            })
            .await
            .unwrap();
        sessions.push(s);
    }
    let first = &sessions[0];
    assert_eq!(first.agent_id.as_deref(), Some(agent.id.as_str()));
    assert_eq!(first.metadata, metadata);
    let history = client.list_all_events(&first.id).await.unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].event_type, "user.message");

    // Paginated list with the agent filter.
    let page1 = client
        .list_sessions(&SessionListQuery {
            agent_id: Some(agent.id.clone()),
            page: ListQuery {
                limit: Some(2),
                page: None,
            },
        })
        .await
        .unwrap();
    assert_eq!(page1.data.len(), 2);
    let page2 = client
        .list_sessions(&SessionListQuery {
            agent_id: Some(agent.id.clone()),
            page: ListQuery {
                limit: Some(2),
                page: page1.next_page.clone(),
            },
        })
        .await
        .unwrap();
    assert_eq!(page2.data.len(), 1);
    assert_eq!(page2.next_page, None);
    let none = client
        .list_sessions(&SessionListQuery {
            agent_id: Some("agent_other".into()),
            page: ListQuery::default(),
        })
        .await
        .unwrap();
    assert!(none.data.is_empty());

    // Budget update, then removal.
    let raised = client
        .update_session(
            &first.id,
            &SessionUpdate {
                budget: Some(BudgetUpdate::Set(Budget {
                    max_list_cost_cents: 5000,
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        raised.budget.unwrap()["max_list_cost"]["amount"],
        json!("5000")
    );
    let removed = client
        .update_session(
            &first.id,
            &SessionUpdate {
                budget: Some(BudgetUpdate::Remove),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(removed.budget, None);

    let echoed = client
        .send_events(&first.id, &[json!({"type": "user.interrupt"})])
        .await
        .unwrap();
    assert_eq!(echoed.len(), 1);
    assert!(echoed[0].id.is_some());

    let archived = client.archive_session(&sessions[1].id).await.unwrap();
    assert!(archived.archived_at.is_some());
    client.delete_session(&sessions[2].id).await.unwrap();
    let gone = client.get_session(&sessions[2].id).await.unwrap_err();
    assert!(matches!(
        gone.downcast_ref::<ManagedError>(),
        Some(ManagedError::NotFound { .. })
    ));

    let create = fake
        .requests()
        .into_iter()
        .find(|r| r.method == "POST" && r.path == "/v1/sessions")
        .unwrap();
    assert_eq!(
        create.json()["budget"]["max_list_cost"]["amount"],
        json!("1000")
    );
    assert_eq!(create.json()["metadata"]["thegn.lane"], json!("l1"));

    // Every request carried the version and beta headers and the key.
    for r in fake.requests() {
        assert_eq!(
            r.header("anthropic-version"),
            Some("2026-10-21"),
            "{}",
            r.path
        );
        assert_eq!(r.header("x-api-key"), Some(KEY), "{}", r.path);
        assert_eq!(
            r.header("anthropic-beta"),
            Some("managed-agents-2026-04-01"),
            "{}",
            r.path
        );
        assert_eq!(r.header("authorization"), None);
    }
}

#[tokio::test]
async fn oauth_credential_sends_bearer_and_oauth_beta() {
    let fake = FakeApi::start().await;
    let client = fake.client(Credential::oauth_bearer("oauth-token"));
    client
        .list_environments(&ListQuery::default())
        .await
        .unwrap();
    let r = &fake.requests()[0];
    assert_eq!(r.header("authorization"), Some("Bearer oauth-token"));
    assert_eq!(r.header("x-api-key"), None);
    assert_eq!(
        r.header("anthropic-beta"),
        Some("managed-agents-2026-04-01,oauth-2025-04-20")
    );
}

#[tokio::test]
async fn rate_limit_retries_after_retry_after_and_surfaces_long_waits() {
    let fake = FakeApi::start().await;
    let client = fake.client(Credential::api_key(KEY));
    fake.fail_next(
        "GET",
        "/v1/environments",
        Failure::RateLimited {
            retry_after: Some("0".into()),
        },
    );
    client
        .list_environments(&ListQuery::default())
        .await
        .unwrap();
    assert_eq!(fake.count("GET", "/v1/environments"), 2);

    // A create refused with 429 is retried too (the server did not act).
    fake.fail_next(
        "POST",
        "/v1/environments",
        Failure::RateLimited {
            retry_after: Some("0".into()),
        },
    );
    client
        .create_environment(&EnvironmentCreate {
            name: "e".into(),
            description: None,
            config: json!({"type": "cloud"}),
            metadata: BTreeMap::new(),
        })
        .await
        .unwrap();

    fake.fail_next(
        "GET",
        "/v1/environments",
        Failure::RateLimited {
            retry_after: Some("120".into()),
        },
    );
    let err = client
        .list_environments(&ListQuery::default())
        .await
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<ManagedError>(),
        Some(&ManagedError::RateLimited {
            operation: "list environments".into(),
            retry_after: Some(Duration::from_secs(120)),
        })
    );
}

#[tokio::test]
async fn credit_auth_and_budget_errors_are_typed_and_redacted() {
    let fake = FakeApi::start().await;
    let (client, env, agent) = seeded(&fake).await;

    fake.fail_next("POST", "/v1/sessions", Failure::CreditTooLow);
    let err = client
        .create_session(&SessionCreate::new(
            AgentRef::Latest(agent.id.clone()),
            env.id.clone(),
        ))
        .await
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<ManagedError>(),
        Some(ManagedError::CreditBalanceTooLow { .. })
    ));

    fake.fail_next("GET", "/v1/environments", Failure::Unauthorized);
    let err = client.get_environment(&env.id).await.unwrap_err();
    assert!(matches!(
        err.downcast_ref::<ManagedError>(),
        Some(ManagedError::Auth { status: 401, .. })
    ));

    let session = client
        .create_session(&SessionCreate::new(
            AgentRef::Latest(agent.id.clone()),
            env.id.clone(),
        ))
        .await
        .unwrap();
    fake.fail_next("POST", "/v1/sessions/", Failure::BudgetReached);
    let err = client
        .send_events(
            &session.id,
            &[json!({"type": "user.message", "content": []})],
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<ManagedError>(),
        Some(ManagedError::BudgetReached { .. })
    ));

    fake.fail_next(
        "GET",
        "/v1/sessions/",
        Failure::Status {
            status: 400,
            kind: "invalid_request_error",
            message: format!("bad header x-api-key: {KEY}"),
        },
    );
    let err = client.get_session(&session.id).await.unwrap_err();
    let text = format!("{err} | {err:#} | {err:?}");
    assert!(!text.contains(KEY), "{text}");
}

fn running(id: &str) -> Value {
    json!({"type": "session.status_running", "id": id, "processed_at": "t"})
}

fn idle(id: &str, reason: Value) -> Value {
    json!({"type": "session.status_idle", "id": id, "stop_reason": reason, "processed_at": "t"})
}

async fn collect(follower: &mut EventFollower<'_>) -> Vec<SessionEvent> {
    let mut out = Vec::new();
    while let Some(event) = tokio::time::timeout(Duration::from_secs(15), follower.next())
        .await
        .expect("follower stalled")
    {
        out.push(event.expect("follower event"));
    }
    out
}

fn ids(events: &[SessionEvent]) -> Vec<&str> {
    events.iter().filter_map(|e| e.id.as_deref()).collect()
}

/// The SSE stream has no replay: a `requires_action` idle present only in
/// reconnect history must still reach the consumer once, while repeated live
/// IDs are skipped. The drop is gated on the first event read, without a timer.
#[tokio::test]
async fn consolidating_reconnect_delivers_pending_requires_action_once() {
    let fake = FakeApi::start().await;
    let (client, env, agent) = seeded(&fake).await;
    let session = client
        .create_session(&SessionCreate::new(
            AgentRef::Latest(agent.id.clone()),
            env.id.clone(),
        ))
        .await
        .unwrap();
    let sid = session.id.clone();
    let tool_use = json!({"type": "agent.custom_tool_use", "id": "e2", "name": "lookup",
        "input": {}, "processed_at": "t"});
    let pending = idle(
        "e3",
        json!({"type": "requires_action", "event_ids": ["e2"]}),
    );
    let signal = std::sync::Arc::new(tokio::sync::Notify::new());
    fake.script_stream(
        &sid,
        vec![
            StreamStep::Emit(running("e1")),
            StreamStep::WaitFor(std::sync::Arc::clone(&signal)),
            StreamStep::Abort,
        ],
    );
    // The second stream repeats an already delivered ID. The pending action
    // exists only in the reconnect history listing.
    fake.script_stream(
        &sid,
        vec![
            StreamStep::Emit(running("e1")),
            StreamStep::Emit(tool_use.clone()),
            StreamStep::Emit(running("e4")),
            StreamStep::Emit(json!({"type": "agent.message", "id": "e5",
                "content": [{"type": "text", "text": "done"}], "processed_at": "t"})),
            StreamStep::Emit(idle("e6", json!({"type": "end_turn"}))),
            StreamStep::Hold,
        ],
    );
    let mut follower = client
        .follow(sid.clone())
        .with_backoff(Duration::from_millis(5));
    let first = follower.next().await.unwrap().unwrap();
    assert_eq!(first.id.as_deref(), Some("e1"));
    fake.set_history(&sid, vec![running("e1"), tool_use, pending]);
    signal.notify_one();
    let mut events = vec![first];
    events.extend(collect(&mut follower).await);
    assert_eq!(ids(&events), vec!["e1", "e2", "e3", "e4", "e5", "e6"]);
    assert_eq!(
        events[2].kind,
        EventKind::StatusIdle {
            stop_reason: StopReason::RequiresAction {
                event_ids: vec!["e2".into()]
            }
        }
    );
    let requests = fake.requests();
    let stream_path = format!("/v1/sessions/{sid}/events/stream");
    assert_eq!(fake.count("GET", &stream_path), 2);
    let second_stream = requests
        .iter()
        .rposition(|r| r.method == "GET" && r.path == stream_path)
        .unwrap();
    let history_request = requests
        .iter()
        .position(|r| r.method == "GET" && r.path == format!("/v1/sessions/{sid}/events"))
        .unwrap();
    assert!(
        second_stream < history_request,
        "reconnect must open stream before listing history"
    );
}

/// A clean end of stream (the server can close a quiet stream) reconnects;
/// a terminal event that only reached history during the gap ends the follow.
#[tokio::test]
async fn clean_close_reconnects_and_history_terminal_ends_follow() {
    let fake = FakeApi::start().await;
    let (client, env, agent) = seeded(&fake).await;
    let sid = client
        .create_session(&SessionCreate::new(
            AgentRef::Latest(agent.id.clone()),
            env.id.clone(),
        ))
        .await
        .unwrap()
        .id;
    fake.set_history(
        &sid,
        vec![
            running("e1"),
            json!({"type": "session.usage", "id": "e2", "usage": {"list_cost": {"amount": "12", "currency": "USD"}}}),
            idle("e3", json!({"type": "budget_reached"})),
        ],
    );
    // Split frame across chunks plus comments, then a clean close.
    fake.script_stream(
        &sid,
        vec![
            StreamStep::Raw(":ping\n\nevent: session.status_running\nda".into()),
            StreamStep::Raw("ta: {\"type\":\"session.status_running\",\"id\":\"e1\"}\n\n".into()),
        ],
    );
    // The reconnect's stream stays quiet; history carries the rest.
    fake.script_stream(&sid, vec![StreamStep::Hold]);
    let mut follower = client
        .follow(sid.clone())
        .with_backoff(Duration::from_millis(5));
    let events = collect(&mut follower).await;
    assert_eq!(ids(&events), vec!["e1", "e2", "e3"]);
    assert_eq!(
        events[1].kind,
        EventKind::Usage {
            list_cost_cents: Some(12)
        }
    );
}

#[tokio::test]
async fn follow_can_establish_stream_before_sending_work() {
    let fake = FakeApi::start().await;
    let (client, env, agent) = seeded(&fake).await;
    let sid = client
        .create_session(&SessionCreate::new(
            AgentRef::Latest(agent.id.clone()),
            env.id.clone(),
        ))
        .await
        .unwrap()
        .id;
    let signal = fake.signal_next_send(&sid);
    fake.script_stream(
        &sid,
        vec![
            StreamStep::WaitFor(signal),
            StreamStep::Emit(json!({"type":"agent.message","id":"live-only",
                "content":[{"type":"text","text":"quick turn"}]})),
            StreamStep::Emit(idle("terminal", json!({"type":"end_turn"}))),
            StreamStep::Hold,
        ],
    );
    let mut follower = client.follow(sid.clone());
    follower.connect().await.unwrap();
    client
        .send_events(&sid, &[json!({"type":"user.message","content":[]} )])
        .await
        .unwrap();
    let first = follower.next().await.unwrap().unwrap();
    assert_eq!(first.id.as_deref(), Some("live-only"));
    let requests = fake.requests();
    let stream = requests
        .iter()
        .position(|r| r.path.ends_with("/events/stream"))
        .unwrap();
    let send = requests
        .iter()
        .position(|r| r.method == "POST" && r.path.ends_with("/events"))
        .unwrap();
    assert!(
        stream < send,
        "the stream handshake must precede work submission"
    );
}

#[tokio::test]
async fn event_history_rejects_repeated_cursor_and_page_cap() {
    let fake = FakeApi::start().await;
    let (client, env, agent) = seeded(&fake).await;
    let sid = client
        .create_session(&SessionCreate::new(
            AgentRef::Latest(agent.id.clone()),
            env.id.clone(),
        ))
        .await
        .unwrap()
        .id;
    fake.script_event_pages(
        &sid,
        vec![
            json!({"data": [], "next_page": "again"}),
            json!({"data": [], "next_page": "again"}),
        ],
    );
    let repeated = client.list_all_events(&sid).await.unwrap_err();
    assert!(repeated.to_string().contains("repeated cursor"));

    let pages = (0..100)
        .map(|page| json!({"data": [], "next_page": format!("cursor-{page}")}))
        .collect();
    fake.script_event_pages(&sid, pages);
    let capped = client.list_all_events(&sid).await.unwrap_err();
    assert!(capped.to_string().contains("page cap reached"));
}

#[tokio::test]
async fn stream_rate_limit_preserves_typed_retry_after() {
    let fake = FakeApi::start().await;
    let (client, env, agent) = seeded(&fake).await;
    let sid = client
        .create_session(&SessionCreate::new(
            AgentRef::Latest(agent.id.clone()),
            env.id.clone(),
        ))
        .await
        .unwrap()
        .id;
    fake.fail_next(
        "GET",
        &format!("/v1/sessions/{sid}/events/stream"),
        Failure::RateLimited {
            retry_after: Some("120".to_string()),
        },
    );
    let mut follower = client.follow(sid);
    let error = follower.next().await.unwrap().unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ManagedError>(),
        Some(ManagedError::RateLimited {
            retry_after: Some(delay), ..
        }) if *delay == Duration::from_secs(120)
    ));
}

#[tokio::test]
async fn stream_rate_limit_within_cap_retries_after_server_delay() {
    let fake = FakeApi::start().await;
    let (client, env, agent) = seeded(&fake).await;
    let sid = client
        .create_session(&SessionCreate::new(
            AgentRef::Latest(agent.id.clone()),
            env.id.clone(),
        ))
        .await
        .unwrap()
        .id;
    fake.fail_next(
        "GET",
        &format!("/v1/sessions/{sid}/events/stream"),
        Failure::RateLimited {
            retry_after: Some("0".to_string()),
        },
    );
    fake.script_stream(
        &sid,
        vec![
            StreamStep::Emit(idle("terminal", json!({"type": "end_turn"}))),
            StreamStep::Hold,
        ],
    );
    let mut follower = client.follow(sid.clone());
    let events = collect(&mut follower).await;
    assert_eq!(ids(&events), vec!["terminal"]);
    assert_eq!(
        fake.count("GET", &format!("/v1/sessions/{sid}/events/stream")),
        2
    );
}

#[tokio::test]
async fn stream_handshake_timeout_releases_control_permit() {
    let fake = FakeApi::start().await;
    let (client, env, agent) = seeded(&fake).await;
    let sid = client
        .create_session(&SessionCreate::new(
            AgentRef::Latest(agent.id.clone()),
            env.id.clone(),
        ))
        .await
        .unwrap()
        .id;
    fake.fail_next(
        "GET",
        &format!("/v1/sessions/{sid}/events/stream"),
        Failure::Stall(Duration::from_secs(2)),
    );
    assert!(client.open_stream(&sid).await.is_err());
    let permit = crate::provider::CONTROL_GATE
        .try_acquire(&client.authority)
        .unwrap();
    drop(permit);
}

#[tokio::test]
async fn redirects_never_forward_credentials_to_another_authority() {
    let second = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let second_addr = second.local_addr().unwrap();
    let fake = FakeApi::start().await;
    let client = fake.client(Credential::api_key(KEY));
    fake.fail_next(
        "GET",
        "/v1/environments",
        Failure::Redirect(format!("http://{second_addr}/capture")),
    );
    assert!(
        client
            .list_environments(&ListQuery::default())
            .await
            .is_err()
    );
    assert!(!format!("{:?}", fake.requests()).contains(KEY));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), second.accept())
            .await
            .is_err()
    );
}

/// Resuming a session whose history holds an earlier turn's end does not end
/// the follow early.
#[tokio::test]
async fn resume_ignores_terminal_events_of_earlier_turns() {
    let fake = FakeApi::start().await;
    let (client, env, agent) = seeded(&fake).await;
    let sid = client
        .create_session(&SessionCreate::new(
            AgentRef::Latest(agent.id.clone()),
            env.id.clone(),
        ))
        .await
        .unwrap()
        .id;
    fake.set_history(
        &sid,
        vec![
            idle("e1", json!({"type": "end_turn"})),
            json!({"type": "user.message", "id": "e2", "content": []}),
            running("e3"),
        ],
    );
    fake.script_stream(
        &sid,
        vec![
            StreamStep::Emit(idle("e1", json!({"type": "end_turn"}))),
            StreamStep::Emit(json!({"type": "agent.message", "id": "e4",
                "content": [{"type": "text", "text": "new turn"}], "processed_at": "t"})),
            StreamStep::Emit(json!({"type": "session.status_idle", "id": "e5",
                "stop_reason": {"type": "end_turn"}})),
            StreamStep::Hold,
        ],
    );
    let mut follower = client.resume(sid.clone());
    let events = collect(&mut follower).await;
    assert_eq!(ids(&events), vec!["e1", "e2", "e3", "e4", "e5"]);
    assert_eq!(
        events[3].kind,
        EventKind::AgentMessage {
            text: "new turn".into()
        }
    );
}

#[tokio::test]
async fn follower_stops_on_a_permanent_error() {
    let fake = FakeApi::start().await;
    let client = fake.client(Credential::api_key(KEY));
    let mut follower = client
        .follow("sesn_missing")
        .with_backoff(Duration::from_millis(1));
    fake.fail_next("GET", "/v1/sessions/sesn_missing", Failure::Unauthorized);
    let first = follower.next().await.expect("an error").unwrap_err();
    assert!(matches!(
        first.downcast_ref::<ManagedError>(),
        Some(ManagedError::Auth { .. })
    ));
    assert!(follower.next().await.is_none());
}

#[tokio::test]
async fn files_upload_list_by_scope_and_download() {
    let fake = FakeApi::start().await;
    let client = fake.client(Credential::api_key(KEY));
    let meta = client
        .upload_file("notes.txt", "text/plain", b"hello files".to_vec())
        .await
        .unwrap();
    assert_eq!(meta.filename, "notes.txt");
    assert_eq!(meta.size_bytes, Some(11));

    let out = fake.add_scoped_file("sesn_7", "report.md", b"# report");
    let out2 = fake.add_scoped_file("sesn_7", "second.md", b"second");
    fake.add_scoped_file("sesn_8", "other.md", b"x");
    let page = client.list_files("sesn_7", None).await.unwrap();
    assert_eq!(page.data.len(), 1);
    assert_eq!(page.data[0].id, out);
    assert_eq!(client.download_file(&out, 1024).await.unwrap(), b"# report");
    let next = page.next_page.as_deref().expect("second page cursor");
    let next_page = client.list_files("sesn_7", Some(next)).await.unwrap();
    assert_eq!(next_page.data.len(), 1);
    assert_eq!(next_page.data[0].id, out2);
    assert_eq!(next_page.next_page, None);

    let upload_err = client.download_file(&meta.id, 1024).await.unwrap_err();
    assert!(upload_err.to_string().contains("not downloadable"));

    let err = client.download_file(&out, 4).await.unwrap_err();
    assert!(err.to_string().contains("body limit"), "{err}");

    let reqs = fake.requests();
    let upload = reqs.iter().find(|r| r.method == "POST").unwrap();
    assert_eq!(upload.header("anthropic-beta"), None);
    let list = reqs
        .iter()
        .find(|r| r.method == "GET" && r.path == "/v1/files")
        .unwrap();
    assert!(list.query.starts_with("scope_id=sesn_7"));
    assert_eq!(
        list.header("anthropic-beta"),
        Some("managed-agents-2026-04-01")
    );
}
