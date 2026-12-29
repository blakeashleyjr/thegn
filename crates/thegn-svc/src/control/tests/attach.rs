//! Attach streams: observers, interactive subscriptions and their admission.

use super::*;

#[tokio::test]
async fn attach_refuses_input_after_revoke_before_the_periodic_check() {
    use futures_util::{SinkExt as _, StreamExt as _};
    use thegn_core::store::ControlStore as _;
    use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

    let r = rig(false);
    r.api
        .keep_attach_open
        .store(true, std::sync::atomic::Ordering::Relaxed);
    r.api
        .suppress_pairing_frames
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("admin"),
        "input revoke test",
        None,
        None,
        1_000,
    );
    r.db.lock().unwrap().put_pairing(&code.row).unwrap();
    let (bearer, pairing_id) = redeem_test_code(&r, &code.token).await;
    let (events_url, server) = event_server(&r).await;
    let attach_url = events_url.replace(
        "/v1/events",
        "/v1/sessions/s1/attach?client_id=pair-revocation-input-test",
    );
    let mut attach = connect_event_stream(&attach_url, &bearer).await;
    for _ in 0..2 {
        tokio::time::timeout(std::time::Duration::from_secs(2), attach.next())
            .await
            .expect("attach bootstrap deadline")
            .expect("attach bootstrap frame")
            .unwrap();
    }
    attach
        .send(Message::Binary(vec![4].into()))
        .await
        .expect("live attach input send");
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while !r.api.calls().iter().any(|call| call == "send_input") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("live input reaches API before revoke");
    let before_revoke = r
        .api
        .calls()
        .iter()
        .filter(|call| *call == "send_input")
        .count();
    assert_eq!(before_revoke, 1);

    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(5)).await;
    tokio::task::yield_now().await;

    assert_eq!(
        call(
            &r,
            "DELETE",
            &format!("/v1/pairings/{pairing_id}"),
            Some(&bearer),
        )
        .await,
        StatusCode::OK
    );
    attach
        .send(Message::Binary(vec![5].into()))
        .await
        .expect("socket stays open until the input guard runs");
    let close = tokio::time::timeout(std::time::Duration::from_millis(900), async {
        loop {
            match attach.next().await {
                Some(Ok(Message::Close(Some(frame)))) => break frame,
                Some(_) => {}
                None => panic!("revoked attach ended without a policy close frame"),
            }
        }
    })
    .await
    .expect("event frame closes before one-second fallback tick");
    assert_eq!(close.code, CloseCode::Policy);
    assert_eq!(
        r.api
            .calls()
            .iter()
            .filter(|call| *call == "send_input")
            .count(),
        before_revoke,
        "post-revocation input must not reach the API"
    );
    server.abort();
}

// --- THE-3213: observer attach is read-only and read-scoped -----------------
//
// Iroh carries no attach code of its own: `control::iroh::serve` serves the
// same `http::router`, so these WebSocket tests cover it too.

type AttachStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The same server as `event_server`, returning its `ws://host:port` base.
async fn observer_attach_base(r: &Rig) -> (String, tokio::task::JoinHandle<()>) {
    let (url, server) = event_server(r).await;
    let base = url
        .strip_suffix("/v1/events")
        .expect("event url")
        .to_owned();
    (base, server)
}

async fn try_connect(
    url: &str,
    token: &str,
) -> Result<AttachStream, tokio_tungstenite::tungstenite::Error> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    tokio_tungstenite::connect_async(request)
        .await
        .map(|(stream, _)| stream)
}

async fn next_msg(stream: &mut AttachStream) -> tokio_tungstenite::tungstenite::Message {
    use futures_util::StreamExt as _;
    tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("attach frame deadline")
        .expect("attach stream open")
        .expect("attach frame")
}

/// Read the hello and the warm-attach snapshot every attach starts with.
async fn expect_hello_and_snapshot(stream: &mut AttachStream) {
    use tokio_tungstenite::tungstenite::Message;
    assert!(
        matches!(next_msg(stream).await, Message::Binary(_)),
        "hello"
    );
    let Message::Binary(bytes) = next_msg(stream).await else {
        panic!("snapshot must be a binary frame");
    };
    let frame = thegn_core::control_wire::EventDecoder::decode_message(&bytes).unwrap();
    assert!(
        matches!(frame, EventFrame::PaneSnapshot { .. }),
        "{frame:?}"
    );
}

