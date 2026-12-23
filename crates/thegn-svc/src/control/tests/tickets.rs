//! Websocket tickets, CORS, origin and host policy.

use super::*;

#[tokio::test]
async fn cors_preflight_allows_idempotency_key() {
    let mut r = rig(false);
    r.state.cors_origins = vec!["https://client.example".into()];
    let request = Request::builder()
        .method("OPTIONS")
        .uri("/v1/sessions/s1/input")
        .header("origin", "https://client.example")
        .header("access-control-request-method", "POST")
        .header(
            "access-control-request-headers",
            "authorization,content-type,idempotency-key",
        )
        .body(Body::empty())
        .unwrap();
    let response = router(r.state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let allowed = response
        .headers()
        .get("access-control-allow-headers")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        allowed.to_ascii_lowercase().contains("idempotency-key"),
        "{allowed}"
    );
}

/// fint-16 review (B): a ticket carries no Iroh peer, so redeeming one would
/// skip the THE-3149 peer binding and the device hard cap. A device token is
/// refused at mint even when its policy names `auth.ws_ticket`.
#[tokio::test]
async fn a_device_token_cannot_mint_a_ws_ticket_even_when_its_policy_allows_it() {
    let r = rig(false);
    let mut policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"]);
    policy.capabilities.insert("auth.ws_ticket".into());
    let phone = device_token(&r, "phone", Some(&policy.to_json().unwrap()));
    // The token itself is good: an allowed verb from the bound peer passes.
    assert_eq!(
        device_call(&r, "GET", "/v1/me", Some(&phone)).await,
        StatusCode::OK
    );
    let refused = device_call_response(&r, "POST", "/v1/auth/ws-ticket", Some(&phone), None).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let bytes = refused.into_body().collect().await.unwrap().to_bytes();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        value["error"]
            .as_str()
            .is_some_and(|e| e.starts_with(thegn_core::device_policy::REFUSAL_PREFIX)),
        "{value}"
    );
    // An ordinary pairing token still mints.
    let _ = ticket_for(&r, "read").await;
}

#[tokio::test]
async fn ws_ticket_mint_requires_an_authenticated_reader() {
    let r = rig(false);
    let (status, body) = mint_ticket(&r, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["code"], "unauthorized");
    let none = token(&r, "");
    assert_eq!(mint_ticket(&r, Some(&none)).await.0, StatusCode::FORBIDDEN);
    assert!(r.api.tickets.is_empty(), "rejected mints store nothing");

    let read = token(&r, "read");
    let (status, body) = mint_ticket(&r, Some(&read)).await;
    assert_eq!(status, StatusCode::OK);
    let ticket = body["ticket"].as_str().unwrap();
    assert!(ticket.starts_with("tgw1_"), "{ticket}");
    assert_eq!(
        body["protocols"],
        serde_json::json!(["thegn.v1", format!("thegn.ticket.{ticket}")])
    );
    assert!(body["expires_at"].as_i64().unwrap() > 0);
    assert_eq!(r.api.tickets.len(), 1);
    assert!(
        r.api.calls().is_empty(),
        "minting never reaches the session API"
    );
}

#[tokio::test]
async fn ws_ticket_cannot_mint_another_ticket_or_authorize_plain_http() {
    let r = rig(false);
    let ticket = ticket_for(&r, "read,write").await;
    for (method, path) in [("POST", "/v1/auth/ws-ticket"), ("GET", "/v1/me")] {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("sec-websocket-protocol", ticket_protocols(&ticket))
            .body(Body::empty())
            .unwrap();
        let res = router(r.state.clone()).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{method} {path}");
    }
}

#[tokio::test]
async fn ws_ticket_authorizes_one_upgrade_with_the_minting_scopes() {
    let r = rig(false);
    let (base, server) = serve(&r).await;
    let ticket = ticket_for(&r, "read").await;
    let (mut stream, echoed) =
        ws_with_protocols(&format!("{base}/v1/events"), &ticket_protocols(&ticket))
            .await
            .expect("a fresh ticket opens the event feed");
    assert_eq!(
        echoed.as_deref(),
        Some("thegn.v1"),
        "only the non-secret subprotocol is echoed"
    );
    assert_eq!(
        hello_scopes(&mut stream).await,
        [thegn_core::control::Scope::Read]
    );
    assert!(r.api.tickets.is_empty(), "the ticket was consumed");

    // Replay: refused with the unauthorized error.
    assert_eq!(
        ws_with_protocols(&format!("{base}/v1/events"), &ticket_protocols(&ticket))
            .await
            .err(),
        Some(StatusCode::UNAUTHORIZED)
    );
    drop(stream);
    server.abort();
}

