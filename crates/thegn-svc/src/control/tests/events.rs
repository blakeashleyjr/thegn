//! Event feeds (SSE and websocket) and revocation closing open streams.

use super::*;

#[tokio::test]
async fn revoking_pairing_closes_event_and_attach_streams_and_refuses_input() {
    use futures_util::StreamExt as _;
    use thegn_core::store::ControlStore as _;
    use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

    let r = rig(false);
    r.api
        .keep_attach_open
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("admin"),
        "revocation test",
        None,
        None,
        1_000,
    );
    r.db.lock().unwrap().put_pairing(&code.row).unwrap();
    let (bearer, pairing_id) = redeem_test_code(&r, &code.token).await;
    let (events_url, server) = event_server(&r).await;
    let attach_url = events_url.replace(
        "/v1/events",
        "/v1/sessions/s1/attach?client_id=pair-revocation-test",
    );
    let mut events = connect_event_stream(&events_url, &bearer).await;
    receive_hello(&mut events).await;
    let mut attach = connect_event_stream(&attach_url, &bearer).await;
    for _ in 0..2 {
        tokio::time::timeout(std::time::Duration::from_secs(2), attach.next())
            .await
            .expect("attach bootstrap deadline")
            .expect("attach bootstrap frame")
            .unwrap();
    }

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

    let close_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    for stream in [&mut events, &mut attach] {
        let close = tokio::time::timeout_at(close_deadline, async {
            loop {
                match stream.next().await {
                    Some(Ok(Message::Close(Some(frame)))) => break frame,
                    Some(_) => {}
                    None => panic!("revoked stream ended without a policy close frame"),
                }
            }
        })
        .await
        .expect("revoked stream close deadline");
        assert_eq!(close.code, CloseCode::Policy);
    }
    assert!(r.api.calls().iter().all(|call| call != "send_input"));
    server.abort();
}

#[tokio::test]
async fn backpressured_event_websocket_is_dropped_after_revocation() {
    use futures_util::StreamExt as _;
    use thegn_core::store::ControlStore as _;
    use tokio_tungstenite::tungstenite::Message;

    let r = rig(false);
    let minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("admin"),
        "backpressure revoke test",
        None,
        None,
        1_000,
    );
    let pairing_id = minted.row.pairing_id.clone();
    r.db.lock().unwrap().put_pairing(&minted.row).unwrap();
    let (events_url, server) = event_server(&r).await;
    let mut events = connect_event_stream(&events_url, &minted.token).await;
    receive_hello(&mut events).await;

    // Do not read while sending enough output to fill a loopback WebSocket
    // send buffer. The lifecycle frame and expiry check must not depend on
    // that stalled write completing.
    for seq in 0..24 {
        r.api.publish(EventFrame::PaneDelta {
            session: "s1".into(),
            seq,
            bytes: vec![b'x'; 512 * 1024],
        });
    }
    assert_eq!(
        call(
            &r,
            "DELETE",
            &format!("/v1/pairings/{pairing_id}"),
            Some(&minted.token),
        )
        .await,
        StatusCode::OK
    );
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    let terminated = tokio::time::timeout(std::time::Duration::from_secs(4), async {
        loop {
            match events.next().await {
                Some(Ok(Message::Close(_))) | None => break,
                Some(Ok(_)) => {}
                Some(Err(_)) => break,
            }
        }
    })
    .await;
    assert!(
        terminated.is_ok(),
        "backpressured stream must be torn down promptly"
    );
    server.abort();
}

