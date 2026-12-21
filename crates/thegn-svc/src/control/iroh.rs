//! Iroh transport for the existing scoped control HTTP API.
//!
//! Direct-only by default; the control client dials relays only under an
//! explicit non-`Disabled` policy.
//! Address lookup (DNS / pkarr publishing) is never enabled: clients learn the
//! relay URL from the invitation only.
//!
//! This is deliberately independent from `iroh_reach` (the sandbox ExecReq
//! protocol). The accepted peer identity is transport-authenticated metadata,
//! but it is never implicit admin: HTTP handlers still require the stored
//! bearer token on every protected operation.

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::http::{ControlState, router};
use crate::ipc::{IpcConnectInfo, PeerIdentity};

pub const CONTROL_ALPN: &[u8] = b"thegn/control/v1";
const MAX_DIRECT_CONNECTIONS: usize = 32;
/// Live control connections one remote endpoint id may hold. The endpoint id
/// is public (it is in pairing QR codes), so without this a single peer could
/// pin every global connection slot and lock the real phone out.
const MAX_CONNECTIONS_PER_PEER: usize = 4;
/// Incoming bidirectional streams a peer may open on one connection. The
/// listener serves exactly one HTTP stream per connection, so any extra stream
/// credit would only let an unauthenticated peer park buffered data.
const MAX_CONTROL_BIDI_STREAMS: u32 = 1;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound on reading a request head. hyper arms it whenever it waits for the
/// next request, so it is also the HTTP/1.1 keep-alive idle timeout. It never
/// applies to upgraded (WebSocket) streams or to a response being written.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound on waiting for a home relay in the relay-capable modes.
const RELAY_ONLINE_TIMEOUT: Duration = Duration::from_secs(5);
const NO_DIRECT_IP: &str =
    "Iroh did not expose a concrete direct IP address; check the host network interfaces and retry";

/// Whether the control endpoint may use a relay server.
///
/// Every policy keeps address lookup cleared; a relay policy only adds a home
/// relay that the endpoint dials out to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RelayPolicy {
    /// No relays: the peer must reach a concrete direct IP address.
    #[default]
    Disabled,
    /// Use only these relay servers (must be non-empty).
    Custom(Vec<iroh::RelayUrl>),
    /// Use the n0 default production relays.
    N0,
}

impl RelayPolicy {
    pub(crate) fn describe_relays(&self) -> String {
        match self {
            RelayPolicy::Disabled => "relays disabled".into(),
            RelayPolicy::Custom(urls) => describe_relay_urls(urls.iter()),
            RelayPolicy::N0 => {
                use iroh::endpoint::RelayMode;

                describe_relay_urls(RelayMode::Default.relay_map().urls::<Vec<_>>().iter())
            }
        }
    }
}

