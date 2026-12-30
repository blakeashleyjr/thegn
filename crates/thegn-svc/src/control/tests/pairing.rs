//! Pairing, redemption, approval and revocation.

use super::*;

#[tokio::test]
async fn local_pair_revoke_management_publishes_revoked_frame_when_local_admin_is_off() {
    use thegn_core::store::ControlStore as _;

    let r = rig(false);
    let code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("admin"),
        "management revoke test",
        None,
        None,
        1_000,
    );
    r.db.lock().unwrap().put_pairing(&code.row).unwrap();
    let (_bearer, pairing_id) = redeem_test_code(&r, &code.token).await;
    let mut events = r.api.subscribe();
    let request = Request::builder()
        .method("DELETE")
        .uri(format!("/_local/pairings/{pairing_id}"))
        .extension(axum::extract::ConnectInfo(
            crate::ipc::IpcConnectInfo::trusted_internal(),
        ))
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let frame = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
        .await
        .expect("revoked lifecycle frame deadline")
        .expect("revoked lifecycle frame");
    assert!(matches!(
        frame.as_ref(),
        EventFrame::Pairing {
            pairing_id: id,
            state: thegn_core::control_wire::PairingState::Revoked,
            ..
        }
            if id == &pairing_id
    ));
}

#[tokio::test]
async fn unauthenticated_pair_redeem_mints_a_scoped_token() {
    let r = rig(false);
    // Issue a code directly (the serve-startup path).
    // No expiry: the HTTP layer checks real wall-clock time, so a tiny
    // epoch-ms expiry would be "expired" before the request runs.
    let code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read,git"),
        "",
        None,
        None,
        1_000,
    );
    {
        use thegn_core::store::ControlStore;
        r.db.lock().unwrap().put_pairing(&code.row).unwrap();
    }
    let req = Request::builder()
        .method("POST")
        .uri("/v1/pair")
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"code":"{}","label":"phone"}}"#,
            code.token
        )))
        .unwrap();
    let res = router(r.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let minted = v.get("token").and_then(|t| t.as_str()).unwrap().to_string();
    // The minted token works, with the code's scopes; the code is burnt.
    assert_eq!(
        call(&r, "GET", "/v1/sessions", Some(&minted)).await,
        StatusCode::OK
    );
    assert_eq!(
        call(&r, "POST", "/v1/git/stage", Some(&minted)).await,
        StatusCode::OK
    );
    assert_eq!(
        call(&r, "POST", "/v1/sessions/s1/input", Some(&minted)).await,
        StatusCode::FORBIDDEN
    );
    let reuse = Request::builder()
        .method("POST")
        .uri("/v1/pair")
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"code":"{}","label":"again"}}"#,
            code.token
        )))
        .unwrap();
    assert_eq!(
        router(r.state.clone())
            .oneshot(reuse)
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn device_code_over_tcp_is_401_and_still_redeemable_over_iroh() {
    use crate::control::client::{ControlAddr, ControlClient};
    use thegn_core::store::ControlStore;

    let r = rig(false); // server approval is disabled; phone codes still park.
    let code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "",
        None,
        None,
        1_000,
    );
    let mut device_row = code.row.clone();
    device_row.device_kind = Some("phone".into());
    device_row.device_policy = Some(
        thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
            .to_json()
            .unwrap(),
    );
    r.db.lock().unwrap().put_pairing(&device_row).unwrap();
    let ordinary_code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "",
        None,
        None,
        1_000,
    );
    r.db.lock()
        .unwrap()
        .put_pairing(&ordinary_code.row)
        .unwrap();

    let tcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tcp_addr = tcp_listener.local_addr().unwrap();
    let tcp_state = r.state.clone();
    let tcp_server = tokio::spawn(async move {
        let _ = axum::serve(tcp_listener, router(tcp_state)).await;
    });
    let http_client = crate::reqwest_client_builder().no_proxy().build().unwrap();
    let tcp_response = http_client
        .post(format!("http://{tcp_addr}/v1/pair"))
        .json(&serde_json::json!({ "code": &code.token, "label": "phone" }))
        .send()
        .await
        .unwrap();
    assert_eq!(tcp_response.status(), StatusCode::UNAUTHORIZED);
    let refusal: serde_json::Value = tcp_response.json().await.unwrap();
    assert_eq!(refusal["code"], "unauthorized");
    assert!(
        refusal["error"].as_str().unwrap().contains("over Iroh"),
        "{refusal}"
    );
    assert_eq!(
        r.db.lock()
            .unwrap()
            .pairing_by_id(&device_row.pairing_id)
            .unwrap()
            .unwrap()
            .redeemed_at,
        None,
        "TCP refusal must leave the device code redeemable"
    );
    let ordinary_response = http_client
        .post(format!("http://{tcp_addr}/v1/pair"))
        .json(&serde_json::json!({ "code": &ordinary_code.token, "label": "desktop" }))
        .send()
        .await
        .unwrap();
    assert_eq!(ordinary_response.status(), StatusCode::OK);
    let ordinary_reply: serde_json::Value = ordinary_response.json().await.unwrap();
    assert_eq!(ordinary_reply["approved"], true);
    tcp_server.abort();

    let mut events = r.api.subscribe();
    let endpoint = crate::control::iroh::bind_direct([9; 32]).await.unwrap();
    let address = crate::control::iroh::direct_address(&endpoint).unwrap();
    let server = tokio::spawn(crate::control::iroh::serve(endpoint, r.state));
    let client = ControlClient::new(ControlAddr::Iroh {
        endpoint: address,
        relay: crate::control::iroh::RelayPolicy::Disabled,
        token: String::new(),
    });
    let reply = client.pair(&code.token, "phone").await.unwrap();
    assert_eq!(reply["approved"], false);
    let pairing_id = reply["pairing_id"].as_str().unwrap();
    let requested = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        requested.as_ref(),
        EventFrame::Pairing {
            pairing_id: id,
            state: thegn_core::control_wire::PairingState::Requested,
            ..
        } if id == pairing_id
    ));
    let parked =
        r.db.lock()
            .unwrap()
            .pairing_by_id(pairing_id)
            .unwrap()
            .unwrap();
    assert_eq!(parked.approved_at, None);
    assert_eq!(parked.device_kind.as_deref(), Some("phone"));
    assert_eq!(parked.device_policy, device_row.device_policy);
    assert!(parked.bound_peer.is_some());
    server.abort();
}