#[tokio::test]
async fn sse_observer_starts_with_the_same_mandatory_hello_as_other_transports() {
    let r = rig(false);
    let read = token(&r, "read");
    let request = Request::builder()
        .method("GET")
        .uri("/v1/events/sse?kinds=activity")
        .header("authorization", format!("Bearer {read}"))
        .body(Body::empty())
        .unwrap();
    let mut response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let frame = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        response.body_mut().frame(),
    )
    .await
    .expect("SSE hello deadline")
    .expect("SSE body open")
    .expect("SSE body frame");
    let data = frame.into_data().expect("SSE data frame");
    let text = String::from_utf8(data.to_vec()).unwrap();
    assert!(
        text.contains("event:hello") || text.contains("event: hello"),
        "{text:?}"
    );
    assert!(text.contains(r#""kind":"hello""#), "{text:?}");
}

#[tokio::test]
async fn sse_observer_terminates_when_pairing_expires() {
    use thegn_core::store::ControlStore as _;

    let r = rig(false);
    let now = crate::control::http::now_ms();
    let minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read"),
        "sse expiry test",
        None,
        Some(now + 250),
        now,
    );
    r.db.lock().unwrap().put_pairing(&minted.row).unwrap();
    let request = Request::builder()
        .method("GET")
        .uri("/v1/events/sse")
        .header("authorization", format!("Bearer {}", minted.token))
        .body(Body::empty())
        .unwrap();
    let mut response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response
        .body_mut()
        .frame()
        .await
        .expect("SSE hello frame")
        .expect("valid SSE hello");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let ended = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if response.body_mut().frame().await.is_none() {
                break;
            }
        }
    })
    .await;
    assert!(
        ended.is_ok(),
        "expired SSE stream should terminate promptly"
    );
}

#[tokio::test]
async fn sse_observer_terminates_when_shutdown_is_cancelled() {
    let r = rig(false);
    let read = token(&r, "read");
    let request = Request::builder()
        .method("GET")
        .uri("/v1/events/sse")
        .header("authorization", format!("Bearer {read}"))
        .body(Body::empty())
        .unwrap();
    let mut response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response
        .body_mut()
        .frame()
        .await
        .expect("SSE hello frame")
        .expect("valid SSE hello");

    r.state.shutdown.cancel();
    let ended = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        response.body_mut().frame(),
    )
    .await
    .expect("SSE shutdown deadline");
    assert!(ended.is_none(), "shutdown should close the SSE body");
}

#[tokio::test]
async fn sse_rejects_attach_only_filters_as_bad_requests() {
    let r = rig(false);
    let read = token(&r, "read");
    for path in [
        "/v1/events/sse?kinds=snapshot",
        "/v1/events/sse?kinds=delta",
    ] {
        let request = Request::builder()
            .method("GET")
            .uri(path)
            .header("authorization", format!("Bearer {read}"))
            .body(Body::empty())
            .unwrap();
        let response = router(r.state.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let error: crate::control::ErrorBody = serde_json::from_slice(&body).unwrap();
        assert_eq!(error.code, crate::control::ControlErrorCode::BadRequest);
        assert!(error.error.contains("supported observer kinds:"));
    }
}

#[tokio::test]
async fn event_websocket_close_after_hello_releases_receiver_and_repeated_connections() {
    use futures_util::StreamExt as _;

    let r = rig(false);
    let token = token(&r, "read");
    let (url, server) = event_server(&r).await;
    let metrics = r.state.event_streams.clone();
    for _ in 0..24 {
        let mut stream = connect_event_stream(&url, &token).await;
        receive_hello(&mut stream).await;
        wait_for_active(&metrics, 1).await;
        assert_eq!(r.api.event_receivers(), 1);
        stream.close(None).await.unwrap();
        let closed = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .expect("server must release the closed peer promptly");
        assert!(
            closed.is_none()
                || matches!(
                    closed,
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_)))
                )
        );
        wait_for_active(&metrics, 0).await;
        assert_eq!(r.api.event_receivers(), 0);
    }
    assert_eq!(metrics.active(), 0);
    assert_eq!(metrics.rejected(), 0);
    server.abort();
}