#[tokio::test]
async fn ws_ticket_is_consumed_even_when_the_upgrade_is_refused() {
    let r = rig(false);
    let (base, server) = serve(&r).await;
    // A read ticket cannot open an interactive (write-scoped) attach…
    let ticket = ticket_for(&r, "read").await;
    let url = format!("{base}/v1/sessions/s1/attach?client_id=c");
    assert_eq!(
        ws_with_protocols(&url, &ticket_protocols(&ticket))
            .await
            .err(),
        Some(StatusCode::FORBIDDEN)
    );
    assert!(
        r.api.calls().is_empty(),
        "no attach ran for a refused ticket"
    );
    // …and the refusal burned it: even a read route now rejects it.
    assert_eq!(
        ws_with_protocols(&format!("{base}/v1/events"), &ticket_protocols(&ticket))
            .await
            .err(),
        Some(StatusCode::UNAUTHORIZED)
    );
    server.abort();
}

#[tokio::test]
async fn ws_ticket_from_a_write_token_attaches_interactively() {
    let r = rig(false);
    let (base, server) = serve(&r).await;
    let ticket = ticket_for(&r, "read,write").await;
    let url = format!("{base}/v1/sessions/s1/attach?client_id=c");
    let (mut stream, echoed) = ws_with_protocols(&url, &ticket_protocols(&ticket))
        .await
        .expect("write ticket attaches");
    assert_eq!(echoed.as_deref(), Some("thegn.v1"));
    let scopes = hello_scopes(&mut stream).await;
    assert!(
        scopes.contains(&thegn_core::control::Scope::Write),
        "{scopes:?}"
    );
    assert!(r.api.calls().contains(&"attach:Interactive".to_string()));
    drop(stream);
    server.abort();
}

#[tokio::test]
async fn ws_ticket_expired_is_refused() {
    // A zero-lifetime table: every ticket is expired the moment it is minted.
    let r = rig_with(
        FakeApi {
            tickets: crate::control::ws_ticket::WsTicketStore::new(0, 8),
            ..Default::default()
        },
        false,
    );
    let (base, server) = serve(&r).await;
    let ticket = ticket_for(&r, "read").await;
    assert_eq!(
        ws_with_protocols(&format!("{base}/v1/events"), &ticket_protocols(&ticket))
            .await
            .err(),
        Some(StatusCode::UNAUTHORIZED)
    );
    server.abort();
}

#[tokio::test]
async fn ws_ticket_dies_with_its_minting_token() {
    use thegn_core::store::ControlStore;
    let r = rig(false);
    let (base, server) = serve(&r).await;
    let bearer = token(&r, "read");
    let (_, body) = mint_ticket(&r, Some(&bearer)).await;
    let ticket = body["ticket"].as_str().unwrap().to_string();
    let pairing_id = bearer.split('_').nth(1).unwrap();
    r.db.lock()
        .unwrap()
        .revoke_pairing(pairing_id, crate::control::http::now_ms())
        .unwrap();
    assert_eq!(
        ws_with_protocols(&format!("{base}/v1/events"), &ticket_protocols(&ticket))
            .await
            .err(),
        Some(StatusCode::UNAUTHORIZED)
    );
    server.abort();
}

/// Redeeming a token-backed ticket must leave a current-thread executor
/// schedulable while its control-store mutex is held by another thread.
#[tokio::test(flavor = "current_thread")]
async fn token_backed_ws_ticket_waits_for_store_without_blocking_executor() {
    let r = rig(false);
    let (base, server) = serve(&r).await;
    let ticket = ticket_for(&r, "read").await;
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
    let (stream, _) = ws_with_protocols(
        &format!("{base}/v1/events"),
        &ticket_protocols(&ticket),
    )
    .await
    .expect("ticket opens the feed once the store frees");
    drop(stream);
    release.await.unwrap();
    assert!(
        holder.join().unwrap(),
        "current-thread executor could not release the deliberately held store"
    );
    server.abort();
}

