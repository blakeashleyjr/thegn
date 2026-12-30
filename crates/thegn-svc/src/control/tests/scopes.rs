//! Scope enforcement, authentication and request shapes.

use super::*;

/// An authenticated route must leave a current-thread executor schedulable
/// while its control-store mutex is held by another thread.
#[tokio::test(flavor = "current_thread")]
async fn authenticated_http_route_waits_for_store_without_blocking_executor() {
    let r = rig(false);
    let bearer = token(&r, "read");
    let db = Arc::clone(&r.db);
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _guard = db.lock().unwrap();
        held_tx.send(()).unwrap();
        release_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .is_ok()
    });
    held_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();

    let release = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        release_tx.send(()).unwrap();
    });
    assert_eq!(
        call(&r, "GET", "/v1/me", Some(&bearer)).await,
        StatusCode::OK
    );
    release.await.unwrap();
    assert!(
        holder.join().unwrap(),
        "current-thread executor could not release the deliberately held store"
    );
}

/// Pairing-management routes must leave a current-thread executor schedulable
/// while the control-store mutex is held by another thread.
#[tokio::test(flavor = "current_thread")]
async fn pairing_store_routes_wait_for_store_without_blocking_executor() {
    let r = rig(true);
    let mut pending = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read"),
        "pending",
        None,
        None,
        1_000,
    );
    pending.row.approved_at = None;
    let token_bearer = token(&r, "read");
    let code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "code",
        None,
        None,
        1_000,
    );
    {
        use thegn_core::store::ControlStore;
        let db = r.db.lock().unwrap();
        db.put_pairing(&pending.row).unwrap();
        db.put_pairing(&code.row).unwrap();
    }

    with_store_held_by_other_thread(Arc::clone(&r.db), async {
        assert_eq!(call(&r, "GET", "/v1/pairings", None).await, StatusCode::OK);
    })
    .await;
    with_store_held_by_other_thread(Arc::clone(&r.db), async {
        assert_eq!(call(&r, "POST", "/v1/pairings", None).await, StatusCode::OK);
    })
    .await;
    let approve_path = format!("/v1/pairings/{}/approve", pending.row.pairing_id);
    with_store_held_by_other_thread(Arc::clone(&r.db), async {
        assert_eq!(call(&r, "POST", &approve_path, None).await, StatusCode::OK);
    })
    .await;
    let revoke_path = format!("/v1/pairings/{}", pairing_id_of(&token_bearer));
    with_store_held_by_other_thread(Arc::clone(&r.db), async {
        assert_eq!(call(&r, "DELETE", &revoke_path, None).await, StatusCode::OK);
    })
    .await;
    let local_path = format!("/_local/pairings/{}", code.row.pairing_id);
    with_store_held_by_other_thread(Arc::clone(&r.db), async {
        assert_eq!(call(&r, "DELETE", &local_path, None).await, StatusCode::OK);
    })
    .await;
}

#[tokio::test]
async fn control_unauthorized_401() {
    let r = rig(false);
    let request = Request::builder()
        .method("GET")
        .uri("/v1/sessions")
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();

    assert_eq!(
        error_code(response).await,
        (
            StatusCode::UNAUTHORIZED,
            crate::control::ControlErrorCode::Unauthorized
        )
    );
}