#[tokio::test]
async fn event_websocket_answers_ping_and_discards_client_data() {
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::Message;

    let r = rig(false);
    let token = token(&r, "read");
    let (url, server) = event_server(&r).await;
    let mut stream = connect_event_stream(&url, &token).await;
    receive_hello(&mut stream).await;
    stream
        .send(Message::Text("must be ignored".into()))
        .await
        .unwrap();
    stream.send(Message::Ping(vec![7, 8].into())).await.unwrap();
    let pong = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("pong deadline")
        .expect("pong frame")
        .unwrap();
    assert_eq!(pong, Message::Pong(vec![7, 8].into()));
    // `Vec::<String>::new()`, not `[]`: an empty array literal leaves the
    // element type uninferable (E0282). This is the file's own idiom elsewhere.
    assert_eq!(
        r.api.calls(),
        Vec::<String>::new(),
        "client data must not invoke control APIs"
    );

    r.api.publish(EventFrame::Sessions);
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("event delivery deadline")
        .expect("event frame")
        .unwrap();
    assert!(matches!(event, Message::Binary(_)));
    stream.close(None).await.unwrap();
    wait_for_active(&r.state.event_streams, 0).await;
    server.abort();
}

#[tokio::test]
async fn event_websocket_skips_oversized_event_and_continues_on_same_socket() {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message;

    let r = rig(false);
    let token = token(&r, "read");
    let (url, server) = event_server(&r).await;
    let mut stream = connect_event_stream(&url, &token).await;
    receive_hello(&mut stream).await;

    r.api.publish(EventFrame::Activity {
        json: "x".repeat(thegn_core::control_wire::MAX_WIRE_PAYLOAD + 1),
    });
    r.api.publish(EventFrame::Sessions);

    let message = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("valid event after oversized event deadline")
        .expect("subscription must remain open")
        .unwrap();
    let Message::Binary(bytes) = message else {
        panic!("expected the valid binary event, got {message:?}");
    };
    assert_eq!(
        thegn_core::control_wire::EventDecoder::decode_message(&bytes),
        Ok(EventFrame::Sessions)
    );

    stream.close(None).await.unwrap();
    wait_for_active(&r.state.event_streams, 0).await;
    server.abort();
}

#[tokio::test]
async fn attach_websocket_closes_when_hello_exceeds_wire_cap_and_cleans_admission() {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message;

    let mut r = rig(false);
    r.state.server_label = "x".repeat(thegn_core::control_wire::MAX_WIRE_PAYLOAD + 1);
    let token = token(&r, "write");
    let (url, server) = attach_server(&r).await;
    let mut stream = connect_attach_stream(&url, &token).await;

    let first = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("attach should close after an unencodable Hello");
    match first {
        None | Some(Ok(Message::Close(_))) => {}
        other => panic!("attach must end without pane data, got {other:?}"),
    }
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while r.api.calls().len() < 4 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("attach cleanup should finish");
    assert_eq!(
        r.api.calls(),
        vec![
            "admit_layout:test-client:s1",
            "attach:Interactive",
            "detach_attachment:test-client:s1:1",
            "release_layout:test-client:s1",
        ]
    );
    assert_eq!(*r.api.active_attachments.lock().unwrap(), 0);
    assert_eq!(*r.api.active_layout_admissions.lock().unwrap(), 0);
    server.abort();
}

#[tokio::test]
async fn silent_events_peer_is_closed_and_releases_its_feed_slot_within_two_pings() {
    let feeds = crate::control::stream_guard::FeedAdmission::with_caps(1, 1);
    let r = rig_with(
        FakeApi {
            feeds: Some(feeds),
            ..Default::default()
        },
        false,
    );
    let token = token(&r, "read");
    let (url, server) = event_server(&r).await;
    let metrics = r.state.event_streams.clone();
    let mut stream = connect_event_stream(&url, &token).await;
    receive_hello(&mut stream).await;
    wait_for_active(&metrics, 1).await;
    let feeds = r.api.feeds.as_ref().unwrap();
    let pairing_id = pairing_id_of(&token);
    assert_eq!(feeds.held_by(&pairing_id), 1);

    // Two ping intervals plus scheduling slack.
    let released = tokio::time::timeout(
        crate::control::http_liveness::PING_INTERVAL * 2 + std::time::Duration::from_millis(500),
        async {
            while metrics.active() != 0 {
                tokio::task::yield_now().await;
            }
        },
    )
    .await;
    assert!(
        released.is_ok(),
        "silent peer held a feed slot past two pings"
    );
    assert_eq!(r.api.event_receivers(), 0);
    assert_eq!(feeds.held_by(&pairing_id), 0);
    drop(stream);
    server.abort();
}

