//! Issue routes.

use super::*;

#[tokio::test]
async fn issues_list_http_decodes_team_state_and_label_filters_with_cursor() {
    let r = rig(false);
    let read = token(&r, "read");
    let request = Request::builder()
        .method("GET")
        .uri(concat!(
            "/v1/issues?state=todo&limit=2&project=project-1&query=needle&",
            "team=THE&label=Dogfood,triage&cursor=page-2"
        ))
        .header("authorization", format!("Bearer {read}"))
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
    let filters = r.api.issue_filters.lock().unwrap();
    assert_eq!(filters.len(), 1);
    assert_eq!(filters[0].statuses, [thegn_core::issue::IssueStatus::Todo]);
    assert_eq!(filters[0].limit, 2);
    assert_eq!(filters[0].project_id.as_deref(), Some("project-1"));
    assert_eq!(filters[0].query.as_deref(), Some("needle"));
    assert_eq!(filters[0].team.as_deref(), Some("THE"));
    assert_eq!(
        filters[0].labels,
        vec!["Dogfood".to_string(), "triage".to_string()]
    );
    assert_eq!(filters[0].cursor.as_deref(), Some("page-2"));
}

#[tokio::test]
async fn issues_list_http_query_rejections_use_the_control_bad_request_envelope() {
    let r = rig(false);
    let read = token(&r, "read");
    for query in [
        "unknown=value",
        "limit=abc",
        "cursor=",
        "state=todo&status=backlog",
        "label=Dogfood,,triage",
    ] {
        let request = Request::builder()
            .method("GET")
            .uri(format!("/v1/issues?{query}"))
            .header("authorization", format!("Bearer {read}"))
            .body(Body::empty())
            .unwrap();
        let response = router(r.state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{query}");
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "bad_request", "{query}");
    }
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn generic_issue_writes_dispatch_account_and_repo_query_params() {
    let rig = rig(true);
    for (cap, params) in [
        (
            "issues.comment",
            serde_json::json!({"id":"linear:THE-1","account":"a","repo":"/repo-a","body":"x"}),
        ),
        (
            "issues.update",
            serde_json::json!({"id":"linear:THE-1","account":"a","repo":"/repo-a","title":"x"}),
        ),
    ] {
        let params = params.as_object().expect("object params").clone();
        let (method, path, body) =
            crate::control::routes::build_call(cap, params).expect("route params");
        let (_status, _value) = dispatch_local(rig.state.clone(), cap, method, &path, body).await;
    }
    assert_eq!(
        rig.api.calls(),
        vec![
            "issues_comment:linear:THE-1:repo=/repo-a:account=a:body=x",
            "issues_update:linear:THE-1:repo=/repo-a:account=a:title=x",
        ]
    );
}

#[tokio::test]
async fn issues_update_http_returns_safe_linear_reasons_for_graphql_envelopes() {
    use crate::issue::http::TrackerHttpBudget;
    use axum::Router;
    use axum::body::Body;
    use axum::extract::Request as AxumRequest;
    use axum::http::HeaderValue;
    use axum::response::IntoResponse;
    use axum::routing::any;

    for (status, payload, reason) in [
        (
            StatusCode::OK,
            serde_json::json!({
                "data": {"issueUpdate": null},
                "errors": [{"message": "You do not have permission to update this issue; token=private"}]
            }),
            "permission denied",
        ),
        (
            StatusCode::TOO_MANY_REQUESTS,
            serde_json::json!({
                "data": {"partial": true},
                "errors": [{"message": "Rate limit exceeded; request-id=private"}]
            }),
            "rate limited",
        ),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().fallback(any(move |_: AxumRequest| {
            let payload = payload.clone();
            async move {
                let mut response = (status, Body::from(payload.to_string())).into_response();
                response.headers_mut().insert(
                    reqwest::header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                );
                response
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let rig = rig(true);
        let state = ControlState {
            api: Arc::new(FixtureLinearApi {
                backend: crate::issue::linear::LinearBackend::new_for_test(
                    "test-token".into(),
                    None,
                    Arc::new(TrackerHttpBudget::with_permits(1)),
                    &format!("http://{address}"),
                ),
            }),
            ..rig.state
        };
        let (status, body) = dispatch_local(
            state,
            "issues.update",
            "POST",
            "/v1/issues/linear%3ATHE-1",
            Some(serde_json::json!({"title": "updated"})),
        )
        .await;
        server.abort();

        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        let message = body["error"].as_str().expect("control error text");
        assert!(message.contains(reason), "{message}");
        assert!(
            !message.contains("private"),
            "provider detail leaked: {message}"
        );
    }
}

/// Use the shipping client encoder and the real Axum extractor/handlers. In
/// particular a literal `%2F` in an opaque plugin key must survive one decode.
#[tokio::test]
async fn issue_identity_roundtrips_client_encoding_through_real_router() {
    for id in [
        "github:owner/repo#42",
        "plugin:demo:客户/任务#7%2Fnext: key?",
    ] {
        for (method, suffix, operation) in [
            ("GET", "", "issues_get"),
            ("POST", "", "issues_update"),
            ("POST", "/comment", "issues_comment"),
        ] {
            let r = rig(false);
            let admin = token(&r, "admin");
            let path = crate::control::client::encoded_issue_path(id, suffix).unwrap();
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", format!("Bearer {admin}"))
                .header("content-type", "application/json")
                .body(Body::from(if suffix.is_empty() {
                    "{}"
                } else {
                    r#"{"body":"fixture"}"#
                }))
                .unwrap();
            let response = router(r.state.clone()).oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
            let expected = if operation == "issues_comment" {
                format!("{operation}:{id}:body=fixture")
            } else {
                format!("{operation}:{id}")
            };
            assert_eq!(r.api.calls(), vec![expected]);
        }
    }
}

#[tokio::test]
async fn issue_routes_forward_optional_repo_context() {
    let encoded_repo = "%2Ftmp%2Frepo%20with%20space";
    let cases = [
        ("GET", "/v1/issues".to_string(), "", "issues_list"),
        (
            "GET",
            format!("/v1/issues?repo={encoded_repo}"),
            "",
            "issues_list:repo=/tmp/repo with space",
        ),
        (
            "GET",
            format!("/v1/issues/ABC?repo={encoded_repo}"),
            "",
            "issues_get:ABC:repo=/tmp/repo with space",
        ),
        (
            "POST",
            format!("/v1/issues/ABC?repo={encoded_repo}"),
            "{}",
            "issues_update:ABC:repo=/tmp/repo with space",
        ),
        (
            "POST",
            format!("/v1/issues/ABC/comment?repo={encoded_repo}"),
            r#"{"body":"fixture"}"#,
            "issues_comment:ABC:repo=/tmp/repo with space:body=fixture",
        ),
    ];
    for (method, path, body, call) in cases {
        let r = rig(false);
        let admin = token(&r, "admin");
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {admin}"))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let response = router(r.state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        assert_eq!(r.api.calls(), vec![call.to_string()]);
    }
}

#[tokio::test]
async fn issue_routes_forward_an_account() {
    let cases = [
        (
            "GET",
            "/v1/issues/ABC?account=work",
            "",
            "issues_get:ABC:account=work",
        ),
        (
            "POST",
            "/v1/issues/ABC?account=work",
            "{}",
            "issues_update:ABC:account=work",
        ),
        (
            "POST",
            "/v1/issues/ABC/comment?account=work",
            r#"{"body":"fixture"}"#,
            "issues_comment:ABC:account=work:body=fixture",
        ),
        (
            "GET",
            "/v1/issues/ABC?repo=%2Ftmp%2Fr&account=work",
            "",
            "issues_get:ABC:repo=/tmp/r:account=work",
        ),
        (
            "POST",
            "/v1/issues/ABC?repo=%2Ftmp%2Fr&account=work",
            "{}",
            "issues_update:ABC:repo=/tmp/r:account=work",
        ),
        (
            "POST",
            "/v1/issues/ABC/comment?repo=%2Ftmp%2Fr&account=work",
            r#"{"body":"fixture"}"#,
            "issues_comment:ABC:repo=/tmp/r:account=work:body=fixture",
        ),
    ];
    for (method, path, body, call) in cases {
        let r = rig(false);
        let admin = token(&r, "admin");
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {admin}"))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let response = router(r.state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        assert_eq!(r.api.calls(), vec![call.to_string()]);
    }
}

#[tokio::test]
async fn issue_get_rejects_list_filters_with_400() {
    let r = rig(false);
    let admin = token(&r, "admin");
    let request = Request::builder()
        .method("GET")
        .uri("/v1/issues/ABC?status=open")
        .header("authorization", format!("Bearer {admin}"))
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(r.api.calls().is_empty());
}

#[tokio::test]
async fn malformed_issue_identity_reaches_no_control_api_operation() {
    for encoded in [
        "linear%3Abad%20key",
        "github%3Ao%2Fr%230",
        "github%3A--help%2Frepo%231",
        "plugin%3Ademo%3Abad%00key",
        "%FF",
    ] {
        for (method, suffix) in [("GET", ""), ("POST", ""), ("POST", "/comment")] {
            let r = rig(false);
            let admin = token(&r, "admin");
            let request = Request::builder()
                .method(method)
                .uri(format!("/v1/issues/{encoded}{suffix}"))
                .header("authorization", format!("Bearer {admin}"))
                .header("content-type", "application/json")
                .body(Body::from(if suffix.is_empty() {
                    "{}"
                } else {
                    r#"{"body":"fixture"}"#
                }))
                .unwrap();
            let response = router(r.state.clone()).oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(r.api.calls().is_empty());
        }
    }
}

#[test]
fn issue_listing_serializes_issues_complete_and_incomplete() {
    let encoded = serde_json::to_value(crate::control::IssueListing {
        issues: vec![],
        cursor: Some("page-2".into()),
        complete: false,
        incomplete: vec![crate::control::IssueListGap {
            account: "work".into(),
            provider: "linear".into(),
            kind: "partial".into(),
            reason: "page cap".into(),
        }],
    })
    .unwrap();

    assert!(
        encoded
            .get("issues")
            .is_some_and(serde_json::Value::is_array)
    );
    assert_eq!(
        encoded.get("complete"),
        Some(&serde_json::Value::Bool(false))
    );
    assert_eq!(encoded["incomplete"][0]["kind"], "partial");
    assert_eq!(encoded["cursor"], "page-2");
    let old_reply: crate::control::IssueListing = serde_json::from_value(serde_json::json!({
        "issues": [], "complete": true, "incomplete": []
    }))
    .unwrap();
    assert_eq!(old_reply.cursor, None);
    assert!(serde_json::from_value::<crate::control::IssueListing>(serde_json::json!({})).is_err());
}

#[tokio::test]
async fn issues_create_requires_write_scope_before_the_api_call() {
    let r = rig(false);
    let read = token(&r, "read");
    let write = token(&r, "write");
    let draft = serde_json::json!({ "title": "Follow-up", "body": "details" });
    let (status, _) = post_json(
        &r,
        "/v1/issues?account=repo-linear&repo=%2Frepo",
        &read,
        draft.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        r.api.calls().is_empty(),
        "read-only refusal must happen before tracker routing"
    );

    let (status, _) = post_json(
        &r,
        "/v1/issues?account=repo-linear&repo=%2Frepo",
        &write,
        draft,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_IMPLEMENTED,
        "the fake API records granted writes"
    );
    assert_eq!(
        r.api.calls(),
        ["issues_create:Follow-up:repo=/repo:account=repo-linear"]
    );

    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let (status, _) = post_json(
        &r,
        "/v1/issues",
        &lead,
        serde_json::json!({ "title": "Lead follow-up" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    let calls = r.api.calls();
    assert_eq!(
        calls.last().map(String::as_str),
        Some(format!("issues_create_confined:Lead follow-up:{LEAD_LABEL}").as_str())
    );
}