#[tokio::test]
async fn device_pair_reply_reports_unapproved_and_policy_summary() {
    use thegn_core::device_policy::DevicePolicy;
    use thegn_core::store::ControlStore;

    let r = rig(false);
    let mut policy = DevicePolicy::phone_default(["/work/a", "/work/b"]);
    policy.capabilities.remove("sessions.wait");
    let policy = policy.to_json().unwrap();
    let device_code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "",
        None,
        None,
        1_000,
    );
    let mut device_row = device_code.row.clone();
    device_row.device_kind = Some("phone".into());
    device_row.device_policy = Some(policy);
    r.db.lock().unwrap().put_pairing(&device_row).unwrap();

    let mut events = r.api.subscribe();
    let request = Request::builder()
        .method("POST")
        .uri("/v1/pair")
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"code":"{}","label":"phone"}}"#,
            device_code.token
        )))
        .unwrap();
    let mut request = request;
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(crate::ipc::IpcConnectInfo {
            endpoint: "test-iroh".into(),
            peer: crate::ipc::PeerIdentity::IrohEndpointId("device-peer".into()),
        }));
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let reply: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(reply["device_kind"], "phone");
    assert_eq!(
        reply["device_policy"]["capability_ids"],
        serde_json::json!([
            "hello",
            "me",
            "overview.get",
            "sessions.input",
            "sessions.list",
            "sessions.snapshot"
        ])
    );
    assert_eq!(reply["device_policy"]["worktree_count"], 2);
    assert_eq!(reply["approved"], false);
    let pairing_id = reply["pairing_id"].as_str().unwrap();
    let requested = events.try_recv().unwrap();
    assert!(matches!(
        requested.as_ref(),
        EventFrame::Pairing {
            pairing_id: id,
            state: thegn_core::control_wire::PairingState::Requested,
            ..
        } if id == pairing_id
    ));

    let ordinary_code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "",
        None,
        None,
        1_000,
    );
    r.db.lock()
        .unwrap()
        .put_pairing(&ordinary_code.row)
        .unwrap();
    let request = Request::builder()
        .method("POST")
        .uri("/v1/pair")
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"code":"{}","label":"desktop"}}"#,
            ordinary_code.token
        )))
        .unwrap();
    let response = router(r.state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let reply: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(reply["approved"], true);
    assert!(reply.get("device_kind").is_none());
    assert!(reply.get("device_policy").is_none());
}