#[tokio::test]
async fn event_websocket_connection_cap_rejects_with_close_and_counts_rejection() {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message;

    // This pins the LISTENER cap. The per-pairing and remote-total admission
    // (8 / 128, tested separately) is widened so one token can reach it.
    let r = rig_with(
        FakeApi {
            admission: crate::control::stream_guard::AttachAdmission::with_caps(256, 256),
            ..Default::default()
        },
        false,
    );
    let token = token(&r, "read");
    let (url, server) = event_server(&r).await;
    let metrics = r.state.event_streams.clone();
    let mut streams = Vec::new();
    for _ in 0..128 {
        let mut stream = connect_event_stream(&url, &token).await;
        receive_hello(&mut stream).await;
        streams.push(stream);
    }
    wait_for_active(&metrics, 128).await;

    let mut refused = connect_event_stream(&url, &token).await;
    let close = tokio::time::timeout(std::time::Duration::from_secs(2), refused.next())
        .await
        .expect("cap close deadline")
        .expect("cap close frame")
        .unwrap();
    // A refused WebSocket is told why in the error envelope (the upgrade has
    // already happened, so it cannot be an HTTP 429), then closed.
    match close {
        Message::Text(text) => {
            let body: crate::control::ErrorBody = serde_json::from_str(&text).unwrap();
            assert_eq!(body.code, crate::control::ControlErrorCode::RateLimited);
            assert!(body.retryable);
            assert!(body.error.contains("connection limit"), "{}", body.error);
        }
        other => panic!("expected the rate_limited envelope, got {other:?}"),
    }
    match tokio::time::timeout(std::time::Duration::from_secs(2), refused.next())
        .await
        .expect("close deadline")
        .expect("close frame")
        .unwrap()
    {
        Message::Close(Some(frame)) => assert_eq!(frame.reason, "rate_limited"),
        other => panic!("expected the close after the envelope, got {other:?}"),
    }
    assert_eq!(metrics.active(), 128);
    assert_eq!(metrics.rejected(), 1);

    for stream in &mut streams {
        let _ = stream.close(None).await;
    }
    wait_for_active(&metrics, 0).await;
    server.abort();
}

#[tokio::test]
async fn slow_event_websocket_does_not_block_publication_or_healthy_consumer() {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message;

    let r = rig(false);
    let token = token(&r, "read");
    let (url, server) = event_server(&r).await;
    let mut slow = connect_event_stream(&url, &token).await;
    receive_hello(&mut slow).await;
    let mut healthy = connect_event_stream(&url, &token).await;
    receive_hello(&mut healthy).await;

    // The API's broadcast send is synchronous and bounded. Flooding past its
    // capacity may lag/drop the slow receiver, but must not delay publication.
    let started = std::time::Instant::now();
    for n in 0..128 {
        r.api.publish(EventFrame::SessionExit {
            session: format!("s{n}"),
            code: Some(n),
        });
    }
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    let mut saw_event = false;
    for _ in 0..16 {
        let message = tokio::time::timeout(std::time::Duration::from_secs(2), healthy.next())
            .await
            .expect("healthy consumer deadline")
            .expect("healthy consumer remains connected")
            .unwrap();
        if matches!(message, Message::Binary(_)) {
            saw_event = true;
            break;
        }
    }
    assert!(
        saw_event,
        "healthy consumer should receive broadcast events"
    );
    let _ = slow.close(None).await;
    let _ = healthy.close(None).await;
    wait_for_active(&r.state.event_streams, 0).await;
    server.abort();
}