#[tokio::test]
async fn ws_credentials_in_the_query_string_are_never_accepted() {
    let r = rig(false);
    let (base, server) = serve(&r).await;
    let bearer = token(&r, "read,write");
    let ticket = ticket_for(&r, "read,write").await;
    for query in [
        format!("access_token={bearer}"),
        format!("token={bearer}"),
        format!("authorization=Bearer%20{bearer}"),
        format!("ticket={ticket}"),
        format!("protocol=thegn.ticket.{ticket}"),
    ] {
        for path in ["/v1/events", "/v1/sessions/s1/attach"] {
            let sep = if path.contains("attach") {
                "?client_id=c&"
            } else {
                "?"
            };
            let url = format!("{base}{path}{sep}{query}");
            assert_eq!(
                ws_with_protocols(&url, "thegn.v1").await.err(),
                Some(StatusCode::UNAUTHORIZED),
                "{path}?{query}"
            );
        }
    }
    assert_eq!(r.api.tickets.len(), 1, "a ticket in a URL is not even read");
    assert!(r.api.calls().is_empty());
    server.abort();
}

#[tokio::test]
async fn ws_header_bearer_auth_is_unchanged() {
    let r = rig(false);
    let (base, server) = serve(&r).await;
    let bearer = token(&r, "read");
    let mut stream = connect_event_stream(&format!("{base}/v1/events"), &bearer).await;
    assert_eq!(
        hello_scopes(&mut stream).await,
        [thegn_core::control::Scope::Read]
    );
    drop(stream);
    server.abort();
}

/// L3 over HTTP: one token minting in a loop cannot flush another's ticket.
#[tokio::test]
async fn one_token_minting_tickets_cannot_flush_another_tokens_ticket() {
    let r = rig(false);
    let victim = ticket_for(&r, "read").await;
    let flooder = token(&r, "read");
    for _ in 0..(crate::control::ws_ticket::MAX_TICKETS_PER_PAIRING * 3) {
        assert_eq!(mint_ticket(&r, Some(&flooder)).await.0, StatusCode::OK);
    }
    assert_eq!(
        r.api.tickets.len(),
        1 + crate::control::ws_ticket::MAX_TICKETS_PER_PAIRING,
        "the flooder holds only its own cap"
    );
    let (base, server) = serve(&r).await;
    ws_with_protocols(&format!("{base}/v1/events"), &ticket_protocols(&victim))
        .await
        .expect("the victim's ticket survived");
    server.abort();
}

/// A browser client may send `Idempotency-Key` on a mutation and read
/// `Retry-After` off a 429/503: the allowed origin's preflight names the former
/// and the response exposes the latter.
#[tokio::test]
async fn cors_allows_the_idempotency_key_header_and_exposes_retry_after() {
    let mut r = rig(false);
    r.state.cors_origins = vec!["https://gui.example".into()];
    let preflight = Request::builder()
        .method("OPTIONS")
        .uri("/v1/worktrees")
        .header("origin", "https://gui.example")
        .header("access-control-request-method", "POST")
        .header(
            "access-control-request-headers",
            "authorization,content-type,idempotency-key",
        )
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(preflight).await.unwrap();
    assert!(response.status().is_success(), "{}", response.status());
    let allowed = response.headers()["access-control-allow-headers"]
        .to_str()
        .unwrap()
        .to_ascii_lowercase();
    assert!(allowed.contains("idempotency-key"), "{allowed}");

    let call = Request::builder()
        .method("GET")
        .uri("/health")
        .header("origin", "https://gui.example")
        .body(Body::empty())
        .unwrap();
    let response = router(r.state.clone()).oneshot(call).await.unwrap();
    let exposed = response.headers()["access-control-expose-headers"]
        .to_str()
        .unwrap()
        .to_ascii_lowercase();
    assert!(exposed.contains("retry-after"), "{exposed}");
}

/// L4: a browser origin that is neither allowed nor this listener is refused
/// even with a perfectly valid ticket — and refused BEFORE the ticket is
/// redeemed, so the legitimate page can still use it.
#[tokio::test]
async fn a_foreign_browser_origin_is_refused_even_with_a_valid_ticket() {
    let mut r = rig(false);
    r.state.cors_origins = vec!["https://gui.example".into()];
    let (base, server) = serve(&r).await;
    let ticket = ticket_for(&r, "read").await;
    let url = format!("{base}/v1/events");
    let protocols = ("sec-websocket-protocol", ticket_protocols(&ticket));
    for evil in ["https://evil.example", "null", "http://gui.example"] {
        assert_eq!(
            ws_with_headers(&url, &[protocols.clone(), ("origin", evil.into())])
                .await
                .err(),
            Some(StatusCode::FORBIDDEN),
            "{evil}"
        );
    }
    for path in [
        "/v1/sessions/s1/attach?client_id=c&observer=true",
        "/v1/views",
    ] {
        assert_eq!(
            ws_with_headers(
                &format!("{base}{path}"),
                &[protocols.clone(), ("origin", "https://evil.example".into())]
            )
            .await
            .err(),
            Some(StatusCode::FORBIDDEN),
            "{path}"
        );
    }
    assert_eq!(r.api.tickets.len(), 1, "no refusal consumed the ticket");
    // The allowed origin, with the same ticket, opens the feed.
    ws_with_headers(&url, &[protocols, ("origin", "https://gui.example".into())])
        .await
        .expect("an allowed origin may use the ticket");
    // A non-browser client sends no Origin at all.
    let t2 = ticket_for(&r, "read").await;
    ws_with_protocols(&url, &ticket_protocols(&t2))
        .await
        .unwrap();
    server.abort();
}