/// Send a Ping and collect every Text frame that arrives before its Pong, so
/// a test sees exactly what the pump answered to the frames sent before it
/// and proves the stream is still open.
async fn texts_until_pong(stream: &mut AttachStream) -> Vec<String> {
    use futures_util::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;
    stream
        .send(Message::Ping(b"p".to_vec().into()))
        .await
        .unwrap();
    let mut texts = Vec::new();
    loop {
        match next_msg(stream).await {
            Message::Text(t) => texts.push(t.to_string()),
            Message::Pong(_) => return texts,
            other => panic!("unexpected frame before pong: {other:?}"),
        }
    }
}

#[tokio::test]
async fn observer_attach_with_read_token_receives_snapshot() {
    let r = rig(false);
    let read = token(&r, "read");
    let (base, server) = observer_attach_base(&r).await;
    let mut stream = try_connect(
        &format!("{base}/v1/sessions/s1/attach?client_id=c1&observer=true"),
        &read,
    )
    .await
    .expect("a read token may attach as an observer");
    expect_hello_and_snapshot(&mut stream).await;
    assert!(
        r.api.calls().iter().any(|c| c == "attach:Observer"),
        "{:?}",
        r.api.calls()
    );
    assert!(
        !r.api.calls().iter().any(|c| c.starts_with("admit_layout:")),
        "observer attach must bypass the write-only layout guard: {:?}",
        r.api.calls()
    );
    server.abort();
}

#[tokio::test]
async fn observer_attach_refuses_input_paste_and_resize() {
    use futures_util::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;
    let captured = audit_capture::Captured::default();
    let _guard = tracing::subscriber::set_default(audit_capture::AuditSubscriber(captured.clone()));

    let r = rig(false);
    // A write token, so the refusal under test is the pump's, not auth's.
    let write = token(&r, "write");
    let (base, server) = observer_attach_base(&r).await;
    let mut stream = try_connect(
        &format!("{base}/v1/sessions/s1/attach?client_id=c1&observer=true"),
        &write,
    )
    .await
    .unwrap();
    expect_hello_and_snapshot(&mut stream).await;

    for msg in [
        Message::Text(r#"{"type":"paste","text":"x"}"#.into()),
        Message::Text(r#"{"type":"input","b64":"aGk="}"#.into()),
        Message::Binary(b"hi".to_vec().into()),
        Message::Text(r#"{"type":"resize","rows":50,"cols":200}"#.into()),
    ] {
        stream.send(msg).await.unwrap();
    }
    let texts = texts_until_pong(&mut stream).await;
    assert_eq!(
        texts.len(),
        4,
        "input, paste, binary and resize are refused: {texts:?}"
    );
    for text in &texts {
        let body: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(body["code"], "no_scope", "{text}");
    }
    let calls = r.api.calls();
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("send_input") || c == "resize"),
        "observer upstream reached the PTY: {calls:?}"
    );
    let refusals: Vec<_> = captured
        .records()
        .into_iter()
        .filter(|m| m.get("outcome").map(String::as_str) == Some("no_scope"))
        .collect();
    assert_eq!(
        refusals.len(),
        1,
        "only the first refusal is audited: {refusals:?}"
    );
    assert_eq!(
        refusals[0].get("capability").map(String::as_str),
        Some("sessions.input")
    );
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("send_input") || c == "resize"),
        "paste refusal must leave PTY input and geometry unchanged: {calls:?}"
    );
    server.abort();
}

#[tokio::test]
async fn interactive_attach_requires_write_scope() {
    let captured = audit_capture::Captured::default();
    let _guard = tracing::subscriber::set_default(audit_capture::AuditSubscriber(captured.clone()));

    let r = rig(false);
    let read = token(&r, "read");
    let (base, server) = observer_attach_base(&r).await;
    let error = try_connect(&format!("{base}/v1/sessions/s1/attach?client_id=c1"), &read)
        .await
        .expect_err("a read token may not attach interactively");
    let tokio_tungstenite::tungstenite::Error::Http(response) = error else {
        panic!("expected an HTTP refusal, got {error:?}");
    };
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
    let refusals: Vec<_> = captured
        .records()
        .into_iter()
        .filter(|m| m.get("outcome").map(String::as_str) == Some("no_scope"))
        .collect();
    assert_eq!(refusals.len(), 1, "{refusals:?}");
    assert_eq!(
        refusals[0].get("capability").map(String::as_str),
        Some("sessions.attach")
    );
    server.abort();
}