pub(crate) fn describe_relay_urls<'a>(
    urls: impl IntoIterator<Item = &'a iroh::RelayUrl>,
) -> String {
    urls.into_iter()
        .map(|relay| {
            let port = relay
                .port()
                .map(|port| format!(":{port}"))
                .unwrap_or_default();
            format!(
                "{}://{}{}{}",
                relay.scheme(),
                relay.host_str().unwrap_or("unknown"),
                port,
                relay.path()
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Build an endpoint which cannot use relays or address lookup. Equivalent to
/// [`bind_control`] with [`RelayPolicy::Disabled`].
pub async fn bind_direct(secret: [u8; 32]) -> Result<iroh::Endpoint> {
    bind_control(secret, &RelayPolicy::Disabled).await
}

/// Build the control endpoint under `policy`. Address lookup is always cleared.
pub async fn bind_control(secret: [u8; 32], policy: &RelayPolicy) -> Result<iroh::Endpoint> {
    use iroh::endpoint::presets::Minimal;

    // Keep the `Minimal` preset: the n0 preset would also turn on n0 DNS
    // address lookup, which the control listener must never publish to.
    let mode = relay_mode(policy)?;
    relay_tls(
        iroh::Endpoint::builder(Minimal)
            .alpns(vec![CONTROL_ALPN.to_vec()])
            .secret_key(iroh::SecretKey::from_bytes(&secret))
            .transport_config(control_transport_config())
            .relay_mode(mode),
        policy,
    )
    .clear_address_lookup()
    .bind()
    .await
    .context("bind Iroh control endpoint")
}

/// iroh's default transport settings with the stream allowance cut to the one
/// bidirectional stream the listener accepts, and no unidirectional streams.
fn control_transport_config() -> iroh::endpoint::QuicTransportConfig {
    use iroh::endpoint::{QuicTransportConfig, VarInt};

    QuicTransportConfig::builder()
        .max_concurrent_bidi_streams(VarInt::from_u32(MAX_CONTROL_BIDI_STREAMS))
        .max_concurrent_uni_streams(VarInt::from_u32(0))
        .build()
}

pub(crate) fn relay_mode(policy: &RelayPolicy) -> Result<iroh::endpoint::RelayMode> {
    use iroh::endpoint::RelayMode;

    Ok(match policy {
        RelayPolicy::Disabled => RelayMode::Disabled,
        RelayPolicy::Custom(urls) => {
            anyhow::ensure!(
                !urls.is_empty(),
                "custom relay policy needs at least one relay URL"
            );
            RelayMode::Custom(urls.iter().cloned().collect::<iroh::RelayMap>())
        }
        RelayPolicy::N0 => RelayMode::Default,
    })
}

/// Allow the self-signed in-process relay certificate in relay connectivity
/// tests. The insecure verifier exists only when iroh's `test-utils` feature is enabled.
pub(crate) fn relay_tls(
    builder: iroh::endpoint::Builder,
    _policy: &RelayPolicy,
) -> iroh::endpoint::Builder {
    #[cfg(test)]
    if *_policy != RelayPolicy::Disabled {
        return builder.ca_tls_config(iroh::tls::CaTlsConfig::insecure_skip_verify());
    }
    builder
}

/// Return only concrete IP socket addresses, with no relay or lookup path.
pub fn direct_address(endpoint: &iroh::Endpoint) -> Result<iroh::EndpointAddr> {
    assemble_control_address(endpoint.addr(), &RelayPolicy::Disabled)
}

/// The address a client needs under `policy`: endpoint id, concrete direct IPs
/// and, in relay modes, the home relay URL. With [`RelayPolicy::Disabled`]
/// this is [`direct_address`]. In relay modes it waits (bounded) for the
/// endpoint to reach a home relay; the direct IP list may then be empty.
pub async fn control_address(
    endpoint: &iroh::Endpoint,
    policy: &RelayPolicy,
) -> Result<iroh::EndpointAddr> {
    use iroh::Watcher;

    if *policy == RelayPolicy::Disabled {
        // Never call `online()` here: with relays disabled it would never return.
        return direct_address(endpoint);
    }
    let wait = async {
        endpoint.online().await;
        // The home relay status can flip to connected a moment before the
        // relay URL is reflected in `addr()`; follow the watcher until it is.
        let mut watcher = endpoint.watch_addr();
        loop {
            let addr = watcher.get();
            if addr.relay_urls().next().is_some() {
                return addr;
            }
            if watcher.updated().await.is_err() {
                return endpoint.addr();
            }
        }
    };
    let Ok(addr) = tokio::time::timeout(RELAY_ONLINE_TIMEOUT, wait).await else {
        anyhow::bail!(
            "Iroh control endpoint did not reach a home relay within {}s ({}); check the relay URL and network",
            RELAY_ONLINE_TIMEOUT.as_secs(),
            policy.describe_relays()
        );
    };
    assemble_control_address(addr, policy)
}

/// Keep concrete IP addresses (and, in relay modes, relay URLs) from `addr`.
pub(super) fn assemble_control_address(
    addr: iroh::EndpointAddr,
    policy: &RelayPolicy,
) -> Result<iroh::EndpointAddr> {
    use iroh::TransportAddr;

    let relays_allowed = *policy != RelayPolicy::Disabled;
    let kept: Vec<_> = addr
        .addrs
        .into_iter()
        .filter(|addr| match addr {
            TransportAddr::Ip(socket) => !socket.ip().is_unspecified() && socket.port() != 0,
            TransportAddr::Relay(_) => relays_allowed,
            _ => false,
        })
        .collect();
    if relays_allowed {
        anyhow::ensure!(
            kept.iter().any(|a| matches!(a, TransportAddr::Relay(_))),
            "Iroh control endpoint has no home relay URL ({})",
            policy.describe_relays()
        );
    } else {
        anyhow::ensure!(!kept.is_empty(), NO_DIRECT_IP);
    }
    Ok(iroh::EndpointAddr::from_parts(addr.id, kept))
}

/// Start a control listener on an already-bound Iroh endpoint. State is
/// defensively forced to token-only even if the caller passed a local state.
pub async fn serve(endpoint: iroh::Endpoint, state: ControlState) -> Result<()> {
    serve_with_header_timeout(endpoint, state, HEADER_READ_TIMEOUT).await
}

/// [`serve`] with an explicit header-read / keep-alive idle bound, so tests
/// can observe the timeout without waiting the production interval.
async fn serve_with_header_timeout(
    endpoint: iroh::Endpoint,
    mut state: ControlState,
    header_read_timeout: Duration,
) -> Result<()> {
    use axum::serve::Listener;

    state.local_admin = false;
    state.daemon_euid = None;
    let app = router(state);
    let mut listener = IrohControlListener::new(endpoint);
    // Dropping the serve future aborts its tracked HTTP connection tasks.
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            (io, info) = listener.accept() => {
                connections.spawn(serve_connection(io, info, app.clone(), header_read_timeout));
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

/// Serve HTTP/1.1 (with upgrades, for WebSockets) on one Iroh control stream.
/// `axum::serve` gives hyper no timer, so it cannot bound header reads or
/// keep-alive idling; this path does.
async fn serve_connection(
    io: QuicControlIo,
    info: IpcConnectInfo,
    app: axum::Router,
    header_read_timeout: Duration,
) {
    use tower::ServiceExt;

    let service =
        hyper::service::service_fn(move |mut request: hyper::Request<hyper::body::Incoming>| {
            request
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(info.clone()));
            app.clone().oneshot(request)
        });
    let mut builder = hyper::server::conn::http1::Builder::new();
    builder
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(header_read_timeout);
    if let Err(error) = builder
        .serve_connection(hyper_util::rt::TokioIo::new(io), service)
        .with_upgrades()
        .await
    {
        tracing::debug!(target: "thegn::control", %error, "Iroh control connection ended");
    }
}

/// Live connection count per remote endpoint id.
#[derive(Clone)]
struct PeerSlots {
    counts: Arc<Mutex<HashMap<iroh::EndpointId, usize>>>,
    limit: usize,
}

impl PeerSlots {
    fn new(limit: usize) -> Self {
        Self {
            counts: Arc::default(),
            limit,
        }
    }

    /// Claim a slot for `peer`, or `None` when it already holds `limit`.
    fn try_acquire(&self, peer: iroh::EndpointId) -> Option<PeerSlot> {
        let mut counts = self
            .counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = counts.entry(peer).or_default();
        if *count >= self.limit {
            return None;
        }
        *count += 1;
        Some(PeerSlot {
            slots: self.clone(),
            peer,
        })
    }

    #[cfg(test)]
    fn held(&self, peer: &iroh::EndpointId) -> usize {
        self.counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(peer)
            .copied()
            .unwrap_or(0)
    }
}

/// One connection's claim on its peer's slots; released on drop.
struct PeerSlot {
    slots: PeerSlots,
    peer: iroh::EndpointId,
}

impl Drop for PeerSlot {
    fn drop(&mut self) {
        let mut counts = self
            .slots
            .counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(count) = counts.get_mut(&self.peer) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.peer);
            }
        }
    }
}

struct IrohControlListener {
    rx: mpsc::Receiver<(QuicControlIo, IpcConnectInfo)>,
    accept_task: tokio::task::JoinHandle<()>,
}

impl IrohControlListener {
    fn new(endpoint: iroh::Endpoint) -> Self {
        let (tx, rx) = mpsc::channel(32);
        let accept_task = tokio::spawn(async move {
            let permits = Arc::new(Semaphore::new(MAX_DIRECT_CONNECTIONS));
            let peers = PeerSlots::new(MAX_CONNECTIONS_PER_PEER);
            let mut pending = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    incoming = endpoint.accept() => {
                        let Some(incoming) = incoming else { break };
                        let permit = match permits.clone().try_acquire_owned() {
                            Ok(permit) => permit,
                            Err(_) => {
                                tracing::debug!(target: "thegn::control", "Iroh control connection limit reached");
                                continue;
                            }
                        };
                        let tx = tx.clone();
                        let peers = peers.clone();
                        pending.spawn(async move {
                            let connection = match tokio::time::timeout(HANDSHAKE_TIMEOUT, incoming).await {
                                Ok(Ok(connection)) => connection,
                                Ok(Err(error)) => {
                                    tracing::debug!(target: "thegn::control", %error, "Iroh control handshake failed");
                                    return;
                                }
                                Err(_) => {
                                    tracing::debug!(target: "thegn::control", "Iroh control handshake timed out");
                                    return;
                                }
                            };
                            let remote = connection.remote_id();
                            let Some(peer_slot) = peers.try_acquire(remote) else {
                                tracing::debug!(target: "thegn::control", peer = %remote, "Iroh control per-peer connection limit reached");
                                connection.close(1u32.into(), b"too many connections from this peer");
                                return;
                            };
                            let peer = remote.to_string();
                            let streams = tokio::time::timeout(HANDSHAKE_TIMEOUT, connection.accept_bi()).await;
                            let (send, recv) = match streams {
                                Ok(Ok(streams)) => streams,
                                Ok(Err(error)) => {
                                    tracing::debug!(target: "thegn::control", %error, "Iroh control stream rejected");
                                    return;
                                }
                                Err(_) => {
                                    tracing::debug!(target: "thegn::control", "Iroh first control stream timed out");
                                    return;
                                }
                            };
                            let io = QuicControlIo { send, recv, _connection: connection, _permit: permit, _peer_slot: peer_slot };
                            let info = IpcConnectInfo {
                                endpoint: format!("iroh:{peer}"),
                                peer: PeerIdentity::IrohEndpointId(peer),
                            };
                            if tx.send((io, info)).await.is_err() {
                                tracing::debug!(
                                    target: "thegn::control",
                                    "Iroh control listener receiver shut down; dropping direct connection"
                                );
                            }
                        });
                    }
                    Some(_) = pending.join_next(), if !pending.is_empty() => {}
                }
            }
        });
        Self { rx, accept_task }
    }
}

