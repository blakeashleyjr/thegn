//! Serve a test daemon's control router over the transport under test: the
//! local unix socket, or (`--features iroh`) a direct Iroh endpoint, the way
//! `thegn serve` exposes it to a paired GUI. With `--features iroh-test-relay`
//! the same router is also served through an in-process Iroh relay, dialed
//! relay-only. The Iroh listener never grants implicit admin, so that daemon
//! mints an admin token and the client sends it on every request, exactly as a
//! paired device does.
//!
//! [`Via`] also has `InProcess`, `Tcp` and `Web` variants (in-memory duplex,
//! loopback TCP with a bearer token, and a web origin); they are used by the
//! conformance script through `every_transport()` and are not covered by
//! [`over_each_transport!`].
//!
//! [`over_each_transport!`] turns each `async fn name(via: Via)` into one
//! test per transport: `over_unix::name`, `over_iroh::name` and
//! `over_iroh_relay::name`.

use std::sync::Arc;

use thegn_client::{Endpoint, Transport};
use thegn_svc::control::http::{ControlState, router};
use thegn_svc::ipc::{BindOutcome, IpcConnectInfo, IpcEndpoint, IpcListener};

/// The transport a test runs over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Unix,
    /// The router served over in-memory duplex streams, with no socket at all.
    InProcess,
    /// Loopback TCP with a bearer token (`Endpoint::Tcp`).
    Tcp,
    /// Loopback TCP named by a web origin (`Endpoint::Web`), as a browser
    /// client addresses a `thegn serve` listener.
    Web,
    #[cfg(feature = "iroh")]
    Iroh,
    /// Iroh through an in-process relay, dialed relay-only.
    #[cfg(feature = "iroh-test-relay")]
    IrohRelay,
}