/// H2: revoking a read token closes its event stream promptly.
#[tokio::test]
async fn revoking_a_token_closes_its_event_stream() {
    let r = rig(false);
    let (base, server) = base_server(&r).await;
    let read = token(&r, "read");
    let admin = token(&r, "admin");
    let mut ws = ws_with_headers(&format!("{base}/v1/events"), &[bearer_header(&read)])
        .await
        .unwrap();
    hello_scopes(&mut ws).await;
    // An unrelated pairing's revocation is just another frame on this feed.
    let other = token(&r, "read");
    revoke_through_the_route(&r, &admin, &pairing_id_of(&other)).await;
    assert!(
        matches!(
            next_message(&mut ws).await,
            tokio_tungstenite::tungstenite::Message::Binary(_)
        ),
        "an unrelated revocation must not close this stream"
    );
    revoke_through_the_route(&r, &admin, &pairing_id_of(&read)).await;
    expect_closed(&mut ws).await;
    server.abort();
}

/// H2: the same for the view stream.
#[tokio::test]
async fn revoking_a_token_closes_its_view_stream() {
    let r = rig(false);
    let (base, server) = base_server(&r).await;
    let read = token(&r, "read");
    let admin = token(&r, "admin");
    let mut ws = ws_with_headers(&format!("{base}/v1/views"), &[bearer_header(&read)])
        .await
        .unwrap();
    hello_scopes(&mut ws).await;
    revoke_through_the_route(&r, &admin, &pairing_id_of(&read)).await;
    expect_closed(&mut ws).await;
    server.abort();
}

/// H2: a READ token's observer attach — the new way a read token holds live
/// terminal contents — ends on revocation, and is detached by its own token.
#[tokio::test]
async fn revoking_a_read_token_closes_its_observer_attach() {
    let r = rig(false);
    let (base, server) = base_server(&r).await;
    let read = token(&r, "read");
    let admin = token(&r, "admin");
    let mut ws = attach_as_client(&base, &read, true, "c1").await.unwrap();
    receive_hello_and_snapshot(&mut ws).await;
    revoke_through_the_route(&r, &admin, &pairing_id_of(&read)).await;
    expect_closed(&mut ws).await;
    wait_for_call_prefix(&r.api, "detach").await;
    server.abort();
}

/// H2: a revoked WRITE token's interactive attach stops typing. Revoked
/// silently (no lifecycle frame), the very next input re-authorises, finds the
/// pairing gone, closes, and never reaches the PTY.
#[tokio::test]
async fn a_revoked_write_token_cannot_keep_typing_into_an_open_attach() {
    use futures_util::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;
    let r = rig(false);
    let (base, server) = base_server(&r).await;
    let write = token(&r, "write");
    let mut ws = attach_as_client(&base, &write, false, "c1").await.unwrap();
    receive_hello_and_snapshot(&mut ws).await;
    ws.send(Message::Binary(b"before".to_vec().into()))
        .await
        .unwrap();
    wait_for_call(&r.api, "send_input").await;

    revoke_silently(&r, &pairing_id_of(&write));
    ws.send(Message::Binary(b"after".to_vec().into()))
        .await
        .unwrap();
    ws.send(Message::Text(
        r#"{"type":"resize","rows":10,"cols":20}"#.into(),
    ))
    .await
    .ok(); // the socket may already be closing
    expect_closed(&mut ws).await;
    let calls = r.api.calls();
    assert_eq!(
        calls.iter().filter(|c| *c == "send_input").count(),
        1,
        "only the pre-revocation input reached the API: {calls:?}"
    );
    assert!(!calls.iter().any(|c| c == "resize"), "{calls:?}");
    server.abort();
}

/// H2: a stream opened with a ticket minted from a token dies with that token.
#[tokio::test]
async fn a_ticket_opened_stream_closes_when_its_minting_token_is_revoked() {
    let r = rig(false);
    let (base, server) = base_server(&r).await;
    let read = token(&r, "read");
    let admin = token(&r, "admin");
    let (_, body) = mint_ticket(&r, Some(&read)).await;
    let ticket = body["ticket"].as_str().unwrap().to_string();
    let (mut ws, _) = ws_with_protocols(
        &format!("{base}/v1/sessions/s1/attach?client_id=c1&observer=true"),
        &ticket_protocols(&ticket),
    )
    .await
    .unwrap();
    receive_hello_and_snapshot(&mut ws).await;
    revoke_through_the_route(&r, &admin, &pairing_id_of(&read)).await;
    expect_closed(&mut ws).await;
    server.abort();
}

