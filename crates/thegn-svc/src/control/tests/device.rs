//! Device tokens and their policy fence.

use super::*;

#[tokio::test]
async fn device_row_with_corrupt_policy_is_401() {
    let r = rig(true);
    let corrupt = device_token(&r, "phone", Some("{not json"));
    let missing = device_token(&r, "phone", None);

    for token in [&corrupt, &missing] {
        assert_eq!(
            call_as(&r, "GET", "/v1/me", Some(token), None).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            device_call(&r, "GET", "/v1/me", Some(token)).await,
            StatusCode::UNAUTHORIZED,
            "matching Iroh peer must not bypass a missing or corrupt device policy"
        );
        assert_eq!(
            call_as(
                &r,
                "GET",
                "/v1/me",
                Some(token),
                Some(crate::ipc::PeerIdentity::UnixEuid(1000)),
            )
            .await,
            StatusCode::UNAUTHORIZED
        );
    }
}

/// fint-16 review (C): the device worktree fence covered only session verbs.
/// Even with a policy that names them, `git.*` is held to the device's
/// worktrees and the cross-worktree view/event feeds are refused.
#[tokio::test]
async fn device_git_verbs_are_fenced_to_policy_worktrees_and_feeds_are_refused() {
    let r = rig(false);
    let mut policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"]);
    for capability in ["git.status", "git.diff", "views.get", "events"] {
        policy.capabilities.insert(capability.into());
    }
    let phone = device_token(&r, "phone", Some(&policy.to_json().unwrap()));
    for path in [
        "/v1/git/status?worktree=/elsewhere",
        "/v1/git/diff?worktree=/elsewhere",
        "/v1/views/notifications",
    ] {
        assert_eq!(
            device_call(&r, "GET", path, Some(&phone)).await,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    let calls_before = r.api.calls().len();
    let allowed = device_call(&r, "GET", "/v1/git/status?worktree=/work", Some(&phone)).await;
    assert!(
        !matches!(allowed, StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED),
        "a registered worktree passes the fence: {allowed}"
    );
    assert!(
        r.api.calls().len() > calls_before,
        "the allowed call reaches the API"
    );
}

#[tokio::test]
async fn device_token_allowed_verbs_pass() {
    use thegn_core::store::ControlStore;

    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(true);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "lead", Some(&policy));

    // Device labels and the Lead listener do not confine a bearer device token.
    let mut lead_state = r.state.clone();
    lead_state.lead_listener = true;
    let request = Request::builder()
        .method("GET")
        .uri("/v1/me")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let mut request = request;
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(crate::ipc::IpcConnectInfo {
            endpoint: "test-iroh".into(),
            peer: crate::ipc::PeerIdentity::IrohEndpointId(DEVICE_PEER.into()),
        }));
    let response = router(lead_state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        device_call(&r, "GET", "/v1/me", Some(&token)).await,
        StatusCode::OK
    );
    assert_eq!(
        device_call(&r, "GET", "/v1/sessions", Some(&token)).await,
        StatusCode::OK
    );

    // Policy permission does not grant the read scope required by `me`.
    let under_scoped = device_token_with_scopes(&r, "phone-readless", "merge_add", Some(&policy));
    assert_eq!(
        device_call(&r, "GET", "/v1/me", Some(&under_scoped)).await,
        StatusCode::FORBIDDEN
    );
    let records = captured.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(
        records[0].get("outcome").map(String::as_str),
        Some("no_scope")
    );

    // The private pairing-management route never treats a bearer device as
    // the matching Unix peer; tokenless same-UID management remains intact.
    let pairing_id = thegn_core::control::parse_token(&token).unwrap().1.id;
    assert_eq!(
        call_as(
            &r,
            "DELETE",
            &format!("/_local/pairings/{pairing_id}"),
            Some(&token),
            Some(crate::ipc::PeerIdentity::UnixEuid(1000)),
        )
        .await,
        StatusCode::UNAUTHORIZED
    );
    let row =
        r.db.lock()
            .unwrap()
            .pairing_by_id(&thegn_core::control::parse_token(&token).unwrap().1.id)
            .unwrap()
            .unwrap();
    assert_eq!(row.revoked_at, None);
    assert_eq!(
        call_as(
            &r,
            "DELETE",
            &format!("/_local/pairings/{}", row.pairing_id),
            None,
            Some(crate::ipc::PeerIdentity::UnixEuid(1000)),
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(call(&r, "GET", "/v1/me", None).await, StatusCode::OK);
}

/// GET as the device's own bound Iroh peer: a device token presented from any
/// other peer (or none) is a 401 before the device filters under test run.
async fn device_get_json(rig: &Rig, path: &str, bearer: &str) -> (StatusCode, serde_json::Value) {
    get_json_as(
        rig,
        path,
        bearer,
        Some(crate::ipc::PeerIdentity::IrohEndpointId(DEVICE_PEER.into())),
    )
    .await
}

/// POST a JSON body as the device's own bound Iroh peer.
async fn device_post_overview(
    rig: &Rig,
    bearer: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    device_post_json(rig, "/v1/overview", bearer, body).await
}

fn device_session(id: &str, worktree: Option<&str>) -> SessionInfo {
    SessionInfo {
        id: id.into(),
        worktree: worktree.map(str::to_string),
        ..Default::default()
    }
}

fn device_overview_fixture() -> serde_json::Value {
    serde_json::json!({
        "generated_at": 123,
        "worktrees": [
            { "worktree": "/work", "workspace": "/repo" },
            { "worktree": "/other", "workspace": "/other-repo" }
        ],
        "roster": { "stage": [{ "worktree": "/other" }] },
        "merge_queue": [{ "worktree": "/other" }],
        "pr_queue": [{ "worktree": "/other" }],
        "ci_failing": [{ "worktree": "/other" }],
        "approvals_pending": [{ "worktree": "/other" }],
        "notifications": { "unread": 1 },
        "calendar_today": [{ "title": "event" }],
        "partial": ["merge_queue: unavailable"]
    })
}

fn device_policy_json() -> String {
    thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .expect("serialize device policy")
}

#[tokio::test]
async fn device_hello_reports_proto_for_current_and_older_policies() {
    let r = rig(false);
    let older = r#"{"capabilities":["me","overview.get","sessions.list","sessions.snapshot","sessions.wait","sessions.input"],"worktrees":["/work"],"max_input_bytes":4096,"input_agent_panes_only":true}"#;
    for (label, policy) in [
        ("phone", device_policy_json()),
        ("older-phone", older.to_owned()),
    ] {
        let token = device_token(&r, label, Some(&policy));
        let (status, reply) = device_get_json(&r, "/v1/hello", &token).await;
        assert_eq!(status, StatusCode::OK, "{label}: {reply}");
        assert_eq!(reply["proto"], thegn_core::control_wire::PROTO_VERSION);
    }
}

#[tokio::test]
async fn device_list_sessions_only_shows_allowed_worktrees() {
    let r = rig(false);
    *r.api.sessions.lock().unwrap() = vec![
        device_session("a", Some("/work")),
        device_session("b", Some("/work/")),
        device_session("c", Some("/other")),
        device_session("d", Some("/workshop")),
    ];
    let token = device_token(&r, "phone", Some(&device_policy_json()));

    let (status, reply) = device_get_json(&r, "/v1/sessions", &token).await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<&str> = reply["sessions"]
        .as_array()
        .expect("sessions array")
        .iter()
        .map(|session| session["id"].as_str().expect("session id"))
        .collect();
    assert_eq!(ids, ["a", "b"]);
}

#[tokio::test]
async fn device_list_sessions_drops_sessions_without_worktree() {
    let r = rig(false);
    *r.api.sessions.lock().unwrap() = vec![
        device_session("missing", None),
        device_session("blank", Some("  ")),
        device_session("allowed", Some("/work")),
    ];
    let token = device_token(&r, "phone", Some(&device_policy_json()));

    let (status, reply) = device_get_json(&r, "/v1/sessions", &token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["sessions"].as_array().map(Vec::len), Some(1));
    assert_eq!(reply["sessions"][0]["id"], "allowed");
}

#[tokio::test]
async fn device_list_sessions_clears_pid_cwd_recording() {
    let r = rig(false);
    *r.api.sessions.lock().unwrap() = vec![SessionInfo {
        id: "s".into(),
        worktree: Some("/work".into()),
        pid: Some(42),
        cwd: Some("/home/example-host/private".into()),
        recording: Some("/tmp/session.cast".into()),
        forked_from: Some("source-session".into()),
        ..Default::default()
    }];
    let device = device_token(&r, "phone", Some(&device_policy_json()));
    let (status, reply) = device_get_json(&r, "/v1/sessions", &device).await;
    assert_eq!(status, StatusCode::OK);
    let session = &reply["sessions"][0];
    assert!(session["pid"].is_null());
    assert!(session["cwd"].is_null());
    assert!(session["recording"].is_null());
    assert!(session["forked_from"].is_null());

    let ordinary = token(&r, "read");
    let (status, reply) = get_json(&r, "/v1/sessions", &ordinary).await;
    assert_eq!(status, StatusCode::OK);
    let session = &reply["sessions"][0];
    assert_eq!(session["pid"], 42);
    assert_eq!(session["cwd"], "/home/example-host/private");
    assert_eq!(session["recording"], "/tmp/session.cast");
    assert_eq!(session["forked_from"], "source-session");
}

#[tokio::test]
async fn device_overview_only_shows_allowed_worktrees() {
    let r = rig(false);
    *r.api.overview.lock().unwrap() = Some(device_overview_fixture());
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work", "/other"])
        .to_json()
        .expect("serialize device policy");
    let token = device_token(&r, "phone", Some(&policy));

    let (status, reply) = device_post_overview(
        &r,
        &token,
        serde_json::json!({ "workspace": "/other-repo", "limit": 1 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["worktrees"].as_array().map(Vec::len), Some(1));
    assert_eq!(reply["worktrees"][0]["worktree"], "/work");
    assert_eq!(reply["device_filtered"], true);
    assert_eq!(
        *r.api.overview_bodies.lock().unwrap(),
        [serde_json::json!({ "limit": 500 })]
    );
}

#[tokio::test]
async fn device_overview_drops_cross_worktree_sections() {
    let r = rig(false);
    *r.api.overview.lock().unwrap() = Some(device_overview_fixture());
    let token = device_token(&r, "phone", Some(&device_policy_json()));

    let (status, reply) = device_post_overview(&r, &token, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::OK);
    for key in [
        "roster",
        "merge_queue",
        "pr_queue",
        "ci_failing",
        "approvals_pending",
        "notifications",
        "calendar_today",
        "partial",
    ] {
        assert!(reply.get(key).is_none(), "unexpected {key}: {reply}");
    }
}

#[tokio::test]
async fn ordinary_overview_reply_is_unchanged() {
    let r = rig(false);
    let fixture = device_overview_fixture();
    *r.api.overview.lock().unwrap() = Some(fixture.clone());
    // `overview.get` folds in the inbox, so a pairing needs the topic grant.
    let token = read_token_with_topic(&r, true);
    let body = serde_json::json!({ "workspace": "/w", "limit": 3 });
    let request = Request::builder()
        .method("POST")
        .uri("/v1/overview")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let expected = serde_json::to_vec(&fixture).unwrap();
    assert_eq!(bytes.as_ref(), expected.as_slice());
    assert_eq!(*r.api.overview_bodies.lock().unwrap(), [body]);
    assert!(fixture.get("device_filtered").is_none());
}

#[tokio::test]
async fn device_token_open_session_is_403() {
    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));
    let response = device_call_response(&r, "POST", "/v1/sessions", Some(&token), None).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let error: crate::control::ErrorBody = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        error.error,
        "device-policy: sessions.open is not allowed for this device"
    );
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn device_token_kill_session_is_403() {
    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));

    assert_eq!(
        device_call(&r, "DELETE", "/v1/sessions/s1", Some(&token)).await,
        StatusCode::FORBIDDEN
    );
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn device_token_with_admin_scope_still_cannot_issue_pairings() {
    use thegn_core::store::ControlStore;

    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));
    let pairings_before = r.db.lock().unwrap().pairings().unwrap();

    assert_eq!(
        device_call(&r, "POST", "/v1/pairings", Some(&token)).await,
        StatusCode::FORBIDDEN
    );
    assert!(r.api.calls().is_empty());
    assert_eq!(r.db.lock().unwrap().pairings().unwrap(), pairings_before);
}