/// A running control server and how to reach it.
pub struct Served {
    connect: Box<dyn Fn() -> Arc<dyn Transport> + Send + Sync>,
    /// Connections the in-process relay accepted (relay variant only).
    #[allow(dead_code)]
    relay_accepts: Option<Box<dyn Fn() -> u64>>,
    server: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl Drop for Served {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Served {
    /// A fresh client transport to this server.
    pub fn transport(&self) -> Arc<dyn Transport> {
        (self.connect)()
    }

    /// How many connections the in-process relay accepted, when this server is
    /// reached through one.
    #[allow(dead_code)]
    pub fn relay_accepts(&self) -> Option<u64> {
        self.relay_accepts.as_ref().map(|accepts| accepts())
    }
}

/// Serve `state`'s router over `via`.
pub async fn serve(via: Via, state: ControlState) -> Served {
    let dir = tempfile::tempdir().unwrap();
    match via {
        Via::Unix => {
            let socket = dir.path().join("control.sock");
            let BindOutcome::Bound(listener) =
                IpcListener::bind_exclusive(&IpcEndpoint::for_socket_path(&socket))
                    .await
                    .unwrap()
            else {
                panic!("a fresh temp socket cannot already be served");
            };
            let app = router(state).into_make_service_with_connect_info::<IpcConnectInfo>();
            let server = tokio::spawn(async move {
                if let Err(e) = axum::serve(listener, app).await {
                    panic!("control server: {e}");
                }
            });
            Served {
                connect: Box::new(move || {
                    thegn_client::default_transport(Endpoint::Unix(socket.clone())).unwrap()
                }),
                relay_accepts: None,
                server,
                _dir: dir,
            }
        }
        Via::InProcess => serve_in_process(state, dir),
        Via::Tcp | Via::Web => serve_tcp(via, state, dir).await,
        #[cfg(feature = "iroh")]
        Via::Iroh => serve_iroh_direct(state, dir).await,
        #[cfg(feature = "iroh-test-relay")]
        Via::IrohRelay => serve_iroh_relay(state, dir).await,
    }
}

/// Mint an admin bearer token that is not bound to a device key, as a client
/// of a token-only (`thegn serve`) listener holds. These listeners grant no
/// implicit admin, so every request must carry it.
fn bearer_token(state: &ControlState) -> String {
    use thegn_core::control::{ScopeSet, TokenKind};
    use thegn_svc::control::auth;

    let minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("admin"),
        "conformance",
        None,
        None,
        1_000,
    );
    state
        .store
        .lock()
        .unwrap()
        .put_pairing(&minted.row)
        .unwrap();
    minted.token
}

/// Hands each connection the client opens to `axum::serve` as a duplex stream.
struct DuplexListener(tokio::sync::mpsc::Receiver<tokio::io::DuplexStream>);

impl axum::serve::Listener for DuplexListener {
    type Io = tokio::io::DuplexStream;
    type Addr = ();

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.0.recv().await {
            Some(io) => (io, ()),
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(())
    }
}

/// The router served over in-memory streams: no socket, no port. The client
/// is the native transport with its dial replaced by a duplex pair.
fn serve_in_process(state: ControlState, dir: tempfile::TempDir) -> Served {
    let token = bearer_token(&state);
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let app = router(state).into_make_service();
    let server = tokio::spawn(async move {
        if let Err(e) = axum::serve(DuplexListener(rx), app).await {
            panic!("control server: {e}");
        }
    });
    Served {
        connect: Box::new(move || {
            let tx = tx.clone();
            let transport = thegn_client::platform::NativeTransport::new(Endpoint::Tcp {
                addr: "localhost:8484".into(),
                token: token.clone(),
            })
            .with_in_process_dialer(move || {
                let tx = tx.clone();
                Box::pin(async move {
                    let (client, server) = tokio::io::duplex(64 * 1024);
                    tx.send(server).await.map_err(|_| {
                        thegn_client::ClientError::Connect("in-process daemon is gone".into())
                    })?;
                    Ok(client)
                })
            });
            let transport: Arc<dyn Transport> = Arc::new(transport);
            transport
        }),
        relay_accepts: None,
        server,
        _dir: dir,
    }
}

/// The router on a loopback TCP listener, reached with a bearer token either
/// as a plain `host:port` (`Via::Tcp`) or as a web origin (`Via::Web`).
async fn serve_tcp(via: Via, state: ControlState, dir: tempfile::TempDir) -> Served {
    let token = bearer_token(&state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state).into_make_service();
    let server = tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            panic!("control server: {e}");
        }
    });
    Served {
        connect: Box::new(move || {
            let endpoint = if via == Via::Web {
                Endpoint::Web {
                    origin: format!("http://{addr}"),
                    token: token.clone(),
                }
            } else {
                Endpoint::Tcp {
                    addr: addr.to_string(),
                    token: token.clone(),
                }
            };
            thegn_client::default_transport(endpoint).unwrap()
        }),
        relay_accepts: None,
        server,
        _dir: dir,
    }
}

/// Mint an admin token bound to the fixed client key, as a paired device holds.
#[cfg(feature = "iroh")]
fn paired_token(state: &ControlState) -> (String, ::iroh::SecretKey) {
    use thegn_core::control::{ScopeSet, TokenKind};
    use thegn_svc::control::auth;

    let minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("admin"),
        "iroh-test",
        None,
        None,
        1_000,
    );
    let client_key = ::iroh::SecretKey::from_bytes(&[23; 32]);
    let mut row = minted.row;
    row.bound_peer = Some(client_key.public().to_string());
    state.store.lock().unwrap().put_pairing(&row).unwrap();
    (minted.token, client_key)
}

#[cfg(feature = "iroh")]
async fn serve_iroh_direct(state: ControlState, dir: tempfile::TempDir) -> Served {
    use thegn_svc::control::iroh as svc_iroh;

    let (token, client_key) = paired_token(&state);
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).unwrap();
    let endpoint = svc_iroh::bind_direct(secret).await.unwrap();
    let addr = svc_iroh::direct_address(&endpoint).unwrap();
    let server = tokio::spawn(async move {
        if let Err(e) = svc_iroh::serve(endpoint, state).await {
            panic!("Iroh control server: {e}");
        }
    });
    Served {
        connect: Box::new(move || {
            thegn_client::platform::iroh_transport(
                addr.clone(),
                token.clone(),
                thegn_client::platform::IrohRelay::Disabled,
                client_key.clone(),
            )
            .unwrap()
        }),
        relay_accepts: None,
        server,
        _dir: dir,
    }
}

