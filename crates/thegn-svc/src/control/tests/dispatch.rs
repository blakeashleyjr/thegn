//! In-process and admitted dispatch, actions and the dispatch ledger.

use super::*;

/// The two client-API verbs that used to be SURFACE_GAPS excuses: the PR
/// status projection answers reads, and a pushed note reaches the API with
/// the parsed body and returns the stored row id.
#[tokio::test]
async fn pr_status_and_notify_push_route_to_the_api() {
    let r = rig(false);
    let read = token(&r, "read");
    let write = token(&r, "write");

    // GET /v1/pr/status with read scope: the fake's row comes back verbatim.
    let req = Request::builder()
        .method("GET")
        .uri("/v1/pr/status")
        .header("authorization", format!("Bearer {read}"))
        .body(Body::empty())
        .unwrap();
    let res = router(r.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(v.get("skipped").is_none(), "a clean reply is unchanged");
    let rows: Vec<crate::control::PrStatusRow> = serde_json::from_value(v["prs"].clone()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].number, 42);
    assert_eq!(rows[0].worktree, "/w");
    assert_eq!(rows[0].state, "OPEN");

    // POST /v1/notify with write scope: 200 + the stored row id.
    let req = Request::builder()
        .method("POST")
        .uri("/v1/notify")
        .header("authorization", format!("Bearer {write}"))
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"title":"build done","body":"all green","urgency":"alert","source":"ci"}"#,
        ))
        .unwrap();
    let res = router(r.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["id"], 7);

    assert_eq!(
        r.api.calls(),
        vec!["pr_status".to_string(), "notify_push".to_string()]
    );
}

/// Rows the daemon left out reach the caller as `skipped`, and the request logs
/// one warning with the count. A clean reply has neither.
#[tokio::test]
async fn pr_status_reports_and_logs_skipped_rows() {
    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
        type Writer = Self;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    let capture = Capture::default();
    // A second live dispatcher stops tracing from caching a "never" interest
    // that another test thread computed for the callsite.
    let _keep_multi = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(capture.clone())
            .finish(),
    );
    tracing::callsite::rebuild_interest_cache();

    let r = rig(false);
    let read = token(&r, "read");
    for (skipped, warnings) in [(None, 0), (Some(2), 1)] {
        *r.api.pr_skipped.lock().unwrap() = skipped;
        capture.0.lock().unwrap().clear();
        let req = Request::builder()
            .uri("/v1/pr/status")
            .header("authorization", format!("Bearer {read}"))
            .body(Body::empty())
            .unwrap();
        let res = router(r.state.clone()).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["prs"].as_array().unwrap().len(), 1);
        assert_eq!(
            v.get("skipped"),
            skipped.map(|n: u32| serde_json::json!(n)).as_ref()
        );

        let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert_eq!(log.matches("pr.status left out").count(), warnings, "{log}");
        assert_eq!(log.contains("skipped=2"), skipped.is_some(), "{log}");
    }
}