#[tokio::test]
async fn interactive_attach_forwards_input_and_resize() {
    use futures_util::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;
    let r = rig(false);
    let write = token(&r, "write");
    let (base, server) = observer_attach_base(&r).await;
    let mut stream = try_connect(
        &format!("{base}/v1/sessions/s1/attach?client_id=c1"),
        &write,
    )
    .await
    .unwrap();
    expect_hello_and_snapshot(&mut stream).await;
    for msg in [
        Message::Text(r#"{"type":"input","b64":"aGk="}"#.into()),
        Message::Binary(b"hi".to_vec().into()),
        Message::Text(r#"{"type":"resize","rows":50,"cols":200}"#.into()),
    ] {
        stream.send(msg).await.unwrap();
    }
    let texts = texts_until_pong(&mut stream).await;
    assert!(
        texts.is_empty(),
        "interactive upstream is not refused: {texts:?}"
    );
    let calls = r.api.calls();
    assert_eq!(
        calls.iter().filter(|c| *c == "send_input").count(),
        2,
        "{calls:?}"
    );
    assert_eq!(
        calls.iter().filter(|c| *c == "resize").count(),
        1,
        "{calls:?}"
    );
    assert!(
        calls.iter().any(|c| c.starts_with("admit_layout:c1:")),
        "interactive attach still uses layout admission: {calls:?}"
    );
    server.abort();
}

#[tokio::test]
async fn same_id_observer_detach_does_not_detach_interactive_subscription() {
    use futures_util::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;

    let r = rig(false);
    let write = token(&r, "write");
    let (base, server) = observer_attach_base(&r).await;
    let mut interactive = try_connect(
        &format!("{base}/v1/sessions/s1/attach?client_id=same"),
        &write,
    )
    .await
    .unwrap();
    expect_hello_and_snapshot(&mut interactive).await;
    let mut observer = try_connect(
        &format!("{base}/v1/sessions/s1/attach?client_id=same&observer=true"),
        &write,
    )
    .await
    .unwrap();
    expect_hello_and_snapshot(&mut observer).await;
    let ids = r.api.attached_ids.lock().unwrap().clone();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1], "observer gets an isolated subscription id");

    drop(observer);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if !r.api.detached_ids.lock().unwrap().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("observer cleanup completes");
    assert_eq!(*r.api.detached_ids.lock().unwrap(), vec![ids[1].clone()]);
    interactive
        .send(Message::Ping(b"still-open".to_vec().into()))
        .await
        .unwrap();
    assert!(matches!(next_msg(&mut interactive).await, Message::Pong(_)));
    server.abort();
}