/// H2: the SSE feed ends when its token is revoked.
#[tokio::test]
async fn the_sse_feed_ends_when_its_token_is_revoked() {
    use http_body_util::BodyExt as _;
    let r = rig(false);
    let read = token(&r, "read");
    let admin = token(&r, "admin");
    let res = router(r.state.clone())
        .oneshot(
            Request::builder()
                .uri("/v1/events/sse")
                .header("authorization", format!("Bearer {read}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let mut body = res.into_body();
    let hello = tokio::time::timeout(std::time::Duration::from_secs(2), body.frame())
        .await
        .expect("hello deadline");
    assert!(hello.is_some(), "the feed opens with a greeting");
    revoke_through_the_route(&r, &admin, &pairing_id_of(&read)).await;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        // Drain the pairing frame(s) the filter lets through, then the end.
        while body.frame().await.is_some() {}
    })
    .await
    .expect("the SSE stream must end after revocation");
}

/// `GET /v1/hello` is the stream greeting as one read-scoped call: the same
/// protocol version, server label, features and the caller's own scopes.
#[tokio::test]
async fn hello_is_the_stream_greeting_as_one_unary_call() {
    use thegn_core::control_wire::{Hello, PROTO_VERSION};
    let r = rig(false);
    let get_hello = |bearer: Option<String>| {
        let router = router(r.state.clone());
        async move {
            let mut req = Request::builder().uri("/v1/hello");
            if let Some(t) = bearer {
                req = req.header("authorization", format!("Bearer {t}"));
            }
            let res = router
                .oneshot(req.body(Body::empty()).unwrap())
                .await
                .unwrap();
            let status = res.status();
            let body = res.into_body().collect().await.unwrap().to_bytes();
            (status, body)
        }
    };
    assert_eq!(get_hello(None).await.0, StatusCode::UNAUTHORIZED);
    let none = token(&r, "");
    assert_eq!(get_hello(Some(none)).await.0, StatusCode::FORBIDDEN);

    let read = token(&r, "read");
    let (status, body) = get_hello(Some(read.clone())).await;
    assert_eq!(status, StatusCode::OK);
    let unary: Hello = serde_json::from_slice(&body).unwrap();
    assert_eq!(unary.proto, PROTO_VERSION);
    assert_eq!(unary.server, "test thegn");
    assert!(
        unary
            .features
            .iter()
            .any(|feature| feature == "idempotency.v1")
    );
    assert_eq!(unary.scopes, [thegn_core::control::Scope::Read]);
    // The caps are advertised on the wire, and are the ones enforced.
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json["limits"]["paste_bytes"],
        crate::control::MAX_PASTE_BYTES
    );
    assert_eq!(json["limits"]["feed_streams_per_pairing"], 4);
    assert_eq!(json["limits"]["attach_streams_per_pairing"], 16);
    assert_eq!(json["limits"]["request_body_bytes"], 2 * 1024 * 1024);
    assert_eq!(json["limits"]["ws_tickets_per_pairing"], 16);
    assert_eq!(json["limits"]["idempotency_ttl_secs"], 24 * 60 * 60);
    assert_eq!(json["limits"]["input_idempotency_ttl_secs"], 600);
    assert_eq!(*unary.limits, crate::control::http::shipped_limits());

    // Identical to what the event stream greets with.
    let (base, server) = base_server(&r).await;
    let mut ws = ws_with_headers(&format!("{base}/v1/events"), &[bearer_header(&read)])
        .await
        .unwrap();
    let tokio_tungstenite::tungstenite::Message::Binary(bytes) = next_message(&mut ws).await else {
        panic!("the stream greeting is binary");
    };
    match thegn_core::control_wire::EventDecoder::decode_message(&bytes).unwrap() {
        EventFrame::Hello(streamed) => assert_eq!(streamed, unary),
        other => panic!("expected Hello, got {other:?}"),
    }
    assert!(
        r.api.calls().is_empty(),
        "a greeting never reaches the session API"
    );
    server.abort();
}

