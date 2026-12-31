//! The iroh client and relay policy.

use super::*;

/// A direct control endpoint on a fixed loopback port, so a restarted
/// daemon can come back at the address a client already holds.
#[cfg(feature = "iroh")]
async fn bind_direct_at(secret: [u8; 32], port: u16) -> anyhow::Result<iroh::Endpoint> {
    use iroh::endpoint::presets::Minimal;

    iroh::Endpoint::builder(Minimal)
        .alpns(vec![crate::control::iroh::CONTROL_ALPN.to_vec()])
        .secret_key(iroh::SecretKey::from_bytes(&secret))
        .relay_mode(iroh::endpoint::RelayMode::Disabled)
        .clear_address_lookup()
        .clear_ip_transports()
        .bind_addr(std::net::SocketAddr::from(([127, 0, 0, 1], port)))?
        .bind()
        .await
        .map_err(Into::into)
}

/// THE-3720: the client keeps one QUIC connection, so a hundred requests
/// cost one handshake, and it reports the path and round-trip time.
#[cfg(feature = "iroh")]
#[tokio::test]
async fn iroh_client_makes_one_handshake_for_a_hundred_requests() {
    use crate::control::client::{ControlAddr, ControlClient, ControlPath};

    let r = rig(false);
    let endpoint = crate::control::iroh::bind_direct([21; 32]).await.unwrap();
    let address = crate::control::iroh::direct_address(&endpoint).unwrap();
    let server = tokio::spawn(crate::control::iroh::serve(endpoint, r.state));

    let client = ControlClient::new(ControlAddr::Iroh {
        endpoint: address,
        relay: crate::control::iroh::RelayPolicy::Disabled,
        token: String::new(),
    });
    let before = client.iroh_session_stats().await.unwrap();
    assert_eq!(before.handshakes, 0, "the session must connect lazily");
    assert_eq!((before.path, before.rtt), (None, None));

    for _ in 0..50 {
        client.health().await.unwrap();
    }
    // Clones share the session, and concurrent requests share its connection.
    let concurrent = (0..50).map(|_| {
        let client = client.clone();
        tokio::spawn(async move { client.health().await })
    });
    for request in concurrent.collect::<Vec<_>>() {
        request.await.unwrap().unwrap();
    }

    let stats = client.iroh_session_stats().await.unwrap();
    assert_eq!(stats.handshakes, 1, "100 requests must share one handshake");
    assert!(
        matches!(stats.path, Some(ControlPath::Direct(_))),
        "a direct-only session must report a direct path: {:?}",
        stats.path
    );
    assert!(stats.rtt.is_some(), "an open connection reports its RTT");
    server.abort();
}

