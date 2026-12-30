//! THE-4789: what a peer on another machine may claim in an open, through the
//! real router. The fake API records the request the daemon would receive.

use super::*;

fn raw_open() -> serde_json::Value {
    serde_json::json!({
        "argv": ["/bin/sh"],
        "rows": 24,
        "cols": 80,
        "already_capped": true,
    })
}

/// `POST path` over a stream whose peer is `peer`, with an optional bearer.
async fn post_from(
    r: &Rig,
    peer: crate::ipc::PeerIdentity,
    bearer: Option<&str>,
    path: &str,
    body: &serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let mut request = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json");
    if let Some(bearer) = bearer {
        request = request.header("authorization", format!("Bearer {bearer}"));
    }
    let mut request = request.body(Body::from(body.to_string())).unwrap();
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(crate::ipc::IpcConnectInfo {
            endpoint: "test".into(),
            peer,
        }));
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

/// The daemon caps every argv whose spec does not say `already_capped`, so a
/// remote claim must reach it as false, whatever the token's scopes.
#[tokio::test]
async fn a_remote_peer_cannot_skip_the_servers_cap() {
    let r = rig(true);
    let admin = token(&r, "read,write,git,exec,admin");
    for peer in [
        crate::ipc::PeerIdentity::Unavailable("tcp".into()),
        crate::ipc::PeerIdentity::IrohEndpointId("peer".into()),
    ] {
        let (status, body) = post_from(&r, peer, Some(&admin), "/v1/sessions", &raw_open()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let opened = r.api.opened.lock().unwrap();
    assert_eq!(opened.len(), 2);
    assert!(opened.iter().all(|spec| !spec.already_capped), "{opened:?}");
    assert_eq!(opened[0].argv, ["/bin/sh"], "the rest of the open is kept");
}

#[tokio::test]
async fn a_remote_peer_cannot_name_a_secret_file_on_the_server() {
    let r = rig(true);
    let admin = token(&r, "read,write,git,exec,admin");
    let mut open = raw_open();
    open["secret_env_file_path"] = "/state/thegn/pane.env".into();
    let action = serde_json::json!({ "id": "new-terminal", "args": open });
    for (path, body) in [("/v1/sessions", &open), ("/v1/actions/invoke", &action)] {
        let (status, reply) = post_json(&r, path, &admin, body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {reply}");
        assert!(
            refusal_text(&reply).contains("secret_env_file_path"),
            "{path}: {reply}"
        );
    }
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
}

/// `new-terminal` turns its args into the same open request.
#[tokio::test]
async fn a_remote_action_cannot_skip_the_servers_cap() {
    let r = rig(true);
    let admin = token(&r, "read,write,git,exec,admin");
    let action = serde_json::json!({ "id": "new-terminal", "args": raw_open() });
    let (status, reply) = post_json(&r, "/v1/actions/invoke", &admin, action).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let args = r.api.action_args.lock().unwrap();
    assert!(args[0].get("already_capped").is_none(), "{args:?}");
    assert_eq!(args[0]["argv"], serde_json::json!(["/bin/sh"]));
}

/// The compositor on this machine really did cap the argv and write the file.
#[tokio::test]
async fn the_local_socket_keeps_both_claims() {
    let r = rig(true);
    let mut open = raw_open();
    open["secret_env_file_path"] = "/state/thegn/pane.env".into();
    let action = serde_json::json!({ "id": "new-terminal", "args": open });
    for (path, body) in [("/v1/sessions", &open), ("/v1/actions/invoke", &action)] {
        let owner = crate::ipc::PeerIdentity::UnixEuid(1000);
        let (status, reply) = post_from(&r, owner, None, path, body).await;
        assert_eq!(status, StatusCode::OK, "{path}: {reply}");
    }
    let opened = r.api.opened.lock().unwrap();
    assert!(opened[0].already_capped);
    assert_eq!(
        opened[0].secret_env_file_path.as_deref(),
        Some("/state/thegn/pane.env")
    );
    assert_eq!(r.api.action_args.lock().unwrap()[0], open);
}
