//! The native transport against a real TLS listener, with a throwaway CA.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::{SinkExt as _, StreamExt as _};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::{RootCertStore, ServerConfig, crypto};

use crate::client::Endpoint;
use crate::error::ClientError;
use crate::platform::NativeTransport;
use crate::transport::{HttpRequest, Transport as _, WsIncoming, WsOutgoing};

/// A TLS listener on loopback whose certificate, issued by its own CA, names
/// only `san`.
struct Daemon {
    port: u16,
    ca: CertificateDer<'static>,
    /// Connections that completed the TLS handshake and sent a request byte.
    requests: Arc<AtomicUsize>,
}

impl Daemon {
    async fn spawn(san: &str) -> Self {
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "thegn test CA");
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let ca = ca_params.self_signed(&ca_key).unwrap().der().clone();
        let issuer = rcgen::Issuer::new(ca_params, ca_key);

        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec![san.to_owned()])
            .unwrap()
            .signed_by(&key, &issuer)
            .unwrap();
        #[expect(deprecated, reason = "ring-only policy, as in the client")]
        let provider = crypto::ring::default_provider();
        let config = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivateKeyDer::Pkcs8(key.serialize_der().into()),
            )
            .unwrap();

        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(AtomicUsize::new(0));
        let seen = requests.clone();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                // A client that rejects the certificate fails one of these.
                let Ok(tls) = acceptor.accept(tcp).await else {
                    continue;
                };
                serve(tls, &seen).await;
            }
        });
        Self { port, ca, requests }
    }

    /// A transport to `scheme://host:<port>` with the bundled roots.
    fn transport(&self, scheme: &str, host: &str) -> NativeTransport {
        let origin = format!("{scheme}://{host}:{}", self.port);
        NativeTransport::new(Endpoint::web(&origin, "tgc1_abc").unwrap())
    }

    /// [`Self::transport`], trusting this daemon's CA instead.
    fn trusted(&self, scheme: &str, host: &str) -> NativeTransport {
        let mut roots = RootCertStore::empty();
        roots.add(self.ca.clone()).unwrap();
        let mut transport = self.transport(scheme, host);
        transport.tls_config = Some(super::config(roots).unwrap());
        transport
    }
}

/// Replies that [`serve`] follows with a bare TCP close, without the TLS
/// `close_notify`: path, bytes, and whether the framing shows the reply is whole.
const ABRUPT: [(&str, &str, bool); 4] = [
    (
        "/abrupt/length",
        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}",
        true,
    ),
    (
        "/abrupt/chunked",
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n",
        true,
    ),
    (
        "/abrupt/truncated",
        "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{}",
        false,
    ),
    ("/abrupt/unframed", "HTTP/1.1 200 OK\r\n\r\n{}", false),
];

/// One connection: `/v1/events` upgrades to a WebSocket that echoes one
/// message; an [`ABRUPT`] path gets its reply and no TLS shutdown; anything else
/// is answered with the request's own head as the body.
async fn serve<S: AsyncRead + AsyncWrite + Unpin>(mut io: S, seen: &AtomicUsize) {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        match io.read_u8().await {
            Ok(b) => head.push(b),
            Err(_) => return,
        }
        if head.len() == 1 {
            seen.fetch_add(1, Ordering::SeqCst);
        }
    }
    let text = String::from_utf8(head.clone()).unwrap();
    if text.starts_with("GET /v1/events ") {
        let (_, key) = text
            .split_once("sec-websocket-key: ")
            .or_else(|| text.split_once("Sec-WebSocket-Key: "))
            .unwrap();
        let key = key.lines().next().unwrap();
        use tokio_tungstenite::tungstenite::{handshake::derive_accept_key, protocol::Role};
        let accept = derive_accept_key(key.as_bytes());
        io.write_all(
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        io.flush().await.unwrap();
        let mut ws =
            tokio_tungstenite::WebSocketStream::from_raw_socket(io, Role::Server, None).await;
        let message = ws.next().await.unwrap().unwrap();
        ws.send(message).await.unwrap();
        return;
    }
    let path = text.split(' ').nth(1).unwrap();
    if let Some((_, reply, _)) = ABRUPT.iter().find(|(p, ..)| *p == path) {
        io.write_all(reply.as_bytes()).await.unwrap();
        io.flush().await.unwrap();
        // Dropping the stream closes TCP; only `shutdown` sends `close_notify`.
        return;
    }
    let reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", head.len());
    io.write_all(reply.as_bytes()).await.unwrap();
    io.write_all(&head).await.unwrap();
    io.shutdown().await.unwrap();
}