#[tokio::test]
async fn pair_rejects_phone_codes_with_missing_or_malformed_policy_before_consuming() {
    use thegn_core::store::ControlStore;

    for policy in [None, Some("not-json".to_string())] {
        let r = rig(false);
        let code = auth::mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read"),
            "",
            None,
            None,
            1_000,
        );
        let mut row = code.row.clone();
        row.device_kind = Some("phone".into());
        row.device_policy = policy;
        r.db.lock().unwrap().put_pairing(&row).unwrap();

        let mut events = r.api.subscribe();
        let mut request = pair_request(&code.token, "phone");
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(crate::ipc::IpcConnectInfo {
                endpoint: "test-iroh".into(),
                peer: crate::ipc::PeerIdentity::IrohEndpointId("device-peer".into()),
            }));
        let response = router(r.state).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let reply: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(reply.get("token").is_none());

        let stored_code = thegn_core::control::parse_token(&code.token).unwrap().1.id;
        let db = r.db.lock().unwrap();
        let stored = db.pairing_by_id(&stored_code).unwrap().unwrap();
        assert_eq!(stored.redeemed_at, None);
        assert_eq!(db.pairings().unwrap().len(), 1);
        drop(db);
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        assert!(r.api.calls().is_empty());
    }
}

/// The pairing lifecycle must be visible on the event feed: redeem announces
/// `Requested` (the `require_approval` park that used to be silent), approve
/// announces `Approved`, revoke announces `Revoked`.
#[tokio::test]
async fn pairing_lifecycle_publishes_feed_frames() {
    let api = Arc::new(FakeApi::default());
    let db = Arc::new(Mutex::new(Db::open_memory().unwrap()));
    let state = ControlState {
        api: api.clone(),
        store: db.clone(),
        shutdown: tokio_util::sync::CancellationToken::new(),
        local_admin: true,
        daemon_euid: Some(1000),
        require_approval: true, // redeemed tokens park ⇒ Requested
        server_label: "test thegn".into(),
        cors_origins: Vec::new(),
        event_streams: Default::default(),
        input_idempotency: Default::default(),
        lead_listener: false,
        lead_token_ttl_secs: 0,
        device_token_idle_secs: 0,
        device_token_max_secs: 0,
    };
    let code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "",
        None,
        None,
        1_000,
    );
    {
        use thegn_core::store::ControlStore;
        db.lock().unwrap().put_pairing(&code.row).unwrap();
    }

    // Redeem → Requested.
    let req = Request::builder()
        .method("POST")
        .uri("/v1/pair")
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"code":"{}","label":"phone"}}"#,
            code.token
        )))
        .unwrap();
    let res = router(state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v.get("approved").and_then(|a| a.as_bool()), Some(false));
    let pid = v
        .get("pairing_id")
        .and_then(|p| p.as_str())
        .unwrap()
        .to_string();

    // Approve → Approved; revoke → Revoked (local_admin listener: no token).
    for (method, path) in [
        ("POST", format!("/v1/pairings/{pid}/approve")),
        ("DELETE", format!("/v1/pairings/{}", code.row.pairing_id)),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(&path)
            .body(Body::empty())
            .unwrap();
        let mut req = req;
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(crate::ipc::IpcConnectInfo {
                endpoint: "test".into(),
                peer: crate::ipc::PeerIdentity::UnixEuid(1000),
            }));
        let res = router(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{method} {path}");
    }

    let published: Vec<String> = api
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("publish_pairing:"))
        .collect();
    assert_eq!(
        published,
        vec![
            "publish_pairing:Requested".to_string(),
            "publish_pairing:Approved".to_string(),
            "publish_pairing:Revoked".to_string(),
            "publish_pairing:Revoked".to_string(),
        ]
    );
}

