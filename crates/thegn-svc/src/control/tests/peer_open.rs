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
/// remote claim must reach it as false, whatever the token's scopes. The mark
/// tells the daemon not to infer either claim from the argv itself.
#[tokio::test]
async fn a_remote_peer_cannot_skip_the_servers_cap() {
    let r = rig(true);
    let admin = token(&r, "read,write,git,exec,admin");
    for peer in [
        crate::ipc::PeerIdentity::Unavailable("tcp".into()),
        crate::ipc::PeerIdentity::IrohEndpointId("peer".into()),
        crate::ipc::PeerIdentity::UnixEuid(1001),
    ] {
        let (status, body) = post_from(&r, peer, Some(&admin), "/v1/sessions", &raw_open()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let opened = r.api.opened.lock().unwrap();
    assert_eq!(opened.len(), 3);
    assert!(
        opened
            .iter()
            .all(|spec| !spec.already_capped && spec.remote_composed),
        "{opened:?}"
    );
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
    let invoked = r.api.invoked.lock().unwrap();
    let args = &invoked[0].args;
    assert!(args.get("already_capped").is_none(), "{args:?}");
    assert_eq!(args["argv"], serde_json::json!(["/bin/sh"]));
    assert!(invoked[0].remote_composed);
}

/// An action that opens no session may give these names its own meaning, or
/// ignore them, so its args reach it untouched.
#[tokio::test]
async fn a_remote_action_that_opens_nothing_keeps_its_args() {
    let r = rig(true);
    let admin = token(&r, "read,write,git,exec,admin");
    let args = serde_json::json!({
        "already_capped": true,
        "secret_env_file_path": "/state/thegn/pane.env",
    });
    let action = serde_json::json!({ "id": "git-fetch", "worktree": "/w", "args": args });
    let (status, reply) = post_json(&r, "/v1/actions/invoke", &admin, action).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(r.api.invoked.lock().unwrap()[0].args, args);
}

/// The compositor on this machine really did cap the argv and write the file,
/// whether the socket makes it the implicit admin or it presents a token (the
/// only way in when `[serve] local_admin` is off).
#[tokio::test]
async fn the_local_socket_keeps_both_claims() {
    for local_admin in [true, false] {
        let r = rig(local_admin);
        let write = token(&r, "read,write");
        let mut open = raw_open();
        open["secret_env_file_path"] = "/state/thegn/pane.env".into();
        let action = serde_json::json!({ "id": "new-terminal", "args": open });
        let bearers = if local_admin {
            vec![None, Some(write.as_str())]
        } else {
            vec![Some(write.as_str())]
        };
        let expected = bearers.len();
        for bearer in bearers {
            for (path, body) in [("/v1/sessions", &open), ("/v1/actions/invoke", &action)] {
                let owner = crate::ipc::PeerIdentity::UnixEuid(1000);
                let (status, reply) = post_from(&r, owner, bearer, path, body).await;
                assert_eq!(status, StatusCode::OK, "{path}: {reply}");
            }
        }
        let opened = r.api.opened.lock().unwrap();
        assert_eq!(opened.len(), expected);
        for spec in opened.iter() {
            assert!(spec.already_capped && !spec.remote_composed, "{spec:?}");
            assert_eq!(
                spec.secret_env_file_path.as_deref(),
                Some("/state/thegn/pane.env")
            );
        }
        let invoked = r.api.invoked.lock().unwrap();
        assert_eq!(invoked.len(), expected);
        for request in invoked.iter() {
            assert_eq!(request.args, open);
            assert!(!request.remote_composed);
        }
    }
}

/// Being on this machine vouches for the launch, not for the scope.
#[tokio::test]
async fn a_local_token_still_needs_its_scope_to_open() {
    let r = rig(true);
    let read = token(&r, "read");
    let owner = crate::ipc::PeerIdentity::UnixEuid(1000);
    let (status, reply) = post_from(&r, owner, Some(&read), "/v1/sessions", &raw_open()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{reply}");
    assert!(r.api.opened.lock().unwrap().is_empty());
}