#[tokio::test]
async fn device_token_input_over_cap_is_403() {
    let r = rig(false);
    place(&r, "s1", Some("/work"), true);
    let mut policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"]);
    policy.max_input_bytes = 512;
    let policy = policy.to_json().unwrap();
    let token = device_token(&r, "phone", Some(&policy));

    // Enter is appended as one carriage-return byte and counts toward the cap.
    let at_cap = serde_json::json!({"text": "x".repeat(511), "enter": true}).to_string();
    assert_eq!(
        device_call_response(
            &r,
            "POST",
            "/v1/sessions/s1/input",
            Some(&token),
            Some(&at_cap)
        )
        .await
        .status(),
        StatusCode::OK
    );

    let over_cap = serde_json::json!({"text": "x".repeat(512), "enter": true}).to_string();
    let response = device_call_response(
        &r,
        "POST",
        "/v1/sessions/s1/input",
        Some(&token),
        Some(&over_cap),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let error: crate::control::ErrorBody = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        error.error,
        "device-policy: sessions.input: input is 513 bytes; this device's limit is 512"
    );
    assert_eq!(r.api.calls(), ["session_facts:s1", "send_input"]);
}

#[tokio::test]
async fn device_refusal_is_audited_with_device_policy_outcome() {
    use thegn_core::store::ControlStore;

    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));
    let pairing_id = thegn_core::control::parse_token(&token).unwrap().1.id;
    let pairings_before = r.db.lock().unwrap().pairings().unwrap();

    assert_eq!(
        device_call(&r, "POST", "/v1/pairings", Some(&token)).await,
        StatusCode::FORBIDDEN
    );

    let records = captured.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(
        records[0].get("pairing_id").map(String::as_str),
        Some(pairing_id.as_str())
    );
    assert_eq!(
        records[0].get("capability").map(String::as_str),
        Some("pairings.issue")
    );
    assert_eq!(
        records[0].get("outcome").map(String::as_str),
        Some("device_policy")
    );
    assert!(r.api.calls().is_empty());
    assert_eq!(r.db.lock().unwrap().pairings().unwrap(), pairings_before);
}

#[tokio::test]
async fn device_snapshot_in_allowed_worktree_is_ok() {
    let r = rig(false);
    place(&r, "s1", Some("/wt-a"), false);
    let token = phone_token(&r);

    assert_eq!(
        device_call(&r, "GET", "/v1/sessions/s1/snapshot", Some(&token)).await,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["session_facts:s1", "snapshot"]);
}

