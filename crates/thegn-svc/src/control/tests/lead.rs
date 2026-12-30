//! Lead-confined tokens and the fail-closed confined defaults.

use super::*;

/// The Lead's per-request slide reuses the verified row over HTTP too.
#[tokio::test]
async fn http_lead_request_reads_the_pairing_row_once() {
    use thegn_core::store::ControlStore;

    let (mut r, store) = counting_rig(false);
    r.state.lead_token_ttl_secs = 3_600;
    let now = crate::control::http::now_ms();
    let minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read"),
        LEAD_LABEL,
        None,
        Some(now + 20_000),
        now,
    );
    store.lock().unwrap().put_pairing(&minted.row).unwrap();
    let (status, _) = get_json(&r, "/v1/me", &minted.token).await;
    assert_eq!(status, StatusCode::OK);
    let expires_at = store
        .lock()
        .unwrap()
        .pairing_by_id(&minted.row.pairing_id)
        .unwrap()
        .unwrap()
        .expires_at;
    assert!(
        expires_at.unwrap() > now + 20_000,
        "lead HTTP request slides expiry"
    );
    assert_eq!(
        store.lock().unwrap().auth_reads(),
        1,
        "a Lead HTTP request reads its pairing row once"
    );
}

/// b155 (6d): a Lead-confined `issues.comment` reaches the daemon's
/// `issues_comment_confined` gate with the verified label; an ordinary
/// caller still reaches the plain method.
#[tokio::test]
async fn lead_confined_issue_comment_routes_to_the_confined_method() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let write = token(&r, "write");
    let (status, _) = post_json(
        &r,
        "/v1/issues/linear:THE-1/comment",
        &lead,
        serde_json::json!({ "body": "hello" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = post_json(
        &r,
        "/v1/issues/linear:THE-1/comment",
        &write,
        serde_json::json!({ "body": "hello" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_IMPLEMENTED,
        "the fake's plain method"
    );
    assert_eq!(
        r.api.calls(),
        [
            format!("issues_comment_confined:linear:THE-1:{LEAD_LABEL}"),
            "issues_comment:linear:THE-1:body=hello".to_string(),
        ]
    );
    // A confined update reaches the defaulted confined method, which fails
    // closed without touching the tracker.
    let (status, _) = post_json(
        &r,
        "/v1/issues/linear:THE-1",
        &lead,
        serde_json::json!({ "title": "x" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert!(r.api.issue_patches.lock().unwrap().is_empty());
}

/// b155: a Lead-confined `sessions.snapshot` has token shapes redacted; an
/// ordinary caller sees the screen unchanged.
#[tokio::test]
async fn lead_confined_snapshot_is_redacted() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let read = token(&r, "read");
    let (status, body) = get_json(&r, "/v1/sessions/s1/snapshot", &lead).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = snapshot_text(&body);
    assert!(!text.contains(SNAPSHOT_SECRET), "{text}");
    assert!(
        text.contains(thegn_core::lead_confine::REDACTED_CREDENTIAL),
        "{text}"
    );
    let (status, body) = get_json(&r, "/v1/sessions/s1/snapshot", &read).await;
    assert_eq!(status, StatusCode::OK);
    assert!(snapshot_text(&body).contains(SNAPSHOT_SECRET));
}

/// A Lead-confined `sessions.search` hit line has complete credential shapes
/// redacted as the snapshot line does, so a complete pairing code or control
/// token within a hit line cannot be read back. An ordinary caller sees the
/// line unchanged.
#[tokio::test]
async fn lead_confined_session_search_hits_are_redacted() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let read = token(&r, "read");
    let path = "/v1/sessions/search?query=tgp1_";
    let (status, body) = get_json(&r, path, &lead).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let line = body["hits"][0]["line"].as_str().expect("hit line");
    assert!(!line.contains(SNAPSHOT_SECRET), "{line}");
    assert!(
        line.contains(thegn_core::lead_confine::REDACTED_CREDENTIAL),
        "{line}"
    );
    let (status, body) = get_json(&r, path, &read).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["hits"][0]["line"]
            .as_str()
            .expect("hit line")
            .contains(SNAPSHOT_SECRET),
        "{body}"
    );
}

/// b155: redeem is Write and refused for the Lead; halt is Admin (a Write
/// token is refused); profile_env is Read and reaches the daemon for the
/// Lead; none of the three is an MCP surface.
#[tokio::test]
async fn b155_spine_verbs_scope_and_lead_rows() {
    use thegn_core::control::{Scope, required_scope};
    for (capability, path, scope) in [
        ("approvals.redeem", "/v1/approvals/redeem", Scope::Write),
        ("approvals.answer", "/v1/approvals/answer", Scope::Write),
        ("automations.halt", "/v1/automations/halt", Scope::Admin),
        (
            "mcp_proxy.profile_env",
            "/v1/mcp_proxy/profile_env",
            Scope::Read,
        ),
    ] {
        assert!(
            crate::control::routes::ROUTES
                .iter()
                .any(|route| route.path == path && route.caps == [capability]),
            "missing route for {capability}"
        );
        assert!(
            crate::control::routes::API_CALLS.contains(&(capability, "POST", path)),
            "missing POST API_CALLS row for {capability}"
        );
        let entry = thegn_core::capability::lookup(capability).unwrap();
        assert_eq!(required_scope(entry.verb), scope, "{capability}");
        assert!(
            !entry
                .surfaces()
                .contains(thegn_core::capability::Surface::Mcp),
            "{capability} must never be an MCP tool"
        );
    }
    let r = rig(false);
    let write = token(&r, "write");
    let admin = token(&r, "admin");
    let lead = token_with_label(&r, "read,write,admin", LEAD_LABEL.to_string());
    let authorized = StatusCode::NOT_IMPLEMENTED;
    let halt = "/v1/automations/halt";
    let empty = serde_json::json!({});
    assert_eq!(
        post_json(&r, halt, &write, empty.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post_json(&r, halt, &admin, empty.clone()).await.0,
        authorized
    );
    let (status, body) = post_json(&r, halt, &lead, empty).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        refusal_text(&body).contains("only the operator halts automations"),
        "{body}"
    );
    let redeem = "/v1/approvals/redeem";
    let answer = serde_json::json!({ "nonce": "n", "decision": "approve" });
    assert_eq!(
        post_json(&r, redeem, &write, answer.clone()).await.0,
        StatusCode::PRECONDITION_FAILED
    );
    let (status, body) = post_json(&r, redeem, &lead, answer).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(refusal_text(&body).contains("phone"), "{body}");
    let answer = serde_json::json!({ "notification_id": 1, "decision": "approve" });
    let (status, _) = post_json(&r, "/v1/approvals/answer", &lead, answer).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // profile_env: the Lead passes the transport (the daemon decides).
    let env = serde_json::json!({ "profile": "lead" });
    assert_eq!(
        post_json(&r, "/v1/mcp_proxy/profile_env", &lead, env)
            .await
            .0,
        authorized
    );
}

/// A Lead token asking `sessions.open` for a raw argv (or an env override) is
/// refused at the transport with a `lead_confined` audit record, and the API
/// is never called.
#[tokio::test]
async fn lead_confined_raw_open_is_refused_audited_and_never_dispatched() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());

    let (status, body) = post_json(
        &r,
        "/v1/sessions",
        &lead,
        serde_json::json!({"argv": ["/bin/sh", "-c", "id"], "rows": 24, "cols": 80}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        refusal_text(&body).starts_with(thegn_core::lead_confine::REFUSAL_PREFIX),
        "{body}"
    );

    let mut with_env = agent_open_body();
    with_env["env"] = serde_json::json!([["LD_PRELOAD", "/tmp/x.so"]]);
    let (status, _) = post_json(&r, "/v1/sessions", &lead, with_env).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
    let recs = captured.records();
    let refused = recs
        .iter()
        .filter(|m| {
            m.get("capability").map(String::as_str) == Some("sessions.open")
                && m.get("outcome").map(String::as_str) == Some("lead_confined")
        })
        .collect::<Vec<_>>();
    assert_eq!(refused.len(), 2, "{recs:?}");
    assert_eq!(
        refused[0].get("label").map(String::as_str),
        Some(LEAD_LABEL)
    );
}

/// A Lead never enqueues or drains the merge queue, whatever its scopes
/// (b155 THE-2171): it lands only through a rule's land step or an owner
/// approval. The API is never called.
#[tokio::test]
async fn lead_confined_merge_add_and_drain_are_refused_whatever_the_scopes() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write,git", LEAD_LABEL.to_string());
    for path in ["/v1/merge/add", "/v1/merge/drain"] {
        let (status, body) =
            post_json(&r, path, &lead, serde_json::json!({"worktree": "/w"})).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
        let text = refusal_text(&body);
        assert!(
            text.starts_with(thegn_core::lead_confine::REFUSAL_PREFIX)
                && text.contains("owner approval"),
            "{path}: {body}"
        );
    }
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
}

/// The PR queue writes reach the forge and the Info report describes the
/// sandbox the Lead is confined by: a Lead gets neither, whatever its scopes
/// (`git` included), and the API is never called.
#[tokio::test]
async fn lead_confined_pr_queue_writes_and_info_are_refused_whatever_the_scopes() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write,git,admin", LEAD_LABEL.to_string());
    for (path, body) in [
        ("/v1/pr_queue/add", serde_json::json!({"worktree": "/w"})),
        ("/v1/pr_queue/refresh", serde_json::json!({"repo": "/r"})),
        // A Lead does not change which worktree ports are reachable.
        (
            "/v1/shares/start",
            serde_json::json!({"worktree": "/w", "port": 3000}),
        ),
        ("/v1/shares/stop", serde_json::json!({"worktree": "/w"})),
        (
            "/v1/forwards/add",
            serde_json::json!({"worktree": "/w", "container_port": 8080}),
        ),
        (
            "/v1/forwards/remove",
            serde_json::json!({"worktree": "/w", "container_port": 8080}),
        ),
    ] {
        let (status, body) = post_json(&r, path, &lead, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
        assert!(
            refusal_text(&body).starts_with(thegn_core::lead_confine::REFUSAL_PREFIX),
            "{path}: {body}"
        );
    }
    assert_eq!(
        call(&r, "GET", "/v1/info?worktree=%2Fw", Some(&lead)).await,
        StatusCode::FORBIDDEN
    );
    // The read the Lead is allowed stays allowed.
    assert_eq!(
        call(&r, "GET", "/v1/pr_queue?repo=%2Fr", Some(&lead)).await,
        StatusCode::NOT_IMPLEMENTED
    );
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
}

/// Regression guard: a non-Lead Write token still opens a raw argv through
/// the ordinary path.
#[tokio::test]
async fn a_normal_write_token_still_opens_a_raw_argv() {
    let r = rig(false);
    let write = token(&r, "read,write");
    let (status, _) = post_json(
        &r,
        "/v1/sessions",
        &write,
        serde_json::json!({"argv": ["/bin/sh"], "rows": 24, "cols": 80}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(r.api.calls(), ["open"]);
}

/// A configured agent in a worktree passes the transport and is routed to the
/// daemon's confined open (which proves registration and the sandbox), never
/// the unconfined one.
#[tokio::test]
async fn a_lead_agent_open_goes_through_the_confined_path() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let (status, _) = post_json(&r, "/v1/sessions", &lead, agent_open_body()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(r.api.calls(), [format!("open_confined:{LEAD_LABEL}")]);
}

/// THE-3417: a Lead `sessions.open` may not resume a harness session in place
/// (`agent.resume`) or continue the harness's latest one
/// (`agent.continue_last`) — a stronger form of the refused `fork`. The
/// transport refuses it naming the field, and the API is never called.
#[tokio::test]
async fn a_lead_agent_open_cannot_resume_or_continue_a_harness_session() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let cases = [
        ("resume", serde_json::json!("sess-9")),
        ("continue_last", serde_json::json!(true)),
    ];
    for (field, value) in cases {
        let mut body = agent_open_body();
        body["agent"][field] = value;
        let (status, reply) = post_json(&r, "/v1/sessions", &lead, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{field}: {reply}");
        let text = refusal_text(&reply);
        assert!(
            text.starts_with(thegn_core::lead_confine::REFUSAL_PREFIX)
                && text.contains(&format!("`{field}`")),
            "{field}: {reply}"
        );
    }
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
}

/// A Lead may not add per-launch `agent.permissions`: an agent entry with no
/// configured grants would accept the list as its complete allow-list, which
/// is a permission widening the Lead must not perform.
#[tokio::test]
async fn a_lead_agent_open_cannot_add_launch_permissions() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let mut body = agent_open_body();
    body["agent"]["permissions"] = serde_json::json!(["Bash"]);
    let (status, reply) = post_json(&r, "/v1/sessions", &lead, body).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{reply}");
    let text = refusal_text(&reply);
    assert!(
        text.starts_with(thegn_core::lead_confine::REFUSAL_PREFIX)
            && text.contains("`permissions`"),
        "{reply}"
    );
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
}

/// Nothing in the request can lift the confinement: body fields and a
/// caller header are ignored; only the stored label and the listener count.
#[tokio::test]
async fn the_confinement_cannot_be_dropped_by_the_request_body() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let (status, _) = post_json(
        &r,
        "/v1/sessions",
        &lead,
        serde_json::json!({
            "argv": ["/bin/sh"],
            "rows": 24,
            "cols": 80,
            "lead_confined": false,
            "label": "phone",
            "caller": "user",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // The bare `wire --lead` label is confined too.
    let bare = token_with_label(&r, "read,write", "lead".to_string());
    let (status, _) = post_json(
        &r,
        "/v1/sessions",
        &bare,
        serde_json::json!({"argv": ["/bin/sh"], "rows": 24, "cols": 80}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
}

/// Every caller on the Lead listener is confined, whatever its token's label.
#[tokio::test]
async fn the_lead_listener_confines_any_token() {
    let mut r = rig(false);
    r.state.lead_listener = true;
    let write = token(&r, "read,write");
    let (status, _) = post_json(
        &r,
        "/v1/sessions",
        &write,
        serde_json::json!({"argv": ["/bin/sh"], "rows": 24, "cols": 80}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(r.api.calls().is_empty());
}

/// Split, resize, fork, host git and the sandbox-profile pin are refused for
/// a Lead caller even when its scopes would allow them; reads still work.
/// (`sessions.input` is shape-checked instead; see the `lead_input_*` tests.)
#[tokio::test]
async fn lead_refused_verbs_never_reach_the_api() {
    let r = rig(false);
    // Admin too, so the sandbox-profile pin (admin-scoped) cannot pass this
    // test on an ordinary scope refusal: every 403 must be the Lead's.
    let lead = token_with_label(&r, "read,write,git,admin", LEAD_LABEL.to_string());
    for path in [
        "/v1/sessions/s1/split",
        "/v1/sessions/s1/resize",
        "/v1/git/commit",
        "/v1/git/stage",
        "/v1/worktrees/open",
        "/v1/worktrees/sandbox-profile/set",
    ] {
        let body: serde_json::Value = serde_json::from_str(default_body(path)).unwrap();
        let (status, reply) = post_json(&r, path, &lead, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {reply}");
        assert!(
            refusal_text(&reply).starts_with(thegn_core::lead_confine::REFUSAL_PREFIX),
            "{path} must be a Lead refusal, not a scope refusal: {reply}"
        );
    }
    let (status, _) = post_json(
        &r,
        "/v1/sessions/fork",
        &lead,
        serde_json::json!({"session": "s1"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
    assert_eq!(
        call(&r, "GET", "/v1/sessions", Some(&lead)).await,
        StatusCode::OK
    );
}

/// Plain-text Lead input (with Enter) passes the transport and is routed to
/// the daemon's confined path, which proves the session is a Lead worker;
/// never the unconfined one.
#[tokio::test]
async fn lead_input_goes_through_the_confined_path() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let (status, _) = post_json(
        &r,
        "/v1/sessions/w1/input",
        &lead,
        serde_json::json!({"text": "use option 2", "enter": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        r.api.calls(),
        [format!(
            "send_input_confined:{LEAD_LABEL}:w1:use option 2\\r"
        )]
    );
}

/// Escape sequences and other control bytes from the Lead are refused at the
/// transport, audited with the label and session id (never the text), and
/// never reach the API, whether sent as `text` or `b64`.
#[tokio::test]
async fn lead_input_with_control_bytes_is_refused_audited_and_never_dispatched() {
    use base64::Engine as _;
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let bodies = [
        serde_json::json!({"text": "\u{1b}[201~secret"}),
        serde_json::json!({"text": "secret\u{3}"}),
        serde_json::json!({
            "b64": base64::engine::general_purpose::STANDARD.encode(b"secret\x1b]52;c;eA==\x07")
        }),
        serde_json::json!({"text": "x".repeat(thegn_core::lead_input::MAX_LEAD_INPUT_BYTES + 1)}),
        // An unparseable body carries no shape: refused for the Lead too.
        serde_json::json!({}),
    ];
    let count = bodies.len();
    for body in bodies {
        let (status, reply) = post_json(&r, "/v1/sessions/w1/input", &lead, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{reply}");
        assert!(
            refusal_text(&reply).starts_with(thegn_core::lead_confine::REFUSAL_PREFIX),
            "{reply}"
        );
    }
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
    let refused = captured
        .records()
        .into_iter()
        .filter(|m| {
            m.get("capability").map(String::as_str) == Some("sessions.input")
                && m.get("outcome").map(String::as_str) == Some("lead_confined")
        })
        .collect::<Vec<_>>();
    assert_eq!(refused.len(), count, "{refused:?}");
    for rec in &refused {
        assert_eq!(rec.get("label").map(String::as_str), Some(LEAD_LABEL));
        assert_eq!(rec.get("resource").map(String::as_str), Some("w1"));
        assert!(rec.values().all(|v| !v.contains("secret")), "{rec:?}");
    }
}

/// Regression guard: a normal Write token's input (control bytes included)
/// takes the ordinary path, untouched by the Lead rules.
#[tokio::test]
async fn a_normal_write_token_input_is_unaffected() {
    use base64::Engine as _;
    let r = rig(false);
    let write = token(&r, "read,write");
    let (status, _) = post_json(
        &r,
        "/v1/sessions/s1/input",
        &write,
        serde_json::json!({"b64": base64::engine::general_purpose::STANDARD.encode(b"\x1b[A\x03")}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(r.api.calls(), ["send_input"]);
}

/// An API impl that does not record who opened a session types nothing for
/// the Lead.
#[tokio::test]
async fn the_default_confined_input_fails_closed() {
    let api = PluginsStatusApi {
        reply: crate::control::PluginsStatusReply::default(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let caller = crate::control::LeadCaller {
        pairing_id: "p".into(),
        label: LEAD_LABEL.into(),
    };
    let err = api
        .send_input_confined("w1", b"hi".to_vec(), caller)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        crate::control::ControlError::FailedPrecondition(_)
    ));
    assert!(
        err.to_string()
            .contains(thegn_core::lead_confine::REFUSAL_PREFIX)
    );
}

#[tokio::test]
async fn default_session_facts_fails_closed() {
    let api = PluginsStatusApi {
        reply: crate::control::PluginsStatusReply::default(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let err = api.session_facts("s1").await.unwrap_err();
    assert!(matches!(
        &err,
        crate::control::ControlError::FailedPrecondition(message)
            if message == "session facts unavailable"
    ));
}

/// `dispatches.put` from the Lead may record a row but never bind a session.
#[tokio::test]
async fn lead_dispatch_put_may_not_bind_a_session() {
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let row = serde_json::json!({
        "issue_id": "THE-1",
        "worktree_path": "/w/feature",
        "agent_name": "coder",
        "session_id": "s9",
    });
    let (status, _) = post_json(&r, "/v1/dispatches", &lead, row).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(r.api.calls().is_empty());
    let unbound = serde_json::json!({
        "issue_id": "THE-1",
        "worktree_path": "/w/feature",
        "agent_name": "coder",
    });
    let (status, _) = post_json(&r, "/v1/dispatches", &lead, unbound).await;
    assert_ne!(status, StatusCode::FORBIDDEN);
    assert_eq!(r.api.calls(), ["dispatch_put:THE-1:/w/feature:coder:None"]);
}

/// An API impl that cannot prove a Lead worker's sandbox launches nothing.
#[tokio::test]
async fn the_default_confined_open_fails_closed() {
    let api = PluginsStatusApi {
        reply: crate::control::PluginsStatusReply::default(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let caller = crate::control::LeadCaller {
        pairing_id: "p".into(),
        label: LEAD_LABEL.into(),
    };
    let err = api
        .open_confined(OpenSpec::default(), caller)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        crate::control::ControlError::FailedPrecondition(_)
    ));
    assert!(
        err.to_string()
            .contains(thegn_core::lead_confine::REFUSAL_PREFIX)
    );
}

/// THE-4058: a Lead `workers.spawn` leaves one log event with redacted
/// arguments, read back as "opened worker <x>"; a call the daemon then fails is
/// logged as failed with the reply's text, never as done.
#[tokio::test]
async fn a_lead_worker_spawn_is_logged_once_with_redacted_args() {
    use crate::control::lead_audit::captured;
    let mut r = rig(false);
    r.state.lead_listener = true;
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let body = serde_json::json!({
        "env": "cloud", "worktree": "/w/feature", "prompt": "secret plan",
    });
    r.api
        .workers_ok
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (status, reply) = post_json(&r, "/v1/workers/spawn", &lead, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let events = captured::take();
    assert_eq!(events.len(), 1, "{events:?}");
    let event = &events[0];
    assert_eq!(event.label, LEAD_LABEL);
    assert_eq!(event.outcome, "ok");
    assert_eq!(event.refusal, None);
    assert_eq!(
        thegn_core::lead_events::describe(&event.capability, &event.resource, &event.outcome),
        "opened worker feature"
    );
    let args = event.args.as_deref().unwrap();
    assert!(
        args.contains("sha256:") && !args.contains("secret plan"),
        "{args}"
    );

    r.api
        .workers_ok
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let (status, reply) = post_json(&r, "/v1/workers/spawn", &lead, body).await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    let events = captured::take();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].outcome, "error");
    assert_eq!(events[0].refusal, Some(refusal_text(&reply)));
}

/// THE-4058: a refusal is logged with the text the Lead was given, and the
/// reply still reaches it; successful reads and other callers leave no event.
#[tokio::test]
async fn lead_refusals_are_logged_with_their_text_and_other_callers_are_not() {
    use crate::control::lead_audit::captured;
    let r = rig(false);
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let raw = serde_json::json!({"argv": ["/bin/sh"], "rows": 24, "cols": 80});
    let (status, reply) = post_json(&r, "/v1/sessions", &lead, raw.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let events = captured::take();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].capability, "sessions.open");
    assert_eq!(events[0].outcome, "lead_confined");
    let refusal = events[0].refusal.as_deref().unwrap();
    assert!(refusal.starts_with(thegn_core::lead_confine::REFUSAL_PREFIX));
    assert_eq!(refusal, refusal_text(&reply));

    assert_eq!(
        call(&r, "GET", "/v1/sessions", Some(&lead)).await,
        StatusCode::OK
    );
    let write = token(&r, "read,write");
    let (status, _) = post_json(&r, "/v1/sessions", &write, raw).await;
    assert_eq!(status, StatusCode::OK);
    let events = captured::take();
    assert!(events.is_empty(), "{events:?}");
}

/// A field this build does not know may be a precondition a newer client relies
/// on, so a typed Lead request that carries one is refused, never run without it.
#[test]
fn lead_requests_refuse_fields_they_do_not_know() {
    fn refuses<T: serde::de::DeserializeOwned>(body: serde_json::Value) {
        assert!(serde_json::from_value::<T>(body.clone()).is_ok());
        let mut extra = body;
        extra["expected_head"] = "abc".into();
        assert!(
            serde_json::from_value::<T>(extra).is_err(),
            "{} accepts an unknown field",
            std::any::type_name::<T>()
        );
    }
    use serde_json::json;
    use thegn_core::automation_authoring as rules;
    refuses::<rules::LeadRulePut>(json!({"rule": {}}));
    refuses::<rules::LeadRuleRm>(json!({"name": "n"}));
    refuses::<rules::LeadRuleEnable>(json!({"name": "n", "enabled": true}));
    refuses::<rules::AutomationRunsQuery>(json!({}));
    refuses::<thegn_core::notification_query::NotificationsListRequest>(json!({}));
    refuses::<thegn_core::notification_query::NotificationsAckRequest>(json!({"id": 1}));
    refuses::<thegn_core::overview::OverviewRequest>(json!({}));
}
