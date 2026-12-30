//! Worker verbs.

use super::*;

/// THE-2878: every worker verb is a POST route, an API_CALLS row and one
/// catalog row at its scope; under-scoped calls never reach the API, the Lead
/// reaches only the daemon-gated verbs, and approving is operator-only.
#[tokio::test]
async fn worker_verbs_have_routes_exact_scopes_and_lead_gates() {
    use thegn_core::control::{Scope, required_scope};
    let workers = [
        ("workers.spawn", "/v1/workers/spawn", Scope::Write),
        ("workers.list", "/v1/workers/list", Scope::Read),
        ("workers.status", "/v1/workers/status", Scope::Read),
        ("workers.transcript", "/v1/workers/transcript", Scope::Read),
        ("workers.send", "/v1/workers/send", Scope::Write),
        ("workers.interrupt", "/v1/workers/interrupt", Scope::Write),
        ("workers.collect", "/v1/workers/collect", Scope::Git),
        ("workers.cancel", "/v1/workers/cancel", Scope::Write),
    ];
    for (capability, path, scope) in workers {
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
    let git = token(&r, "git");
    let admin = token(&r, "admin");
    let lead = token_with_label(&r, "read,write,git,admin", LEAD_LABEL.to_string());
    // The fake leaves `workers_call` at `Unimplemented`: authorized = 501.
    let authorized = StatusCode::NOT_IMPLEMENTED;
    let id = serde_json::json!({ "id": format!("wk-{}", "a".repeat(32)) });
    // The smallest body each route's typed request accepts.
    let body = |path: &str| {
        let mut body = id.clone();
        match path {
            "/v1/workers/list" => body = serde_json::json!({}),
            "/v1/workers/spawn" => {
                body = serde_json::json!({ "env": "cloud", "worktree": "/w", "prompt": "p" });
            }
            "/v1/workers/send" => body["message"] = "m".into(),
            "/v1/workers/approve" => {
                body["request_id"] = "r1".into();
                body["allow"] = true.into();
            }
            _ => {}
        }
        body
    };
    for (path, under, enough) in [
        ("/v1/workers/list", None, &read),
        ("/v1/workers/status", None, &read),
        ("/v1/workers/transcript", None, &read),
        ("/v1/workers/spawn", Some(&read), &write),
        ("/v1/workers/send", Some(&read), &write),
        ("/v1/workers/interrupt", Some(&read), &write),
        ("/v1/workers/cancel", Some(&read), &write),
        ("/v1/workers/collect", Some(&write), &git),
    ] {
        if let Some(under) = under {
            assert_eq!(
                post_json(&r, path, under, body(path)).await.0,
                StatusCode::FORBIDDEN,
                "{path} under-scoped"
            );
        }
        assert_eq!(
            post_json(&r, path, enough, body(path)).await.0,
            authorized,
            "{path}"
        );
    }
    assert_eq!(
        post_json(
            &r,
            "/v1/workers/approve",
            &write,
            body("/v1/workers/approve")
        )
        .await
        .0,
        StatusCode::FORBIDDEN,
        "write scope cannot grant an approval"
    );
    assert_eq!(
        post_json(
            &r,
            "/v1/workers/approve",
            &admin,
            body("/v1/workers/approve")
        )
        .await
        .0,
        authorized,
        "operator scope reaches the approval boundary"
    );
    assert!(
        !r.api.calls().iter().any(|call| call.starts_with("workers")),
        "the fake records no worker calls: {:?}",
        r.api.calls()
    );
    // The Lead reaches reads and daemon-gated worker operations; approval
    // remains an operator-only action.
    for path in [
        "/v1/workers/list",
        "/v1/workers/spawn",
        "/v1/workers/send",
        "/v1/workers/interrupt",
        "/v1/workers/cancel",
    ] {
        assert_eq!(
            post_json(&r, path, &lead, body(path)).await.0,
            authorized,
            "{path} for the Lead"
        );
    }
    // Collect is allowed to the Lead only for an owned worker and its
    // registered target worktree; a bare id names neither.
    assert_eq!(
        post_json(&r, "/v1/workers/collect", &lead, id.clone())
            .await
            .0,
        StatusCode::FORBIDDEN,
        "/v1/workers/collect for the Lead without an owned target"
    );
    for path in ["/v1/workers/approve"] {
        let (status, body) = post_json(&r, path, &lead, id.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        assert!(
            refusal_text(&body).starts_with(thegn_core::lead_confine::REFUSAL_PREFIX),
            "{body}"
        );
    }
    // A non-object body is refused once authorized.
    assert_eq!(
        post_json(&r, "/v1/workers/list", &read, serde_json::json!([]))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
}

/// A write token refused `workers.approve` (it lacks admin) must leave a
/// `no_scope` audit record and no `ok` one: the trail may never say a caller
/// was allowed to grant an approval the handler then refused.
#[tokio::test]
async fn refused_worker_approval_is_audited_as_no_scope_never_ok() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    let write = token(&r, "write");
    let id = serde_json::json!({
        "id": format!("wk-{}", "a".repeat(32)),
        "request_id": "r1",
        "allow": true,
    });
    assert_eq!(
        post_json(&r, "/v1/workers/approve", &write, id.clone())
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let outcomes = |records: &[std::collections::BTreeMap<String, String>]| -> Vec<String> {
        records
            .iter()
            .filter(|record| {
                record.get("capability").map(String::as_str) == Some("workers.approve")
            })
            .filter_map(|record| record.get("outcome").cloned())
            .collect()
    };
    assert_eq!(outcomes(&captured.records()), ["no_scope"]);

    // A normal Lead (read,write, no Admin) is refused by confinement, not by
    // the operator scope check: the `lead-confined:` refusal and its
    // `lead_confined` audit outcome are preserved.
    let lead = token_with_label(&r, "read,write", LEAD_LABEL.to_string());
    let (status, body) = post_json(&r, "/v1/workers/approve", &lead, id.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        refusal_text(&body).starts_with(thegn_core::lead_confine::REFUSAL_PREFIX),
        "{body}"
    );
    assert_eq!(outcomes(&captured.records()), ["no_scope", "lead_confined"]);

    // A peer-bound Write device whose policy forbids `workers.approve` keeps
    // its `device_policy` refusal and audit outcome.
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"])
        .to_json()
        .unwrap();
    let device = device_token_with_scopes(&r, "phone-write", "write", Some(&policy));
    let device_body = id.to_string();
    let response = device_call_response(
        &r,
        "POST",
        "/v1/workers/approve",
        Some(&device),
        Some(&device_body),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let error: crate::control::ErrorBody = serde_json::from_slice(&bytes).unwrap();
    assert!(
        error
            .error
            .starts_with(thegn_core::device_policy::REFUSAL_PREFIX),
        "{}",
        error.error
    );
    assert_eq!(
        outcomes(&captured.records()),
        ["no_scope", "lead_confined", "device_policy"]
    );

    // An admin caller is still recorded as allowed.
    let admin = token(&r, "admin");
    assert_eq!(
        post_json(&r, "/v1/workers/approve", &admin, id).await.0,
        StatusCode::NOT_IMPLEMENTED
    );
    let seen = outcomes(&captured.records());
    assert_eq!(seen, ["no_scope", "lead_confined", "device_policy", "ok"]);
}