/// THE-3720: a client that outlives the daemon dials again on its next
/// request, and a resume from suspend re-dials without waiting for QUIC to
/// time the old connection out.
#[cfg(feature = "iroh")]
#[tokio::test]
async fn iroh_client_redials_after_a_server_restart_and_after_a_wake() {
    use crate::control::client::{ControlAddr, ControlClient};
    use std::time::Duration;

    let r = rig(false);
    let endpoint = bind_direct_at([22; 32], 0).await.unwrap();
    let address = crate::control::iroh::direct_address(&endpoint).unwrap();
    let port = address.ip_addrs().next().unwrap().port();
    let server = tokio::spawn(crate::control::iroh::serve(
        endpoint.clone(),
        r.state.clone(),
    ));

    let client = ControlClient::new(ControlAddr::Iroh {
        endpoint: address,
        relay: crate::control::iroh::RelayPolicy::Disabled,
        token: String::new(),
    });
    client.health().await.unwrap();
    let first = client.iroh_session_stats().await.unwrap();
    assert_eq!(first.handshakes, 1);

    // Restart the daemon: same identity, same address, new endpoint.
    server.abort();
    drop(server.await);
    endpoint.close().await;
    drop(endpoint);
    let closed = tokio::time::timeout(Duration::from_secs(10), async {
        while client.iroh_session_stats().await.unwrap().path.is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(closed.is_ok(), "the client must see the daemon's close");
    // The old socket is released a moment after its endpoint closes.
    let endpoint = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match bind_direct_at([22; 32], port).await {
                Ok(endpoint) => break endpoint,
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .expect("the restarted daemon must get its port back");
    let server = tokio::spawn(crate::control::iroh::serve(endpoint, r.state));

    client.health().await.unwrap();
    let second = client.iroh_session_stats().await.unwrap();
    assert_eq!(
        second.handshakes, 2,
        "the lost connection must be re-dialed"
    );
    assert_eq!(
        second.endpoint_id, first.endpoint_id,
        "a re-dial must keep the client's endpoint ID"
    );
    client.health().await.unwrap();
    assert_eq!(client.iroh_session_stats().await.unwrap().handshakes, 2);

    // The wall clock ran a minute ahead of the monotonic clock: a suspend.
    client.simulate_iroh_suspend(Duration::from_secs(60));
    client.health().await.unwrap();
    assert_eq!(
        client.iroh_session_stats().await.unwrap().handshakes,
        3,
        "a wake must re-dial at once"
    );
    server.abort();
}

/// THE-3720: a client given a stored key presents the same endpoint ID in
/// every process, and a client without one gets its own.
#[cfg(feature = "iroh")]
#[tokio::test]
async fn iroh_client_endpoint_id_is_stable_across_restarts() {
    use crate::control::client::{ControlAddr, ControlClient};
    use std::time::Duration;

    let endpoint = crate::control::iroh::bind_direct([23; 32]).await.unwrap();
    let address = crate::control::iroh::direct_address(&endpoint).unwrap();
    // Record the identity each connection authenticated with.
    let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel();
    let accept = endpoint.clone();
    let server = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Some(incoming) = accept.accept().await {
            if let Ok(connection) = incoming.await {
                seen_tx.send(connection.remote_id().to_string()).unwrap();
                held.push(connection);
            }
        }
    });

    let secret = [24; 32];
    let expected = iroh::SecretKey::from_bytes(&secret).public().to_string();
    let limits = crate::control::client::ControlLimits {
        connect_timeout: Duration::from_millis(500),
        request_timeout: Duration::from_millis(500),
        ..Default::default()
    };
    let mut seen = Vec::new();
    // Two "processes" with the stored key, then one without.
    for stored in [true, true, false] {
        let client = ControlClient::new(ControlAddr::Iroh {
            endpoint: address.clone(),
            relay: crate::control::iroh::RelayPolicy::Disabled,
            token: String::new(),
        })
        .with_limits(limits);
        let client = if stored {
            client.with_iroh_secret(&secret)
        } else {
            client
        };
        // The peer never answers, so only the handshake matters here.
        assert!(client.health().await.is_err());
        let id = tokio::time::timeout(Duration::from_secs(10), seen_rx.recv())
            .await
            .expect("the peer must see a handshake")
            .unwrap();
        assert_eq!(
            client.iroh_session_stats().await.unwrap().endpoint_id,
            id,
            "the reported endpoint ID must be the authenticated one"
        );
        seen.push(id);
    }
    assert_eq!(seen[0], expected);
    assert_eq!(seen[1], expected, "the stored key must survive a restart");
    assert_ne!(seen[2], expected, "a client without a key gets its own");
    server.abort();
    endpoint.close().await;
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn direct_iroh_pairing_is_token_scoped_reconnectable_and_revocable() {
    use crate::control::client::{ControlAddr, ControlClient, ControlRequestError};
    use thegn_core::store::ControlStore;

    let r = rig(true); // direct serve must override this local-only admin setting.
    let code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "",
        None,
        None,
        1_000,
    );
    r.db.lock().unwrap().put_pairing(&code.row).unwrap();
    let expired = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "expired direct invitation",
        None,
        Some(1),
        1,
    );
    r.db.lock().unwrap().put_pairing(&expired.row).unwrap();

    let endpoint = crate::control::iroh::bind_direct([9; 32]).await.unwrap();
    let address = crate::control::iroh::direct_address(&endpoint).unwrap();
    let server = tokio::spawn(crate::control::iroh::serve(endpoint, r.state));

    let impostor = crate::control::iroh::bind_direct([8; 32]).await.unwrap();
    let wrong_peer = ControlClient::new(ControlAddr::Iroh {
        endpoint: iroh::EndpointAddr::from_parts(impostor.id(), address.addrs.clone()),
        relay: crate::control::iroh::RelayPolicy::Disabled,
        token: code.token.clone(),
    });
    let wrong_identity = wrong_peer
        .pair(&code.token, "wrong identity peer")
        .await
        .expect_err("wrong endpoint identity must fail before pairing redemption");
    assert!(
        wrong_identity
            .chain()
            .any(|cause| cause.to_string() == "connect to Iroh control endpoint"),
        "wrong endpoint identity must fail during Iroh connect: {wrong_identity:#}"
    );
    assert!(
        r.db.lock()
            .unwrap()
            .pairing_by_id(&code.row.pairing_id)
            .unwrap()
            .unwrap()
            .redeemed_at
            .is_none(),
        "wrong identity must leave the invitation unredeemed"
    );
    impostor.close().await;

    let anonymous = ControlClient::new(ControlAddr::Iroh {
        endpoint: address.clone(),
        relay: crate::control::iroh::RelayPolicy::Disabled,
        token: String::new(),
    });
    assert!(
        anonymous.me().await.is_err(),
        "Iroh peer identity must not imply local admin"
    );
    let expired_error = anonymous
        .pair(&expired.token, "expired direct peer")
        .await
        .expect_err("expired direct invitation must be refused");
    assert_eq!(
        expired_error
            .downcast_ref::<ControlRequestError>()
            .map(ControlRequestError::status),
        Some(401),
        "expired invitation must be rejected by the control API"
    );

    let pairing = anonymous
        .pair(&code.token, "direct test peer")
        .await
        .unwrap();
    assert_eq!(pairing["approved"], true);
    let pairing_id = pairing["pairing_id"].as_str().unwrap().to_owned();
    let token = pairing["token"].as_str().unwrap().to_owned();
    assert_eq!(pairing["scopes"].as_str(), Some("read"));
    let replay_error = anonymous
        .pair(&code.token, "replayed direct peer")
        .await
        .expect_err("single-use direct invitation must reject replay");
    assert_eq!(
        replay_error
            .downcast_ref::<ControlRequestError>()
            .map(ControlRequestError::status),
        Some(401),
        "replayed invitation must be rejected by the control API"
    );

    // A fresh ControlClient/QUIC connection proves the saved peer address and
    // minted bearer can reconnect through the existing scoped API.
    let reconnect = ControlClient::new(ControlAddr::Iroh {
        endpoint: address,
        relay: crate::control::iroh::RelayPolicy::Disabled,
        token,
    });
    assert_eq!(
        reconnect.me().await.unwrap()["scopes"].as_str(),
        Some("read")
    );
    // Redemption has already recorded its pairing publish.
    let calls_before = r.api.calls();
    let shutdown_error = reconnect
        .call_raw("POST", "/v1/daemon/shutdown", None)
        .await
        .expect_err("read-only direct pairing must not authorize an admin operation");
    assert_eq!(
        shutdown_error
            .downcast_ref::<ControlRequestError>()
            .map(ControlRequestError::status),
        Some(403),
        "read-only direct pairing must receive a forbidden response"
    );
    assert_eq!(
        r.api.calls(),
        calls_before,
        "unauthorized direct shutdown must not reach the API"
    );

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    r.db.lock()
        .unwrap()
        .revoke_pairing(&pairing_id, now)
        .unwrap();
    assert!(
        reconnect.me().await.is_err(),
        "revoked token must fail on a new connection"
    );
    server.abort();
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn iroh_client_default_still_refuses_relay_addresses() {
    use crate::control::client::{ControlAddr, ControlClient};
    use crate::control::iroh::RelayPolicy;
    use iroh::TransportAddr;

    let id = iroh::SecretKey::from_bytes(&[3; 32]).public();
    let relay: iroh::RelayUrl = "https://relay.example.test".parse().unwrap();
    for addrs in [
        vec![
            TransportAddr::Ip("127.0.0.1:4433".parse().unwrap()),
            TransportAddr::Relay(relay.clone()),
        ],
        vec![TransportAddr::Relay(relay.clone())],
    ] {
        let client = ControlClient::new(ControlAddr::Iroh {
            endpoint: iroh::EndpointAddr::from_parts(id, addrs),
            relay: RelayPolicy::Disabled,
            token: String::new(),
        });
        let err = client.me().await.unwrap_err();
        assert!(
            format!("{err:#}").contains("Iroh direct control refuses relay addresses"),
            "{err:#}"
        );
    }
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn iroh_client_custom_relay_refuses_unlisted_relay_url() {
    use crate::control::client::{ControlAddr, ControlClient};
    use crate::control::iroh::RelayPolicy;
    use iroh::TransportAddr;

    let id = iroh::SecretKey::from_bytes(&[3; 32]).public();
    let policy = RelayPolicy::Custom(vec!["https://allowed.example.test".parse().unwrap()]);
    let address = iroh::EndpointAddr::from_parts(
        id,
        [
            TransportAddr::Ip("127.0.0.1:4433".parse().unwrap()),
            TransportAddr::Relay(
                "https://user:pw@other.example.test/?token=secret"
                    .parse()
                    .unwrap(),
            ),
        ],
    );
    let client = ControlClient::new(ControlAddr::Iroh {
        endpoint: address,
        relay: policy.clone(),
        token: String::new(),
    });
    let err = client.me().await.unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("not in the custom relay policy"),
        "{message}"
    );
    assert!(!message.contains("pw"), "{message}");
    assert!(!message.contains("secret"), "{message}");

    let listed: iroh::RelayUrl = "https://allowed.example.test".parse().unwrap();
    let invalid_ip = iroh::EndpointAddr::from_parts(
        id,
        [
            TransportAddr::Ip("0.0.0.0:0".parse().unwrap()),
            TransportAddr::Relay(listed),
        ],
    );
    let client = ControlClient::new(ControlAddr::Iroh {
        endpoint: invalid_ip,
        relay: policy,
        token: String::new(),
    });
    let err = client.me().await.unwrap_err();
    assert!(
        format!("{err:#}").contains("must have a concrete IP and port"),
        "{err:#}"
    );
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn iroh_client_does_not_probe_allowed_relay_omitted_from_address() {
    use crate::control::client::{ControlAddr, ControlClient};
    use crate::control::iroh::RelayPolicy;
    use iroh::TransportAddr;

    let (_map, relay_url, relay) = iroh::test_utils::run_relay_server().await.unwrap();
    let policy = RelayPolicy::Custom(vec![relay_url]);
    let address = iroh::EndpointAddr::from_parts(
        iroh::SecretKey::from_bytes(&[7; 32]).public(),
        [TransportAddr::Ip("127.0.0.1:9".parse().unwrap())],
    );
    let client = ControlClient::new(ControlAddr::Iroh {
        endpoint: address,
        relay: policy,
        token: String::new(),
    });
    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), client.me()).await;

    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert_eq!(
        relay.metrics().server.accepts.get(),
        0,
        "a configured relay omitted from the peer address must receive no client traffic"
    );
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn iroh_client_rejects_credentials_on_a_listed_relay_url() {
    use crate::control::client::{ControlAddr, ControlClient};
    use crate::control::iroh::RelayPolicy;
    use iroh::TransportAddr;

    let id = iroh::SecretKey::from_bytes(&[8; 32]).public();
    let relay: iroh::RelayUrl = "https://user:password@relay.example.test/?token=secret"
        .parse()
        .unwrap();
    let policy = RelayPolicy::Custom(vec![relay.clone()]);
    let address = iroh::EndpointAddr::from_parts(id, [TransportAddr::Relay(relay)]);
    let client = ControlClient::new(ControlAddr::Iroh {
        endpoint: address,
        relay: policy,
        token: String::new(),
    });

    let err = client.me().await.unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("must not contain credentials"),
        "{message}"
    );
    assert!(!message.contains("password"), "{message}");
    assert!(!message.contains("secret"), "{message}");
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn iroh_client_reports_direct_path_on_loopback() {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        use crate::control::client::{ControlAddr, ControlClient, ControlPath};
        use crate::control::iroh::{direct_address, serve};
        use iroh::endpoint::presets::Minimal;
        use thegn_core::store::ControlStore;

        let r = rig(true);
        let code = auth::mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read"),
            "",
            None,
            None,
            1_000,
        );
        r.db.lock().unwrap().put_pairing(&code.row).unwrap();

        let endpoint = iroh::Endpoint::builder(Minimal)
            .alpns(vec![crate::control::iroh::CONTROL_ALPN.to_vec()])
            .secret_key(iroh::SecretKey::from_bytes(&[9; 32]))
            .relay_mode(iroh::endpoint::RelayMode::Disabled)
            .clear_address_lookup()
            .clear_ip_transports()
            .bind_addr("127.0.0.1:0")
            .unwrap()
            .bind()
            .await
            .unwrap();
        let address = direct_address(&endpoint).unwrap();
        let expected = address.ip_addrs().next().unwrap();
        assert!(expected.ip().is_loopback());
        let server = tokio::spawn(serve(endpoint, r.state));
        let anonymous = ControlClient::new(ControlAddr::Iroh {
            endpoint: address.clone(),
            relay: crate::control::iroh::RelayPolicy::Disabled,
            token: String::new(),
        });
        let pairing = anonymous
            .pair(&code.token, "direct path test")
            .await
            .unwrap();
        let reconnect = ControlClient::new(ControlAddr::Iroh {
            endpoint: address.clone(),
            relay: crate::control::iroh::RelayPolicy::Disabled,
            token: pairing["token"].as_str().unwrap().to_owned(),
        });
        let reply = reconnect.me_with_path().await.unwrap();
        assert_eq!(reply.me["scopes"].as_str(), Some("read"));
        assert!(matches!(
            &reply.path,
            Some(ControlPath::Direct(addr)) if addr == expected
        ));
        assert_eq!(serde_json::to_value(&reply.path).unwrap()["kind"], "direct");
        assert_eq!(
            serde_json::to_value(&reply.path).unwrap()["addr"],
            serde_json::json!(expected.to_string())
        );
        server.abort();
    })
    .await
    .expect("direct Iroh path request should complete within 30 seconds");
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn iroh_client_reports_relay_path_when_no_direct_address() {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        use crate::control::client::{ControlAddr, ControlClient, ControlPath};
        use crate::control::iroh::{RelayPolicy, control_address, relay_mode, relay_tls, serve};
        use iroh::endpoint::presets::Minimal;
        use thegn_core::store::ControlStore;

        let (_map, relay_url, _relay) = iroh::test_utils::run_relay_server().await.unwrap();
        let policy = RelayPolicy::Custom(vec![relay_url.clone()]);
        let r = rig(true);
        let code = auth::mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read"),
            "",
            None,
            None,
            1_000,
        );
        r.db.lock().unwrap().put_pairing(&code.row).unwrap();

        let endpoint = relay_tls(
            iroh::Endpoint::builder(Minimal)
                .alpns(vec![crate::control::iroh::CONTROL_ALPN.to_vec()])
                .secret_key(iroh::SecretKey::from_bytes(&[5; 32]))
                .relay_mode(relay_mode(&policy).unwrap())
                .clear_ip_transports(),
            &policy,
        )
        .clear_address_lookup()
        .bind()
        .await
        .unwrap();
        let relay_only = control_address(&endpoint, &policy).await.unwrap();
        assert_eq!(relay_only.ip_addrs().count(), 0);
        let server = tokio::spawn(serve(endpoint, r.state));
        let anonymous = ControlClient::new(ControlAddr::Iroh {
            endpoint: relay_only.clone(),
            relay: policy.clone(),
            token: String::new(),
        });
        let pairing = anonymous
            .pair(&code.token, "relay path test")
            .await
            .unwrap();
        let reconnect = ControlClient::new(ControlAddr::Iroh {
            endpoint: relay_only,
            relay: policy,
            token: pairing["token"].as_str().unwrap().to_owned(),
        });
        let reply = reconnect.me_with_path().await.unwrap();
        assert_eq!(reply.me["scopes"].as_str(), Some("read"));
        assert!(matches!(
            &reply.path,
            Some(ControlPath::Relay(url)) if url == &relay_url.to_string()
        ));
        assert_eq!(serde_json::to_value(&reply.path).unwrap()["kind"], "relay");
        server.abort();
    })
    .await
    .expect("relay-only Iroh path request should complete within 30 seconds");
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn iroh_relay_only_pairing_round_trip() {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        use crate::control::client::{ControlAddr, ControlClient};
        use crate::control::iroh::{RelayPolicy, bind_control, control_address, serve};
        use thegn_core::store::ControlStore;

        let (_map, relay_url, _relay) = iroh::test_utils::run_relay_server().await.unwrap();
        let policy = RelayPolicy::Custom(vec![relay_url.clone()]);
        let r = rig(true);
        let code = auth::mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read"),
            "",
            None,
            None,
            1_000,
        );
        r.db.lock().unwrap().put_pairing(&code.row).unwrap();

        let endpoint = bind_control([5; 32], &policy).await.unwrap();
        let address = control_address(&endpoint, &policy).await.unwrap();
        assert!(address.relay_urls().any(|url| url == &relay_url));
        let relay_only = iroh::EndpointAddr::from_parts(
            address.id,
            address
                .relay_urls()
                .cloned()
                .map(iroh::TransportAddr::Relay),
        );
        assert_eq!(relay_only.ip_addrs().count(), 0);
        let server = tokio::spawn(serve(endpoint, r.state));
        let client = ControlClient::new(ControlAddr::Iroh {
            endpoint: relay_only.clone(),
            relay: policy.clone(),
            token: String::new(),
        });
        let pairing = client.pair(&code.token, "relay peer").await.unwrap();
        assert_eq!(pairing["approved"], true);
        assert_eq!(pairing["scopes"].as_str(), Some("read"));
        let reconnect = ControlClient::new(ControlAddr::Iroh {
            endpoint: relay_only,
            relay: policy,
            token: pairing["token"].as_str().unwrap().to_owned(),
        });
        assert_eq!(
            reconnect.me().await.unwrap()["scopes"].as_str(),
            Some("read")
        );
        server.abort();
    })
    .await
    .expect("relay-only pairing should complete within 30 seconds");
}