/// The host homes on an in-process relay and the client dials a relay-only
/// address (no IP), so the connection can only be made through that relay. Both
/// ends trust the relay's self-signed certificate through test-only hooks;
/// production TLS verification is not touched.
#[cfg(feature = "iroh-test-relay")]
async fn serve_iroh_relay(state: ControlState, dir: tempfile::TempDir) -> Served {
    use ::iroh::endpoint::{RelayMode, presets::Minimal};
    use thegn_svc::control::iroh as svc_iroh;

    let (token, client_key) = paired_token(&state);
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).unwrap();
    let (_map, relay_url, relay_server) = ::iroh::test_utils::run_relay_server().await.unwrap();
    let policy = svc_iroh::RelayPolicy::Custom(vec![relay_url.clone()]);
    let endpoint = ::iroh::Endpoint::builder(Minimal)
        .alpns(vec![svc_iroh::CONTROL_ALPN.to_vec()])
        .secret_key(::iroh::SecretKey::from_bytes(&secret))
        .relay_mode(RelayMode::Custom(
            [relay_url].into_iter().collect::<::iroh::RelayMap>(),
        ))
        .ca_tls_config(::iroh::tls::CaTlsConfig::insecure_skip_verify())
        .clear_address_lookup()
        .bind()
        .await
        .unwrap();
    let address = svc_iroh::control_address(&endpoint, &policy).await.unwrap();
    let addr = ::iroh::EndpointAddr::from_parts(
        address.id,
        address
            .relay_urls()
            .cloned()
            .map(::iroh::TransportAddr::Relay),
    );
    assert_eq!(
        addr.ip_addrs().count(),
        0,
        "the client must dial relay-only"
    );
    assert_eq!(addr.relay_urls().count(), 1);
    let server = tokio::spawn(async move {
        if let Err(e) = svc_iroh::serve(endpoint, state).await {
            panic!("Iroh control server: {e}");
        }
    });
    Served {
        connect: Box::new(move || {
            let transport: Arc<dyn Transport> = Arc::new(
                thegn_client::platform::IrohTransport::new(
                    addr.clone(),
                    token.clone(),
                    thegn_client::platform::IrohRelay::FromAddress,
                    client_key.clone(),
                )
                .unwrap()
                .trust_test_relay(),
            );
            transport
        }),
        relay_accepts: Some(Box::new(move || {
            relay_server.metrics().server.accepts.get()
        })),
        server,
        _dir: dir,
    }
}

/// Every transport this build can serve: the five the conformance suite
/// compares (in-process, unix, tcp, web origin, Iroh — the last needs
/// `--features iroh`) plus the relay-only Iroh path with `iroh-test-relay`.
#[allow(dead_code, unused_mut)]
pub fn every_transport() -> Vec<Via> {
    let mut all = vec![Via::InProcess, Via::Unix, Via::Tcp, Via::Web];
    #[cfg(feature = "iroh")]
    all.push(Via::Iroh);
    #[cfg(feature = "iroh-test-relay")]
    all.push(Via::IrohRelay);
    all
}

/// One test per transport for each named `async fn name(via: Via)`, all with
/// the given test attribute.
macro_rules! over_each_transport {
    (#[$attr:meta] $($name:ident),+ $(,)?) => {
        mod over_unix {
            $( #[$attr] async fn $name() { super::$name(super::Via::Unix).await } )+
        }
        #[cfg(feature = "iroh")]
        mod over_iroh {
            $( #[$attr] async fn $name() { super::$name(super::Via::Iroh).await } )+
        }
        #[cfg(feature = "iroh-test-relay")]
        mod over_iroh_relay {
            $( #[$attr] async fn $name() { super::$name(super::Via::IrohRelay).await } )+
        }
    };
}