/// The push inbox admits `actions.invoke` at Write scope, but dispatches as
/// local admin: an admitted envelope must not reach the action's target (a Git
/// or Admin action) with admin authority.
#[tokio::test]
async fn in_process_dispatch_never_invokes_an_action() {
    let r = rig(true);
    let (status, _) = dispatch_local(
        r.state.clone(),
        "actions.invoke",
        "POST",
        "/v1/actions/invoke",
        Some(serde_json::json!({ "id": "git-push" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        !r.api
            .calls()
            .iter()
            .any(|c| c.starts_with("invoke_action:")),
        "the action must not reach the API"
    );
}

#[tokio::test]
async fn in_process_dispatch_rechecks_the_admitted_capability_after_routing() {
    let r = rig(true);
    let body = serde_json::json!({"body": "fixture"});
    let (status, _) = dispatch_local(
        r.state.clone(),
        "issues.update",
        "POST",
        "/v1/issues/plugin:demo:ABC/comment",
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(r.api.calls().is_empty(), "mismatched route reached the API");

    let (status, _) = dispatch_local(
        r.state.clone(),
        "issues.comment",
        "POST",
        "/v1/issues/plugin:demo:ABC/comment",
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(
        r.api.calls(),
        vec!["issues_comment:plugin:demo:ABC:body=fixture".to_string()]
    );

    let params = serde_json::json!({"id": "plugin:demo:ABC/comment"})
        .as_object()
        .cloned()
        .unwrap();
    let (method, path, body) = crate::control::routes::build_call("issues.update", params).unwrap();
    assert_eq!(path, "/v1/issues/plugin%3Ademo%3AABC%2Fcomment");
    let encoded = rig(true);
    let (status, _) =
        dispatch_local(encoded.state.clone(), "issues.update", method, &path, body).await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(
        encoded.api.calls(),
        vec!["issues_update:plugin:demo:ABC/comment".to_string()]
    );
}

#[tokio::test]
async fn dispatch_status_http_routes_to_proof_or_legacy_api_method() {
    let r = rig(true);
    let (without_lead, _) = dispatch_local(
        r.state.clone(),
        "dispatches.set_status",
        "POST",
        "/v1/dispatches/42/status",
        Some(serde_json::json!({"status": "running"})),
    )
    .await;
    assert_eq!(without_lead, StatusCode::OK);
    assert_eq!(
        r.api.calls(),
        vec!["dispatch_set_status:42:running".to_string()]
    );

    let (with_lead, _) = dispatch_local(
        r.state.clone(),
        "dispatches.set_status",
        "POST",
        "/v1/dispatches/43/status",
        Some(serde_json::json!({
            "status": "done",
            "lead": {
                "lease": "repo:linear:A-1",
                "owner": "lead-a",
                "lease_gen": 7
            }
        })),
    )
    .await;
    assert_eq!(with_lead, StatusCode::OK);
    assert_eq!(
        r.api.calls(),
        vec![
            "dispatch_set_status:42:running".to_string(),
            "dispatch_set_status_led:43:done:repo:linear:A-1:lead-a:Some(7)".to_string()
        ]
    );
}

#[tokio::test]
async fn dispatches_list_page_params_reach_the_api() {
    let r = rig(false);
    let read = token(&r, "read");
    let request = Request::builder()
        .method("GET")
        .uri("/v1/dispatches?limit=5&before=7")
        .header("authorization", format!("Bearer {read}"))
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
        serde_json::json!({"dispatches": [], "truncated": false, "next_before": null})
    );
    assert_eq!(
        r.api.calls(),
        vec!["dispatches_list:before=Some(7):limit=5"]
    );

    let r = rig(false);
    let read = token(&r, "read");
    let request = Request::builder()
        .method("GET")
        .uri("/v1/dispatches")
        .header("authorization", format!("Bearer {read}"))
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        r.api.calls(),
        vec!["dispatches_list:before=None:limit=2048"]
    );
}

#[tokio::test]
async fn dispatches_list_refuses_an_out_of_range_limit_before_the_api() {
    for limit in [0, 4097] {
        let r = rig(false);
        let read = token(&r, "read");
        let request = Request::builder()
            .method("GET")
            .uri(format!("/v1/dispatches?limit={limit}"))
            .header("authorization", format!("Bearer {read}"))
            .body(Body::empty())
            .unwrap();
        let response = router(r.state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(r.api.calls().is_empty());
    }
}

/// The default `ControlApi::split` (for adapters with no target lookup of
/// their own) refuses a missing or exited target without
/// opening anything, and the sibling inherits the live target's worktree,
/// cwd and geometry instead of opening a worktree-less 1x1 pane.
#[tokio::test]
async fn default_split_requires_a_live_target_and_inherits_its_context() {
    let api = SplitApi::default();
    let bare = OpenSpec {
        argv: vec!["sh".into()],
        ..Default::default()
    };
    for target in ["ghost", "dead"] {
        match api
            .split(target, crate::control::SplitDir::Right, bare.clone())
            .await
        {
            Err(crate::control::ControlError::NotFound(what)) => {
                assert!(what.contains(target), "{what}")
            }
            other => panic!("split of {target} gave {:?}", other.map(|info| info.id)),
        }
    }
    assert!(api.opened.lock().unwrap().is_empty());

    let child = api
        .split("live", crate::control::SplitDir::Down, bare.clone())
        .await
        .unwrap();
    assert_eq!(child.id, "child");
    let explicit = OpenSpec {
        cwd: Some("/elsewhere".into()),
        rows: 10,
        cols: 20,
        ..bare.clone()
    };
    api.split("live", crate::control::SplitDir::Right, explicit)
        .await
        .unwrap();
    let opened = api.opened.lock().unwrap().clone();
    assert_eq!(
        opened,
        vec![
            OpenSpec {
                cwd: Some("/w/sub".into()),
                worktree: Some("/w".into()),
                rows: 40,
                cols: 120,
                ..bare.clone()
            },
            OpenSpec {
                cwd: Some("/elsewhere".into()),
                worktree: Some("/w".into()),
                rows: 10,
                cols: 20,
                ..bare
            },
        ]
    );
}

/// HTTP leaves unset split fields to the shared method, so the target roster
/// is resolved once and that snapshot supplies the inherited open context.
#[tokio::test]
async fn http_split_resolves_target_once_and_inherits_its_context() {
    let api = Arc::new(SplitApi::default());
    let db = Arc::new(Mutex::new(Db::open_memory().unwrap()));
    let state = ControlState {
        api: api.clone(),
        store: db.clone(),
        shutdown: tokio_util::sync::CancellationToken::new(),
        local_admin: false,
        daemon_euid: None,
        require_approval: false,
        server_label: "test thegn".into(),
        cors_origins: Vec::new(),
        event_streams: Default::default(),
        lead_listener: false,
        lead_token_ttl_secs: 0,
        device_token_idle_secs: 0,
        device_token_max_secs: 0,
        input_idempotency: Default::default(),
    };
    let bearer = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read,write"),
        "test",
        None,
        None,
        1_000,
    );
    {
        use thegn_core::store::ControlStore;
        db.lock().unwrap().put_pairing(&bearer.row).unwrap();
    }
    let request = Request::builder()
        .method("POST")
        .uri("/v1/sessions/live/split")
        .header("authorization", format!("Bearer {}", bearer.token))
        .header("content-type", "application/json")
        .body(Body::from(r#"{"dir":"right","argv":["sh"]}"#))
        .unwrap();
    let response = router(state).oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(api.list_calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(
        *api.opened.lock().unwrap(),
        vec![OpenSpec {
            argv: vec!["sh".into()],
            cwd: Some("/w/sub".into()),
            worktree: Some("/w".into()),
            rows: 40,
            cols: 120,
            // The transport could not place this caller on this machine.
            remote_composed: true,
            ..Default::default()
        }]
    );
}

/// `POST /v1/actions/invoke` for `id` as `bearer`.
async fn invoke_action_as(rig: &Rig, bearer: &str, id: &str) -> StatusCode {
    let mut req = Request::builder()
        .method("POST")
        .uri("/v1/actions/invoke")
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .body(Body::from(serde_json::json!({ "id": id }).to_string()))
        .unwrap();
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(crate::ipc::IpcConnectInfo {
            endpoint: "test".into(),
            peer: crate::ipc::PeerIdentity::UnixEuid(1000),
        }));
    router(rig.state.clone())
        .oneshot(req)
        .await
        .unwrap()
        .status()
}

/// fint-16 review (A): `actions.invoke` authenticates outside `authed_with`,
/// so it must apply the device policy itself. A device token with every scope
/// is refused (403, `device-policy:`) both directly and through the durable
/// idempotency middleware, and never reaches the action.
#[tokio::test]
async fn device_tokens_cannot_invoke_actions_directly_or_through_idempotency() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let phone = device_token_with_scopes(&r, "phone", "read,write,git,exec,admin", Some(&policy));
    let body = r#"{"id":"apply-layout"}"#;

    let direct =
        device_call_response(&r, "POST", "/v1/actions/invoke", Some(&phone), Some(body)).await;
    assert_eq!(direct.status(), StatusCode::FORBIDDEN);
    let bytes = direct.into_body().collect().await.unwrap().to_bytes();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        value["error"]
            .as_str()
            .is_some_and(|e| e.starts_with(thegn_core::device_policy::REFUSAL_PREFIX)),
        "{value}"
    );
    let records = captured.records();
    assert!(
        records.iter().any(|record| {
            record.get("outcome").map(String::as_str) == Some("device_policy")
                && record.get("resource").map(String::as_str) == Some("apply-layout")
        }),
        "{records:?}"
    );

    let mut req = Request::builder()
        .method("POST")
        .uri("/v1/actions/invoke")
        .header("authorization", format!("Bearer {phone}"))
        .header("content-type", "application/json")
        .header("idempotency-key", "device-action-key-0001")
        .body(Body::from(body))
        .unwrap();
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(crate::ipc::IpcConnectInfo {
            endpoint: "test-iroh".into(),
            peer: crate::ipc::PeerIdentity::IrohEndpointId(DEVICE_PEER.into()),
        }));
    let before = captured.records().len();
    let keyed = router(r.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(keyed.status(), StatusCode::FORBIDDEN);
    // The middleware refuses before claiming the key, so the handler (which
    // audits against the action id) never runs.
    let keyed_records: Vec<_> = captured.records().into_iter().skip(before).collect();
    assert!(
        keyed_records.iter().any(|record| {
            record.get("outcome").map(String::as_str) == Some("device_policy")
                && record.get("resource").map(String::as_str) == Some("/v1/actions/invoke")
        }),
        "{keyed_records:?}"
    );
    assert!(
        !keyed_records
            .iter()
            .any(|record| record.get("resource").map(String::as_str) == Some("apply-layout")),
        "the handler must not run behind the idempotency middleware: {keyed_records:?}"
    );
    assert!(
        !r.api
            .calls()
            .iter()
            .any(|c| c.starts_with("invoke_action:")),
        "a device token must never reach the action"
    );

    // A non-device token with the same scopes still invokes the action.
    let owner = token(&r, "read,write,git,exec,admin");
    assert_eq!(
        invoke_action_as(&r, &owner, "apply-layout").await,
        StatusCode::OK
    );
}

/// An action needs write plus its mapped capability scope independently:
/// scopes are not an ordering, so Git alone cannot satisfy Write.
#[tokio::test]
async fn actions_invoke_requires_the_mapped_capability_scope_for_every_audited_action() {
    use thegn_core::control::{Scope, required_scope};
    let rows: Vec<(String, String, String)> = include_str!("../../../../../test/action-routes.tsv")
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            let mut f = line.split('\t');
            Some((f.next()?.into(), f.next()?.into(), f.next()?.into()))
        })
        .collect();
    assert!(rows.len() > 100, "the route audit should list every action");
    let r = rig(false);
    let read = token(&r, "read");
    let write = token(&r, "write");
    let git = token(&r, "git");
    let mut elevated_rows = 0;
    for (id, route, target) in &rows {
        let mapped = if route == "Catalog" {
            let cap = thegn_core::capability::lookup(target)
                .unwrap_or_else(|| panic!("{id}: unknown capability {target}"));
            required_scope(cap.verb)
        } else {
            Scope::Write
        };
        assert_eq!(
            invoke_action_as(&r, &read, id).await,
            StatusCode::FORBIDDEN,
            "{id}: a read token must never invoke an action"
        );
        if mapped == Scope::Git {
            elevated_rows += 1;
            assert_eq!(
                invoke_action_as(&r, &git, id).await,
                StatusCode::FORBIDDEN,
                "{id}: Git does not imply the independent Write grant"
            );
        }
        if matches!(
            mapped,
            Scope::Git | Scope::Exec | Scope::Admin | Scope::MergeAdd
        ) {
            elevated_rows += 1;
            assert_eq!(
                invoke_action_as(&r, &write, id).await,
                StatusCode::FORBIDDEN,
                "{id}: a mapped capability needs {} in addition to Write",
                mapped.as_str()
            );
            // The full requirement list: `merge-drain` also needs `git`,
            // like `POST /v1/merge/drain`'s `may_route_merge`.
            let needs = thegn_core::action_authz::action_requirements(id)
                .unwrap_or_else(|e| panic!("{id}: {e:?}"))
                .scopes;
            let grant = needs
                .iter()
                .map(Scope::as_str)
                .collect::<Vec<_>>()
                .join(",");
            let exact = token(&r, &grant);
            assert_eq!(
                invoke_action_as(&r, &exact, id).await,
                StatusCode::OK,
                "{id}: a {grant} token should reach the action"
            );
            if needs.len() > 2 {
                let narrow = token(&r, &format!("write,{}", mapped.as_str()));
                assert_eq!(
                    invoke_action_as(&r, &narrow, id).await,
                    StatusCode::FORBIDDEN,
                    "{id}: write,{} alone is narrower than {grant}",
                    mapped.as_str()
                );
            }
        } else {
            assert_eq!(
                invoke_action_as(&r, &write, id).await,
                StatusCode::OK,
                "{id}: a write token should reach the action"
            );
        }
    }
    assert!(
        elevated_rows >= 5,
        "git/admin-scoped actions must be covered"
    );
    let invoked: Vec<String> = r
        .api
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("invoke_action:"))
        .collect();
    // Exactly one successful invocation per row; refused calls never reached the API.
    assert_eq!(invoked.len(), rows.len());
    let anon = Request::builder()
        .method("POST")
        .uri("/v1/actions/invoke")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"id":"git-push"}"#))
        .unwrap();
    assert_eq!(
        router(r.state.clone())
            .oneshot(anon)
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

// --- R14: an admitted in-process dispatch is never the local owner ----------
//
// The push inbox runs an envelope from a REMOTE sender through `dispatch_local`.
// Every entitlement that is "the caller is the local owner" must treat it as a
// remote caller: refused or redacted, while a genuine local caller (the unix
// peer) and a token caller are unchanged. One test per entitlement site.

/// `GET`/`POST` through the inbox executor as an admitted `capability`.
async fn admitted(
    r: &Rig,
    capability: &str,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    dispatch_local(r.state.clone(), capability, method, path, body).await
}

/// Site: the user-level view topic allowlist (`views.get notifications`).
#[tokio::test]
async fn an_admitted_dispatch_is_refused_user_level_view_topics() {
    let r = rig(true);
    let (status, body) = admitted(&r, "views.get", "GET", "/v1/views/notifications", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "forbidden_topic");
    // The admission still reaches the one capability it was admitted for: a
    // non-user-level topic is not refused (the fake has no view body: 501).
    let (status, body) = admitted(&r, "views.get", "GET", "/v1/views/weather", None).await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");

    // A genuine local caller is unchanged (reaches the handler: 501).
    assert_eq!(
        call(&r, "GET", "/v1/views/notifications", None).await,
        StatusCode::NOT_IMPLEMENTED
    );
    // Token callers are unchanged: refused without the grant, allowed with it.
    let rt = rig(false);
    let plain = read_token_with_topic(&rt, false);
    let granted = read_token_with_topic(&rt, true);
    assert_eq!(
        get_json(&rt, "/v1/views/notifications", &plain).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get_json(&rt, "/v1/views/notifications", &granted).await.0,
        StatusCode::NOT_IMPLEMENTED
    );
}

/// Site: the inbox-backed Lead-surface verbs (`notifications.list`,
/// `overview.get`), gated on the same topic.
#[tokio::test]
async fn an_admitted_dispatch_is_refused_the_notification_inbox_verbs() {
    let r = rig(true);
    for (capability, path) in [
        ("notifications.list", "/v1/notifications/list"),
        ("overview.get", "/v1/overview"),
    ] {
        let (status, body) =
            admitted(&r, capability, "POST", path, Some(serde_json::json!({}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{capability}: {body}");
        assert_eq!(body["code"], "forbidden_topic", "{capability}");
        // Genuine local caller: unchanged (the fake leaves the verb
        // unimplemented, so an authorized call answers 501).
        assert_eq!(
            call(&r, "POST", path, None).await,
            StatusCode::NOT_IMPLEMENTED,
            "{capability}"
        );
    }
    // Token callers: unchanged.
    let rt = rig(false);
    let plain = read_token_with_topic(&rt, false);
    let granted = read_token_with_topic(&rt, true);
    for path in ["/v1/notifications/list", "/v1/overview"] {
        assert_eq!(
            call(&rt, "POST", path, Some(&plain)).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call(&rt, "POST", path, Some(&granted)).await,
            StatusCode::NOT_IMPLEMENTED
        );
    }
}

/// Site: `merge.add` for an admitted capability still works (the route-to-host
/// binding exists to confine provider tokens, not the inbox's own admission),
/// but the admission is the one capability only: it cannot reach another verb.
#[tokio::test]
async fn an_admitted_dispatch_holds_exactly_its_one_capability() {
    let r = rig(true);
    let (status, body) = admitted(
        &r,
        "merge.add",
        "POST",
        "/v1/merge/add",
        Some(serde_json::json!({ "worktree": "/w" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(r.api.calls(), ["merge_add"]);

    // A Read-scope admission does not hold Write: the verb routed is not the
    // one admitted, so it is refused before the API.
    let r = rig(true);
    for (capability, method, path) in [
        ("info.get", "POST", "/v1/merge/add"),
        ("sessions.list", "POST", "/v1/merge/add"),
    ] {
        let (status, _) = admitted(
            &r,
            capability,
            method,
            path,
            Some(serde_json::json!({ "worktree": "/w" })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{capability}");
    }
    assert!(r.api.calls().is_empty());
}

/// Site: the ws-ticket mint (an inbox grant must not become a WebSocket
/// credential) and the hello/me scopes the admitted caller reports.
#[tokio::test]
async fn an_admitted_dispatch_reports_only_its_capability_scope_and_mints_no_ticket() {
    let r = rig(true);
    let (status, body) = admitted(&r, "me", "GET", "/v1/me", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["scopes"], "read",
        "an admitted read capability holds read only"
    );
    assert_ne!(body["label"], "local unix-socket peer");
    let (status, _) = admitted(&r, "auth.ws_ticket", "POST", "/v1/auth/ws-ticket", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // The owner is unchanged: whole scope on `me`.
    assert_eq!(call(&r, "GET", "/v1/me", None).await, StatusCode::OK);
}

/// The phone approval flow: the push inbox executes `approvals.redeem` as an
/// admitted caller, which must reach the API and succeed.
#[tokio::test]
async fn an_admitted_approvals_redeem_reaches_the_api_and_succeeds() {
    let r = rig(true);
    let (status, body) = admitted(
        &r,
        "approvals.redeem",
        "POST",
        "/v1/approvals/redeem",
        Some(serde_json::json!({ "nonce": "phone-nonce", "decision": "approve" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["redeemed"], true);
    assert_eq!(r.api.calls(), ["approvals_redeem"]);
}

/// `mcp_proxy.profile_env` through the inbox executor is never an admin call.
#[tokio::test]
async fn an_admitted_profile_env_call_is_not_admin() {
    let r = rig(true);
    let body = Some(serde_json::json!({ "profile": "probe" }));
    let (status, reply) = admitted(
        &r,
        "mcp_proxy.profile_env",
        "POST",
        "/v1/mcp_proxy/profile_env",
        body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let (status, _) = dispatch_owner(
        r.state.clone(),
        "mcp_proxy.profile_env",
        "POST",
        "/v1/mcp_proxy/profile_env",
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        r.api.calls(),
        ["profile_env:admin=false", "profile_env:admin=true"]
    );
}

/// The owner's in-process handle is the local admin; the same cross-check on
/// the routed verb applies, and a mismatch is a 400 before the API.
#[tokio::test]
async fn dispatch_owner_is_the_local_admin_and_cross_checks_the_route() {
    let r = rig(true);
    let (status, body) = dispatch_owner(r.state.clone(), "me", "GET", "/v1/me", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["scopes"].as_str().unwrap().contains("admin"), "{body}");
    assert_eq!(body["label"], "local unix-socket peer");
    // The owner is the whole Info report (the admitted caller never is).
    let (status, _) = dispatch_owner(
        r.state.clone(),
        "info.get",
        "GET",
        "/v1/info?worktree=%2Fw",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(r.api.calls(), ["info_get:Some(\"/w\"):None:full=true"]);
    // A capability that is not the routed verb: refused before the API.
    let r = rig(true);
    let (status, _) = dispatch_owner(
        r.state.clone(),
        "info.get",
        "POST",
        "/v1/merge/add",
        Some(serde_json::json!({ "worktree": "/w" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(r.api.calls().is_empty());
}

/// An admitted capability on a listener that does not trust in-process
/// dispatch (`local_admin = false`) is refused outright, never downgraded to a
/// token or a local caller.
#[tokio::test]
async fn a_stray_admitted_extension_on_a_network_listener_is_a_401() {
    let r = rig(false);
    let (status, _) = admitted(&r, "me", "GET", "/v1/me", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(r.api.calls().is_empty());
}

/// An admitted `sessions.detach` is its own principal: it cannot detach the
/// owner's subscriptions (the owner is `local`).
#[tokio::test]
async fn an_admitted_detach_never_acts_as_the_owner() {
    let r = rig(true);
    let body = Some(serde_json::json!({ "client_id": "owner-client" }));
    let (status, _) = admitted(
        &r,
        "sessions.detach",
        "POST",
        "/v1/sessions/s1/detach",
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        call(&r, "POST", "/v1/sessions/s1/detach", None).await,
        StatusCode::OK
    );
    assert_eq!(
        r.api.principals.lock().unwrap().as_slice(),
        ["detach:a:sessions.detach", "detach:local"]
    );
}

/// A streaming capability is refused in-process (it would never complete under
/// `oneshot` and would pin the sequential inbox executor).
#[tokio::test]
async fn in_process_dispatch_refuses_streaming_capabilities() {
    let r = rig(true);
    for capability in ["events.subscribe", "sessions.attach", "views.subscribe"] {
        let (status, _) = admitted(&r, capability, "GET", "/v1/events/sse", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{capability}");
    }
    let (status, _) = dispatch_owner(
        r.state.clone(),
        "events.subscribe",
        "GET",
        "/v1/events/sse",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