/// M-REL-10: the identity a phone pairing binds is the client's endpoint id,
/// whether the client reached the daemon through the relay or directly. It
/// must never be the daemon's id, the relay URL or a socket address.
#[cfg(feature = "iroh")]
#[tokio::test]
async fn relayed_peer_identity_is_the_client_endpoint_id() {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        use crate::control::iroh::{
            CONTROL_ALPN, RelayPolicy, bind_control, control_address, direct_address, relay_tls,
            serve,
        };
        use iroh::Endpoint;
        use iroh::endpoint::{RelayMode, presets::Minimal};
        use thegn_core::store::ControlStore;

        let (_map, relay_url, _relay) = iroh::test_utils::run_relay_server().await.unwrap();
        let policy = RelayPolicy::Custom(vec![relay_url.clone()]);
        let r = rig(false);
        let phone_policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work/a"])
            .to_json()
            .unwrap();
        let mint_phone_code = || {
            let mut code = auth::mint(
                TokenKind::PairingCode,
                ScopeSet::parse("read"),
                "",
                None,
                None,
                1_000,
            );
            code.row.device_kind = Some("phone".into());
            code.row.device_policy = Some(phone_policy.clone());
            r.db.lock().unwrap().put_pairing(&code.row).unwrap();
            code.token
        };
        let relayed_code = mint_phone_code();
        let direct_code = mint_phone_code();

        let endpoint = bind_control([5; 32], &policy).await.unwrap();
        let server_id = endpoint.id();
        let address = control_address(&endpoint, &policy).await.unwrap();
        let relay_only = iroh::EndpointAddr::from_parts(
            address.id,
            address
                .relay_urls()
                .cloned()
                .map(iroh::TransportAddr::Relay),
        );
        assert_eq!(relay_only.ip_addrs().count(), 0);
        let direct = direct_address(&endpoint).unwrap();
        assert_eq!(direct.relay_urls().count(), 0);
        assert!(direct.ip_addrs().count() > 0);
        let server = tokio::spawn(serve(endpoint, r.state.clone()));

        // Pair over one fresh client endpoint and return the parked row.
        let pair = |key: iroh::SecretKey,
                    mode: RelayMode,
                    relay_only_client: bool,
                    target: iroh::EndpointAddr,
                    code: String| {
            let client_policy = if relay_only_client {
                policy.clone()
            } else {
                RelayPolicy::Disabled
            };
            let db = r.db.clone();
            async move {
                let mut builder = Endpoint::builder(Minimal)
                    .alpns(vec![CONTROL_ALPN.to_vec()])
                    .secret_key(key)
                    .relay_mode(mode);
                if relay_only_client {
                    // No UDP socket: the relay is the only path to the daemon.
                    builder = builder.clear_ip_transports();
                }
                let client = relay_tls(builder, &client_policy)
                    .clear_address_lookup()
                    .bind()
                    .await
                    .unwrap();
                let connection = client.connect(target, CONTROL_ALPN).await.unwrap();
                let (send, recv) = connection.open_bi().await.unwrap();
                let (status, reply) = crate::control::client::send_request(
                    tokio::io::join(recv, send),
                    crate::control::client::RawRequest::new(
                        "POST",
                        "/v1/pair",
                        Some(serde_json::json!({ "code": code, "label": "phone" })),
                    ),
                    crate::control::client::RequestPeer {
                        host: "thegn-iroh",
                        token: None,
                    },
                    std::time::Duration::from_secs(5),
                    64 * 1024,
                )
                .await
                .unwrap();
                assert_eq!(status, 200, "{reply}");
                assert_eq!(reply["approved"], false, "phone pairings park: {reply}");
                let pairing_id = reply["pairing_id"].as_str().unwrap().to_owned();
                connection.close(0u32.into(), b"done");
                client.close().await;
                db.lock()
                    .unwrap()
                    .pairing_by_id(&pairing_id)
                    .unwrap()
                    .unwrap()
            }
        };

        let relayed_key = iroh::SecretKey::from_bytes(&[21; 32]);
        let relayed_id = relayed_key.public().to_string();
        let relay_map = std::iter::once(relay_url.clone()).collect::<iroh::RelayMap>();
        let relayed = pair(
            relayed_key,
            RelayMode::Custom(relay_map),
            true,
            relay_only,
            relayed_code,
        )
        .await;

        let direct_key = iroh::SecretKey::from_bytes(&[22; 32]);
        let direct_id = direct_key.public().to_string();
        let direct_row = pair(direct_key, RelayMode::Disabled, false, direct, direct_code).await;

        for (row, expected) in [(&relayed, &relayed_id), (&direct_row, &direct_id)] {
            let bound = row.bound_peer.as_deref();
            assert_eq!(
                bound,
                Some(expected.as_str()),
                "bound peer is the client id"
            );
            let bound = bound.unwrap();
            assert_ne!(bound, server_id.to_string(), "never the daemon id");
            assert!(!bound.contains("://"), "never a relay URL: {bound}");
            assert!(
                bound.parse::<std::net::SocketAddr>().is_err(),
                "never a socket address: {bound}"
            );
        }
        assert_ne!(relayed.bound_peer, direct_row.bound_peer);
        server.abort();
    })
    .await
    .expect("relayed and direct phone pairings should complete within 30 seconds");
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn direct_peer_relay_only_invitation_redeems_and_me_uses_saved_policy() {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        use crate::control::client::ControlPath;
        use crate::control::direct_peer::{ProfileRelay, me, redeem};
        use crate::control::iroh::{RelayPolicy, control_address, relay_mode, relay_tls, serve};
        use iroh::endpoint::presets::Minimal;
        use thegn_core::control_invite::Invitation;
        use thegn_core::store::ControlStore;

        let (_map, relay_url, _relay) = iroh::test_utils::run_relay_server().await.unwrap();
        let policy = RelayPolicy::Custom(vec![relay_url.clone()]);
        let r = rig(true);
        let code = auth::mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read"),
            "",
            None,
            None,
            1_000,
        );
        r.db.lock().unwrap().put_pairing(&code.row).unwrap();
        // No IP transports: the relay is the only route, so the reported path
        // is deterministic.
        let endpoint = relay_tls(
            iroh::Endpoint::builder(Minimal)
                .alpns(vec![crate::control::iroh::CONTROL_ALPN.to_vec()])
                .secret_key(iroh::SecretKey::from_bytes(&[6; 32]))
                .relay_mode(relay_mode(&policy).unwrap())
                .clear_ip_transports(),
            &policy,
        )
        .clear_address_lookup()
        .bind()
        .await
        .unwrap();
        let address = control_address(&endpoint, &policy).await.unwrap();
        let server = tokio::spawn(serve(endpoint, r.state));

        // A relay-only invitation: no direct address, as `pair direct new
        // --relay-url` writes it, then parsed as `redeem` reads it.
        let invite = Invitation::new(
            address.id.to_string(),
            Vec::new(),
            vec![relay_url.to_string()],
            code.token.clone(),
            "relay peer".into(),
        )
        .unwrap();
        let invite = Invitation::parse(invite.encode().unwrap().as_bytes()).unwrap();
        let redeemed = redeem(&invite).await.unwrap();
        assert_eq!(redeemed.scopes, "read");
        assert_eq!(redeemed.endpoint.ip_addrs().count(), 0);
        assert_eq!(
            redeemed.relay,
            ProfileRelay::Custom {
                urls: vec![relay_url.to_string()]
            }
        );

        // `me` reloads the saved policy from its serialized form.
        let saved: ProfileRelay =
            serde_json::from_slice(&serde_json::to_vec(&redeemed.relay).unwrap()).unwrap();
        let reply = me(&redeemed.endpoint, &saved, redeemed.token.clone())
            .await
            .unwrap();
        assert_eq!(reply.me["scopes"].as_str(), Some("read"));
        assert!(matches!(
            &reply.path,
            Some(ControlPath::Relay(url)) if url == &relay_url.to_string()
        ));

        // A saved profile that drops its relay policy cannot dial the relay.
        let error = me(&redeemed.endpoint, &ProfileRelay::Disabled, redeemed.token)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("refuses relay addresses"));

        // Credentialed relay URLs are refused before anything is dialled.
        let credentialed = ProfileRelay::Custom {
            urls: vec![format!(
                "https://user:secret@{}/",
                relay_url.host_str().unwrap()
            )],
        };
        let error = me(&redeemed.endpoint, &credentialed, String::new())
            .await
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("index 0"), "{message}");
        assert!(!message.contains("secret"), "{message}");
        server.abort();
    })
    .await
    .expect("relay-only redeem and me should complete within 30 seconds");
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn relay_policy_disabled_matches_bind_direct() {
    use crate::control::iroh::{
        RelayPolicy, bind_control, bind_direct, control_address, direct_address,
    };

    let endpoint = bind_control([7; 32], &RelayPolicy::Disabled).await.unwrap();
    let address = control_address(&endpoint, &RelayPolicy::Disabled)
        .await
        .unwrap();
    assert_eq!(
        address.relay_urls().count(),
        0,
        "Disabled must not carry a relay"
    );
    assert!(address.ip_addrs().count() > 0, "Disabled needs a direct IP");
    assert_eq!(address, direct_address(&endpoint).unwrap());
    assert!(
        endpoint.address_lookup().unwrap().is_empty(),
        "address lookup must stay cleared"
    );

    let direct = bind_direct([7; 32]).await.unwrap();
    assert_eq!(direct.id(), endpoint.id());
    assert!(direct.address_lookup().unwrap().is_empty());
    direct.close().await;
    endpoint.close().await;
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn relay_policy_custom_unreachable_relay_times_out_naming_url() {
    use crate::control::iroh::{RelayPolicy, bind_control, control_address};

    // A loopback port with nothing listening: the endpoint can never reach a
    // home relay, so the bounded online wait must fail and name the relay.
    let port = std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let relay_url: iroh::RelayUrl = format!("https://127.0.0.1:{port}").parse().unwrap();
    let policy = RelayPolicy::Custom(vec![relay_url.clone()]);
    let endpoint = bind_control([6; 32], &policy).await.unwrap();
    assert!(
        endpoint.address_lookup().unwrap().is_empty(),
        "relay mode must not enable address lookup"
    );

    let started = std::time::Instant::now();
    let err = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        control_address(&endpoint, &policy),
    )
    .await
    .expect("control address must honor its production deadline")
    .unwrap_err();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(15),
        "online wait must be bounded"
    );
    let message = err.to_string();
    assert!(message.contains("did not reach a home relay"), "{message}");
    assert!(
        message.contains(relay_url.as_str()),
        "error must name the relay URL: {message}"
    );
    endpoint.close().await;
}