/// Once the pair job has started, dropping its HTTP waiter must not lose the
/// Requested event for a redeemed token parked for operator approval.
#[tokio::test(flavor = "current_thread")]
async fn cancelled_pair_request_still_publishes_requested_after_redemption() {
    let r = rig(false);
    let code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "",
        None,
        None,
        1_000,
    );
    {
        use thegn_core::store::ControlStore;
        r.db.lock().unwrap().put_pairing(&code.row).unwrap();
    }
    let mut state = r.state.clone();
    state.require_approval = true;

    let db = Arc::clone(&r.db);
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _guard = db.lock().unwrap();
        held_tx.send(()).unwrap();
        release_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
    });
    held_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();

    let request = Request::builder()
        .method("POST")
        .uri("/v1/pair")
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"code":"{}","label":"phone"}}"#,
            code.token
        )))
        .unwrap();
    let request = tokio::spawn(async move { router(state).oneshot(request).await });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    request.abort();
    let _ = request.await;
    release_tx.send(()).unwrap();
    holder.join().unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if r.api
                .calls()
                .iter()
                .any(|call| call == "publish_pairing:Requested")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancelled pair request lost the Requested event");
}

/// THE-3454: approve/revoke of a missing, revoked, already-approved, expired
/// or code pairing must not answer 200 nor publish a lifecycle frame — the
/// approval overlay would otherwise show a token approved that cannot auth.
#[tokio::test]
async fn approve_and_revoke_refuse_unmatched_pairings_without_publishing() {
    use thegn_core::store::ControlStore;
    let r = rig(true); // local_admin: no bearer needed

    // Missing ids: 404.
    assert_eq!(
        call(&r, "POST", "/v1/pairings/bogus/approve", None).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&r, "DELETE", "/v1/pairings/bogus", None).await,
        StatusCode::NOT_FOUND
    );

    let parked = |id: &str, kind: &str, expires_at: Option<i64>| thegn_core::store::PairingRow {
        pairing_id: id.into(),
        kind: kind.into(),
        token_hash: "h".into(),
        scope: "read".into(),
        label: "phone".into(),
        parent_id: None,
        created_at: 1_000,
        expires_at,
        redeemed_at: None,
        approved_at: None,
        revoked_at: None,
        device_kind: None,
        device_policy: None,
        bound_peer: None,
        allow_topics: Vec::new(),
    };
    {
        let db = r.db.lock().unwrap();
        db.put_pairing(&parked("tok-ok", "token", None)).unwrap();
        db.put_pairing(&parked("tok-rev", "token", None)).unwrap();
        db.put_pairing(&parked("tok-exp", "token", Some(2_000)))
            .unwrap();
        db.put_pairing(&parked("code-1", "code", None)).unwrap();
        assert!(db.revoke_pairing("tok-rev", 1_500).unwrap());
    }

    // Existing but not approvable: 409.
    for id in ["tok-rev", "tok-exp", "code-1"] {
        assert_eq!(
            call(&r, "POST", &format!("/v1/pairings/{id}/approve"), None).await,
            StatusCode::CONFLICT,
            "{id}"
        );
    }
    // First approve succeeds; a second is a conflict.
    assert_eq!(
        call(&r, "POST", "/v1/pairings/tok-ok/approve", None).await,
        StatusCode::OK
    );
    assert_eq!(
        call(&r, "POST", "/v1/pairings/tok-ok/approve", None).await,
        StatusCode::CONFLICT
    );
    // Revoking an already-revoked pairing is a conflict.
    assert_eq!(
        call(&r, "DELETE", "/v1/pairings/tok-rev", None).await,
        StatusCode::CONFLICT
    );

    let published: Vec<String> = r
        .api
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("publish_pairing:"))
        .collect();
    assert_eq!(published, vec!["publish_pairing:Approved".to_string()]);
}

/// `GET /pair` serves an unauthenticated, self-contained redeem page with a
/// restrictive CSP and no external assets.
#[tokio::test]
async fn pair_page_is_self_contained_and_unauthenticated() {
    let r = rig(false);
    let req = Request::builder()
        .method("GET")
        .uri("/pair")
        .body(Body::empty())
        .unwrap();
    let res = router(r.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let ctype = res
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ctype.contains("text/html"), "{ctype}");
    let csp = res
        .headers()
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(csp.contains("default-src 'none'"), "{csp}");
    let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
        .await
        .unwrap();
    let html = String::from_utf8(body.to_vec()).unwrap();
    assert!(html.contains("Pair a client"), "{html}");
    // It hands the unspent code to a served browser client (fragment only).
    assert!(html.contains("location.replace(\"/#pair=\""), "{html}");
    // Self-contained: no external asset loads (no src=/href= to a remote URL).
    assert!(!html.contains("src=\"http"), "external script");
    assert!(!html.contains("href=\"http"), "external stylesheet");
    assert!(
        r.api.calls().is_empty(),
        "the page performs no control call"
    );
}