impl Drop for IrohControlListener {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

/// Direct QUIC bidirectional stream exposed as one Tokio byte stream. Keeping
/// the connection, the global permit and the per-peer slot in this object ties
/// their lifetime and cancellation to the HTTP/WebSocket connection lifetime.
struct QuicControlIo {
    send: iroh::endpoint::SendStream,
    recv: iroh::endpoint::RecvStream,
    _connection: iroh::endpoint::Connection,
    _permit: OwnedSemaphorePermit,
    _peer_slot: PeerSlot,
}

impl Drop for QuicControlIo {
    fn drop(&mut self) {
        self._connection
            .close(0u32.into(), b"control stream closed");
    }
}

impl AsyncRead for QuicControlIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.recv).poll_read(cx, buf)
    }
}

impl AsyncWrite for QuicControlIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.send), cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.send), cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.send), cx)
    }
}

impl axum::serve::Listener for IrohControlListener {
    type Io = QuicControlIo;
    type Addr = IpcConnectInfo;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.rx.recv().await {
            Some(stream) => stream,
            // The accept task ended (endpoint closed) and dropped every
            // sender, so `recv` would return `None` immediately forever. Park
            // instead of polling: Axum's `serve` has no "listener finished"
            // signal, and a timer loop here woke the task 20x/s for the rest
            // of the serve task's life.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(IpcConnectInfo {
            endpoint: "iroh:listener".into(),
            peer: PeerIdentity::Unavailable("listener address has no peer".into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::serve::Listener;
    use std::future::Future;

    /// After the accept task is gone (endpoint closed), `accept` must park
    /// rather than spin a timer: count how often the future is polled across
    /// a second of (auto-advanced) time.
    #[tokio::test(start_paused = true)]
    async fn accept_parks_once_the_endpoint_is_closed() {
        let (tx, rx) = mpsc::channel(1);
        drop(tx);
        let mut listener = IrohControlListener {
            rx,
            accept_task: tokio::spawn(async {}),
        };
        let mut accept = std::pin::pin!(listener.accept());
        let mut polls = 0u32;
        let parked = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            std::future::poll_fn(|cx| {
                polls += 1;
                accept.as_mut().poll(cx)
            }),
        )
        .await;
        assert!(parked.is_err(), "accept must never yield a stream");
        // One poll to park, one more when the timeout fires (tokio's
        // `Timeout` polls its inner future before checking the deadline). The
        // old 50 ms sleep loop was woken ~20 more times.
        assert!(
            polls <= 2,
            "accept woke {polls} times after the endpoint closed"
        );
    }

    #[test]
    fn peer_slots_cap_each_peer_and_release_on_drop() {
        let slots = PeerSlots::new(2);
        let a = iroh::SecretKey::from_bytes(&[1; 32]).public();
        let b = iroh::SecretKey::from_bytes(&[2; 32]).public();
        let first = slots.try_acquire(a).expect("first slot");
        let _second = slots.try_acquire(a).expect("second slot");
        assert!(
            slots.try_acquire(a).is_none(),
            "a third slot must be refused"
        );
        let _other = slots
            .try_acquire(b)
            .expect("another peer keeps its own allowance");
        drop(first);
        assert_eq!(slots.held(&a), 1);
        let _again = slots.try_acquire(a).expect("a released slot is reusable");
        drop(_again);
        drop(_second);
        assert_eq!(slots.held(&a), 0);
        assert!(
            slots.counts.lock().unwrap().get(&a).is_none(),
            "idle peers must not accumulate map entries"
        );
    }

    const PARTIAL_HEAD: &[u8] = b"GET /health HTTP/1.1\r\n";
    const FULL_REQUEST: &[u8] = b"GET /health HTTP/1.1\r\nHost: thegn-daemon\r\n\r\n";
    const WAIT: Duration = Duration::from_secs(5);

    async fn raw_peer(secret: u8) -> iroh::Endpoint {
        use iroh::endpoint::RelayMode;
        use iroh::endpoint::presets::Minimal;

        iroh::Endpoint::builder(Minimal)
            .secret_key(iroh::SecretKey::from_bytes(&[secret; 32]))
            .relay_mode(RelayMode::Disabled)
            .clear_address_lookup()
            .bind()
            .await
            .unwrap()
    }

    /// Start a listener on a fresh direct endpoint and return its address.
    async fn start_listener(
        header_read_timeout: Duration,
    ) -> (iroh::EndpointAddr, tokio::task::JoinHandle<Result<()>>) {
        let rig = super::super::tests::rig(false);
        let endpoint = bind_direct([9; 32]).await.unwrap();
        let address = direct_address(&endpoint).unwrap();
        let server = tokio::spawn(serve_with_header_timeout(
            endpoint,
            rig.state,
            header_read_timeout,
        ));
        (address, server)
    }

    /// Open a connection with one stream that has sent `head` (QUIC only
    /// shows a stream to the server once it carries data).
    async fn open_with(
        peer: &iroh::Endpoint,
        address: &iroh::EndpointAddr,
        head: &[u8],
    ) -> (
        iroh::endpoint::Connection,
        iroh::endpoint::SendStream,
        iroh::endpoint::RecvStream,
    ) {
        let connection = peer.connect(address.clone(), CONTROL_ALPN).await.unwrap();
        let (mut send, recv) = connection.open_bi().await.unwrap();
        send.write_all(head).await.unwrap();
        (connection, send, recv)
    }

    /// Send a full request and read until the response head arrives. The
    /// request keeps the connection alive: the listener closes the QUIC
    /// connection as soon as hyper drops the stream, which can race the tail
    /// of a `Connection: close` reply.
    async fn health_over(peer: &iroh::Endpoint, address: &iroh::EndpointAddr) -> String {
        let Ok(connection) = peer.connect(address.clone(), CONTROL_ALPN).await else {
            return String::new();
        };
        let Ok((mut send, mut recv)) = connection.open_bi().await else {
            return String::new();
        };
        if send.write_all(FULL_REQUEST).await.is_err() {
            return String::new();
        }
        read_response_head(&mut recv).await
    }

    async fn read_response_head(recv: &mut iroh::endpoint::RecvStream) -> String {
        let mut reply = Vec::new();
        let read_head = async {
            while !reply.windows(4).any(|w| w == b"\r\n\r\n") {
                let mut chunk = [0u8; 1024];
                match recv.read(&mut chunk).await {
                    Ok(Some(n)) => reply.extend_from_slice(&chunk[..n]),
                    Ok(None) | Err(_) => break,
                }
            }
        };
        tokio::time::timeout(WAIT, read_head)
            .await
            .expect("health reply within the wait");
        String::from_utf8_lossy(&reply).into_owned()
    }

    /// THE-3900: one endpoint id may hold at most `MAX_CONNECTIONS_PER_PEER`
    /// control connections; further ones are closed after the handshake, while
    /// other peers are still served.
    #[tokio::test]
    async fn one_peer_cannot_hold_more_than_its_connection_share() {
        let (address, server) = start_listener(Duration::from_secs(60)).await;
        let hog = raw_peer(3).await;
        let mut held = Vec::new();
        for _ in 0..MAX_CONNECTIONS_PER_PEER {
            let (connection, send, mut recv) = open_with(&hog, &address, FULL_REQUEST).await;
            let reply = read_response_head(&mut recv).await;
            assert!(reply.starts_with("HTTP/1.1 200"), "held peer reply: {reply}");
            held.push((connection, send, recv));
        }

        let extra = hog.connect(address.clone(), CONTROL_ALPN).await.unwrap();
        let closed = tokio::time::timeout(WAIT, extra.closed())
            .await
            .expect("the over-limit connection must be closed by the listener");
        match closed {
            iroh::endpoint::ConnectionError::ApplicationClosed(close) => {
                assert_eq!(
                    close.reason.as_ref(),
                    b"too many connections from this peer"
                );
            }
            other => panic!("unexpected close: {other:?}"),
        }

        let phone = raw_peer(4).await;
        let reply = health_over(&phone, &address).await;
        assert!(
            reply.starts_with("HTTP/1.1 200"),
            "other peer reply: {reply}"
        );

        // Releasing one held connection frees a slot for the same peer.
        let (connection, _, _) = held.pop().unwrap();
        connection.close(0u32.into(), b"done");
        drop(connection);
        let mut reply = String::new();
        for _ in 0..50 {
            reply = health_over(&hog, &address).await;
            if reply.starts_with("HTTP/1.1 200") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            reply.starts_with("HTTP/1.1 200"),
            "freed slot reply: {reply}"
        );

        drop(held);
        server.abort();
        hog.close().await;
        phone.close().await;
    }

    /// THE-3900: a completed HTTP/1.1 request that leaves its connection
    /// keep-alive idle is disconnected after the header-read timeout.
    #[tokio::test]
    async fn idle_keep_alive_connection_is_closed_after_the_header_timeout() {
        let (address, server) = start_listener(Duration::from_millis(300)).await;
        let peer = raw_peer(5).await;
        let (connection, _send, mut recv) = open_with(&peer, &address, FULL_REQUEST).await;
        let reply = read_response_head(&mut recv).await;
        assert!(reply.starts_with("HTTP/1.1 200"), "health reply: {reply}");
        let closed = tokio::time::timeout(WAIT, connection.closed())
            .await
            .expect("the idle keep-alive connection must be closed");
        match closed {
            iroh::endpoint::ConnectionError::ApplicationClosed(close) => {
                assert_eq!(close.reason.as_ref(), b"control stream closed");
            }
            other => panic!("unexpected close: {other:?}"),
        }
        server.abort();
        peer.close().await;
    }

    /// THE-3900: the listener serves one stream per connection, so the QUIC
    /// layer grants an unauthenticated peer no credit for a second one.
    #[tokio::test]
    async fn a_connection_gets_credit_for_only_one_stream() {
        let (address, server) = start_listener(Duration::from_secs(60)).await;
        let peer = raw_peer(6).await;
        let (connection, _send, _recv) = open_with(&peer, &address, PARTIAL_HEAD).await;
        let second = tokio::time::timeout(Duration::from_millis(500), connection.open_bi()).await;
        assert!(
            second.is_err(),
            "a second bidirectional stream must wait for credit the listener never grants"
        );
        let unidirectional =
            tokio::time::timeout(Duration::from_millis(500), connection.open_uni()).await;
        assert!(
            unidirectional.is_err(),
            "a unidirectional stream must wait for credit the listener never grants"
        );
        server.abort();
        peer.close().await;
    }
}