#[cfg(feature = "iroh")]
#[test]
fn relay_policy_custom_reports_home_relay_url() {
    use crate::control::iroh::{RelayPolicy, assemble_control_address};
    use iroh::{EndpointAddr, SecretKey, TransportAddr};

    let relay_url: iroh::RelayUrl = "https://relay.example.test:3340".parse().unwrap();
    let policy = RelayPolicy::Custom(vec![relay_url.clone()]);
    let id = SecretKey::from_bytes(&[8; 32]).public();
    let ip: std::net::SocketAddr = "192.0.2.10:4433".parse().unwrap();
    let input = EndpointAddr::from_parts(
        id,
        [
            TransportAddr::Ip(ip),
            TransportAddr::Relay(relay_url.clone()),
        ],
    );
    let address = assemble_control_address(input, &policy).unwrap();

    assert_eq!(address.id, id);
    assert_eq!(address.ip_addrs().collect::<Vec<_>>(), vec![&ip]);
    assert_eq!(address.relay_urls().collect::<Vec<_>>(), vec![&relay_url]);
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn relay_policy_error_redacts_custom_url_credentials_and_query() {
    use crate::control::iroh::{RelayPolicy, assemble_control_address};
    use iroh::{EndpointAddr, SecretKey, TransportAddr};

    let relay_url: iroh::RelayUrl = "https://user:password@example-host/relay?token=secret-token"
        .parse()
        .unwrap();
    let policy = RelayPolicy::Custom(vec![relay_url]);
    let id = SecretKey::from_bytes(&[9; 32]).public();
    let ip: std::net::SocketAddr = "192.0.2.10:4433".parse().unwrap();
    let address = EndpointAddr::from_parts(id, [TransportAddr::Ip(ip)]);

    let message = assemble_control_address(address, &policy)
        .unwrap_err()
        .to_string();
    assert!(
        message.contains("example-host"),
        "destination should remain identifiable: {message}"
    );
    assert!(
        !message.contains("user"),
        "username leaked in error: {message}"
    );
    assert!(
        !message.contains("password"),
        "password leaked in error: {message}"
    );
    assert!(
        !message.contains("secret-token"),
        "query token leaked in error: {message}"
    );
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn relay_policy_n0_address_error_lists_default_relay_destinations() {
    use crate::control::iroh::{RelayPolicy, assemble_control_address};
    use iroh::{EndpointAddr, SecretKey, TransportAddr, endpoint::RelayMode};

    let id = SecretKey::from_bytes(&[10; 32]).public();
    let ip: std::net::SocketAddr = "192.0.2.10:4433".parse().unwrap();
    let address = EndpointAddr::from_parts(id, [TransportAddr::Ip(ip)]);
    let message = assemble_control_address(address, &RelayPolicy::N0)
        .unwrap_err()
        .to_string();

    for relay_url in RelayMode::Default.relay_map().urls::<Vec<_>>() {
        assert!(message.contains(relay_url.host_str().unwrap()), "{message}");
    }
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn control_address_relay_mode_allows_no_direct_ip() {
    use crate::control::iroh::{RelayPolicy, assemble_control_address};
    use iroh::{EndpointAddr, RelayUrl, SecretKey, TransportAddr};

    let id = SecretKey::from_bytes(&[5; 32]).public();
    let url: RelayUrl = "https://relay.invalid".parse().unwrap();
    let relay_only = EndpointAddr::from_parts(id, [TransportAddr::Relay(url.clone())]);

    let custom = RelayPolicy::Custom(vec![url.clone()]);
    let addr = assemble_control_address(relay_only.clone(), &custom).unwrap();
    assert_eq!(addr.ip_addrs().count(), 0);
    assert_eq!(addr.relay_urls().collect::<Vec<_>>(), vec![&url]);
    assert!(assemble_control_address(relay_only.clone(), &RelayPolicy::N0).is_ok());

    let err = assemble_control_address(relay_only, &RelayPolicy::Disabled).unwrap_err();
    assert!(
        err.to_string().contains("concrete direct IP"),
        "Disabled keeps the direct-only error: {err}"
    );

    let ip: std::net::SocketAddr = "192.0.2.10:4433".parse().unwrap();
    let mixed = EndpointAddr::from_parts(id, [TransportAddr::Ip(ip), TransportAddr::Relay(url)]);
    let direct = assemble_control_address(mixed, &RelayPolicy::Disabled).unwrap();
    assert_eq!(direct.relay_urls().count(), 0, "Disabled strips relay URLs");
    assert_eq!(direct.ip_addrs().collect::<Vec<_>>(), vec![&ip]);

    let no_relay = EndpointAddr::from_parts(id, [TransportAddr::Ip(ip)]);
    let err = assemble_control_address(no_relay, &custom).unwrap_err();
    assert!(err.to_string().contains("no home relay URL"), "{err}");
}

#[cfg(feature = "iroh")]
#[tokio::test]
async fn relay_policy_custom_rejects_empty_url_list() {
    use crate::control::iroh::{RelayPolicy, bind_control};

    let err = bind_control([4; 32], &RelayPolicy::Custom(Vec::new()))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("at least one relay URL"), "{err}");
}

/// THE-4630: `serve` hands the Iroh listener a copy of the TCP listener's
/// state, Host policy included. That policy knows only the TCP names, so it
/// used to refuse every request of our own client with 421. The TCP and Lead
/// listeners must go on refusing the Iroh name.
#[cfg(feature = "iroh")]
#[tokio::test]
async fn iroh_listener_admits_its_own_host_and_tcp_does_not() {
    use crate::control::client::{ControlAddr, ControlClient};
    use crate::control::http::EventStreamMetrics;
    use crate::control::ws_policy::HostPolicy;

    let mut r = rig(false);
    r.state.event_streams =
        EventStreamMetrics::with_host_policy(HostPolicy::new(["box.example".to_string()]));
    let endpoint = crate::control::iroh::bind_direct([25; 32]).await.unwrap();
    let address = crate::control::iroh::direct_address(&endpoint).unwrap();
    let server = tokio::spawn(crate::control::iroh::serve(
        endpoint.clone(),
        r.state.clone(),
    ));
    let client = ControlClient::new(ControlAddr::Iroh {
        endpoint: address,
        relay: crate::control::iroh::RelayPolicy::Disabled,
        token: String::new(),
    });
    client
        .health()
        .await
        .expect("the client's own Host is served over Iroh");

    let mut lead = r.state.clone();
    lead.event_streams = EventStreamMetrics::with_host_policy(HostPolicy::default());
    for (listener, state) in [("TCP", r.state.clone()), ("Lead", lead)] {
        let request = Request::builder()
            .uri("/health")
            .header("host", "thegn-iroh")
            .body(Body::empty())
            .unwrap();
        let status = router(state).oneshot(request).await.unwrap().status();
        assert_eq!(status, StatusCode::MISDIRECTED_REQUEST, "{listener}");
    }
    server.abort();
    endpoint.close().await;
}