fn pair_request(code: &str, label: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/v1/pair")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({ "code": code, "label": label }).to_string(),
        ))
        .unwrap()
}

/// HUNT-svc-10: a pairing redeemer chose its own token label, so a `read`
/// code holder could call itself `lead` and be treated as the Lead (e.g. to
/// read `[lead] mcp_profile` secrets via `mcp_proxy.profile_env`). Reserved
/// labels are refused before the code is consumed, so the code still works.
#[tokio::test]
async fn pair_refuses_host_reserved_labels_without_burning_the_code() {
    let r = rig(false);
    let code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "",
        None,
        None,
        1_000,
    );
    {
        use thegn_core::store::ControlStore;
        r.db.lock().unwrap().put_pairing(&code.row).unwrap();
    }
    let long = "x".repeat(129);
    for label in [
        "lead",
        "lead:g/0",
        "route-to-host:{\"worktree\":\"/w\"}",
        "phone\nforged audit line",
        long.as_str(),
    ] {
        let res = router(r.state.clone())
            .oneshot(pair_request(&code.token, label))
            .await
            .unwrap();
        assert_eq!(
            error_code(res).await,
            (
                StatusCode::BAD_REQUEST,
                crate::control::ControlErrorCode::BadRequest
            ),
            "label {label:?} must be refused"
        );
    }
    {
        use thegn_core::store::ControlStore;
        let rows = r.db.lock().unwrap().pairings().unwrap();
        assert!(
            rows.iter()
                .all(|row| !thegn_core::lead_confine::is_lead_label(&row.label)),
            "no Lead-labelled row was minted"
        );
    }
    // The refused attempts burned nothing: an ordinary label still redeems.
    let res = router(r.state.clone())
        .oneshot(pair_request(&code.token, "phone"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

/// THE-4122: a flood of well-formed but unknown codes is refused with 429
/// before it reaches the control store, and a valid code still redeems once
/// the bucket has refilled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pair_flood_is_rate_limited_before_the_store() {
    use thegn_core::store::ControlStore;

    let (r, store) = counting_rig(false);
    let started = std::time::Instant::now();
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..50 {
        let code = auth::mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read"),
            "",
            None,
            None,
            1_000,
        );
        let app = router(r.state.clone());
        set.spawn(async move {
            let res = app
                .oneshot(pair_request(&code.token, "phone"))
                .await
                .unwrap();
            let retry_after = res.headers().contains_key("retry-after");
            let status = res.status();
            let body = res.into_body().collect().await.unwrap().to_bytes();
            (status, retry_after, body)
        });
    }
    let mut limited = 0;
    while let Some(joined) = set.join_next().await {
        let (status, retry_after, body) = joined.unwrap();
        match status {
            StatusCode::UNAUTHORIZED => {}
            StatusCode::TOO_MANY_REQUESTS => {
                limited += 1;
                assert!(retry_after, "a 429 carries Retry-After");
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(v["code"], "rate_limited");
            }
            other => panic!("unexpected status {other}"),
        }
    }
    // The bucket refills while the flood runs, so allow for the time it took.
    let admitted = crate::control::http::PAIR_REDEEM_BURST
        + (started.elapsed().as_secs_f64() * crate::control::http::PAIR_REDEEMS_PER_SEC).ceil();
    assert!(
        f64::from(limited) >= 50.0 - admitted,
        "at most the burst and the refill are admitted, got {limited} 429s"
    );
    assert!(
        store.lock().unwrap().pairing_lookups() as f64 <= admitted,
        "refused attempts must not read the store"
    );

    // Real time: the limiter uses std::time::Instant.
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "",
        None,
        None,
        1_000,
    );
    r.db.lock().unwrap().put_pairing(&code.row).unwrap();
    let res = router(r.state.clone())
        .oneshot(pair_request(&code.token, "phone"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(v.get("token").and_then(|t| t.as_str()).is_some());
}