#[tokio::test]
async fn read_scope_observer_attach_streams_hello_and_snapshot() {
    let r = rig(false);
    let read = token(&r, "read");
    let (base, server) = attach_base_server(&r).await;
    let mut ws = connect_attach(&base, &read, true)
        .await
        .expect("read scope may observe");
    receive_hello_and_snapshot(&mut ws).await;
    assert_eq!(r.api.calls(), ["attach:Observer"]);
    ws.close(None).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn read_scope_interactive_attach_is_forbidden_before_the_api() {
    let r = rig(false);
    let read = token(&r, "read");
    let none = token(&r, "");
    let (base, server) = attach_base_server(&r).await;
    assert_eq!(
        connect_attach(&base, &read, false).await.err(),
        Some(StatusCode::FORBIDDEN),
        "an interactive attach still needs write"
    );
    assert_eq!(
        connect_attach(&base, &none, true).await.err(),
        Some(StatusCode::FORBIDDEN),
        "an observer still needs read"
    );
    assert_eq!(r.api.calls(), Vec::<String>::new());
    server.abort();
}

/// The observer boundary is the attach mode, not the token: even a
/// write-scoped observer's input and resize are refused with the stable
/// `no_scope` error, never reach the API, and the view keeps streaming.
#[tokio::test]
async fn observer_input_and_resize_are_refused_and_never_reach_the_pty() {
    use futures_util::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;
    for scope in ["read", "write"] {
        let r = rig(false);
        let bearer = token(&r, scope);
        let (base, server) = attach_base_server(&r).await;
        let mut ws = connect_attach(&base, &bearer, true).await.unwrap();
        receive_hello_and_snapshot(&mut ws).await;
        let upstream = [
            Message::Binary(b"typed".to_vec().into()),
            Message::Text(r#"{"type":"input","b64":"aGk="}"#.into()),
            Message::Text(r#"{"type":"resize","rows":10,"cols":20}"#.into()),
        ];
        for message in upstream {
            ws.send(message).await.unwrap();
            let Message::Text(text) = next_message(&mut ws).await else {
                panic!("refusal is a JSON text frame");
            };
            let body: crate::control::ErrorBody = serde_json::from_str(&text).unwrap();
            assert_eq!(
                body.code,
                crate::control::ControlErrorCode::NoScope,
                "{scope}"
            );
        }
        // Still a live view after the refusals.
        let frame = EventFrame::PaneDelta {
            session: "s1".into(),
            seq: 1,
            bytes: b"out".to_vec(),
        };
        let senders = r.api.attach_frames.lock().unwrap().clone();
        senders[0].send(frame).await.unwrap();
        assert!(matches!(next_message(&mut ws).await, Message::Binary(_)));
        ws.close(None).await.unwrap();
        wait_for_call_prefix(&r.api, "detach").await;
        let calls = r.api.calls();
        assert!(
            !calls.iter().any(|c| c == "send_input" || c == "resize"),
            "{scope}: observer upstream reached the API: {calls:?}"
        );
        server.abort();
    }
}

/// An interactive attach applies input and resize, and its close detaches
/// it (main detaches an HTTP attach by client id).
#[tokio::test]
async fn interactive_attach_applies_upstream_and_detaches_its_own_subscription() {
    use futures_util::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;
    let r = rig(false);
    let write = token(&r, "write");
    let (base, server) = attach_base_server(&r).await;
    let mut ws = connect_attach(&base, &write, false).await.unwrap();
    receive_hello_and_snapshot(&mut ws).await;
    ws.send(Message::Binary(b"typed".to_vec().into()))
        .await
        .unwrap();
    ws.send(Message::Text(
        r#"{"type":"resize","rows":10,"cols":20}"#.into(),
    ))
    .await
    .unwrap();
    wait_for_call(&r.api, "send_input").await;
    wait_for_call(&r.api, "resize").await;
    ws.close(None).await.unwrap();
    // The close detaches this attachment, scoped to the caller's principal.
    wait_for_call_prefix(&r.api, "detach_attachment:").await;
    let principals = r.api.principals.lock().unwrap().clone();
    assert!(
        principals.contains(&format!("detach_attachment:t:{}:c1", pairing_id_of(&write))),
        "{principals:?}"
    );
    server.abort();
}

/// M1: transports hand the daemon the caller's principal, never a shared one,
/// so two tokens that pick the same client id own different subscriptions.
#[tokio::test]
async fn attach_and_detach_name_the_callers_principal() {
    let r = rig(false);
    let (base, server) = base_server(&r).await;
    let a = token(&r, "read,write");
    let b = token(&r, "read");
    let mut wa = attach_as_client(&base, &a, true, "compositor-1")
        .await
        .unwrap();
    let mut wb = attach_as_client(&base, &b, true, "compositor-1")
        .await
        .unwrap();
    // Both attaches have reached the API once their snapshots arrive.
    receive_hello_and_snapshot(&mut wa).await;
    receive_hello_and_snapshot(&mut wb).await;
    let res = router(r.state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/sessions/s1/detach")
                .header("authorization", format!("Bearer {a}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"client_id":"compositor-1"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let principals = r.api.principals.lock().unwrap().clone();
    let (ia, ib) = (pairing_id_of(&a), pairing_id_of(&b));
    assert!(
        principals.contains(&format!("attach:t:{ia}")),
        "{principals:?}"
    );
    assert!(
        principals.contains(&format!("attach:t:{ib}")),
        "{principals:?}"
    );
    assert!(
        principals.contains(&format!("detach:t:{ia}")),
        "{principals:?}"
    );
    assert!(
        !principals.iter().any(|p| p.ends_with("local")),
        "a token is never the local principal: {principals:?}"
    );
    server.abort();
}

/// M4: a pairing may hold only so many attach streams; the refusal is a typed
/// `rate_limited` frame, another pairing is unaffected, and closing a
/// stream frees its slot.
#[tokio::test]
async fn attach_streams_are_admitted_per_pairing() {
    use futures_util::StreamExt as _;
    let r = rig_with(
        FakeApi {
            admission: crate::control::stream_guard::AttachAdmission::with_caps(2, 100),
            ..Default::default()
        },
        false,
    );
    let (base, server) = base_server(&r).await;
    let a = token(&r, "read");
    let b = token(&r, "read");
    let mut one = attach_as_client(&base, &a, true, "c1").await.unwrap();
    receive_hello_and_snapshot(&mut one).await;
    let mut two = attach_as_client(&base, &a, true, "c2").await.unwrap();
    receive_hello_and_snapshot(&mut two).await;

    let mut refused = attach_as_client(&base, &a, true, "c3").await.unwrap();
    let tokio_tungstenite::tungstenite::Message::Text(text) = next_message(&mut refused).await
    else {
        panic!("the refusal is a JSON text frame");
    };
    let body: crate::control::ErrorBody = serde_json::from_str(&text).unwrap();
    assert_eq!(body.code, crate::control::ControlErrorCode::RateLimited);
    assert!(body.retryable);
    assert_eq!(body.retry_after_ms, Some(1_000));
    assert_eq!(
        r.api.calls(),
        ["attach:Observer", "attach:Observer"],
        "refused before the API"
    );

    let mut other = attach_as_client(&base, &b, true, "c1").await.unwrap();
    receive_hello_and_snapshot(&mut other).await;

    // Closing one frees a slot for the pairing.
    one.close(None).await.unwrap();
    while one.next().await.is_some() {}
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while r.api.admission.held_by(&pairing_id_of(&a)) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the closed stream releases its slot");
    let mut again = attach_as_client(&base, &a, true, "c4").await.unwrap();
    receive_hello_and_snapshot(&mut again).await;
    server.abort();
}

/// The attach refusal over a socket carries the stable error code (it used to
/// be a bare `{"error"}`), so a socket client and an in-process one agree.
#[tokio::test]
async fn an_attach_refusal_carries_a_stable_code() {
    let r = rig(false);
    r.api
        .refuse_attach
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (base, server) = base_server(&r).await;
    let write = token(&r, "write");
    let mut ws = attach_as_client(&base, &write, false, "c1").await.unwrap();
    let tokio_tungstenite::tungstenite::Message::Text(text) = next_message(&mut ws).await else {
        panic!("a refused attach is a JSON text frame");
    };
    let body: crate::control::ErrorBody = serde_json::from_str(&text).unwrap();
    assert_eq!(body.code, crate::control::ControlErrorCode::Conflict);
    assert!(body.error.contains("held elsewhere"), "{}", body.error);
    server.abort();
}

/// M3 (server half): a genuine token awaiting approval gets the distinct
/// `pending_approval` code, everything else stays `unauthorized`.
#[tokio::test]
async fn a_token_awaiting_approval_gets_the_pending_approval_code() {
    use thegn_core::store::ControlStore;
    let r = rig(false);
    let mut m = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read"),
        "browser",
        None,
        None,
        1_000,
    );
    m.row.approved_at = None;
    r.db.lock().unwrap().put_pairing(&m.row).unwrap();
    let get_me = |bearer: String| {
        let router = router(r.state.clone());
        async move {
            let res = router
                .oneshot(
                    Request::builder()
                        .uri("/v1/me")
                        .header("authorization", format!("Bearer {bearer}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = res.status();
            let body = res.into_body().collect().await.unwrap().to_bytes();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            )
        }
    };
    let (status, body) = get_me(m.token.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "pending_approval", "{body}");

    let (_, parts) = thegn_core::control::parse_token(&m.token).unwrap();
    let forged = thegn_core::control::format_token(
        TokenKind::Control,
        &parts.id,
        &"0".repeat(thegn_core::control::TOKEN_SECRET_HEX),
    );
    let (status, body) = get_me(forged).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("unauthorized"))
    );
    let (_, body) = get_me("garbage".into()).await;
    assert_eq!(body["code"], "unauthorized");

    r.db.lock()
        .unwrap()
        .approve_pairing(&m.row.pairing_id, 2_000)
        .unwrap();
    assert_eq!(get_me(m.token).await.0, StatusCode::OK);
}

/// Paste: a `paste` message on an interactive attach reaches the daemon's
/// paste path (not the raw-input path); an observer's is refused; an oversized
/// one is refused with a typed error and the stream stays open.
#[tokio::test]
async fn paste_messages_are_routed_to_the_paste_path() {
    use futures_util::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;
    let r = rig(false);
    let (base, server) = base_server(&r).await;
    let write = token(&r, "write");
    let mut ws = attach_as_client(&base, &write, false, "c1").await.unwrap();
    receive_hello_and_snapshot(&mut ws).await;
    ws.send(Message::Text(
        r#"{"type":"paste","text":"hello\nworld"}"#.into(),
    ))
    .await
    .unwrap();
    wait_for_call(&r.api, "paste:hello\nworld").await;
    assert!(
        !r.api.calls().iter().any(|c| c == "send_input"),
        "a paste is not raw input"
    );

    let big = "x".repeat(crate::control::MAX_PASTE_BYTES + 1);
    ws.send(Message::Text(
        serde_json::json!({ "type": "paste", "text": big })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let Message::Text(text) = next_message(&mut ws).await else {
        panic!("the refusal is a text frame");
    };
    let body: crate::control::ErrorBody = serde_json::from_str(&text).unwrap();
    assert_eq!(
        body.code,
        crate::control::ControlErrorCode::ResourceExhausted
    );
    assert_eq!(
        r.api
            .calls()
            .iter()
            .filter(|c| c.starts_with("paste:"))
            .count(),
        1,
        "the oversized paste never reached the API"
    );

    let read = token(&r, "read");
    let mut observer = attach_as_client(&base, &read, true, "o1").await.unwrap();
    receive_hello_and_snapshot(&mut observer).await;
    observer
        .send(Message::Text(r#"{"type":"paste","text":"nope"}"#.into()))
        .await
        .unwrap();
    let Message::Text(text) = next_message(&mut observer).await else {
        panic!("the refusal is a text frame");
    };
    let body: crate::control::ErrorBody = serde_json::from_str(&text).unwrap();
    assert_eq!(body.code, crate::control::ControlErrorCode::NoScope);
    assert!(!r.api.calls().iter().any(|c| c == "paste:nope"));
    server.abort();
}

/// H5: the feed budget and the attach budget are separate, end to end. One
/// remote pairing holds a views stream, an events stream and twelve pane
/// attaches at once (the old shared pool of eight refused the seventh pane);
/// feeds stop at their own cap without taking a pane slot, and every stream's
/// slot comes back when it closes.
#[tokio::test]
async fn one_pairing_holds_feeds_and_twelve_pane_attaches_within_the_split_budgets() {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message;
    let r = rig_with(
        FakeApi {
            feeds: Some(crate::control::stream_guard::AttachAdmission::feeds()),
            ..Default::default()
        },
        false,
    );
    let (base, server) = base_server(&r).await;
    let read = token(&r, "read");
    let id = pairing_id_of(&read);
    let feeds = r.api.feeds.as_ref().unwrap();

    let mut views = ws_with_headers(&format!("{base}/v1/views"), &[bearer_header(&read)])
        .await
        .unwrap();
    hello_scopes(&mut views).await;
    let mut events = ws_with_headers(&format!("{base}/v1/events"), &[bearer_header(&read)])
        .await
        .unwrap();
    hello_scopes(&mut events).await;
    let mut panes = Vec::new();
    for n in 0..12 {
        let mut pane = attach_as_client(&base, &read, true, &format!("pane{n}"))
            .await
            .unwrap();
        receive_hello_and_snapshot(&mut pane).await;
        panes.push(pane);
    }
    assert_eq!(feeds.held_by(&id), 2);
    assert_eq!(r.api.admission.held_by(&id), 12);

    // Two more feeds fit (4 per pairing); the fifth is refused with a reasoned close.
    let mut more = Vec::new();
    for _ in 0..2 {
        let mut feed = ws_with_headers(&format!("{base}/v1/events"), &[bearer_header(&read)])
            .await
            .unwrap();
        hello_scopes(&mut feed).await;
        more.push(feed);
    }
    let mut refused = ws_with_headers(&format!("{base}/v1/events"), &[bearer_header(&read)])
        .await
        .unwrap();
    match next_message(&mut refused).await {
        Message::Text(text) => {
            let body: crate::control::ErrorBody = serde_json::from_str(&text).unwrap();
            assert_eq!(body.code, crate::control::ControlErrorCode::RateLimited);
            assert!(body.retryable);
            assert!(body.error.contains("connection limit"), "{}", body.error);
        }
        other => panic!("expected the rate_limited envelope, got {other:?}"),
    }
    match next_message(&mut refused).await {
        Message::Close(Some(frame)) => assert_eq!(frame.reason, "rate_limited"),
        other => panic!("expected the close after the envelope, got {other:?}"),
    }
    assert_eq!(feeds.held_by(&id), 4);
    // A full feed budget leaves the pane budget alone.
    let mut pane = attach_as_client(&base, &read, true, "pane12")
        .await
        .unwrap();
    receive_hello_and_snapshot(&mut pane).await;
    panes.push(pane);

    // Every exit path releases: closing the streams empties both pools.
    for mut stream in [views, events].into_iter().chain(more) {
        stream.close(None).await.unwrap();
        while stream.next().await.is_some() {}
    }
    for mut pane in panes {
        pane.close(None).await.unwrap();
        while pane.next().await.is_some() {}
    }
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while feeds.held_by(&id) != 0 || r.api.admission.held_by(&id) != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("every closed stream releases its slot");
    server.abort();
}

/// Send one live delta down the `index`th attachment the fake handed out.
async fn push_delta_to_attachment(r: &Rig, index: usize) {
    let sender = r.api.attach_frames.lock().unwrap()[index].clone();
    sender
        .send(EventFrame::PaneDelta {
            session: "s1".into(),
            seq: 1,
            bytes: b"still-mine".to_vec(),
        })
        .await
        .expect("attachment still has a live receiver");
}

/// Cross-principal isolation over HTTP: pairing B, holding A's client id,
/// cannot detach or evict A's attachment. B's explicit detach and B's socket
/// close are both scoped to B's own principal (the daemon keys subscriptions
/// on `(principal, client_id)` and close-detaches also on the server-held
/// attachment id), and A keeps receiving frames. A read-only B cannot type
/// into or resize the session at all.
#[tokio::test]
async fn another_principal_cannot_detach_or_drive_an_attachment_over_http() {
    use tokio_tungstenite::tungstenite::Message;
    let r = rig(false);
    let (base, server) = base_server(&r).await;
    let a = token(&r, "read,write");
    let b = token(&r, "read,write");
    let b_read = token(&r, "read");
    let (ia, ib) = (pairing_id_of(&a), pairing_id_of(&b));

    let mut wa = attach_as_client(&base, &a, false, "shared").await.unwrap();
    receive_hello_and_snapshot(&mut wa).await;
    let mut wb = attach_as_client(&base, &b, false, "shared").await.unwrap();
    receive_hello_and_snapshot(&mut wb).await;

    // B names A's client id in an explicit detach: scoped to B only.
    let res = call_response(
        &r,
        "POST",
        "/v1/sessions/s1/detach",
        Some(&b),
        Some(r#"{"client_id":"shared"}"#),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    // B's socket closes: its close-detach is scoped to B as well.
    wb.close(None).await.unwrap();
    wait_for_call_prefix(&r.api, "detach_attachment:").await;

    // A read-only B is refused input and resize outright.
    for (path, body) in [
        ("/v1/sessions/s1/input", r#"{"text":"x"}"#),
        ("/v1/sessions/s1/resize", r#"{"rows":10,"cols":20}"#),
    ] {
        let res = call_response(&r, "POST", path, Some(&b_read), Some(body)).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{path}");
    }

    let principals = r.api.principals.lock().unwrap().clone();
    assert!(
        principals.contains(&format!("detach:t:{ib}")),
        "{principals:?}"
    );
    assert!(
        principals.contains(&format!("detach_attachment:t:{ib}:shared")),
        "{principals:?}"
    );
    assert!(
        !principals
            .iter()
            .any(|p| p.starts_with("detach") && (p.contains(&ia) || p.contains("local"))),
        "nothing B did detached as A or as the local principal: {principals:?}"
    );
    assert!(
        !r.api
            .calls()
            .iter()
            .any(|c| c == "send_input" || c == "resize"),
        "the refused input and resize never reached the session: {:?}",
        r.api.calls()
    );

    // A is unaffected: its attachment still streams.
    push_delta_to_attachment(&r, 0).await;
    assert!(matches!(next_message(&mut wa).await, Message::Binary(_)));
    server.abort();
}
