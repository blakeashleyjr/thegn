//! Wire-format round trips and the plugin status route.

use super::*;

#[test]
fn session_info_without_state_deserializes() {
    let json = serde_json::json!({
        "id": "legacy",
        "program": "sh",
        "rows": 24,
        "cols": 80,
        "created_at_ms": 1,
        "attached_clients": 0,
        "final_state": "done"
    });
    let info: SessionInfo = serde_json::from_value(json).expect("legacy session row");
    assert_eq!(info.state, None);
    assert!(!info.agent);
    assert_eq!(info.final_state.as_deref(), Some("done"));

    let json = serde_json::to_value(SessionInfo::default()).expect("default session row");
    assert!(json.get("state").is_none());
    assert!(json.get("agent").is_none());
}

/// The new wire types survive a serde round-trip, and `PushedNote`'s optional
/// fields default when absent (the minimal `{"title": …}` push is valid).
#[test]
fn pr_status_row_and_pushed_note_serde_round_trip() {
    let row = crate::control::PrStatusRow {
        worktree: "/w/x".into(),
        branch: "feat".into(),
        number: 7,
        title: "t".into(),
        state: "MERGED".into(),
        url: "https://forge/pr/7".into(),
        is_draft: true,
        fetched_at: 123,
    };
    let back: crate::control::PrStatusRow =
        serde_json::from_str(&serde_json::to_string(&row).unwrap()).unwrap();
    assert_eq!(back, row);

    let note = crate::control::PushedNote {
        title: "hi".into(),
        body: "there".into(),
        urgency: Some("alert".into()),
        source: Some("ci".into()),
        kind: None,
        worktree: None,
        automation_origin: None,
    };
    let back: crate::control::PushedNote =
        serde_json::from_str(&serde_json::to_string(&note).unwrap()).unwrap();
    assert_eq!(back, note);

    let minimal: crate::control::PushedNote =
        serde_json::from_str(r#"{"title":"t","body":""}"#).unwrap();
    assert_eq!(minimal.title, "t");
    assert!(minimal.body.is_empty());
    assert_eq!(minimal.urgency, None);
    assert_eq!(minimal.source, None);
    assert_eq!(minimal.kind, None);
    assert_eq!(minimal.worktree, None);
    assert_eq!(minimal.automation_origin, None);
}

#[test]
fn ci_logs_reply_without_warnings_still_decodes() {
    let reply: crate::control::CiLogsReply = serde_json::from_value(serde_json::json!({
        "worktree": "/repo",
        "run_id": "run",
        "job_id": "job",
        "logs": [],
        "source": "cache",
        "fetched_at": 1,
        "truncated": false,
        "redacted": true
    }))
    .unwrap();

    assert!(reply.warnings.is_empty());
    let encoded = serde_json::to_value(reply).unwrap();
    assert!(encoded.get("warnings").is_none());
}

#[test]
fn ci_logs_reply_carries_redaction_changed_and_older_replies_decode() {
    let legacy: crate::control::CiLogsReply = serde_json::from_value(serde_json::json!({
        "worktree": "/repo",
        "run_id": "run",
        "job_id": "job",
        "logs": [],
        "source": "cache",
        "fetched_at": 1,
        "truncated": false,
        "redacted": true
    }))
    .unwrap();
    assert_eq!(legacy.redaction_changed, None);

    let changed: crate::control::CiLogsReply = serde_json::from_value(serde_json::json!({
        "worktree": "/repo",
        "run_id": "run",
        "job_id": "job",
        "logs": [],
        "source": "cache",
        "fetched_at": 1,
        "truncated": false,
        "redacted": true,
        "redaction_changed": true
    }))
    .unwrap();
    assert_eq!(changed.redaction_changed, Some(true));

    let unchanged: crate::control::CiLogsReply = serde_json::from_value(serde_json::json!({
        "worktree": "/repo",
        "run_id": "run",
        "job_id": "job",
        "logs": [],
        "source": "cache",
        "fetched_at": 1,
        "truncated": false,
        "redacted": true,
        "redaction_changed": false
    }))
    .unwrap();
    assert_eq!(unchanged.redaction_changed, Some(false));

    let encoded_legacy = serde_json::to_value(&legacy).unwrap();
    assert_eq!(
        encoded_legacy.get("redaction_changed"),
        Some(&serde_json::Value::Null)
    );
    let encoded_changed = serde_json::to_value(crate::control::CiLogsReply {
        redaction_changed: Some(true),
        ..legacy
    })
    .unwrap();
    assert_eq!(
        encoded_changed.get("redaction_changed"),
        Some(&serde_json::json!(true))
    );
}

#[test]
fn plugins_status_reply_defaults_decode_and_round_trip() {
    let minimal: crate::control::PluginsStatusReply =
        serde_json::from_str(r#"{"published":false,"live":false}"#).unwrap();
    assert_eq!(minimal, crate::control::PluginsStatusReply::default());
    let full = crate::control::PluginsStatusReply {
        published: true,
        live: true,
        pid: Some(17),
        published_at_ms: Some(123),
        rows: vec![thegn_core::plugin_status::PluginStatusRow {
            plugin: "sample".into(),
            rejected: 2,
            ..Default::default()
        }],
    };
    let encoded = serde_json::to_vec(&full).unwrap();
    assert_eq!(
        serde_json::from_slice::<crate::control::PluginsStatusReply>(&encoded).unwrap(),
        full
    );
}

#[tokio::test]
async fn plugins_status_route_requires_read_scope_and_serves_the_api_result() {
    let rig = rig(false);
    let reply = crate::control::PluginsStatusReply {
        published: true,
        live: false,
        pid: Some(42),
        published_at_ms: Some(456),
        rows: vec![thegn_core::plugin_status::PluginStatusRow {
            plugin: "route-test".into(),
            ..Default::default()
        }],
    };
    let api = Arc::new(PluginsStatusApi {
        reply: reply.clone(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut state = rig.state.clone();
    state.api = api.clone();
    let no_scope = token(&rig, "");
    let denied = Request::builder()
        .method("GET")
        .uri("/v1/plugins/status")
        .header("authorization", format!("Bearer {no_scope}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router(state.clone())
            .oneshot(denied)
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(api.calls.load(std::sync::atomic::Ordering::Relaxed), 0);

    let read = token(&rig, "read");
    let response = router(state)
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/plugins/status")
                .header("authorization", format!("Bearer {read}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<crate::control::PluginsStatusReply>(&body).unwrap(),
        reply
    );
    assert_eq!(api.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
}