#[tokio::test]
async fn control_scope_forbidden_403() {
    let r = rig(false);
    let no_scopes = token(&r, "");
    let request = Request::builder()
        .method("GET")
        .uri("/v1/fleet")
        .header("authorization", format!("Bearer {no_scopes}"))
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();

    assert_eq!(
        error_code(response).await,
        (
            StatusCode::FORBIDDEN,
            crate::control::ControlErrorCode::NoScope
        )
    );
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn control_malformed_json_400_code() {
    let r = rig(false);
    let admin = token(&r, "read,write,git,admin");
    let request = Request::builder()
        .method("POST")
        .uri("/v1/sessions")
        .header("authorization", format!("Bearer {admin}"))
        .header("content-type", "application/json")
        .body(Body::from("not json"))
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();

    assert_eq!(
        error_code(response).await,
        (
            StatusCode::BAD_REQUEST,
            crate::control::ControlErrorCode::BadRequest
        )
    );
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn control_oversized_body_413() {
    let r = rig(false);
    let admin = token(&r, "read,write,git,admin");
    let request = Request::builder()
        .method("POST")
        .uri("/v1/sessions")
        .header("authorization", format!("Bearer {admin}"))
        .header("content-type", "application/json")
        .body(Body::from(vec![b' '; 3 * 1024 * 1024]))
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();

    assert_eq!(
        error_code(response).await,
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            crate::control::ControlErrorCode::ResourceExhausted
        )
    );
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn control_unknown_route_404() {
    let r = rig(false);
    let request = Request::builder()
        .method("GET")
        .uri("/v1/not-a-route")
        .body(Body::empty())
        .unwrap();
    let response = crate::control::http::normalize_assembled_router(router(r.state.clone()))
        .oneshot(request)
        .await
        .unwrap();

    assert_eq!(
        error_code(response).await,
        (
            StatusCode::NOT_FOUND,
            crate::control::ControlErrorCode::NotFound
        )
    );
}

#[tokio::test]
async fn retired_calendar_ingest_route_returns_control_not_found() {
    let r = rig(false);
    let admin = token(&r, "read,write,git,admin");
    let request = Request::builder()
        .method("POST")
        .uri("/v1/calendar/sources/fixture/events")
        .header("authorization", format!("Bearer {admin}"))
        .header("content-type", "application/json")
        .body(Body::from(r#"{"events":[]}"#))
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();

    assert_eq!(
        error_code(response).await,
        (
            StatusCode::NOT_FOUND,
            crate::control::ControlErrorCode::NotFound
        )
    );
}

#[tokio::test]
async fn control_json_rejections_keep_status_code_and_framework_diagnostic() {
    let r = rig(false);
    let admin = token(&r, "read,write,git,admin");
    for (content_type, body, expected_status) in [
        (
            Some("application/json"),
            "{}",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (None, "{}", StatusCode::UNSUPPORTED_MEDIA_TYPE),
    ] {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/v1/sessions")
            .header("authorization", format!("Bearer {admin}"));
        if let Some(content_type) = content_type {
            builder = builder.header("content-type", content_type);
        }
        let response = router(r.state.clone())
            .oneshot(builder.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let error: crate::control::ErrorBody = serde_json::from_slice(&bytes).unwrap();

        assert_eq!(status, expected_status);
        assert_eq!(error.code, crate::control::ControlErrorCode::BadRequest);
        assert!(!error.error.is_empty());
        assert_ne!(error.error, "malformed request");
    }
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn authenticated_service_resource_exhausted_keeps_typed_http_envelope() {
    let r = rig(false);
    r.api
        .fail_issues_list_with_resource_exhausted
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let read = token(&r, "read");
    let request = Request::builder()
        .method("GET")
        .uri("/v1/issues")
        .header("authorization", format!("Bearer {read}"))
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let error: crate::control::ErrorBody = serde_json::from_slice(&bytes).unwrap();

    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        error.code,
        crate::control::ControlErrorCode::ResourceExhausted
    );
    assert_eq!(
        error.error,
        "resource exhausted: recording issue fixture queue is full"
    );
    assert_eq!(r.api.calls(), ["issues_list"]);
}

#[tokio::test]
async fn read_scope_covers_exactly_the_read_surface() {
    let r = rig(false);
    let read = token(&r, "read");
    for (method, path) in [
        ("GET", "/v1/sessions"),
        ("GET", "/v1/worktrees"),
        ("GET", "/v1/skills"),
        ("GET", "/v1/leases"),
        ("GET", "/v1/me"),
        ("GET", "/v1/fleet"),
        ("GET", "/v1/sessions/s1/snapshot"),
        ("GET", "/v1/agent/sessions"),
        ("GET", "/v1/git/status?worktree=%2Fw"),
        ("GET", "/v1/merge/list?worktree=%2Fw"),
        ("GET", "/v1/pr/status"),
    ] {
        assert_eq!(
            call(&r, method, path, Some(&read)).await,
            StatusCode::OK,
            "{method} {path} must be readable with read scope"
        );
    }
}

#[tokio::test]
async fn fleet_list_is_read_scoped_and_never_reaches_the_api_without_it() {
    let r = rig(false);
    let none = token(&r, "");
    assert_eq!(
        call(&r, "GET", "/v1/fleet", Some(&none)).await,
        StatusCode::FORBIDDEN
    );
    assert!(r.api.calls().is_empty(), "refusal happens before the trait");

    let read = token(&r, "read");
    let req = Request::builder()
        .method("GET")
        .uri("/v1/fleet")
        .header("authorization", format!("Bearer {read}"))
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["generated_ms"], 42);
    assert_eq!(value["view"]["rows"][0]["provider"], "fly");
    assert_eq!(r.api.calls(), ["fleet_list"]);
}

#[tokio::test]
async fn preview_fetch_requires_exec_scope_before_the_api() {
    let r = rig(false);
    let none = token(&r, "");
    assert_eq!(
        call(&r, "POST", "/v1/preview/fetch", Some(&none)).await,
        StatusCode::FORBIDDEN
    );
    assert!(r.api.calls().is_empty());

    let read = token(&r, "read");
    assert_eq!(
        router(r.state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/preview/fetch")
                    .header("authorization", format!("Bearer {read}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"url":"http://127.0.0.1:2375/containers/json"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn preview_fetch_authenticates_before_decoding_its_bounded_body() {
    let r = rig(false);
    let none = token(&r, "");
    let request = |bearer: &str| {
        Request::builder()
            .method("POST")
            .uri("/v1/preview/fetch")
            .header("authorization", format!("Bearer {bearer}"))
            .header("content-type", "application/json")
            .body(Body::from("not json"))
            .unwrap()
    };
    let response = router(r.state.clone())
        .oneshot(request(&none))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(r.api.calls().is_empty());

    let exec = token(&r, "exec");
    let response = router(r.state.clone())
        .oneshot(request(&exec))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn under_scoped_requests_are_rejected_with_zero_side_effects() {
    let r = rig(false);
    let read = token(&r, "read");
    // Write and git verbs with a read-only token: 403, and the API must have
    // recorded NO calls (rejection happens before the trait).
    for (method, path) in [
        ("POST", "/v1/sessions"),
        ("POST", "/v1/sessions/s1/input"),
        ("POST", "/v1/sessions/s1/resize"),
        ("POST", "/v1/sessions/s1/record"),
        ("POST", "/v1/sessions/s1/detach"),
        ("DELETE", "/v1/sessions/s1"),
        ("POST", "/v1/worktrees/open"),
        ("POST", "/v1/worktrees"),
        ("POST", "/v1/git/stage"),
        ("POST", "/v1/git/commit"),
        ("POST", "/v1/merge/add"),
        ("POST", "/v1/merge/clear"),
        ("POST", "/v1/notify"),
        ("POST", "/v1/pairings"),
        ("GET", "/v1/pairings"),
        ("DELETE", "/v1/pairings/x"),
        ("POST", "/v1/pairings/x/approve"),
    ] {
        assert_eq!(
            call(&r, method, path, Some(&read)).await,
            StatusCode::FORBIDDEN,
            "{method} {path} must be forbidden for read scope"
        );
    }
    assert_eq!(
        r.api.calls(),
        Vec::<String>::new(),
        "no API call may run for a rejected request"
    );
}

#[tokio::test]
async fn worktrees_list_needs_read_and_is_rejected_before_the_api() {
    let r = rig(false);
    // A token with no scopes at all: forbidden, and the fake saw nothing.
    let none = token(&r, "");
    assert_eq!(
        call(&r, "GET", "/v1/worktrees", Some(&none)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(r.api.calls(), Vec::<String>::new());
    let read = token(&r, "read");
    assert_eq!(
        call(&r, "GET", "/v1/worktrees", Some(&read)).await,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), vec!["list_worktrees".to_string()]);
}

#[tokio::test]
async fn shared_layout_routes_enforce_read_and_write_scopes() {
    let r = rig(false);
    let none = token(&r, "");
    assert_eq!(
        call(&r, "GET", "/v1/sessions/s1/layout", Some(&none)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(&r, "POST", "/v1/sessions/s1/layout", Some(&none)).await,
        StatusCode::FORBIDDEN
    );
    assert!(
        r.api.calls().is_empty(),
        "scope denial must precede the API"
    );

    let read = token(&r, "read");
    assert_eq!(
        call(&r, "POST", "/v1/sessions/s1/layout", Some(&read)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(&r, "GET", "/v1/sessions/s1/layout", Some(&read)).await,
        StatusCode::OK
    );
    let write = token(&r, "write");
    assert_eq!(
        call(&r, "POST", "/v1/sessions/s1/layout", Some(&write)).await,
        StatusCode::OK
    );
    assert_eq!(
        r.api.calls(),
        ["shared_layout:s1", "apply_shared_layout:s1"]
    );
}

#[tokio::test]
async fn semantic_session_routes_deny_unrelated_scopes_before_the_api() {
    let r = rig(false);
    let git = token(&r, "git");
    assert_eq!(
        call(&r, "GET", "/v1/sessions/s1/model", Some(&git)).await,
        StatusCode::FORBIDDEN,
        "model read must reject a Git-only token"
    );
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let (subscribe_url, server) = layout_server(&r).await;
    let mut subscribe = subscribe_url.into_client_request().unwrap();
    subscribe
        .headers_mut()
        .insert("authorization", format!("Bearer {git}").parse().unwrap());
    let refused = tokio_tungstenite::connect_async(subscribe).await;
    match refused {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        other => panic!("expected scope refusal before WebSocket upgrade, got {other:?}"),
    }
    server.abort();
    let request = Request::builder()
        .method("POST")
        .uri("/v1/sessions/s1/layout/apply")
        .header("authorization", format!("Bearer {git}"))
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"session_id":"s1","expected_epoch":"e1","base_revision":0,"operation_id":"op1","operations":[]}"#,
        ))
        .unwrap();
    assert_eq!(
        router(r.state.clone())
            .oneshot(request)
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN,
        "layout mutation must reject a Git-only token"
    );
    let read = token(&r, "read");
    let read_only_apply = Request::builder()
        .method("POST")
        .uri("/v1/sessions/s1/layout/apply")
        .header("authorization", format!("Bearer {read}"))
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"session_id":"s1","expected_epoch":"e1","base_revision":0,"operation_id":"op2","operations":[]}"#,
        ))
        .unwrap();
    assert_eq!(
        router(r.state.clone())
            .oneshot(read_only_apply)
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN,
        "read-only pairing must not apply layout"
    );
    assert!(
        r.api.calls().is_empty(),
        "scope denial must precede the API"
    );
}

#[tokio::test]
async fn shared_layout_update_must_match_the_route_session() {
    let r = rig(false);
    let write = token(&r, "write");
    let request = Request::builder()
        .method("POST")
        .uri("/v1/sessions/s1/layout")
        .header("authorization", format!("Bearer {write}"))
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"session_id":"s2","expected_epoch":"epoch","expected_sequence":0,"panes":["s2"]}"#,
        ))
        .unwrap();
    assert_eq!(
        router(r.state.clone())
            .oneshot(request)
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert!(
        r.api.calls().is_empty(),
        "mismatched session must not reach the API"
    );
}

#[test]
fn semantic_layout_stream_checks_snapshot_identity_and_keeps_focus_private() {
    let mismatched = crate::control::SessionModel {
        session_id: "other-session".into(),
        revision: 4,
        model: serde_json::json!({"private": true}),
    };
    assert!(!layout_model_matches_session(&mismatched, "s1"));

    let focus = EventFrame::FocusChanged(thegn_core::control_wire::FocusChanged {
        session_id: "s1".into(),
        pane: Some(7),
    });
    // Two subscribers to the same session must both be excluded: this frame
    // describes the origin client's local view, not shared session state.
    for (_client, session) in [("client-a", "s1"), ("client-b", "s1")] {
        assert!(matching_layout_delta(&focus, session, 4).is_none());
    }
}

#[tokio::test]
async fn semantic_layout_stream_rejects_mismatched_snapshot_before_upgrade() {
    let r = rig(false);
    *r.api.semantic_model.lock().unwrap() = Some(crate::control::SessionModel {
        session_id: "other-session".into(),
        revision: 4,
        model: serde_json::json!({"private": true}),
    });
    let read = token(&r, "read");
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let (subscribe_url, server) = layout_server(&r).await;
    let mut subscribe = subscribe_url.into_client_request().unwrap();
    subscribe
        .headers_mut()
        .insert("authorization", format!("Bearer {read}").parse().unwrap());
    let refused = tokio_tungstenite::connect_async(subscribe).await;
    match refused {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        other => panic!("mismatched model must be refused before WebSocket upgrade: {other:?}"),
    }
    server.abort();
    assert_eq!(r.api.calls(), ["session_model:s1"]);
}

#[tokio::test]
async fn folder_assignment_requires_git_scope_and_reaches_the_control_api() {
    let r = rig(false);
    let read = token(&r, "read");
    assert_eq!(
        call(&r, "POST", "/v1/worktrees/folder", Some(&read)).await,
        StatusCode::FORBIDDEN
    );
    assert!(
        r.api.calls().is_empty(),
        "scope denial must precede the API"
    );

    let git = token(&r, "git");
    assert_eq!(
        call(&r, "POST", "/v1/worktrees/folder", Some(&git)).await,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["folder_assign:/w:Some(\"Agents\")"]);

    // A write token alone is not enough: folder assignment is Git-scoped.
    let write = token(&r, "write");
    assert_eq!(
        call(&r, "POST", "/v1/worktrees/folder", Some(&write)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(r.api.calls().len(), 1, "write token must not reach the API");
}

#[tokio::test]
async fn sandbox_profile_set_requires_admin_and_read_requires_read() {
    let r = rig(false);
    let read = token(&r, "read");
    assert_eq!(
        call(
            &r,
            "GET",
            "/v1/worktrees/sandbox-profile?worktree=%2Fw",
            Some(&read)
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["sandbox_profile:/w"]);
    assert_eq!(
        call(&r, "POST", "/v1/worktrees/sandbox-profile/set", Some(&read)).await,
        StatusCode::FORBIDDEN
    );
    let git = token(&r, "git");
    assert_eq!(
        call(&r, "POST", "/v1/worktrees/sandbox-profile/set", Some(&git)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        r.api.calls().len(),
        1,
        "denied tokens must not reach the API"
    );

    let admin = token(&r, "admin");
    assert_eq!(
        call(
            &r,
            "POST",
            "/v1/worktrees/sandbox-profile/set",
            Some(&admin)
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        r.api.calls(),
        [
            "sandbox_profile:/w",
            "sandbox_profile_set:/w:Some(\"sealed\")"
        ]
    );
}

async fn post_folder(r: &Rig, bearer: &str, body: &'static str) -> StatusCode {
    let req = Request::builder()
        .method("POST")
        .uri("/v1/worktrees/folder")
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    router(r.state.clone()).oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn folder_assignment_shape_is_strict_and_clearing_is_explicit() {
    let r = rig(false);
    let git = token(&r, "git");
    // Misspelled field, empty body, neither, both: all rejected before the API.
    for body in [
        r#"{"worktree":"/w","folder":"A","clera":true}"#,
        r#"{}"#,
        r#"{"worktree":"/w"}"#,
        r#"{"worktree":"/w","folder":"A","clear":true}"#,
    ] {
        let status = post_folder(&r, &git, body).await;
        assert!(status.is_client_error(), "{body} -> {status}");
    }
    assert!(r.api.calls().is_empty());
    assert_eq!(
        post_folder(&r, &git, r#"{"worktree":"/w","clear":true}"#).await,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["folder_assign:/w:None"]);
}

/// One call of the native-client catalog rows, with the scope it needs.
struct NativeRow {
    method: &'static str,
    path: &'static str,
    /// The scope the verb requires, and the lower one that must be refused.
    needs: &'static str,
    refused_with: &'static str,
    body: &'static str,
    /// What the fake must have recorded after the authorised call.
    recorded: &'static str,
}

const NATIVE_ROWS: &[NativeRow] = &[
    NativeRow {
        method: "POST",
        path: "/v1/git/sync",
        needs: "git",
        refused_with: "write",
        body: r#"{"worktree":"/w","op":"push"}"#,
        recorded: "git_sync:/w:Push",
    },
    NativeRow {
        method: "GET",
        path: "/v1/git/diff?worktree=%2Fw&path=src%2Fa.rs&offset=2&limit=5",
        needs: "read",
        refused_with: "",
        body: "",
        recorded: "git_diff:/w:Some(\"src/a.rs\")",
    },
    NativeRow {
        method: "GET",
        path: "/v1/bindings?worktree=%2Fw",
        needs: "read",
        refused_with: "",
        body: "",
        recorded: "bindings_list:/w",
    },
    NativeRow {
        method: "POST",
        path: "/v1/bindings",
        needs: "write",
        refused_with: "read",
        body: r#"{"worktree":"/w","kind":"identity","name":"work"}"#,
        recorded: "bindings_set:/w:Identity:Some(\"work\")",
    },
    NativeRow {
        method: "POST",
        path: "/v1/connections/act",
        needs: "admin",
        refused_with: "write",
        body: r#"{"worktree":"/w","provider":"linear","account":"work","client":"linear","owner_kind":"provider","owner":"issue-tracker","scope":"issue tracker","action":"reconnect"}"#,
        recorded: "connections_act:/w:linear:work:Reconnect",
    },
    NativeRow {
        method: "GET",
        path: "/v1/workspaces",
        needs: "read",
        refused_with: "",
        body: "",
        recorded: "workspaces_list",
    },
    NativeRow {
        method: "POST",
        path: "/v1/workspaces",
        needs: "write",
        refused_with: "read",
        body: r#"{"path":"/r"}"#,
        recorded: "workspace_add:/r",
    },
    NativeRow {
        method: "POST",
        path: "/v1/workspaces/remove",
        needs: "write",
        refused_with: "read",
        body: r#"{"repo":"/r"}"#,
        recorded: "workspace_remove:/r",
    },
    NativeRow {
        method: "POST",
        path: "/v1/worktrees/remove",
        needs: "git",
        refused_with: "write",
        body: r#"{"worktree":"/w","delete_files":true,"force":true}"#,
        recorded: "worktree_remove:/w:files=true:force=true",
    },
    NativeRow {
        method: "POST",
        path: "/v1/worktrees/rename",
        needs: "git",
        refused_with: "write",
        body: r#"{"worktree":"/w","to":"feat"}"#,
        recorded: "worktree_rename:/w:feat",
    },
    NativeRow {
        method: "POST",
        path: "/v1/sidebar/reorder",
        needs: "write",
        refused_with: "read",
        body: r#"{"kind":"folder","repo":"/r","folder":"A","before":"B"}"#,
        recorded: "sidebar_reorder:Folder { repo: \"/r\", folder: \"A\", before: Some(\"B\"), direction: None }",
    },
    NativeRow {
        method: "POST",
        path: "/v1/pool/target",
        needs: "write",
        refused_with: "read",
        body: r#"{"worktree":"/w","delta":-1}"#,
        recorded: "pool_target_adjust:/w:-1",
    },
    NativeRow {
        method: "POST",
        path: "/v1/notify/read",
        needs: "write",
        refused_with: "read",
        body: r#"{"id":7}"#,
        recorded: "notify_mark_read:7",
    },
    NativeRow {
        method: "POST",
        path: "/v1/notify/read-all",
        needs: "write",
        refused_with: "read",
        body: r#"{"worktree":"/w"}"#,
        recorded: "notify_mark_all_read:Some(\"/w\")",
    },
    NativeRow {
        method: "POST",
        path: "/v1/pr_queue/add",
        needs: "git",
        refused_with: "write",
        body: r#"{"worktree":"/w","pr":7}"#,
        recorded: "pr_queue_add:/w:Some(7)",
    },
    NativeRow {
        method: "POST",
        path: "/v1/pr_queue/refresh",
        needs: "git",
        refused_with: "write",
        body: r#"{"repo":"/r"}"#,
        recorded: "pr_queue_refresh:/r",
    },
    // Exposing a port is an admin decision; taking an exposure down is a write.
    NativeRow {
        method: "POST",
        path: "/v1/shares/start",
        needs: "admin",
        refused_with: "write",
        body: r#"{"worktree":"/w","port":3000,"reach":"team"}"#,
        recorded: "shares_start:/w:3000:Some(\"team\")",
    },
    NativeRow {
        method: "POST",
        path: "/v1/shares/stop",
        needs: "write",
        refused_with: "read",
        body: r#"{"worktree":"/w","port":3000}"#,
        recorded: "shares_stop:/w:Some(3000)",
    },
    NativeRow {
        method: "POST",
        path: "/v1/forwards/add",
        needs: "admin",
        refused_with: "write",
        body: r#"{"worktree":"/w","container_port":8080}"#,
        recorded: "forwards_add:/w:8080",
    },
    NativeRow {
        method: "POST",
        path: "/v1/forwards/remove",
        needs: "write",
        refused_with: "read",
        body: r#"{"worktree":"/w","container_port":8080}"#,
        recorded: "forwards_remove:/w:8080",
    },
    NativeRow {
        method: "GET",
        path: "/v1/info?worktree=%2Fw",
        needs: "read",
        refused_with: "",
        body: "",
        recorded: "info_get:Some(\"/w\"):None:full=false",
    },
];

async fn send_native(r: &Rig, row: &NativeRow, bearer: Option<&str>, body: &str) -> StatusCode {
    let mut req = Request::builder().method(row.method).uri(row.path);
    if let Some(t) = bearer {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let mut req = req
        .header("content-type", "application/json")
        .body(if row.method == "POST" {
            Body::from(body.to_string())
        } else {
            Body::empty()
        })
        .unwrap();
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(crate::ipc::IpcConnectInfo {
            endpoint: "test".into(),
            peer: crate::ipc::PeerIdentity::UnixEuid(1000),
        }));
    router(r.state.clone()).oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn native_client_rows_enforce_scope_before_the_api_and_reach_it_when_allowed() {
    for row in NATIVE_ROWS {
        let r = rig(false);
        // No credential: refused, and the API saw nothing.
        assert_eq!(
            send_native(&r, row, None, row.body).await,
            StatusCode::UNAUTHORIZED,
            "{} {}",
            row.method,
            row.path
        );
        // One scope short: refused before the API.
        if !row.refused_with.is_empty() {
            let short = token(&r, row.refused_with);
            assert_eq!(
                send_native(&r, row, Some(&short), row.body).await,
                StatusCode::FORBIDDEN,
                "{} {} with {}",
                row.method,
                row.path,
                row.refused_with
            );
        }
        assert!(
            r.api.calls().is_empty(),
            "{} {}: a refused call must not reach the API: {:?}",
            row.method,
            row.path,
            r.api.calls()
        );
        // The required scope: through, exactly once.
        let ok = token(&r, row.needs);
        assert_eq!(
            send_native(&r, row, Some(&ok), row.body).await,
            StatusCode::OK,
            "{} {}",
            row.method,
            row.path
        );
        assert_eq!(r.api.calls(), [row.recorded], "{} {}", row.method, row.path);
    }
}

#[tokio::test]
async fn native_client_request_shapes_are_strict() {
    let r = rig(false);
    let git = token(&r, "git");
    let write = token(&r, "write");
    let sync = &NATIVE_ROWS[0];
    for body in [
        r#"{"worktree":"/w","op":"push","force":true}"#,
        r#"{"worktree":"/w","op":"rebase"}"#,
        r#"{"op":"push"}"#,
        "{}",
    ] {
        let status = send_native(&r, sync, Some(&git), body).await;
        assert!(status.is_client_error(), "{body} -> {status}");
    }
    let reorder = NATIVE_ROWS
        .iter()
        .find(|row| row.path == "/v1/sidebar/reorder")
        .unwrap();
    for body in [
        r#"{"kind":"column","repo":"/r"}"#,
        r#"{"kind":"folder","repo":"/r"}"#,
        r#"{"kind":"workspace","repo":"/r","after":"x"}"#,
        r#"{"repo":"/r"}"#,
    ] {
        let status = send_native(&r, reorder, Some(&write), body).await;
        assert!(status.is_client_error(), "{body} -> {status}");
    }
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
    // The three reorder kinds all decode.
    for (body, call) in [
        (
            r#"{"kind":"worktree","worktree":"/w","before":"/x","folder":"F"}"#,
            "sidebar_reorder:Worktree { worktree: \"/w\", before: Some(\"/x\"), folder: Some(\"F\"), direction: None }",
        ),
        (
            r#"{"kind":"workspace","repo":"/r"}"#,
            "sidebar_reorder:Workspace { repo: \"/r\", before: None, direction: None }",
        ),
    ] {
        assert_eq!(
            send_native(&r, reorder, Some(&write), body).await,
            StatusCode::OK
        );
        assert_eq!(r.api.calls().last().map(String::as_str), Some(call));
    }
}

/// THE-3417 guard: a route-to-host token (the only target-bound credential)
/// holds just `merge_add`, so a session verb such as `split` is refused by the
/// scope check before the API.
#[tokio::test]
async fn route_to_host_token_is_refused_on_session_verbs() {
    let r = rig(false);
    let bound = token_with_label(
        &r,
        "merge_add",
        RouteToHostTokenBinding {
            owner: "provider/account/sandbox-a".into(),
            worktree: "/w".into(),
        }
        .label(),
    );
    let (status, _) = post_json(
        &r,
        "/v1/sessions/s1/split",
        &bound,
        serde_json::json!({"dir": "right", "argv": []}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
}

#[tokio::test]
async fn skills_list_is_metadata_only_and_read_scoped() {
    let r = rig(false);
    let none = token(&r, "");
    assert_eq!(
        call(&r, "GET", "/v1/skills", Some(&none)).await,
        StatusCode::FORBIDDEN
    );
    assert!(r.api.calls().is_empty());
    let read = token(&r, "read");
    let req = Request::builder()
        .method("GET")
        .uri("/v1/skills")
        .header("authorization", format!("Bearer {read}"))
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["skills"][0]["name"], "mq");
    assert!(value.get("worktree").is_none());
    assert_eq!(r.api.calls(), ["list_skills"]);
}

#[tokio::test]
async fn git_scope_commits_but_cannot_type_into_terminals() {
    let r = rig(false);
    let git = token(&r, "git");
    // The mobile stage/commit contract: git scope routes stage/commit…
    assert_eq!(
        call(&r, "POST", "/v1/git/stage", Some(&git)).await,
        StatusCode::OK
    );
    assert_eq!(
        call(&r, "POST", "/v1/git/commit", Some(&git)).await,
        StatusCode::OK
    );
    // …and the git-adjacent merge add/clear verbs.
    assert_eq!(
        call(&r, "POST", "/v1/merge/add", Some(&git)).await,
        StatusCode::OK
    );
    assert_eq!(
        call(&r, "POST", "/v1/merge/clear", Some(&git)).await,
        StatusCode::OK
    );
    assert_eq!(
        r.api.calls(),
        vec![
            "git_stage".to_string(),
            "git_commit".to_string(),
            "merge_add".to_string(),
            "merge_clear".to_string(),
        ]
    );
    // …but must NOT reach a terminal (Git ⊅ Write) or admin surface.
    assert_eq!(
        call(&r, "POST", "/v1/sessions/s1/input", Some(&git)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(&r, "GET", "/v1/pairings", Some(&git)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(r.api.calls().len(), 4, "rejections added no calls");
}

#[tokio::test]
async fn merge_add_scope_reaches_only_the_return_route() {
    let r = rig(false);
    let token = token(&r, "merge_add");
    assert_eq!(
        call(&r, "POST", "/v1/merge/add", Some(&token)).await,
        StatusCode::FORBIDDEN,
        "a generic MergeAdd token has no worktree binding and must fail closed"
    );
    for (method, path) in [
        ("GET", "/v1/merge/list?worktree=%2Fw"),
        ("POST", "/v1/merge/clear"),
        ("POST", "/v1/git/stage"),
        ("POST", "/v1/git/commit"),
        ("GET", "/v1/worktrees"),
    ] {
        assert_eq!(
            call(&r, method, path, Some(&token)).await,
            StatusCode::FORBIDDEN,
            "{method} {path} escaped the merge-add-only grant"
        );
    }
    assert!(
        r.api.calls().is_empty(),
        "rejections must not reach the API"
    );
}

#[tokio::test]
async fn route_to_host_token_cannot_enqueue_another_remote_or_local_worktree() {
    let r = rig(false);
    let token = token_with_label(
        &r,
        "merge_add",
        RouteToHostTokenBinding {
            owner: "provider/account/sandbox-a".into(),
            worktree: "/opaque/remote-a".into(),
        }
        .label(),
    );

    assert_eq!(
        merge_add_for(&r, &token, "/opaque/remote-a").await,
        StatusCode::OK
    );
    assert_eq!(
        merge_add_for(&r, &token, "/opaque/remote-b").await,
        StatusCode::FORBIDDEN,
        "a route token must not enqueue another remote worktree"
    );
    assert_eq!(
        merge_add_for(&r, &token, "/host/local-worktree").await,
        StatusCode::FORBIDDEN,
        "a route token must not enqueue a registered local worktree"
    );
    assert_eq!(r.api.calls(), ["merge_add"]);
}

#[tokio::test]
async fn missing_revoked_and_expired_tokens_are_401() {
    let r = rig(false);
    assert_eq!(
        call(&r, "GET", "/v1/sessions", None).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&r, "GET", "/v1/sessions", Some("garbage")).await,
        StatusCode::UNAUTHORIZED
    );
    // Revoked.
    let t = token(&r, "read");
    {
        use thegn_core::store::ControlStore;
        let (_, parts) = thegn_core::control::parse_token(&t).unwrap();
        r.db.lock()
            .unwrap()
            .revoke_pairing(&parts.id, 2_000)
            .unwrap();
    }
    assert_eq!(
        call(&r, "GET", "/v1/sessions", Some(&t)).await,
        StatusCode::UNAUTHORIZED
    );
    // Expired: the HTTP layer checks wall-clock time, so an epoch-ms expiry
    // of 2_000 is long past. Same scopes as a live token, still refused.
    let expired = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read"),
        "test",
        None,
        Some(2_000),
        1_000,
    );
    {
        use thegn_core::store::ControlStore;
        r.db.lock().unwrap().put_pairing(&expired.row).unwrap();
    }
    assert_eq!(
        call(&r, "GET", "/v1/sessions", Some(&expired.token)).await,
        StatusCode::UNAUTHORIZED
    );
    assert!(r.api.calls().is_empty());
    // Control: an otherwise identical unexpired token is accepted, so the
    // 401s above are the revocation and expiry, not the fixture.
    let live = token(&r, "read");
    assert_eq!(
        call(&r, "GET", "/v1/sessions", Some(&live)).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn me_reflects_the_presented_token_scope_switch() {
    // "Switch account or scope": stateless bearer — switching tokens between
    // requests changes the authorized scope, visible via /v1/me.
    let r = rig(false);
    let read = token(&r, "read");
    let admin = token(&r, "read,write,git,admin");
    for (tok, expect) in [(&read, "read"), (&admin, "read,write,git,admin")] {
        let req = Request::builder()
            .method("GET")
            .uri("/v1/me")
            .header("authorization", format!("Bearer {tok}"))
            .body(Body::empty())
            .unwrap();
        let res = router(r.state.clone()).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v.get("scopes").and_then(|s| s.as_str()), Some(expect));
    }
}

#[tokio::test]
async fn automation_and_tool_verbs_have_catalog_routes_and_exact_scopes() {
    for (capability, path) in [
        ("automations.list", "/v1/automations"),
        ("automations.test", "/v1/automations/test"),
        ("tools.run", "/v1/tools/run"),
    ] {
        assert!(
            crate::control::routes::ROUTES
                .iter()
                .any(|route| route.path == path && route.caps.contains(&capability)),
            "missing route/catalog projection for {capability}"
        );
        assert!(
            thegn_core::capability::CATALOG
                .iter()
                .any(|entry| entry.id.as_str() == capability),
            "missing capability catalog row for {capability}"
        );
    }

    let r = rig(false);
    let read = token(&r, "read");
    let exec = token(&r, "exec");

    assert_eq!(
        call(&r, "GET", "/v1/automations", Some(&read)).await,
        StatusCode::OK
    );
    let test_request = Request::builder()
        .method("POST")
        .uri("/v1/automations/test")
        .header("authorization", format!("Bearer {read}"))
        .header("content-type", "application/json")
        .body(Body::from(r#"{"rule":"green","event":{}}"#))
        .unwrap();
    assert_eq!(
        router(r.state.clone())
            .oneshot(test_request)
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    let tool_request = |bearer: &str| {
        Request::builder()
            .method("POST")
            .uri("/v1/tools/run")
            .header("authorization", format!("Bearer {bearer}"))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"name":"trusted-tool","worktree":"/w"}"#))
            .unwrap()
    };
    assert_eq!(
        router(r.state.clone())
            .oneshot(tool_request(&read))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    // THE-3419: the Exec-only success above already fails if the route is
    // loosened to Write, since Exec does not satisfy Write. This assertion
    // directly proves that a write-capable token is refused before the handler.
    let write = token(&r, "read,write,git");
    assert_eq!(
        router(r.state.clone())
            .oneshot(tool_request(&write))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert!(
        !r.api.calls().iter().any(|call| call == "tools_run"),
        "refused tools.run reached the handler: {:?}",
        r.api.calls()
    );
    assert_eq!(
        router(r.state.clone())
            .oneshot(tool_request(&exec))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        r.api.calls(),
        ["automations_list", "automations_test", "tools_run"]
    );
}

#[tokio::test]
async fn lead_verbs_have_catalog_routes_and_exact_scopes() {
    use thegn_core::control::{Scope, required_scope};
    // THE-2172: every Lead verb is a POST route, an API_CALLS row and one
    // catalog row, at exactly the batch's scope.
    let lead = [
        ("overview.get", "/v1/overview", Scope::Read),
        ("producers.status", "/v1/producers/status", Scope::Read),
        ("notifications.list", "/v1/notifications/list", Scope::Read),
        ("notifications.ack", "/v1/notifications/ack", Scope::Write),
        ("automations.put", "/v1/automations/put", Scope::Write),
        ("automations.rm", "/v1/automations/rm", Scope::Write),
        ("automations.enable", "/v1/automations/enable", Scope::Write),
        ("automations.runs", "/v1/automations/runs", Scope::Read),
        ("approvals.list", "/v1/approvals/list", Scope::Read),
        ("approvals.request", "/v1/approvals/request", Scope::Write),
        ("approvals.resolve", "/v1/approvals/resolve", Scope::Admin),
        ("merge.drain", "/v1/merge/drain", Scope::MergeAdd),
    ];
    for (capability, path, scope) in lead {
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
        let entry = thegn_core::capability::lookup(capability)
            .unwrap_or_else(|| panic!("missing capability catalog row for {capability}"));
        assert_eq!(required_scope(entry.verb), scope, "{capability}");
    }
    assert_eq!(
        required_scope(
            thegn_core::capability::lookup("approvals.resolve")
                .unwrap()
                .verb
        ),
        Scope::Admin
    );

    let r = rig(false);
    let read = token(&r, "read");
    let write = token(&r, "write");
    let git = token(&r, "git");
    let merge_add = token(&r, "merge_add");
    let admin = token(&r, "admin");
    let confined = token_with_label(
        &r,
        "read,merge_add",
        RouteToHostTokenBinding {
            owner: "provider/account/sandbox-a".into(),
            worktree: "/w".into(),
        }
        .label(),
    );
    let inbox_read = {
        let mut minted = auth::mint(
            TokenKind::Control,
            ScopeSet::parse("read"),
            "inbox-phone",
            None,
            None,
            1_000,
        );
        minted.row.allow_topics = vec!["notifications".into()];
        use thegn_core::store::ControlStore;
        r.db.lock().unwrap().put_pairing(&minted.row).unwrap();
        minted.token
    };
    let post = |path: &'static str, bearer: String, body: &'static str| {
        let state = r.state.clone();
        async move {
            let request = Request::builder()
                .method("POST")
                .uri(path)
                .header("authorization", format!("Bearer {bearer}"))
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            router(state).oneshot(request).await.unwrap().status()
        }
    };
    // The fake leaves every Lead method at its `Unimplemented` default, so an
    // authorized call answers 501 and a refused one 403.
    let authorized = StatusCode::NOT_IMPLEMENTED;
    // R9-M1: a read pairing with no `--allow-topic notifications` grant is
    // refused the inbox-backed verbs (default-deny, as `views.get` does); the
    // grant opens them. Verbs that do not read the inbox are not topic-gated.
    for path in ["/v1/overview", "/v1/notifications/list"] {
        assert_eq!(
            post(path, read.clone(), "{}").await,
            StatusCode::FORBIDDEN,
            "{path}"
        );
        assert_eq!(
            post(path, inbox_read.clone(), "{}").await,
            authorized,
            "{path}"
        );
    }
    assert_eq!(
        post("/v1/producers/status", read.clone(), "{}").await,
        authorized
    );
    assert_eq!(
        post("/v1/notifications/ack", read.clone(), r#"{"all":true}"#).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post("/v1/notifications/ack", write.clone(), r#"{"all":true}"#).await,
        authorized
    );
    // Granting is Admin: a write token is refused, admin passes.
    assert_eq!(
        post("/v1/approvals/resolve", write.clone(), "{}").await,
        StatusCode::FORBIDDEN
    );
    let resolve = r#"{"issue_id":"local:x","stage":"code","commit_sha":"0123456789abcdef","decision":"approve","approver":"operator"}"#;
    assert_eq!(
        post("/v1/approvals/resolve", admin.clone(), "{}").await,
        StatusCode::BAD_REQUEST,
        "an incomplete answer is a 400 once authorized"
    );
    assert_eq!(
        post("/v1/approvals/resolve", admin, resolve).await,
        authorized
    );
    // A non-object body is a 400 once authorized.
    assert_eq!(
        post("/v1/approvals/list", read.clone(), "[]").await,
        StatusCode::BAD_REQUEST
    );
    // merge.drain: an unbound caller needs git; a naked merge_add grant fails.
    assert_eq!(
        post("/v1/merge/drain", git, r#"{"worktree":"/w"}"#).await,
        authorized
    );
    assert_eq!(
        post("/v1/merge/drain", merge_add, r#"{"worktree":"/w"}"#).await,
        StatusCode::FORBIDDEN
    );
    // A worktree-confined route-to-host token never reaches a Lead verb, not
    // even the cross-worktree reads its `read` grant would otherwise allow.
    assert_eq!(
        post("/v1/merge/drain", confined.clone(), r#"{"worktree":"/w"}"#).await,
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        post("/v1/overview", confined, "{}").await,
        StatusCode::PRECONDITION_FAILED
    );
}

/// THE-2197: pause is Write, resume is Admin, and a Lead token is refused
/// resume even when it somehow holds admin scope.
#[tokio::test]
async fn automations_pause_is_write_and_resume_refuses_write_and_lead_tokens() {
    use thegn_core::control::{Scope, required_scope};
    for (capability, path, scope) in [
        ("automations.pause", "/v1/automations/pause", Scope::Write),
        ("automations.resume", "/v1/automations/resume", Scope::Admin),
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
    }

    let r = rig(false);
    let read = token(&r, "read");
    let write = token(&r, "write");
    let admin = token(&r, "admin");
    let lead = token_with_label(&r, "read,write,admin", LEAD_LABEL.to_string());
    // The fake leaves both methods at `Unimplemented`: authorized = 501.
    let authorized = StatusCode::NOT_IMPLEMENTED;
    let pause = "/v1/automations/pause";
    let resume = "/v1/automations/resume";
    let empty = serde_json::json!({});
    assert_eq!(
        post_json(&r, pause, &read, empty.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post_json(&r, pause, &write, empty.clone()).await.0,
        authorized
    );
    assert_eq!(
        post_json(&r, pause, &lead, empty.clone()).await.0,
        authorized
    );
    assert_eq!(
        post_json(&r, resume, &write, empty.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post_json(&r, resume, &admin, empty.clone()).await.0,
        authorized
    );
    let (status, body) = post_json(&r, resume, &lead, empty).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let text = refusal_text(&body);
    assert!(
        text.starts_with(thegn_core::lead_confine::REFUSAL_PREFIX),
        "{body}"
    );
    assert!(
        text.contains("only the operator resumes automations"),
        "{body}"
    );
}

#[tokio::test]
async fn removed_browser_route_is_stably_unknown_while_preview_remains_available() {
    let r = rig(true);
    assert_eq!(call(&r, "GET", "/v1/sessions", None).await, StatusCode::OK);
    assert_eq!(call(&r, "GET", "/v1/pairings", None).await, StatusCode::OK);
    // Old HTTP clients get the router's stable unknown-route behavior, not an
    // advertised operation that can only answer Unimplemented.
    let calls_before_removed_route = r.api.calls();
    assert_eq!(
        call(&r, "POST", "/v1/browser", None).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(r.api.calls(), calls_before_removed_route);

    let exec = token(&r, "exec");
    assert_eq!(
        call(&r, "POST", "/v1/preview/fetch", Some(&exec)).await,
        StatusCode::OK
    );
    assert_eq!(
        r.api.calls().last().map(String::as_str),
        Some("preview_fetch")
    );
    // Push registration is reserved for AI 422/423 — absent in v1 (404).
    assert_eq!(
        call(&r, "POST", "/v1/push/register", None).await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn local_admin_fails_closed_for_mismatched_or_unknown_peer_but_tokens_escape() {
    let r = rig(true);
    let read = token(&r, "read");
    let mismatch = Some(crate::ipc::PeerIdentity::UnixEuid(1001));
    let unavailable = Some(crate::ipc::PeerIdentity::Unavailable("test failure".into()));

    assert_eq!(
        call_as(&r, "GET", "/v1/sessions", None, mismatch.clone()).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call_as(&r, "GET", "/v1/sessions", Some(&read), mismatch).await,
        StatusCode::OK
    );
    assert_eq!(
        call_as(&r, "GET", "/v1/sessions", None, unavailable.clone()).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call_as(&r, "GET", "/v1/sessions", Some(&read), unavailable).await,
        StatusCode::OK
    );
    assert_eq!(
        call_as(&r, "GET", "/v1/sessions", None, None).await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn local_admin_off_requires_token_even_for_same_uid() {
    let r = rig(false);
    assert_eq!(
        call(&r, "GET", "/v1/sessions", None).await,
        StatusCode::UNAUTHORIZED
    );
    let read = token(&r, "read");
    assert_eq!(
        call(&r, "GET", "/v1/sessions", Some(&read)).await,
        StatusCode::OK
    );
}

/// `daemon.shutdown` is admin-scoped: a read/git token is rejected before any
/// shutdown begins; an admin token (or a local_admin listener) reaches it.
#[tokio::test]
async fn daemon_shutdown_is_admin_scoped() {
    let r = rig(false);
    let git = token(&r, "git");
    assert_eq!(
        call(&r, "POST", "/v1/daemon/shutdown", Some(&git)).await,
        StatusCode::FORBIDDEN
    );
    assert!(
        r.api.calls().is_empty(),
        "no shutdown for a non-admin token"
    );
    let admin = token(&r, "admin");
    assert_eq!(
        call(&r, "POST", "/v1/daemon/shutdown", Some(&admin)).await,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), vec!["shutdown".to_string()]);
}

async fn post_zone_assign(r: &Rig, bearer: &str) -> StatusCode {
    let req = Request::builder()
        .method("POST")
        .uri("/v1/zones/assign")
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .body(Body::from(r#"{"repo":"/w","zone":"dev"}"#))
        .unwrap();
    router(r.state.clone()).oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn launch_catalog_is_read_scoped_and_launch_open_requires_exec() {
    let rig = rig(false);
    let api = Arc::new(FakeApi::default());
    let mut state = rig.state.clone();
    state.api = api.clone();

    let read = token(&rig, "read");
    let catalog = router(state.clone())
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/launch/catalog")
                .header("authorization", format!("Bearer {read}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(catalog.status(), StatusCode::OK);
    assert_eq!(api.calls(), vec!["launch_catalog".to_string()]);

    let write = token(&rig, "write");
    let denied = router(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/launch/open")
                .header("authorization", format!("Bearer {write}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"id":"agent:codex","worktree":"/repo/wt","rows":24,"cols":80}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(api.calls(), vec!["launch_catalog".to_string()]);

    let exec = token(&rig, "exec");
    let opened = router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/launch/open")
                .header("authorization", format!("Bearer {exec}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"id":"agent:codex","worktree":"/repo/wt","rows":24,"cols":80}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(opened.status(), StatusCode::OK);
    assert_eq!(
        api.calls(),
        vec![
            "launch_catalog".to_string(),
            "launch_open:agent:codex:/repo/wt".to_string()
        ]
    );
}

async fn post_sandbox_profile_set(r: &Rig, bearer: &str, body: &'static str) -> StatusCode {
    let req = Request::builder()
        .method("POST")
        .uri("/v1/worktrees/sandbox-profile/set")
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    router(r.state.clone()).oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn sandbox_profile_set_shape_is_strict_and_clearing_is_explicit() {
    let r = rig(false);
    let admin = token(&r, "admin");
    for body in [
        // A misspelled key must never clear the pin.
        r#"{"worktree":"/w","profle":"sealed"}"#,
        // Neither `profile` nor `clear: true`.
        r#"{"worktree":"/w"}"#,
        // Both.
        r#"{"worktree":"/w","profile":"sealed","clear":true}"#,
    ] {
        let status = post_sandbox_profile_set(&r, &admin, body).await;
        assert!(status.is_client_error(), "{body} -> {status}");
    }
    assert!(r.api.calls().is_empty());
    assert_eq!(
        post_sandbox_profile_set(&r, &admin, r#"{"worktree":"/w","clear":true}"#).await,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["sandbox_profile_set:/w:None"]);
}

#[tokio::test]
async fn zones_list_and_assign_require_read_and_git_scopes() {
    let r = rig(false);
    let read = token(&r, "read");
    assert_eq!(
        call(&r, "GET", "/v1/zones?repo=%2Fw", Some(&read)).await,
        StatusCode::OK
    );
    assert_eq!(r.api.calls(), ["zone_list:Some(\"/w\")"]);
    let write = token(&r, "write");
    assert_eq!(post_zone_assign(&r, &write).await, StatusCode::FORBIDDEN);
    let git = token(&r, "git");
    assert_eq!(post_zone_assign(&r, &git).await, StatusCode::OK);
    assert_eq!(
        r.api.calls(),
        ["zone_list:Some(\"/w\")", "zone_assign:/w:Some(\"dev\")"]
    );
}

/// `info.get` hands the whole report only to the local admin and to a pairing
/// holding `admin`; every other reader is told what was withheld.
#[tokio::test]
async fn info_get_is_full_only_for_the_local_admin_and_admin_pairings() {
    let path = "/v1/info?worktree=%2Fw";
    let r = rig(false);
    let read = token(&r, "read");
    let write_git = token(&r, "read,write,git");
    let admin = token(&r, "admin");
    for bearer in [&read, &write_git, &admin] {
        assert_eq!(call(&r, "GET", path, Some(bearer)).await, StatusCode::OK);
    }
    assert_eq!(
        r.api.calls(),
        [
            "info_get:Some(\"/w\"):None:full=false",
            "info_get:Some(\"/w\"):None:full=false",
            "info_get:Some(\"/w\"):None:full=true",
        ]
    );
    // A token holder is not the local admin because it dials from the
    // daemon's own machine; and with no credential at all it is refused.
    assert_eq!(call(&r, "GET", path, None).await, StatusCode::UNAUTHORIZED);

    // The implicit local admin (`[serve] local_admin`, same-uid peer): whole.
    let local = rig(true);
    assert_eq!(call(&local, "GET", path, None).await, StatusCode::OK);
    assert_eq!(local.api.calls(), ["info_get:Some(\"/w\"):None:full=true"]);
}

/// The push inbox dispatches in-process as the local admin on behalf of a
/// remote sender: an admitted `info.get` must get the redacted report, never the
/// whole one (the same guard `actions.invoke` has).
#[tokio::test]
async fn an_admitted_in_process_info_get_is_never_the_full_report() {
    let r = rig(true);
    let (status, body) = dispatch_local(
        r.state.clone(),
        "info.get",
        "GET",
        "/v1/info?worktree=%2Fw",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(r.api.calls(), ["info_get:Some(\"/w\"):None:full=false"]);
    assert_eq!(body["redacted"], serde_json::json!(["settings"]));
}

/// A saturated `info.get` answers `429 rate_limited` with a retry hint, like a
/// saturated search.
#[tokio::test]
async fn a_saturated_info_get_is_rate_limited_with_a_retry_hint() {
    let r = rig(false);
    let read = token(&r, "read");
    let (status, body) = get_json(&r, "/v1/info?worktree=busy", &read).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["code"], "rate_limited");
    assert_eq!(body["retryable"], true);
    assert_eq!(body["retry_after_ms"], 1000);
}

/// The two PR queue writes are strict about their bodies: an unknown field,
/// a missing target and a wrong type are client errors that never reach the
/// forge-calling API.
#[tokio::test]
async fn pr_queue_write_bodies_are_strict() {
    let r = rig(false);
    let git = token(&r, "git");
    let add = NATIVE_ROWS
        .iter()
        .find(|row| row.path == "/v1/pr_queue/add")
        .unwrap();
    let refresh = NATIVE_ROWS
        .iter()
        .find(|row| row.path == "/v1/pr_queue/refresh")
        .unwrap();
    for (row, body) in [
        (add, r#"{"worktree":"/w","base":"main"}"#),
        (add, r#"{"pr":1}"#),
        (add, r#"{"worktree":"/w","pr":"seven"}"#),
        (add, "{}"),
        (refresh, r#"{"repo":"/r","force":true}"#),
        (refresh, "{}"),
    ] {
        let status = send_native(&r, row, Some(&git), body).await;
        assert!(status.is_client_error(), "{} {body} -> {status}", row.path);
    }
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
}

/// Regression (THE-3416): RFC 9110 auth schemes are case-insensitive, so the
/// HTTP adapter accepts `bearer`/`BEARER` like `Bearer`.
#[tokio::test]
async fn http_bearer_scheme_is_case_insensitive() {
    let r = rig(false);
    let read = token(&r, "read");
    for scheme in ["Bearer", "bearer", "BEARER"] {
        let request = Request::builder()
            .method("GET")
            .uri("/v1/sessions")
            .header("authorization", format!("{scheme} {read}"))
            .body(Body::empty())
            .unwrap();
        let status = router(r.state.clone())
            .oneshot(request)
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::OK, "{scheme}");
    }
}

/// HUNT-svc-10: the auth scheme is case-insensitive (RFC 9110 §11.1); a
/// client sending `bearer <token>` was refused as unauthenticated.
#[tokio::test]
async fn bearer_scheme_is_case_insensitive() {
    let r = rig(false);
    let read = token(&r, "read");
    for scheme in ["Bearer", "bearer", "BEARER"] {
        let req = Request::builder()
            .method("GET")
            .uri("/v1/sessions")
            .header("authorization", format!("{scheme} {read}"))
            .body(Body::empty())
            .unwrap();
        let res = router(r.state.clone()).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "scheme {scheme}");
    }
    let req = Request::builder()
        .method("GET")
        .uri("/v1/sessions")
        .header("authorization", format!("Basic {read}"))
        .body(Body::empty())
        .unwrap();
    let res = router(r.state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

/// HTTP reports the poison-specific safe response, not a generic task panic.
#[tokio::test]
async fn http_auth_returns_safe_error_when_store_mutex_is_poisoned() {
    let r = rig(false);
    let bearer = token(&r, "read");
    let db = r.db.clone();
    let poisoner = std::thread::spawn(move || {
        let _guard = db.lock().unwrap();
        panic!("poison control-store mutex for regression test");
    });
    assert!(poisoner.join().is_err());

    let request = Request::builder()
        .method("GET")
        .uri("/v1/sessions")
        .header("authorization", format!("Bearer {bearer}"))
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let request_id = body_json["request_id"].as_str().expect("request id");
    assert!(crate::control::http::valid_internal_request_id(request_id));
    let logged = crate::control::http::internal_error_log_line(
        request_id,
        &anyhow::anyhow!("control store mutex was poisoned during authentication"),
    );
    assert!(logged.contains(&format!("request_id={request_id}")));
    assert!(logged.contains("control store mutex was poisoned during authentication"));
    assert!(
        String::from_utf8_lossy(&body).contains("control store is unavailable"),
        "poison response was not the safe internal error: {body:?}"
    );
}

#[tokio::test]
async fn malformed_body_is_rejected_after_auth() {
    let r = rig(false);
    let unauthenticated = Request::builder()
        .method("POST")
        .uri("/v1/automations/runs")
        .header("content-type", "application/json")
        .body(Body::from("[]"))
        .unwrap();
    let response = router(r.state.clone())
        .oneshot(unauthenticated)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let read = token(&r, "read");
    let malformed = Request::builder()
        .method("POST")
        .uri("/v1/automations/runs")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {read}"))
        .body(Body::from(r#"{"limit":"x"}"#))
        .unwrap();
    let response = router(r.state.clone()).oneshot(malformed).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let error: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(error["code"], "bad_request");
}