#[tokio::test]
async fn device_snapshot_outside_allowlist_is_403() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    place(&r, "s2", Some("/wt-b"), false);
    let token = phone_token(&r);

    let response =
        device_call_response(&r, "GET", "/v1/sessions/s2/snapshot", Some(&token), None).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let error: crate::control::ErrorBody = serde_json::from_slice(&bytes).unwrap();
    assert!(error.error.starts_with("device-policy: "));
    assert!(error.error.contains("sessions.snapshot"));
    assert_eq!(r.api.calls(), ["session_facts:s2"]);
    let records = captured.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(
        records[0].get("outcome").map(String::as_str),
        Some("device_policy")
    );
    assert_eq!(records[0].get("resource").map(String::as_str), Some("s2"));
}

#[tokio::test]
async fn device_unknown_session_and_forbidden_session_look_the_same() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    place(&r, "s2", Some("/wt-b"), true);
    place(&r, "no_worktree", None, true);
    let token = phone_token(&r);

    let mut expected_audit_targets = Vec::new();
    for (path, method, body) in [
        ("snapshot", "GET", None),
        ("input", "POST", Some(r#"{"text":"hi","enter":true}"#)),
        (
            "wait",
            "POST",
            Some(r#"{"condition":{"kind":"exited"},"timeout_ms":1000}"#),
        ),
    ] {
        for forbidden_id in ["s2", "no_worktree"] {
            let forbidden = device_call_response(
                &r,
                method,
                &format!("/v1/sessions/{forbidden_id}/{path}"),
                Some(&token),
                body,
            )
            .await;
            let unknown = device_call_response(
                &r,
                method,
                &format!("/v1/sessions/nope/{path}"),
                Some(&token),
                body,
            )
            .await;
            assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
            assert_eq!(unknown.status(), forbidden.status());
            let forbidden_body = axum::body::to_bytes(forbidden.into_body(), 64 * 1024)
                .await
                .unwrap();
            let unknown_body = axum::body::to_bytes(unknown.into_body(), 64 * 1024)
                .await
                .unwrap();
            assert_eq!(forbidden_body, unknown_body);
            expected_audit_targets.extend([forbidden_id, "nope"]);
            let records = captured.records();
            for (expected_target, record) in expected_audit_targets
                .iter()
                .rev()
                .take(2)
                .zip(records.iter().rev().take(2))
            {
                assert_eq!(
                    record.get("outcome").map(String::as_str),
                    Some("device_policy")
                );
                assert_eq!(
                    record.get("resource").map(String::as_str),
                    Some(*expected_target)
                );
            }
        }
    }

    // A regex wait must not disclose its condition-specific refusal for an
    // unknown or worktree-forbidden target.
    let regex_body =
        Some(r#"{"condition":{"kind":"output_matches","regex":"x"},"timeout_ms":1000}"#);
    for forbidden_id in ["s2", "no_worktree"] {
        let forbidden = device_call_response(
            &r,
            "POST",
            &format!("/v1/sessions/{forbidden_id}/wait"),
            Some(&token),
            regex_body,
        )
        .await;
        let unknown = device_call_response(
            &r,
            "POST",
            "/v1/sessions/nope/wait",
            Some(&token),
            regex_body,
        )
        .await;
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
        assert_eq!(unknown.status(), forbidden.status());
        let forbidden_body = axum::body::to_bytes(forbidden.into_body(), 64 * 1024)
            .await
            .unwrap();
        let unknown_body = axum::body::to_bytes(unknown.into_body(), 64 * 1024)
            .await
            .unwrap();
        assert_eq!(forbidden_body, unknown_body);
        expected_audit_targets.extend([forbidden_id, "nope"]);
    }

    let records = captured.records();
    assert_eq!(records.len(), expected_audit_targets.len());
    assert!(
        records
            .iter()
            .all(|record| record.get("outcome").map(String::as_str) == Some("device_policy"))
    );
    assert_eq!(
        records
            .iter()
            .map(|record| record
                .get("resource")
                .map(String::as_str)
                .unwrap_or_default())
            .collect::<Vec<_>>(),
        expected_audit_targets
    );
    assert!(
        r.api
            .calls()
            .iter()
            .all(|call| call.starts_with("session_facts:"))
    );
}

#[tokio::test]
async fn device_input_to_agent_pane_is_ok() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    place(&r, "s1", Some("/wt-a"), true);
    let token = phone_token(&r);
    let pairing_id = thegn_core::control::parse_token(&token).unwrap().1.id;

    assert_eq!(
        device_call_response(
            &r,
            "POST",
            "/v1/sessions/s1/input",
            Some(&token),
            Some(r#"{"text":"hi","enter":true}"#),
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["session_facts:s1", "send_input"]);
    let records = captured.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].get("outcome").map(String::as_str), Some("ok"));
    assert_eq!(records[0].get("resource").map(String::as_str), Some("s1"));
    assert_eq!(records[0].get("pairing_id"), Some(&pairing_id));
}

#[tokio::test]
async fn device_input_to_shell_pane_is_403() {
    let r = rig(false);
    place(&r, "s1", Some("/wt-a"), false);
    let token = phone_token(&r);

    let response = device_call_response(
        &r,
        "POST",
        "/v1/sessions/s1/input",
        Some(&token),
        Some(r#"{"text":"hi","enter":true}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let error: crate::control::ErrorBody = serde_json::from_slice(&bytes).unwrap();
    assert!(error.error.contains("may only type into agent panes"));
    assert_eq!(r.api.calls(), ["session_facts:s1"]);
}

#[tokio::test]
async fn device_input_to_shell_pane_is_refused_when_policy_disables_agent_only_input() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    place(&r, "s1", Some("/wt-a"), false);
    let mut policy = thegn_core::device_policy::DevicePolicy::phone_default(["/wt-a"]);
    policy.input_agent_panes_only = false;
    let token = device_token(&r, "phone", Some(&policy.to_json().unwrap()));

    let response = device_call_response(
        &r,
        "POST",
        "/v1/sessions/s1/input",
        Some(&token),
        Some(r#"{"text":"hi","enter":true}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let error: crate::control::ErrorBody = serde_json::from_slice(&bytes).unwrap();
    assert!(error.error.contains("may only type into agent panes"));
    assert_eq!(r.api.calls(), ["session_facts:s1"]);
    let records = captured.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(
        records[0].get("outcome").map(String::as_str),
        Some("device_policy")
    );
    assert_eq!(records[0].get("resource").map(String::as_str), Some("s1"));
}

#[tokio::test]
async fn device_input_outside_allowlist_is_403_and_nothing_is_written() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    place(&r, "s2", Some("/wt-b"), true);
    let token = phone_token(&r);

    assert_eq!(
        device_call_response(
            &r,
            "POST",
            "/v1/sessions/s2/input",
            Some(&token),
            Some(r#"{"text":"hi","enter":true}"#),
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(r.api.calls(), ["session_facts:s2"]);
    let records = captured.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(
        records[0].get("outcome").map(String::as_str),
        Some("device_policy")
    );
    assert_eq!(records[0].get("resource").map(String::as_str), Some("s2"));
}

#[tokio::test]
async fn device_wait_without_timeout_is_refused() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    place(&r, "s1", Some("/wt-a"), false);
    let token = phone_token(&r);

    let response = device_call_response(
        &r,
        "POST",
        "/v1/sessions/s1/wait",
        Some(&token),
        Some(r#"{"condition":{"kind":"exited"}}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let error: crate::control::ErrorBody = serde_json::from_slice(&bytes).unwrap();
    assert!(error.error.contains("timeout_ms"));
    assert_eq!(r.api.calls(), ["session_facts:s1"]);
    let records = captured.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(
        records[0].get("outcome").map(String::as_str),
        Some("device_policy")
    );
    assert_eq!(records[0].get("resource").map(String::as_str), Some("s1"));
}

#[tokio::test]
async fn device_wait_timeout_is_clamped() {
    let r = rig(false);
    place(&r, "s1", Some("/wt-a"), false);
    let token = phone_token(&r);

    for (timeout_ms, expected) in [(600_000, Some(30_000)), (5_000, Some(5_000))] {
        let body =
            serde_json::json!({"condition":{"kind":"exited"},"timeout_ms":timeout_ms}).to_string();
        assert_eq!(
            device_call_response(
                &r,
                "POST",
                "/v1/sessions/s1/wait",
                Some(&token),
                Some(&body),
            )
            .await
            .status(),
            StatusCode::OK
        );
        assert_eq!(r.api.wait_timeouts.lock().unwrap().last(), Some(&expected));
    }
}

#[tokio::test]
async fn device_wait_negative_timeout_is_clamped_to_zero() {
    let r = rig(false);
    place(&r, "s1", Some("/wt-a"), false);
    let token = phone_token(&r);

    assert_eq!(
        device_call_response(
            &r,
            "POST",
            "/v1/sessions/s1/wait",
            Some(&token),
            Some(r#"{"condition":{"kind":"exited"},"timeout_ms":-5000}"#),
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(*r.api.wait_timeouts.lock().unwrap(), [Some(0)]);
}

#[tokio::test]
async fn device_wait_output_matches_is_403() {
    let r = rig(false);
    place(&r, "s1", Some("/wt-a"), false);
    let token = phone_token(&r);

    let response = device_call_response(
        &r,
        "POST",
        "/v1/sessions/s1/wait",
        Some(&token),
        Some(r#"{"condition":{"kind":"output_matches","regex":"needle"},"timeout_ms":1000}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let error: crate::control::ErrorBody = serde_json::from_slice(&bytes).unwrap();
    assert!(error.error.contains("output_matches"));
    assert_eq!(r.api.calls(), ["session_facts:s1"]);
}

#[tokio::test]
async fn ordinary_token_snapshot_does_not_call_session_facts() {
    let r = rig(false);
    let token = token(&r, "read");

    assert_eq!(
        call(&r, "GET", "/v1/sessions/s1/snapshot", Some(&token)).await,
        StatusCode::OK
    );
    assert!(
        !r.api
            .calls()
            .iter()
            .any(|call| call.starts_with("session_facts:"))
    );
    assert_eq!(
        call_response(
            &r,
            "POST",
            "/v1/sessions/s1/wait",
            Some(&token),
            Some(r#"{"condition":{"kind":"exited"}}"#),
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(*r.api.wait_timeouts.lock().unwrap(), [None]);
}

#[tokio::test]
async fn device_token_from_tcp_is_401() {
    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));
    let response = call_response(&r, "GET", "/v1/me", Some(&token), None).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response_body: crate::control::ErrorBody = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let unknown = call_response(&r, "GET", "/v1/me", Some("tgc1_garbage"), None).await;
    assert_eq!(unknown.status(), StatusCode::UNAUTHORIZED);
    let unknown_body: crate::control::ErrorBody = serde_json::from_slice(
        &axum::body::to_bytes(unknown.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();

    assert_eq!(
        response_body.code,
        crate::control::ControlErrorCode::Unauthorized
    );
    assert_eq!(response_body.error, "invalid or revoked token");
    assert_eq!(response_body.code, unknown_body.code);
    assert_eq!(response_body.error, unknown_body.error);
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn device_token_from_unix_socket_is_401_even_with_local_admin_off() {
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    for local_admin in [false, true] {
        let r = rig(local_admin);
        let token = device_token(&r, "phone", Some(&policy));
        assert_eq!(
            call_as(
                &r,
                "GET",
                "/v1/me",
                Some(&token),
                Some(crate::ipc::PeerIdentity::UnixEuid(1000)),
            )
            .await,
            StatusCode::UNAUTHORIZED,
            "local_admin={local_admin}"
        );
    }
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn device_token_from_other_iroh_peer_is_401() {
    use crate::control::iroh::{bind_direct, direct_address, serve};
    use thegn_core::store::ControlStore;

    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));
    let bound_client = bind_direct([7; 32]).await.unwrap();
    let mut row =
        r.db.lock()
            .unwrap()
            .pairing_by_id(&thegn_core::control::parse_token(&token).unwrap().1.id)
            .unwrap()
            .unwrap();
    row.bound_peer = Some(bound_client.id().to_string());
    r.db.lock().unwrap().put_pairing(&row).unwrap();

    let endpoint = bind_direct([9; 32]).await.unwrap();
    let address = direct_address(&endpoint).unwrap();
    let server = tokio::spawn(serve(endpoint, r.state));

    async fn request(
        client: &iroh::Endpoint,
        address: &iroh::EndpointAddr,
        token: &str,
    ) -> (u16, String) {
        let connection = client
            .connect(address.clone(), crate::control::iroh::CONTROL_ALPN)
            .await
            .unwrap();
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        let request = format!(
            "GET /v1/me HTTP/1.1\r\nHost: thegn-daemon\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        );
        send.write_all(request.as_bytes()).await.unwrap();
        // Do not finish `send` yet: the server does not allow HTTP half-close,
        // so an early EOF can abort the request before it is answered.
        // `Connection: close` ends the read.
        let response = recv.read_to_end(64 * 1024).await.unwrap();
        let response = String::from_utf8(response).unwrap();
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        let status = headers
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap()
            .parse()
            .unwrap();
        (status, body.to_owned())
    }

    let (bound_status, _) = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        request(&bound_client, &address, &token),
    )
    .await
    .expect("bound Iroh request finishes within its timeout");
    assert_eq!(bound_status, StatusCode::OK.as_u16());

    let other_client = bind_direct([8; 32]).await.unwrap();
    assert_ne!(bound_client.id(), other_client.id());
    let (other_status, other_body) = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        request(&other_client, &address, &token),
    )
    .await
    .expect("other-peer Iroh request finishes within its timeout");
    assert_eq!(other_status, StatusCode::UNAUTHORIZED.as_u16());
    let other_error: crate::control::ErrorBody = serde_json::from_str(&other_body).unwrap();
    assert_eq!(other_error.error, "invalid or revoked token");

    bound_client.close().await;
    other_client.close().await;
    server.abort();
}

#[tokio::test]
async fn peer_mismatch_does_not_slide_device_expiry() {
    use thegn_core::store::ControlStore;

    let mut r = rig(false);
    r.state.device_token_idle_secs = 30 * 86_400;
    r.state.device_token_max_secs = 90 * 86_400;
    let created_at = crate::control::http::now_ms() - 20 * 86_400_000;
    let expires_at = created_at + 30 * 86_400_000;
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"]);
    let mut minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read"),
        "phone",
        None,
        Some(expires_at),
        created_at,
    );
    minted.row.device_kind = Some("phone".into());
    minted.row.device_policy = Some(policy.to_json().unwrap());
    minted.row.bound_peer = Some(DEVICE_PEER.into());
    r.db.lock().unwrap().put_pairing(&minted.row).unwrap();

    assert_eq!(
        call_as(
            &r,
            "GET",
            "/v1/me",
            Some(&minted.token),
            Some(crate::ipc::PeerIdentity::IrohEndpointId(
                "other-peer".into()
            )),
        )
        .await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        r.db.lock()
            .unwrap()
            .pairing_by_id(&minted.row.pairing_id)
            .unwrap()
            .unwrap()
            .expires_at,
        Some(expires_at),
        "a foreign transport peer must not slide a bound device token"
    );

    assert_eq!(
        device_call(&r, "GET", "/v1/me", Some(&minted.token)).await,
        StatusCode::OK
    );
    let slid =
        r.db.lock()
            .unwrap()
            .pairing_by_id(&minted.row.pairing_id)
            .unwrap()
            .unwrap()
            .expires_at
            .unwrap();
    assert!(slid > expires_at, "matching peer slides the idle expiry");
}

#[tokio::test]
async fn device_token_from_bound_peer_is_ok() {
    use thegn_core::store::ControlStore;

    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));
    assert_eq!(
        device_call(&r, "GET", "/v1/me", Some(&token)).await,
        StatusCode::OK
    );
    assert_eq!(
        device_call(&r, "GET", "/v1/sessions", Some(&token)).await,
        StatusCode::OK
    );

    let unbound = device_token(&r, "unbound-phone", Some(&policy));
    let pairing_id = thegn_core::control::parse_token(&unbound).unwrap().1.id;
    let mut row =
        r.db.lock()
            .unwrap()
            .pairing_by_id(&pairing_id)
            .unwrap()
            .unwrap();
    row.bound_peer = None;
    r.db.lock().unwrap().put_pairing(&row).unwrap();
    assert_eq!(
        device_call(&r, "GET", "/v1/me", Some(&unbound)).await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn peer_mismatch_is_audited_with_pairing_id() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));
    let pairing_id = thegn_core::control::parse_token(&token).unwrap().1.id;

    assert_eq!(
        call_as(
            &r,
            "GET",
            "/v1/me",
            Some(&token),
            Some(crate::ipc::PeerIdentity::IrohEndpointId(
                "other-peer".into()
            )),
        )
        .await,
        StatusCode::UNAUTHORIZED
    );

    let records = captured.records();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(
        records[0].get("pairing_id").map(String::as_str),
        Some(pairing_id.as_str())
    );
    assert_eq!(
        records[0].get("outcome").map(String::as_str),
        Some("device_policy")
    );
    assert_eq!(records[0].get("capability").map(String::as_str), Some("me"));
}

#[tokio::test]
async fn ordinary_token_is_untouched_by_device_policy() {
    let r = rig(false);
    let ordinary = token(&r, "read,admin");

    assert_eq!(
        call(&r, "GET", "/v1/me", Some(&ordinary)).await,
        StatusCode::OK
    );
    assert_eq!(
        call(&r, "POST", "/v1/pairings", Some(&ordinary)).await,
        StatusCode::OK
    );
}

/// Walks every authenticated row of `routes::ROUTES` with a phone device
/// token that holds every scope, presented from its bound peer. Each refusal
/// must therefore come from device policy, and the set of capabilities that
/// get past the device check must equal the policy exactly. Expectations are
/// derived from the route table and the policy, never a hand-written list, so
/// a new route that forgets device rules fails here.
#[tokio::test]
async fn device_token_route_sweep_allows_exactly_the_policy() {
    use std::collections::BTreeSet;
    use thegn_core::device_policy::{DevicePolicy, PHONE_CAPABILITIES, REFUSAL_PREFIX};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    fn fill(template: &str) -> String {
        let mut out = String::new();
        let mut rest = template;
        while let Some(open) = rest.find('{') {
            let close = open + rest[open..].find('}').expect("balanced template");
            out.push_str(&rest[..open]);
            out.push_str(match &rest[open + 1..close] {
                "s" | "encoded" => "s1",
                _ => "1",
            });
            rest = &rest[close + 1..];
        }
        out.push_str(rest);
        out
    }

    // Query strings and bodies that parse, so a handler's `Query`/`Json`
    // extractor (which runs before the auth check) lets the request reach
    // device policy instead of answering 400/422 first.
    fn sweep_query(path: &str) -> &'static str {
        if path.ends_with("/attach") {
            "?client_id=c"
        } else if path.ends_with("/sessions/search") {
            "?query=x"
        } else if path.ends_with("/ci/logs") {
            "?run=1&job=1"
        } else if path.ends_with("/v1/pr_queue") {
            "?repo=/r"
        } else if path.ends_with("/calendar/events") {
            "?from=2026-01-01&to=2026-01-02"
        } else if path.ends_with("/env/status")
            || path.ends_with("/git/status")
            || path.ends_with("/git/diff")
            || path.ends_with("/v1/bindings")
            || path.ends_with("/merge/list")
            || path.ends_with("/sandbox-profile")
        {
            "?worktree=/w"
        } else {
            ""
        }
    }

    fn sweep_body(path: &str) -> &'static str {
        if path.ends_with("/wait") {
            r#"{"condition":{"kind":"exited"},"timeout_ms":1000}"#
        } else if path.ends_with("/sessions/fork") {
            r#"{"session":"s1"}"#
        } else if path.ends_with("/approvals/answer") {
            r#"{"notification_id":1,"decision":"approve"}"#
        } else if path.ends_with("/layout/apply") {
            r#"{"session_id":"s1","expected_epoch":"e","base_revision":0,"operation_id":"o","operations":[]}"#
        } else if path.ends_with("/zones/assign") {
            r#"{"repo":"r"}"#
        } else if path.ends_with("/editor/open") {
            r#"{"worktree":"/w"}"#
        } else if path.ends_with("/comment") {
            r#"{"body":"b"}"#
        } else if path.ends_with("/v1/dispatches") {
            r#"{"issue_id":"i","worktree_path":"/w","agent_name":"a"}"#
        } else if path.ends_with("/status") && path.contains("/dispatches/") {
            r#"{"status":"done"}"#
        } else if path.ends_with("/report") || path.ends_with("/note") {
            r#"{"text":"t","token":"k"}"#
        } else if path.ends_with("/automations/test") {
            r#"{"rule":"r","event":{}}"#
        } else if path.ends_with("/tools/run") {
            r#"{"name":"n"}"#
        } else if path.ends_with("/placement/inspect") {
            r#"{"worktree":"/w"}"#
        } else if path.ends_with("/actions/invoke") {
            r#"{"id":"a"}"#
        } else if path.ends_with("/launch/open") {
            r#"{"id":"l","worktree":"/w","rows":24,"cols":80}"#
        } else if path.ends_with("/git/unstage") {
            r#"{"worktree":"/w","paths":["f"]}"#
        } else if path.ends_with("/git/discard") {
            r#"{"worktree":"/w","files":[],"confirm":"c"}"#
        } else if path.ends_with("/git/stage-lines") {
            r#"{"worktree":"/w","path":"f","target":"unstaged","diff_id":"d","hunks":[]}"#
        } else if path.ends_with("/search/query") {
            r#"{"worktree":"/w","query":"q"}"#
        } else if path.ends_with("/search/replace") {
            r#"{"worktree":"/w","query":"q","replacement":"r"}"#
        } else if path.ends_with("/ci/rerun") {
            r#"{"worktree":"/w","run_id":"1","scope":"all"}"#
        } else if path.ends_with("/ci/cancel") {
            r#"{"worktree":"/w","run_id":"1"}"#
        } else if path.ends_with("/ci/trigger") {
            r#"{"worktree":"/w","workflow":"ci"}"#
        } else {
            default_body(path)
        }
    }

    let r = rig(false);
    place(&r, "s1", Some("/work"), true);
    let policy = DevicePolicy::phone_default(["/work"]);
    let policy_json = policy.to_json().unwrap();
    let token = device_token_with_scopes(
        &r,
        "phone",
        "read,write,git,merge_add,exec,admin",
        Some(&policy_json),
    );
    let bound_peer = crate::ipc::PeerIdentity::IrohEndpointId("device-peer".into());

    // One real socket for WebSocket routes: their handlers take
    // `WebSocketUpgrade` as an extractor, so a oneshot request never reaches
    // the auth check. Every connection carries the bound peer.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    let ws_peer = bound_peer.clone();
    let ws_app = router(r.state.clone()).layer(axum::middleware::map_request(
        move |mut req: axum::extract::Request| {
            let peer = ws_peer.clone();
            async move {
                req.extensions_mut().insert(axum::extract::ConnectInfo(
                    crate::ipc::IpcConnectInfo {
                        endpoint: "test".into(),
                        peer,
                    },
                ));
                req
            }
        },
    ));
    let ws_server = tokio::spawn(async move {
        let _ = axum::serve(listener, ws_app).await;
    });

    let mut table: Vec<(&str, &str, String, u16)> = Vec::new();
    let mut bad: Vec<String> = Vec::new();
    let mut passed: BTreeSet<&str> = BTreeSet::new();
    for route in crate::control::routes::ROUTES
        .iter()
        .filter(|r| !r.caps.is_empty())
    {
        for cap in route.caps {
            let allowed = policy.capabilities.contains(*cap);
            // The SSE alias of `events.subscribe` has no API_CALLS row of its
            // own (the generic client names the WebSocket path); it is a GET.
            let method = crate::control::routes::API_CALLS
                .iter()
                .find(|(c, _, p)| c == cap && *p == route.path)
                .map(|(_, m, _)| *m)
                .or_else(|| route.path.ends_with("/sse").then_some("GET"))
                .unwrap_or_else(|| panic!("{cap}: no API_CALLS row at {}", route.path));
            let path = format!("{}{}", fill(route.path), sweep_query(route.path));
            let (status, error) = if method == "WS" {
                let mut request = format!("ws://{ws_addr}{path}")
                    .into_client_request()
                    .unwrap();
                request
                    .headers_mut()
                    .insert("authorization", format!("Bearer {token}").parse().unwrap());
                match tokio_tungstenite::connect_async(request).await {
                    Ok((mut stream, response)) => {
                        let _ = stream.close(None).await;
                        (response.status().as_u16(), (String::new(), None))
                    }
                    Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                        let error = response
                            .body()
                            .as_deref()
                            .and_then(|b| {
                                serde_json::from_slice::<crate::control::ErrorBody>(b).ok()
                            })
                            .map_or((String::new(), None), |e| (e.error, Some(e.code)));
                        (response.status().as_u16(), error)
                    }
                    Err(e) => panic!("{cap}: websocket handshake failed: {e}"),
                }
            } else {
                let mut req = Request::builder()
                    .method(method)
                    .uri(&path)
                    .header("authorization", format!("Bearer {token}"));
                let mut req = if method == "POST" {
                    req = req.header("content-type", "application/json");
                    req.body(Body::from(sweep_body(route.path))).unwrap()
                } else {
                    req.body(Body::empty()).unwrap()
                };
                req.extensions_mut().insert(axum::extract::ConnectInfo(
                    crate::ipc::IpcConnectInfo {
                        endpoint: "test".into(),
                        peer: bound_peer.clone(),
                    },
                ));
                let response = router(r.state.clone()).oneshot(req).await.unwrap();
                let status = response.status().as_u16();
                let error = if status >= 400 {
                    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                        .await
                        .unwrap();
                    serde_json::from_slice::<crate::control::ErrorBody>(&body)
                        .map_or((String::new(), None), |e| (e.error, Some(e.code)))
                } else {
                    (String::new(), None)
                };
                (status, error)
            };
            table.push((cap, method, path.clone(), status));
            if allowed {
                let reached_handler = match *cap {
                    "overview.get" => {
                        status == 501
                            && error.1 == Some(crate::control::ControlErrorCode::Unimplemented)
                    }
                    "me" | "hello" | "sessions.list" | "sessions.snapshot" | "sessions.wait"
                    | "sessions.input" => (200..300).contains(&status),
                    _ => false,
                };
                if reached_handler {
                    passed.insert(cap);
                } else {
                    bad.push(format!(
                        "{cap} {method} {path}: allowed request did not reach its expected handler response, got {status} ({:?})",
                        error.0
                    ));
                }
            } else if status != 403 || !error.0.starts_with(REFUSAL_PREFIX) {
                bad.push(format!(
                    "{cap} {method} {path}: refused by policy but got {status} ({:?})",
                    error.0
                ));
            }
        }
    }
    ws_server.abort();

    assert!(bad.is_empty(), "{bad:#?}\nfull sweep: {table:#?}");
    let expected: BTreeSet<&str> = PHONE_CAPABILITIES.iter().copied().collect();
    assert_eq!(passed, expected, "full sweep: {table:#?}");
}

#[tokio::test]
async fn device_me_reports_expiry_fields() {
    use thegn_core::store::ControlStore;

    let (mut r, store) = counting_rig(false);
    r.state.device_token_idle_secs = 30 * 86_400;
    r.state.device_token_max_secs = 90 * 86_400;
    let created_at = crate::control::http::now_ms() - 30 * 86_400_000 + 60_000;
    let expires_at = created_at + 30 * 86_400_000;
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"]);
    let mut minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read"),
        "phone",
        None,
        Some(expires_at),
        created_at,
    );
    minted.row.device_kind = Some("phone".into());
    minted.row.device_policy = Some(policy.to_json().unwrap());
    minted.row.bound_peer = Some(DEVICE_PEER.into());
    store.lock().unwrap().put_pairing(&minted.row).unwrap();

    let response = device_call_response(&r, "GET", "/v1/me", Some(&minted.token), None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let stored_expiry = store
        .lock()
        .unwrap()
        .pairing_by_id(&minted.row.pairing_id)
        .unwrap()
        .unwrap()
        .expires_at
        .unwrap();
    assert!(stored_expiry > expires_at);
    assert_eq!(body["expires_at"], stored_expiry);
    assert_eq!(body["hard_expires_at"], created_at + 90 * 86_400_000);
    assert_eq!(
        store.lock().unwrap().auth_reads(),
        1,
        "a device HTTP request reads its pairing row once"
    );
}

#[tokio::test]
async fn device_me_includes_policy_summary() {
    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy {
        capabilities: ["me".to_owned(), "overview.get".to_owned()]
            .into_iter()
            .collect(),
        worktrees: vec!["/w/a/".into(), "/w/b".into()],
        workspaces: Vec::new(),
        max_input_bytes: 1_500,
        input_agent_panes_only: false,
    };
    let token = device_token(&r, "tablet", Some(&policy.to_json().unwrap()));

    let (status, body) = get_json_as(
        &r,
        "/v1/me",
        &token,
        Some(crate::ipc::PeerIdentity::IrohEndpointId(DEVICE_PEER.into())),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["device"]["kind"], "phone");
    assert_eq!(
        body["device"]["capabilities"],
        serde_json::json!(&policy.capabilities)
    );
    assert_eq!(
        body["device"]["worktrees"],
        serde_json::json!(["/w/a/", "/w/b"])
    );
    assert_eq!(body["device"]["workspaces"], serde_json::json!([]));
    assert_eq!(body["device"]["max_input_bytes"], policy.max_input_bytes);
    assert_eq!(
        body["device"]["input_agent_panes_only"],
        policy.input_agent_panes_only
    );
    let mut keys = body["device"]
        .as_object()
        .expect("device summary is an object")
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "capabilities",
            "input_agent_panes_only",
            "kind",
            "max_input_bytes",
            "workspaces",
            "worktrees",
        ]
    );
    assert!(body.get("expires_at").is_some());
    assert!(body.get("hard_expires_at").is_some());
}

#[tokio::test]
async fn ordinary_me_has_no_device_key() {
    let r = rig(false);
    let bearer = token(&r, "read");
    let (status, body) = get_json(&r, "/v1/me", &bearer).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.get("device").is_none());

    let admin = rig(true);
    let (status, body) = dispatch_owner(admin.state.clone(), "me", "GET", "/v1/me", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.get("device").is_none());
}

/// fint-14 review: the THE-3149 peer binding refuses a copied device bearer,
/// and that refusal must come before the idle-expiry slide. Otherwise every
/// request from the wrong peer would keep the phone's token alive.
#[tokio::test]
async fn peer_mismatched_device_request_does_not_slide_expiry() {
    use thegn_core::store::ControlStore;

    let (mut r, store) = counting_rig(false);
    r.state.device_token_idle_secs = 30 * 86_400;
    r.state.device_token_max_secs = 90 * 86_400;
    // Well under half the idle window remains, so a matching request slides.
    let created_at = crate::control::http::now_ms() - 30 * 86_400_000 + 60_000;
    let expires_at = created_at + 30 * 86_400_000;
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"]);
    let mut minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read"),
        "phone",
        None,
        Some(expires_at),
        created_at,
    );
    minted.row.device_kind = Some("phone".into());
    minted.row.device_policy = Some(policy.to_json().unwrap());
    minted.row.bound_peer = Some(DEVICE_PEER.into());
    store.lock().unwrap().put_pairing(&minted.row).unwrap();
    let stored = || {
        store
            .lock()
            .unwrap()
            .pairing_by_id(&minted.row.pairing_id)
            .unwrap()
            .unwrap()
            .expires_at
    };

    for peer in [
        None,
        Some(crate::ipc::PeerIdentity::IrohEndpointId(
            "other-peer".into(),
        )),
        Some(crate::ipc::PeerIdentity::UnixEuid(1000)),
    ] {
        let before = store.lock().unwrap().auth_reads();
        let (status, _) = get_json_as(&r, "/v1/me", &minted.token, peer.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{peer:?}");
        assert_eq!(
            store.lock().unwrap().auth_reads() - before,
            1,
            "{peer:?} read count"
        );
        assert_eq!(stored(), Some(expires_at), "{peer:?} moved expires_at");
    }

    // The bound peer still slides it (the test above is not vacuous).
    let before = store.lock().unwrap().auth_reads();
    let (status, _) = get_json_as(
        &r,
        "/v1/me",
        &minted.token,
        Some(crate::ipc::PeerIdentity::IrohEndpointId(DEVICE_PEER.into())),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        store.lock().unwrap().auth_reads() - before,
        1,
        "a bound-peer device request reads its pairing row once"
    );
    assert!(stored().unwrap() > expires_at);
}

/// A legacy device row (NULL `expires_at`) still resolves through
/// `pairing_for_auth`; both stream liveness re-checks must apply the same
/// hard cap request auth does.
#[tokio::test]
async fn stream_liveness_checks_hold_legacy_devices_to_the_hard_cap() {
    use thegn_core::store::ControlStore;

    let mut r = rig(false);
    r.state.device_token_idle_secs = 30;
    r.state.device_token_max_secs = 90;
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"]);
    let mint_at = |created_at: i64| {
        let mut minted = auth::mint(
            TokenKind::Control,
            ScopeSet::parse("read"),
            "phone",
            None,
            None,
            created_at,
        );
        minted.row.device_kind = Some("phone".into());
        minted.row.device_policy = Some(policy.to_json().unwrap());
        minted.row.bound_peer = Some(DEVICE_PEER.into());
        r.db.lock().unwrap().put_pairing(&minted.row).unwrap();
        let ctx = auth::verify(&*r.db.lock().unwrap(), &minted.token, created_at)
            .expect("device verifies");
        assert!(ctx.device.is_some());
        ctx
    };
    let now = crate::control::http::now_ms();
    let fresh = mint_at(now - 1_000);
    let capped = mint_at(now - 90_000);

    assert!(crate::control::http::pairing_is_live(&r.state, &fresh).await);
    assert!(
        !crate::control::http::pairing_is_live(&r.state, &capped).await,
        "the one-shot re-check must apply the hard cap"
    );
    assert!(crate::control::stream_guard::still_authorised(
        &r.state.store,
        &fresh,
        crate::control::http::now_ms(),
        r.state.device_token_max_secs
    ));
    assert!(!crate::control::stream_guard::still_authorised(
        &r.state.store,
        &capped,
        crate::control::http::now_ms(),
        r.state.device_token_max_secs
    ));
}

#[tokio::test]
async fn legacy_device_at_hard_cap_is_unauthorized() {
    use thegn_core::store::ControlStore;

    let mut r = rig(false);
    r.state.device_token_idle_secs = 30;
    r.state.device_token_max_secs = 90;
    let created_at = crate::control::http::now_ms() - 90_000;
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"]);
    let mut minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read"),
        "phone",
        None,
        None,
        created_at,
    );
    minted.row.device_kind = Some("phone".into());
    minted.row.device_policy = Some(policy.to_json().unwrap());
    r.db.lock().unwrap().put_pairing(&minted.row).unwrap();

    let (status, _) = get_json(&r, "/v1/me", &minted.token).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        r.db.lock()
            .unwrap()
            .pairing_by_id(&minted.row.pairing_id)
            .unwrap()
            .unwrap()
            .expires_at,
        None
    );
}

#[tokio::test]
async fn device_deadline_above_new_cap_is_unauthorized_at_cap() {
    use thegn_core::store::ControlStore;

    let mut r = rig(false);
    r.state.device_token_idle_secs = 30;
    r.state.device_token_max_secs = 90;
    let created_at = crate::control::http::now_ms() - 90_000;
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"]);
    let mut minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read"),
        "phone",
        None,
        Some(created_at + 7 * 86_400_000),
        created_at,
    );
    minted.row.device_kind = Some("phone".into());
    minted.row.device_policy = Some(policy.to_json().unwrap());
    r.db.lock().unwrap().put_pairing(&minted.row).unwrap();

    let (status, _) = get_json(&r, "/v1/me", &minted.token).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn ordinary_me_reply_is_unchanged() {
    let r = rig(false);
    let bearer = token(&r, "read");
    let (status, body) = get_json(&r, "/v1/me", &bearer).await;
    assert_eq!(status, StatusCode::OK);
    let mut keys = body
        .as_object()
        .expect("me response is an object")
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>();
    keys.sort_unstable();
    assert_eq!(keys, vec!["label", "pairing_id", "scopes"]);
}

fn pending_approval(id: i64, worktree: &str, description: &str) -> serde_json::Value {
    serde_json::json!({
        "issue_id": "local:fixture",
        "stage": "code",
        "commit_sha": "0123456789abcdef",
        "worktree": worktree,
        "requested_at": 1,
        "notification_id": id,
        "message": "approve?",
        "description": description,
    })
}

#[tokio::test]
async fn device_approvals_list_is_filtered() {
    let r = rig(false);
    *r.api.approvals_pending.lock().unwrap() = serde_json::json!([
        pending_approval(1, "/work", ""),
        pending_approval(2, "/other", ""),
        pending_approval(3, "", "")
    ]);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .with_approvals()
        .to_json()
        .unwrap();
    let phone = device_token_with_scopes(&r, "phone", "read,write", Some(&policy));
    let (status, body) =
        device_post_json(&r, "/v1/approvals/list", &phone, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["approvals"], serde_json::json!([]));
    assert_eq!(body["pending"].as_array().unwrap().len(), 1);
    assert_eq!(body["pending"][0]["notification_id"], 1);
    let ordinary = token(&r, "write");
    let (status, body) =
        post_json(&r, "/v1/approvals/list", &ordinary, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["approvals"].as_array().unwrap().len(), 1);
    assert_eq!(body["pending"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn device_answer_outside_allowlist_is_403() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    *r.api.approvals_pending.lock().unwrap() =
        serde_json::json!([pending_approval(2, "/other", "Verified change summary")]);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .with_approvals()
        .to_json()
        .unwrap();
    let phone = device_token_with_scopes(&r, "phone", "read,write", Some(&policy));
    let (status, body) = device_post_json(
        &r,
        "/v1/approvals/answer",
        &phone,
        serde_json::json!({"notification_id":2,"decision":"approve"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        refusal_text(&body).contains("not allowed for this device"),
        "{body}"
    );
    assert!(
        !r.api
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("approvals_answer:"))
    );
    assert!(
        captured
            .records()
            .iter()
            .any(
                |record| record.get("capability").map(String::as_str) == Some("approvals.answer")
                    && record.get("outcome").map(String::as_str) == Some("device_policy")
            )
    );
    assert!(
        !captured
            .records()
            .iter()
            .any(
                |record| record.get("capability").map(String::as_str) == Some("approvals.answer")
                    && record.get("outcome").map(String::as_str) == Some("ok")
                    && record.get("resource").map(String::as_str) == Some("notification:2")
            )
    );
    let (status, _) = device_post_json(
        &r,
        "/v1/approvals/answer",
        &phone,
        serde_json::json!({"notification_id":999,"decision":"approve"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let ordinary = token(&r, "write");
    let (status, _) = post_json(
        &r,
        "/v1/approvals/answer",
        &ordinary,
        serde_json::json!({"notification_id":2,"decision":"approve"}),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
    let no_answer_policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let no_answer =
        device_token_with_scopes(&r, "phone-readonly", "read,write", Some(&no_answer_policy));
    let (status, _) = device_post_json(
        &r,
        "/v1/approvals/answer",
        &no_answer,
        serde_json::json!({"notification_id":2,"decision":"approve"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn approvals_redeem_still_requires_signed_inbox() {
    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"]);
    let mut policy = policy;
    policy.capabilities.insert("approvals.redeem".into());
    let policy = policy.to_json().unwrap();
    let phone = device_token_with_scopes(&r, "phone", "read,write", Some(&policy));
    let (status, body) = device_post_json(
        &r,
        "/v1/approvals/redeem",
        &phone,
        serde_json::json!({ "nonce": "phone-nonce", "decision": "approve" }),
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED);
    assert!(refusal_text(&body).contains("signed push inbox"), "{body}");
    assert!(!r.api.calls().iter().any(|call| call == "approvals_redeem"));
}

#[tokio::test]
async fn device_answer_is_audited() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    *r.api.approvals_pending.lock().unwrap() =
        serde_json::json!([pending_approval(9, "/work", "Verified change summary")]);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .with_approvals()
        .to_json()
        .unwrap();
    let phone = device_token_with_scopes(&r, "phone", "read,write", Some(&policy));
    let (status, _) = device_post_json(
        &r,
        "/v1/approvals/answer",
        &phone,
        serde_json::json!({"notification_id":9,"decision":"approve"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        r.api
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.as_str()
                == format!(
                    "approvals_answer:device:{}:9",
                    thegn_core::control::parse_token(&phone).unwrap().1.id
                ))
            .count(),
        1
    );
    let successes = captured.records().into_iter().filter(|record| {
        record.get("capability").map(String::as_str) == Some("approvals.answer")
            && record.get("outcome").map(String::as_str) == Some("ok")
            && record.get("resource").map(String::as_str) == Some("notification:9")
    });
    assert_eq!(successes.count(), 1);
    let read_only = device_token_with_scopes(&r, "phone-read", "read", Some(&policy));
    let (status, _) = device_post_json(
        &r,
        "/v1/approvals/answer",
        &read_only,
        serde_json::json!({"notification_id":9,"decision":"approve"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        captured
            .records()
            .iter()
            .any(
                |record| record.get("capability").map(String::as_str) == Some("approvals.answer")
                    && record.get("outcome").map(String::as_str) == Some("ok")
                    && record.get("resource").map(String::as_str) == Some("notification:9")
            )
    );
}

/// b155 review: a non-Lead Write token on a token-authenticated listener
/// cannot redeem (the code alone must not approve; only the signed inbox, or
/// the local owner's same-uid transport, may). The API is never reached for
/// the token caller; a same-uid implicit-local-admin caller reaches it. (The
/// same-uid peer being allowed is an open owner decision: the approval is then
/// recorded as `push` although it did not come through the inbox.)
#[tokio::test]
async fn approvals_redeem_refuses_token_callers_but_not_implicit_local_admin() {
    let r = rig(false);
    let write = token(&r, "write");
    let answer = serde_json::json!({ "nonce": "n", "decision": "approve" });
    let (status, body) = post_json(&r, "/v1/approvals/redeem", &write, answer).await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
    assert!(refusal_text(&body).contains("signed push inbox"), "{body}");
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());

    let local = rig(true);
    // The FakeApi keeps the trait's default (NOT_IMPLEMENTED), which proves
    // the call got past the transport to the API method.
    assert_eq!(
        call(&local, "POST", "/v1/approvals/redeem", None).await,
        StatusCode::NOT_IMPLEMENTED
    );
}

#[tokio::test]
async fn device_snapshot_in_workspace_worktree_created_after_pairing_is_ok() {
    use thegn_core::store::WorkspaceStore;

    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/wt-a"])
        .with_workspaces(["/repo"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));
    r.db.lock()
        .unwrap()
        .put_worktree("t", "/repo", "/repo/wt-new", "b", None, None)
        .unwrap();
    place(&r, "s1", Some("/repo/wt-new"), false);

    assert_eq!(
        device_call(&r, "GET", "/v1/sessions/s1/snapshot", Some(&token)).await,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["session_facts:s1", "snapshot"]);
}

#[tokio::test]
async fn device_snapshot_in_other_workspace_is_403() {
    use thegn_core::store::WorkspaceStore;

    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/wt-a"])
        .with_workspaces(["/repo"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));
    r.db.lock()
        .unwrap()
        .put_worktree("t", "/other", "/other/wt", "b", None, None)
        .unwrap();
    place(&r, "s1", Some("/other/wt"), false);

    let response =
        device_call_response(&r, "GET", "/v1/sessions/s1/snapshot", Some(&token), None).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let error: crate::control::ErrorBody = serde_json::from_slice(&bytes).unwrap();
    assert!(error.error.starts_with("device-policy: "));
}

#[tokio::test]
async fn device_sessions_list_includes_workspace_worktree() {
    use thegn_core::store::WorkspaceStore;

    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/wt-a"])
        .with_workspaces(["/repo"])
        .to_json()
        .unwrap();
    let token = device_token(&r, "phone", Some(&policy));
    r.db.lock()
        .unwrap()
        .put_worktree("t", "/repo", "/repo/wt-new", "b", None, None)
        .unwrap();
    *r.api.sessions.lock().unwrap() = vec![device_session("s1", Some("/repo/wt-new"))];

    let (status, reply) = device_get_json(&r, "/v1/sessions", &token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["sessions"][0]["id"], "s1");
}