/// The Lead's loopback listener installs an empty Host policy: IP literals and
/// localhost only, never an advertised name.
#[tokio::test]
async fn an_empty_host_policy_serves_only_loopback_names() {
    let mut r = rig(false);
    r.state.event_streams =
        crate::control::http::EventStreamMetrics::with_host_policy(crate::control::ws_policy::HostPolicy::default());
    let status = |host: &'static str| {
        let router = router(r.state.clone());
        async move {
            router
                .oneshot(
                    Request::builder()
                        .uri("/health")
                        .header("host", host)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        }
    };
    assert_eq!(
        status("rebound.example:5390").await,
        StatusCode::MISDIRECTED_REQUEST
    );
    assert_eq!(status("127.0.0.1:5390").await, StatusCode::OK);
    assert_eq!(status("localhost:5390").await, StatusCode::OK);
}

/// L4 (DNS rebinding): a page whose hostname was re-pointed at the daemon
/// reaches it with that name as `Host`. With a Host policy installed, the name
/// is refused on every route — including the unauthenticated ones and the
/// WebSocket upgrade, even when the page's Origin matches its own Host.
#[tokio::test]
async fn a_rebound_host_name_is_refused_on_every_route() {
    let mut r = rig(false);
    // Minted before the policy exists: an in-process `oneshot` request carries
    // no `Host`, which the policy (rightly) refuses.
    let ticket = ticket_for(&r, "read").await;
    r.state.event_streams =
        crate::control::http::EventStreamMetrics::with_host_policy(crate::control::ws_policy::HostPolicy::new([
            "box.example".to_string(),
        ]));
    let get_health = |host: &'static str| {
        let router = router(r.state.clone());
        async move {
            router
                .oneshot(
                    Request::builder()
                        .uri("/health")
                        .header("host", host)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        }
    };
    assert_eq!(
        get_health("evil.example:5390").await,
        StatusCode::MISDIRECTED_REQUEST
    );
    assert_eq!(get_health("127.0.0.1:5390").await, StatusCode::OK);
    assert_eq!(get_health("localhost").await, StatusCode::OK);
    assert_eq!(get_health("box.example").await, StatusCode::OK);

    let (base, server) = serve(&r).await;
    let addr = base.trim_start_matches("ws://");
    // A raw handshake, because a WebSocket client library derives `Host` from
    // the URL and a rebound page's `Host` is exactly what it cannot be made to
    // send. Origin agrees with Host, as a rebound page's does.
    let upgrade = |host: &str, origin: &str| {
        format!(
            "GET /v1/events HTTP/1.1\r\nHost: {host}\r\nOrigin: {origin}\r\n\
             Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Protocol: {}\r\n\r\n",
            ticket_protocols(&ticket)
        )
    };
    assert_eq!(
        raw_status_line(
            addr,
            &upgrade("evil.example:5390", "http://evil.example:5390")
        )
        .await,
        421
    );
    // The same handshake to an allowed Host (the listener's own address, same
    // origin) is accepted — the refusal above was the Host, and it did not
    // burn the ticket.
    assert_eq!(
        raw_status_line(addr, &upgrade(addr, &format!("http://{addr}"))).await,
        101
    );
    server.abort();
}

/// The status code of the first response line to a raw request.
async fn raw_status_line(addr: &str, request: &str) -> u16 {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(std::time::Duration::from_secs(2), stream.read(&mut buf))
        .await
        .expect("a status line within 2s")
        .unwrap();
    let line = String::from_utf8_lossy(&buf[..n]).into_owned();
    line.split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status in {line:?}"))
}