/// H2: `thegn pair revoke` edits the database directly, so no lifecycle frame
/// reaches the daemon's feed. Idle event, view and observer-attach streams still
/// end, at the next periodic re-verification.
#[tokio::test]
async fn a_revocation_no_frame_announced_still_closes_idle_streams() {
    let r = rig(false);
    let (base, server) = base_server(&r).await;
    let read = token(&r, "read");
    let mut events = ws_with_headers(&format!("{base}/v1/events"), &[bearer_header(&read)])
        .await
        .unwrap();
    hello_scopes(&mut events).await;
    let mut views = ws_with_headers(&format!("{base}/v1/views"), &[bearer_header(&read)])
        .await
        .unwrap();
    hello_scopes(&mut views).await;
    let mut attach = attach_as_client(&base, &read, true, "c1").await.unwrap();
    receive_hello_and_snapshot(&mut attach).await;

    revoke_silently(&r, &pairing_id_of(&read));
    expect_closed(&mut events).await;
    expect_closed(&mut views).await;
    expect_closed(&mut attach).await;
    wait_for_call_prefix(&r.api, "detach").await;
    server.abort();
}

/// The event stream's liveness-tick slide waits for a held control store on
/// the blocking pool, so other tasks on the executor keep running, and the
/// slide is written before it returns.
#[tokio::test(flavor = "current_thread")]
async fn event_stream_lead_slide_waits_for_store_without_blocking_executor() {
    use thegn_core::store::ControlStore;

    let r = rig(false);
    let now = crate::control::http::now_ms();
    let minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read"),
        LEAD_LABEL,
        None,
        Some(now + 20_000),
        now,
    );
    r.db.lock().unwrap().put_pairing(&minted.row).unwrap();
    let mut ctx =
        auth::verify(&*r.db.lock().unwrap(), &minted.token, now).expect("lead token verifies");
    ctx.lead_confined = true;

    with_store_held_by_other_thread(Arc::clone(&r.db), async {
        crate::control::http::slide_lead_on_recheck(&r.state.store, &ctx, 3_600).await;
    })
    .await;

    let row =
        r.db.lock()
            .unwrap()
            .pairing_by_id(&minted.row.pairing_id)
            .unwrap()
            .unwrap();
    assert!(
        row.expires_at.unwrap() > now + 20_000,
        "the slide is written by the time it returns"
    );
}

/// THE-4409: a busy control store is contention, not revocation. The store
/// is held from about 850 ms to 1150 ms, across the old 1 s liveness tick and
/// two periodic re-checks (`REAUTH_PERIOD` is 150 ms under test). The stream
/// survives; revocation still closes it afterwards.
#[tokio::test]
async fn a_busy_store_does_not_close_a_healthy_event_stream() {
    use futures_util::StreamExt as _;
    let r = rig(false);
    let (base, server) = base_server(&r).await;
    let read = token(&r, "read");
    let admin = token(&r, "admin");
    let mut ws = ws_with_headers(&format!("{base}/v1/events"), &[bearer_header(&read)])
        .await
        .unwrap();
    hello_scopes(&mut ws).await;
    let db = r.db.clone();
    let holder = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(850));
        let _guard = db.lock().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
    });
    // Liveness pings keep arriving; anything else ends the stream's quiet.
    let quiet = tokio::time::timeout(std::time::Duration::from_millis(1300), async {
        loop {
            match ws.next().await {
                Some(Ok(tokio_tungstenite::tungstenite::Message::Ping(_))) => {}
                other => return format!("{other:?}"),
            }
        }
    })
    .await;
    assert!(
        quiet.is_err(),
        "a busy store must not close the stream: {quiet:?}"
    );
    holder.join().unwrap();
    revoke_through_the_route(&r, &admin, &pairing_id_of(&read)).await;
    expect_closed(&mut ws).await;
    server.abort();
}