fn sessions() -> HttpRequest {
    HttpRequest {
        method: "GET",
        path: "/v1/sessions".into(),
        body: None,
        timeout: None,
        idempotency_key: None,
    }
}

/// Both request paths must fail in the TLS handshake with `why`, before the
/// daemon is sent anything (the bearer token above all).
async fn assert_refused(daemon: &Daemon, transport: &NativeTransport, why: &str) {
    let http = transport.request(sessions()).await.err();
    let ws = transport.websocket("/v1/events".into()).await.err();
    for (path, err) in [("http", http), ("websocket", ws)] {
        assert!(
            matches!(&err, Some(ClientError::Connect(m)) if m.contains("TLS handshake") && m.contains(why)),
            "{path}: {err:?}"
        );
    }
    assert_eq!(daemon.requests.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn http_and_websocket_work_over_tls_with_a_trusted_ca() {
    let daemon = Daemon::spawn("localhost").await;
    for scheme in ["https", "wss"] {
        let transport = daemon.trusted(scheme, "localhost");
        let reply = transport.request(sessions()).await.unwrap();
        assert_eq!(reply.status, 200);
        let head = String::from_utf8(reply.body).unwrap();
        assert!(head.starts_with("GET /v1/sessions HTTP/1.1\r\n"), "{head}");
        assert!(
            head.contains("Authorization: Bearer tgc1_abc\r\n"),
            "{head}"
        );
        assert!(
            head.contains(&format!("Host: localhost:{}\r\n", daemon.port)),
            "{head}"
        );

        let mut ws = transport.websocket("/v1/events".into()).await.unwrap();
        ws.send(WsOutgoing::Text("ping".into())).await.unwrap();
        assert!(matches!(ws.recv().await, WsIncoming::Text(t) if t == "ping"));
    }
}

#[tokio::test]
async fn a_close_without_close_notify_keeps_only_a_complete_framed_reply() {
    let daemon = Daemon::spawn("localhost").await;
    let transport = daemon.trusted("https", "localhost");
    for (path, _, whole) in ABRUPT {
        let request = HttpRequest {
            path: path.into(),
            ..sessions()
        };
        match transport.request(request).await {
            Ok(reply) => {
                assert!(whole, "{path}: a possibly truncated reply was accepted");
                assert_eq!((reply.status, reply.body), (200, b"{}".to_vec()), "{path}");
            }
            Err(e) => {
                assert!(!whole, "{path}: {e}");
                assert!(matches!(e, ClientError::Transport(_)), "{path}: {e}");
            }
        }
    }
}

#[tokio::test]
async fn an_ip_address_origin_is_verified_against_the_certificate_ip() {
    let daemon = Daemon::spawn("127.0.0.1").await;
    let reply = daemon
        .trusted("https", "127.0.0.1")
        .request(sessions())
        .await;
    assert_eq!(reply.unwrap().status, 200);
    let other = Daemon::spawn("127.0.0.2").await;
    assert_refused(
        &other,
        &other.trusted("https", "127.0.0.1"),
        "not valid for name",
    )
    .await;
}

#[tokio::test]
async fn an_untrusted_certificate_is_refused_by_the_default_roots() {
    let daemon = Daemon::spawn("localhost").await;
    let transport = daemon.transport("https", "localhost");
    assert_refused(&daemon, &transport, "UnknownIssuer").await;
    // The plaintext opt-in is not a "skip verification" switch.
    let opted_in = transport.allow_plaintext_non_loopback();
    assert_refused(&daemon, &opted_in, "UnknownIssuer").await;
}

#[tokio::test]
async fn a_certificate_for_another_host_is_refused() {
    let daemon = Daemon::spawn("other.example").await;
    let transport = daemon.trusted("https", "localhost");
    assert_refused(&daemon, &transport, "not valid for name").await;
}
