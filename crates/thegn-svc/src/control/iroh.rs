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
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::http::{ControlState, router};
use super::promotion::IrohPromotion;
use crate::ipc::{IpcConnectInfo, PeerIdentity};

pub use thegn_core::control_invite::CONTROL_ALPN;
/// The fixed `Host` our own clients send over Iroh, where there is no DNS name.
const NATIVE_HOST: &str = "thegn-iroh";
const MAX_DIRECT_CONNECTIONS: usize = 32;
const MAX_BIDI_STREAMS: usize = 64;
/// Live control connections one remote endpoint id may hold.
const MAX_CONNECTIONS_PER_PEER: usize = 4;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a connection with no open stream is kept for the client's next request.
const CONNECTION_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Connections that have not yet passed credential auth (THE-4101). Endpoint ids
/// are free to mint, so these cannot share the pool with authenticated peers.
// mechanism: abuse bound on connections nobody has authenticated
const MAX_PREAUTH_CONNECTIONS: usize = 8;
/// How long an admitted connection may stay unauthenticated before it is closed (THE-4101).
// mechanism: abuse bound on connections nobody has authenticated
const PREAUTH_TIMEOUT: Duration = Duration::from_secs(5);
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

fn control_transport_config() -> iroh::endpoint::QuicTransportConfig {
    use iroh::endpoint::{QuicTransportConfig, VarInt};

    QuicTransportConfig::builder()
        .max_concurrent_bidi_streams(VarInt::from_u32(MAX_BIDI_STREAMS as u32))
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

/// No configured relay answered within the startup wait. The endpoint keeps
/// dialing its relays, so a caller may treat this as degraded, not fatal.
#[derive(Debug)]
pub struct RelayUnreachable {
    relays: String,
}

impl std::fmt::Display for RelayUnreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Iroh control endpoint did not reach a home relay within {}s ({}); check the relay URL and network",
            RELAY_ONLINE_TIMEOUT.as_secs(),
            self.relays
        )
    }
}

impl std::error::Error for RelayUnreachable {}

/// The address a client needs under `policy`: endpoint id, concrete direct IPs
/// and, in relay modes, the home relay URL. With [`RelayPolicy::Disabled`]
/// this is [`direct_address`]. In relay modes it waits (bounded) for the
/// endpoint to reach a home relay and fails with [`RelayUnreachable`] when
/// none answers in time; the direct IP list may be empty.
pub async fn control_address(
    endpoint: &iroh::Endpoint,
    policy: &RelayPolicy,
) -> Result<iroh::EndpointAddr> {
    match tokio::time::timeout(
        RELAY_ONLINE_TIMEOUT,
        control_address_when_online(endpoint, policy),
    )
    .await
    {
        Ok(address) => address,
        Err(_) => Err(RelayUnreachable {
            relays: policy.describe_relays(),
        }
        .into()),
    }
}

/// [`control_address`] without the time limit: in relay modes it resolves only
/// once the endpoint reaches a home relay, however long that takes.
pub async fn control_address_when_online(
    endpoint: &iroh::Endpoint,
    policy: &RelayPolicy,
) -> Result<iroh::EndpointAddr> {
    use iroh::Watcher;

    if *policy == RelayPolicy::Disabled {
        // Never call `online()` here: with relays disabled it would never return.
        return direct_address(endpoint);
    }
    endpoint.online().await;
    // The home relay status can flip to connected a moment before the
    // relay URL is reflected in `addr()`; follow the watcher until it is.
    let mut watcher = endpoint.watch_addr();
    let addr = loop {
        let addr = watcher.get();
        if addr.relay_urls().next().is_some() {
            break addr;
        }
        if watcher.updated().await.is_err() {
            break endpoint.addr();
        }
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
///
/// Runs until the endpoint closes: that is an error, unless `state.shutdown`
/// is already cancelled. It does not watch `state.shutdown` itself, so the
/// caller drops this future to stop a listener whose endpoint is still open.
pub async fn serve(endpoint: iroh::Endpoint, state: ControlState) -> Result<()> {
    serve_with_header_timeout(
        endpoint,
        state,
        HEADER_READ_TIMEOUT,
        CONNECTION_IDLE_TIMEOUT,
        PREAUTH_TIMEOUT,
    )
    .await
}

async fn serve_with_header_timeout(
    endpoint: iroh::Endpoint,
    mut state: ControlState,
    header_read_timeout: Duration,
    idle_timeout: Duration,
    preauth_timeout: Duration,
) -> Result<()> {
    let shutdown = state.shutdown.clone();
    state.local_admin = false;
    state.daemon_euid = None;
    // `serve` hands over a copy of the TCP listener's state, whose Host policy
    // does not know the name our clients send here. Admit that one name; the
    // pairing throttle and the Origin check stay the TCP listener's.
    state.event_streams = state.event_streams.admitting_host(NATIVE_HOST);
    let store = Arc::clone(&state.store);
    let app = router(state);
    let mut listener = IrohControlListener::with_limits(
        endpoint,
        MAX_DIRECT_CONNECTIONS,
        HANDSHAKE_TIMEOUT,
        idle_timeout,
        preauth_timeout,
        Some(store),
    );
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            stream = listener.next_stream() => {
                let Some((io, info)) = stream else { break };
                connections.spawn(serve_connection(io, info, app.clone(), header_read_timeout));
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    anyhow::ensure!(
        shutdown.is_cancelled(),
        "the Iroh endpoint closed; the control listener accepts no more connections"
    );
    Ok(())
}

async fn serve_connection(
    io: QuicControlIo,
    info: IpcConnectInfo,
    app: axum::Router,
    header_read_timeout: Duration,
) {
    use tower::ServiceExt;

    let promotion = io.promotion.clone();
    let service =
        hyper::service::service_fn(move |mut request: hyper::Request<hyper::body::Incoming>| {
            request
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(info.clone()));
            request.extensions_mut().insert(promotion.clone());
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

struct PeerSlot {
    slots: PeerSlots,
    peer: iroh::EndpointId,
}

/// Whether `peer` is the bound peer of a live token row. Fails closed: any
/// store or join error counts as "not bound".
async fn is_bound_peer(
    store: Option<&Arc<Mutex<dyn thegn_core::store::ControlStore + Send>>>,
    peer: &iroh::EndpointId,
) -> bool {
    let Some(store) = store else { return false };
    let store = Arc::clone(store);
    let peer = peer.to_string();
    let lookup = tokio::task::spawn_blocking(move || {
        let store = store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        store.has_live_bound_peer(&peer, super::http::now_ms())
    })
    .await;
    match lookup {
        Ok(Ok(bound)) => bound,
        Ok(Err(error)) => {
            tracing::debug!(target: "thegn::control", %error, "Iroh bound-peer lookup failed");
            false
        }
        Err(error) => {
            tracing::debug!(target: "thegn::control", %error, "Iroh bound-peer lookup did not finish");
            false
        }
    }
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
    #[cfg(test)]
    fn new(endpoint: iroh::Endpoint) -> Self {
        Self::with_limits(
            endpoint,
            MAX_DIRECT_CONNECTIONS,
            HANDSHAKE_TIMEOUT,
            CONNECTION_IDLE_TIMEOUT,
            PREAUTH_TIMEOUT,
            None,
        )
    }

    fn with_limits(
        endpoint: iroh::Endpoint,
        max_connections: usize,
        handshake_timeout: Duration,
        idle_timeout: Duration,
        preauth_timeout: Duration,
        store: Option<Arc<Mutex<dyn thegn_core::store::ControlStore + Send>>>,
    ) -> Self {
        let (tx, rx) = mpsc::channel(MAX_BIDI_STREAMS);
        let accept_task = tokio::spawn(async move {
            let connection_permits = Arc::new(Semaphore::new(max_connections));
            let preauth_permits = Arc::new(Semaphore::new(MAX_PREAUTH_CONNECTIONS));
            let peers = PeerSlots::new(MAX_CONNECTIONS_PER_PEER);
            let mut pending = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    incoming = endpoint.accept() => {
                        let Some(incoming) = incoming else { break };
                        let permit = match connection_permits.clone().try_acquire_owned() {
                            Ok(permit) => permit,
                            Err(_) => {
                                tracing::debug!(target: "thegn::control", "Iroh control connection limit reached");
                                continue;
                            }
                        };
                        let tx = tx.clone();
                        let peers = peers.clone();
                        let preauth_permits = preauth_permits.clone();
                        let store = store.clone();
                        pending.spawn(async move {
                            let _connection_permit = permit;
                            let stream_permits =
                                std::sync::Arc::new(Semaphore::new(MAX_BIDI_STREAMS));
                            let connection = match tokio::time::timeout(
                                handshake_timeout,
                                incoming,
                            )
                            .await
                            {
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
                            let Some(_peer_slot) = peers.try_acquire(remote) else {
                                tracing::debug!(target: "thegn::control", peer = %remote, "Iroh control per-peer connection limit reached");
                                connection.close(1u32.into(), b"too many connections from this peer");
                                return;
                            };
                            let promotion = IrohPromotion::default();
                            let preauth = match preauth_permits.clone().try_acquire_owned() {
                                Ok(permit) => Some(permit),
                                Err(_) if is_bound_peer(store.as_ref(), &remote).await => None,
                                Err(_) => {
                                    tracing::debug!(target: "thegn::control", peer = %remote, "Iroh control pre-auth connection limit reached");
                                    connection.close(2u32.into(), b"too many unauthenticated connections");
                                    return;
                                }
                            };
                            let peer = remote.to_string();
                            let mut first_stream = true;
                            let active_streams = std::sync::Arc::new(AtomicUsize::new(0));
                            let stream_closed = std::sync::Arc::new(tokio::sync::Notify::new());
                            let idle_since = std::sync::Arc::new(std::sync::Mutex::new(None));
                            let mut idle_deadline = None;
                            // The stream-accept loop runs until the next `};` at this
                            // indent (not re-indented, to keep the diff small); a `break`
                            // inside only ends this future, which still ends the task.
                            let serve_streams = async {
                            'connection: loop {
                                let accepted = if first_stream {
                                    match tokio::time::timeout(
                                        handshake_timeout,
                                        connection.accept_bi(),
                                    )
                                    .await
                                    {
                                        Ok(result) => result,
                                        Err(_) => {
                                            tracing::debug!(target: "thegn::control", "Iroh first control stream timed out");
                                            break;
                                        }
                                    }
                                } else if let Some(deadline) = idle_deadline {
                                    let notified = stream_closed.notified();
                                    tokio::pin!(notified);
                                    tokio::select! {
                                        result = connection.accept_bi() => result,
                                        _ = &mut notified => {
                                            if active_streams.load(Ordering::Acquire) == 0 {
                                                idle_deadline = idle_since
                                                    .lock()
                                                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                                                    .map(|since| since + idle_timeout);
                                            } else {
                                                idle_deadline = None;
                                            }
                                            continue 'connection;
                                        }
                                        _ = tokio::time::sleep_until(deadline) => {
                                            if active_streams.load(Ordering::Acquire) == 0 {
                                                connection.close(0u32.into(), b"idle control connection");
                                                tracing::debug!(target: "thegn::control", "Iroh control connection idle timeout");
                                                break;
                                            }
                                            idle_deadline = None;
                                            continue 'connection;
                                        }
                                    }
                                } else {
                                    let notified = stream_closed.notified();
                                    tokio::pin!(notified);
                                    tokio::select! {
                                        result = connection.accept_bi() => result,
                                        _ = &mut notified => {
                                            if active_streams.load(Ordering::Acquire) == 0 {
                                                idle_deadline = idle_since
                                                    .lock()
                                                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                                                    .map(|since| since + idle_timeout);
                                            }
                                            continue 'connection;
                                        }
                                    }
                                };
                                let (mut send, mut recv) = match accepted {
                                    Ok(streams) => streams,
                                    Err(error) => {
                                        tracing::debug!(target: "thegn::control", %error, "Iroh control connection closed");
                                        break;
                                    }
                                };
                                first_stream = false;
                                let stream_permit =
                                    match stream_permits.clone().try_acquire_owned() {
                                        Ok(permit) => permit,
                                        Err(_) => {
                                            // Refuse excess streams immediately so a peer cannot
                                            // make the listener wait behind its active requests.
                                            if let Err(error) = send.reset(0u32.into()) {
                                                tracing::debug!(
                                                    target: "thegn::control",
                                                    %error,
                                                    "failed to reset excess Iroh control stream"
                                                );
                                            }
                                            if let Err(error) = recv.stop(0u32.into()) {
                                                tracing::debug!(
                                                    target: "thegn::control",
                                                    %error,
                                                    "failed to stop excess Iroh control stream"
                                                );
                                            }
                                            tracing::debug!(target: "thegn::control", "Iroh control stream limit reached");
                                            continue;
                                        }
                                    };
                                if active_streams.fetch_add(1, Ordering::AcqRel) == 0 {
                                    *idle_since
                                        .lock()
                                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
                                    idle_deadline = None;
                                }
                                let io = QuicControlIo {
                                    send,
                                    recv,
                                    _connection: connection.clone(),
                                    active_streams: active_streams.clone(),
                                    stream_closed: stream_closed.clone(),
                                    idle_since: idle_since.clone(),
                                    stream_permit: Some(stream_permit),
                                    promotion: promotion.clone(),
                                };
                                let info = IpcConnectInfo {
                                    endpoint: format!("iroh:{peer}"),
                                    peer: PeerIdentity::IrohEndpointId(peer.clone()),
                                };
                                if tx.send((io, info)).await.is_err() {
                                    tracing::debug!(
                                        target: "thegn::control",
                                        "Iroh control listener receiver shut down; dropping direct connection"
                                    );
                                    break;
                                }
                            }
                            };
                            // Until a request passes credential auth the connection
                            // holds a pre-auth permit and has a hard deadline. A bound
                            // peer that skipped the pool has no deadline.
                            let preauth_watch = async {
                                match preauth {
                                    Some(permit) => tokio::select! {
                                        _ = promotion.promoted() => {
                                            drop(permit);
                                            std::future::pending::<()>().await;
                                        }
                                        _ = tokio::time::sleep(preauth_timeout) => {}
                                    },
                                    None => std::future::pending::<()>().await,
                                }
                            };
                            let timed_out = tokio::select! {
                                _ = serve_streams => false,
                                _ = preauth_watch => true,
                            };
                            if timed_out {
                                tracing::debug!(target: "thegn::control", peer = %remote, "Iroh control connection not authenticated in time");
                                connection.close(2u32.into(), b"unauthenticated control connection");
                            }
                        });
                    }
                    Some(_) = pending.join_next(), if !pending.is_empty() => {}
                }
            }
        });
        Self { rx, accept_task }
    }

    /// The next control stream, or `None` once the endpoint is closed: the
    /// accept task then ends and drops every sender.
    async fn next_stream(&mut self) -> Option<(QuicControlIo, IpcConnectInfo)> {
        self.rx.recv().await
    }
}

impl Drop for IrohControlListener {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

/// Direct QUIC bidirectional stream exposed as one Tokio byte stream. The
/// Stream permits live as long as this stream's Axum IO; the enclosing
/// connection task owns the endpoint connection permit.
struct QuicControlIo {
    send: iroh::endpoint::SendStream,
    recv: iroh::endpoint::RecvStream,
    _connection: iroh::endpoint::Connection,
    active_streams: std::sync::Arc<AtomicUsize>,
    stream_closed: std::sync::Arc<tokio::sync::Notify>,
    idle_since: std::sync::Arc<std::sync::Mutex<Option<tokio::time::Instant>>>,
    stream_permit: Option<OwnedSemaphorePermit>,
    promotion: IrohPromotion,
}

impl Drop for QuicControlIo {
    fn drop(&mut self) {
        self.stream_permit.take();
        if self.active_streams.fetch_sub(1, Ordering::AcqRel) == 1 {
            *self
                .idle_since
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                Some(tokio::time::Instant::now());
        }
        self.stream_closed.notify_one();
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
        match self.next_stream().await {
            Some(stream) => stream,
            // The endpoint closed, so `next_stream` would return `None`
            // immediately forever. Park instead of polling: this trait has no
            // "listener finished" signal, and a timer loop here woke the task
            // 20x/s. `serve` calls `next_stream` itself, so it does end.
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

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, IrohControlListener>>
    for IpcConnectInfo
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, IrohControlListener>) -> Self {
        stream.remote_addr().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::serve::Listener;
    use std::future::Future;
    use tokio::io::AsyncWriteExt;

    /// The listener, the daemon-side client and the invitation module name one
    /// ALPN; a drifted copy would make every Iroh dial fail its handshake.
    #[test]
    fn control_alpn_constants_are_one_value() {
        assert_eq!(CONTROL_ALPN, b"thegn/control/v1");
        assert_eq!(CONTROL_ALPN, crate::control::client::IROH_CONTROL_ALPN);
        assert_eq!(CONTROL_ALPN, thegn_core::control_invite::CONTROL_ALPN);
    }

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

    /// THE-5403: `serve` ends with an error when its endpoint closes, and
    /// learns that from a wakeup: an idle listener is not polled on a timer.
    #[tokio::test]
    async fn serve_returns_an_error_when_the_endpoint_closes() {
        let rig = super::super::tests::rig(false);
        let endpoint = bind_direct([41; 32]).await.unwrap();
        let mut server = std::pin::pin!(serve(endpoint.clone(), rig.state.clone()));
        let mut polls = 0u32;
        let idle = tokio::time::timeout(
            Duration::from_millis(500),
            std::future::poll_fn(|cx| {
                polls += 1;
                server.as_mut().poll(cx)
            }),
        )
        .await;
        assert!(idle.is_err(), "serve must run while the endpoint is open");
        // One poll to park and one when the timeout fires.
        assert!(polls <= 2, "an idle listener was polled {polls} times");

        let ((), result) = tokio::join!(endpoint.close(), async {
            tokio::time::timeout(WAIT, server)
                .await
                .expect("serve must return once the endpoint closes")
        });
        let error = result.expect_err("a closed endpoint outside shutdown is an error");
        assert!(error.to_string().contains("endpoint closed"), "{error:#}");
    }

    #[tokio::test]
    async fn serve_returns_ok_when_the_endpoint_closes_during_shutdown() {
        let rig = super::super::tests::rig(false);
        let endpoint = bind_direct([42; 32]).await.unwrap();
        let server = tokio::spawn(serve(endpoint.clone(), rig.state.clone()));
        rig.state.shutdown.cancel();
        endpoint.close().await;
        tokio::time::timeout(WAIT, server)
            .await
            .expect("serve must return once the endpoint closes")
            .unwrap()
            .expect("closing the endpoint during shutdown is not an error");
    }

    #[tokio::test]
    async fn bidi_capacity_is_per_connection_and_refuses_stream_sixty_five() {
        use iroh::endpoint::presets::Minimal;

        let server = bind_direct([31; 32]).await.unwrap();
        let address = direct_address(&server).unwrap();
        let mut listener = IrohControlListener::new(server.clone());
        let client = iroh::Endpoint::builder(Minimal)
            .alpns(vec![CONTROL_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let connection = client.connect(address.clone(), CONTROL_ALPN).await.unwrap();

        let (mut first_send, first_recv) = connection.open_bi().await.unwrap();
        first_send.write_all(b"x").await.unwrap();
        let (first_io, first_info) =
            tokio::time::timeout(Duration::from_secs(2), listener.accept())
                .await
                .unwrap();
        assert_eq!(
            first_info.peer,
            PeerIdentity::IrohEndpointId(client.id().to_string())
        );
        let mut active_ios = vec![first_io];
        let mut client_streams = vec![(first_send, first_recv)];

        for _ in 1..MAX_BIDI_STREAMS {
            let (mut send, recv) = connection.open_bi().await.unwrap();
            send.write_all(b"x").await.unwrap();
            let (io, _) = tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .expect("a stalled stream must not delay accepting its siblings");
            active_ios.push(io);
            client_streams.push((send, recv));
        }

        // The server advertises the per-connection cap at QUIC admission. An
        // excess stream cannot be opened until a slot is released.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), connection.open_bi())
                .await
                .is_err(),
            "the 65th bidi stream must be refused"
        );

        // A second connection has independent capacity while the first is
        // full, and both streams carry the same authenticated peer per conn.
        let second_connection = client.connect(address, CONTROL_ALPN).await.unwrap();
        let (mut second_send, second_recv) = second_connection.open_bi().await.unwrap();
        second_send.write_all(b"x").await.unwrap();
        let (second_io, second_info) =
            tokio::time::timeout(Duration::from_secs(2), listener.accept())
                .await
                .expect("a full connection must not consume its sibling's capacity");
        assert_eq!(
            second_info.peer,
            PeerIdentity::IrohEndpointId(client.id().to_string())
        );
        assert_eq!(second_io.active_streams.load(Ordering::Acquire), 1);
        drop(second_io);
        drop((second_send, second_recv));

        // Releasing one first-connection stream restores one QUIC slot; the
        // still-open siblings remain independently accepted.
        drop(active_ios.remove(0));
        drop(client_streams.remove(0));
        let (mut replacement_send, replacement_recv) =
            tokio::time::timeout(Duration::from_secs(2), connection.open_bi())
                .await
                .expect("a closed stream releases its connection's capacity")
                .unwrap();
        replacement_send.write_all(b"x").await.unwrap();
        let (replacement_io, replacement_info) =
            tokio::time::timeout(Duration::from_secs(2), listener.accept())
                .await
                .unwrap();
        assert_eq!(
            replacement_info.peer,
            PeerIdentity::IrohEndpointId(client.id().to_string())
        );
        drop(replacement_io);
        drop((replacement_send, replacement_recv));
        drop(active_ios);
        drop(client_streams);
        second_connection.close(0u32.into(), b"test complete");
        connection.close(0u32.into(), b"test complete");
        client.close().await;
        server.close().await;
    }

    #[tokio::test]
    async fn connection_deadlines_release_slots_without_expiring_active_streams() {
        use iroh::endpoint::presets::Minimal;

        let server = bind_direct([33; 32]).await.unwrap();
        let address = direct_address(&server).unwrap();
        let mut listener = IrohControlListener::with_limits(
            server.clone(),
            1,
            Duration::from_millis(60),
            Duration::from_millis(60),
            Duration::from_secs(60),
            None,
        );
        let client = iroh::Endpoint::builder(Minimal)
            .alpns(vec![CONTROL_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();

        let first_connection = client.connect(address.clone(), CONTROL_ALPN).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            first_connection.open_bi().await.is_err(),
            "a connection with no first stream must expire"
        );

        // The expired first connection released the sole endpoint slot.
        let connection = client.connect(address.clone(), CONTROL_ALPN).await.unwrap();
        let (mut first_send, first_recv) = connection.open_bi().await.unwrap();
        first_send.write_all(b"x").await.unwrap();
        let (first_io, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap();

        // Active IO keeps the connection alive beyond several idle periods.
        tokio::time::sleep(Duration::from_millis(140)).await;
        let (mut sibling_send, sibling_recv) = connection.open_bi().await.unwrap();
        sibling_send.write_all(b"x").await.unwrap();
        let (sibling_io, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("an active stream must keep its connection alive");
        drop((first_io, first_send, first_recv));
        drop((sibling_io, sibling_send, sibling_recv));

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            connection.open_bi().await.is_err(),
            "the connection must close after its last stream becomes idle"
        );

        // Expiry after the last active stream also releases the sole slot.
        let replacement = client.connect(address, CONTROL_ALPN).await.unwrap();
        let (mut send, recv) = replacement.open_bi().await.unwrap();
        send.write_all(b"x").await.unwrap();
        let (io, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("idle expiry must release the connection admission slot");
        drop((io, send, recv));
        replacement.close(0u32.into(), b"test complete");
        client.close().await;
        server.close().await;
    }

    async fn test_peer(info: axum::extract::ConnectInfo<IpcConnectInfo>) -> String {
        let axum::extract::ConnectInfo(info) = info;
        format!("{:?}", info.peer)
    }

    async fn connect_test_websocket(
        connection: &iroh::endpoint::Connection,
        path: &str,
        token: &str,
    ) -> tokio_tungstenite::WebSocketStream<
        tokio::io::Join<iroh::endpoint::RecvStream, iroh::endpoint::SendStream>,
    > {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let (send, recv) = connection.open_bi().await.unwrap();
        let mut request = format!("ws://thegn{path}").into_client_request().unwrap();
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        let (websocket, response) =
            tokio_tungstenite::client_async(request, tokio::io::join(recv, send))
                .await
                .unwrap();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SWITCHING_PROTOCOLS
        );
        websocket
    }

    #[tokio::test]
    async fn router_serves_websockets_and_http_siblings_on_one_connection() {
        use futures_util::{SinkExt, StreamExt};
        use iroh::endpoint::presets::Minimal;
        use tokio_tungstenite::tungstenite::Message;

        let rig = super::super::tests::rig(false);
        rig.api.keep_attach_open.store(true, Ordering::Relaxed);
        let token = super::super::tests::token(&rig, "admin");
        let server = bind_direct([32; 32]).await.unwrap();
        let address = direct_address(&server).unwrap();
        let app = super::super::http::router(rig.state.clone())
            .route("/_lane/peer", axum::routing::get(test_peer));
        let listener = IrohControlListener::new(server.clone());
        let serve_task = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<IpcConnectInfo>(),
            )
            .await
            .unwrap();
        });
        let client = iroh::Endpoint::builder(Minimal)
            .alpns(vec![CONTROL_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let connection = client.connect(address, CONTROL_ALPN).await.unwrap();
        let mut attach = connect_test_websocket(
            &connection,
            "/v1/sessions/s1/attach?client_id=iroh-attach-regression",
            &token,
        )
        .await;
        let mut events = connect_test_websocket(&connection, "/v1/events", &token).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            assert!(
                attach.next().await.expect("attach remains open").is_ok(),
                "attach stream sends its bootstrap"
            );
            assert!(
                events.next().await.expect("events remains open").is_ok(),
                "events stream sends its hello"
            );
        })
        .await
        .expect("both WebSockets should remain independently active");

        let expected_peer = format!("IrohEndpointId(\"{}\")", client.id());
        for request_number in 0..50 {
            let started = tokio::time::Instant::now();
            let (mut send, mut recv) = connection.open_bi().await.unwrap();
            send.write_all(b"GET /_lane/peer HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            send.shutdown().await.unwrap();
            let response = tokio::time::timeout(Duration::from_millis(50), recv.read_to_end(4096))
                .await
                .unwrap_or_else(|_| panic!("HTTP sibling request {request_number} exceeded 50 ms"))
                .unwrap();
            assert!(response.starts_with(b"HTTP/1.1 200 OK"), "{response:?}");
            assert!(
                std::str::from_utf8(&response)
                    .unwrap()
                    .contains(&expected_peer),
                "HTTP sibling request lost authenticated peer identity"
            );
            assert!(started.elapsed() <= Duration::from_millis(50));
        }

        // A completed HTTP stream closing must leave both WebSocket siblings
        // and their shared QUIC connection usable.
        attach
            .send(Message::Ping(b"attach-sibling".to_vec().into()))
            .await
            .unwrap();
        events
            .send(Message::Ping(b"events-sibling".to_vec().into()))
            .await
            .unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), attach.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            Message::Pong(_)
        ));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), events.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            Message::Pong(_)
        ));
        assert_eq!(connection.remote_id(), server.id());
        drop((attach, events));
        connection.close(0u32.into(), b"test complete");
        client.close().await;
        server.close().await;
        serve_task.abort();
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
        idle_timeout: Duration,
        preauth_timeout: Duration,
    ) -> (
        iroh::EndpointAddr,
        tokio::task::JoinHandle<Result<()>>,
        super::super::tests::Rig,
    ) {
        let rig = super::super::tests::rig(false);
        let endpoint = bind_direct([9; 32]).await.unwrap();
        let address = direct_address(&endpoint).unwrap();
        let server = tokio::spawn(serve_with_header_timeout(
            endpoint,
            rig.state.clone(),
            header_read_timeout,
            idle_timeout,
            preauth_timeout,
        ));
        (address, server, rig)
    }

    /// A control token whose `bound_peer` is `peer`.
    fn bound_token(rig: &super::super::tests::Rig, peer: &iroh::EndpointId) -> String {
        use thegn_core::control::{ScopeSet, TokenKind};
        use thegn_core::store::ControlStore;

        let mut m = super::super::auth::mint(
            TokenKind::Control,
            ScopeSet::parse("read"),
            "test",
            None,
            None,
            1_000,
        );
        m.row.bound_peer = Some(peer.to_string());
        rig.db.lock().unwrap().put_pairing(&m.row).unwrap();
        m.token
    }

    fn me_request(bearer: &str) -> Vec<u8> {
        format!(
            "GET /v1/me HTTP/1.1\r\nHost: thegn-daemon\r\nAuthorization: Bearer {bearer}\r\n\r\n"
        )
        .into_bytes()
    }

    fn close_reason(error: iroh::endpoint::ConnectionError) -> Vec<u8> {
        match error {
            iroh::endpoint::ConnectionError::ApplicationClosed(close) => close.reason.to_vec(),
            other => panic!("unexpected close: {other:?}"),
        }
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
        let (address, server, _rig) = start_listener(
            Duration::from_secs(60),
            Duration::from_secs(60),
            Duration::from_secs(60),
        )
        .await;
        let hog = raw_peer(3).await;
        let mut held = Vec::new();
        for _ in 0..MAX_CONNECTIONS_PER_PEER {
            let (connection, send, mut recv) = open_with(&hog, &address, FULL_REQUEST).await;
            let reply = read_response_head(&mut recv).await;
            assert!(
                reply.starts_with("HTTP/1.1 200"),
                "held peer reply: {reply}"
            );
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
    /// keep-alive idle is disconnected: the header-read timeout ends the
    /// stream, then the idle timeout closes the connection.
    #[tokio::test]
    async fn idle_keep_alive_connection_is_closed_after_the_idle_timeout() {
        let (address, server, _rig) = start_listener(
            Duration::from_millis(300),
            Duration::from_millis(300),
            Duration::from_secs(60),
        )
        .await;
        let peer = raw_peer(5).await;
        let (connection, _send, mut recv) = open_with(&peer, &address, FULL_REQUEST).await;
        let reply = read_response_head(&mut recv).await;
        assert!(reply.starts_with("HTTP/1.1 200"), "health reply: {reply}");
        let closed = tokio::time::timeout(WAIT, connection.closed())
            .await
            .expect("the idle keep-alive connection must be closed");
        match closed {
            iroh::endpoint::ConnectionError::ApplicationClosed(close) => {
                assert_eq!(close.reason.as_ref(), b"idle control connection");
            }
            other => panic!("unexpected close: {other:?}"),
        }
        server.abort();
        peer.close().await;
    }

    /// THE-4749: the production timeouts keep an authenticated connection with
    /// no open stream past the header timeout. This goes through `serve` and
    /// waits in real time because the constants it wires up are the subject.
    #[tokio::test]
    async fn served_connection_idle_past_the_header_timeout_still_replies() {
        let rig = super::super::tests::rig(false);
        let endpoint = bind_direct([10; 32]).await.unwrap();
        let address = direct_address(&endpoint).unwrap();
        let server = tokio::spawn(serve(endpoint, rig.state.clone()));
        let token = super::super::tests::token(&rig, "read");
        let peer = raw_peer(11).await;
        let (connection, mut send, mut recv) =
            open_with(&peer, &address, &me_request(&token)).await;
        let reply = read_response_head(&mut recv).await;
        assert!(reply.starts_with("HTTP/1.1 200"), "first reply: {reply}");
        // End the stream now, so the connection is idle from here on.
        send.finish().unwrap();
        tokio::time::timeout(WAIT, recv.read_to_end(64 * 1024))
            .await
            .expect("the finished stream must end")
            .unwrap();

        tokio::time::sleep(HEADER_READ_TIMEOUT + Duration::from_secs(2)).await;
        let (mut send, mut recv) = connection
            .open_bi()
            .await
            .expect("the idle connection must still be open");
        send.write_all(&me_request(&token)).await.unwrap();
        let reply = read_response_head(&mut recv).await;
        assert!(reply.starts_with("HTTP/1.1 200"), "second reply: {reply}");
        server.abort();
        peer.close().await;
    }

    /// THE-4749: a request head that never completes is still cut off by the
    /// header timeout, not by the longer idle timeout.
    #[tokio::test]
    async fn slow_request_head_is_cut_off_at_the_header_timeout() {
        let (address, server, _rig) = start_listener(
            Duration::from_millis(300),
            Duration::from_secs(60),
            Duration::from_secs(60),
        )
        .await;
        let peer = raw_peer(12).await;
        let (connection, _send, mut recv) = open_with(&peer, &address, PARTIAL_HEAD).await;
        let reply = read_response_head(&mut recv).await;
        assert!(
            !reply.starts_with("HTTP/1.1 200"),
            "a partial head must not be served: {reply}"
        );
        assert!(
            connection.close_reason().is_none(),
            "only the slow stream ends, not its connection"
        );
        server.abort();
        peer.close().await;
    }

    /// THE-3900 stream admission keeps unidirectional streams disabled while
    /// the multiplexing lane grants bounded bidirectional stream credit.
    #[tokio::test]
    async fn connection_allows_bounded_bidi_but_no_unidirectional_streams() {
        let (address, server, _rig) = start_listener(
            Duration::from_secs(60),
            Duration::from_secs(60),
            Duration::from_secs(60),
        )
        .await;
        let peer = raw_peer(6).await;
        let (connection, _send, _recv) = open_with(&peer, &address, PARTIAL_HEAD).await;
        let second = tokio::time::timeout(Duration::from_millis(500), connection.open_bi()).await;
        assert!(
            second.is_ok(),
            "a bounded sibling bidi stream must have credit"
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

    /// THE-4101: free endpoint ids cannot exhaust the pre-auth pool and lock
    /// out a client whose endpoint id is bound to a live token. The pre-auth
    /// deadline is long, so the pool stays full while the bound client dials.
    #[tokio::test]
    async fn unbound_peers_cannot_starve_a_bound_client() {
        let (address, server, rig) = start_listener(
            Duration::from_secs(60),
            Duration::from_secs(60),
            Duration::from_secs(60),
        )
        .await;
        let mut attackers = Vec::new();
        let mut held = Vec::new();
        for i in 0..40u8 {
            let peer = raw_peer(100 + i).await;
            if usize::from(i) < MAX_PREAUTH_CONNECTIONS {
                held.push(open_with(&peer, &address, PARTIAL_HEAD).await);
            } else {
                // The pool is full: an unbound peer is refused, not queued.
                // Do not open a stream: the listener closes straight away.
                let connection = peer.connect(address.clone(), CONTROL_ALPN).await.unwrap();
                let reason = close_reason(
                    tokio::time::timeout(WAIT, connection.closed())
                        .await
                        .expect("an unbound peer past the pool must be closed"),
                );
                assert_eq!(reason, b"too many unauthenticated connections");
            }
            attackers.push(peer);
        }

        let bound = raw_peer(200).await;
        let token = bound_token(&rig, &bound.id());
        let (connection, _send, mut recv) = open_with(&bound, &address, &me_request(&token)).await;
        let reply = read_response_head(&mut recv).await;
        assert!(
            reply.starts_with("HTTP/1.1 200"),
            "bound client reply: {reply}"
        );

        drop(connection);
        drop(held);
        server.abort();
        bound.close().await;
        for peer in attackers {
            peer.close().await;
        }
    }

    /// THE-4101: one request that passes credential auth promotes the whole
    /// connection past the pre-auth deadline.
    #[tokio::test]
    async fn authenticated_connection_outlives_the_preauth_deadline() {
        let (address, server, rig) = start_listener(
            Duration::from_secs(60),
            Duration::from_secs(60),
            Duration::from_millis(300),
        )
        .await;
        let token = super::super::tests::token(&rig, "read");
        let peer = raw_peer(7).await;
        let (connection, _send, mut recv) = open_with(&peer, &address, &me_request(&token)).await;
        let reply = read_response_head(&mut recv).await;
        assert!(reply.starts_with("HTTP/1.1 200"), "first reply: {reply}");

        tokio::time::sleep(Duration::from_millis(600)).await;
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        send.write_all(&me_request(&token)).await.unwrap();
        let reply = read_response_head(&mut recv).await;
        assert!(reply.starts_with("HTTP/1.1 200"), "second reply: {reply}");
        server.abort();
        peer.close().await;
    }

    /// THE-4101: an unauthenticated `/health` request does not promote.
    #[tokio::test]
    async fn unauthenticated_connection_closes_at_the_preauth_deadline() {
        let (address, server, _rig) = start_listener(
            Duration::from_secs(60),
            Duration::from_secs(60),
            Duration::from_millis(300),
        )
        .await;
        let peer = raw_peer(8).await;
        let (connection, _send, mut recv) = open_with(&peer, &address, FULL_REQUEST).await;
        let reply = read_response_head(&mut recv).await;
        assert!(reply.starts_with("HTTP/1.1 200"), "health reply: {reply}");
        let reason = close_reason(
            tokio::time::timeout(WAIT, connection.closed())
                .await
                .expect("the unauthenticated connection must be closed"),
        );
        assert_eq!(reason, b"unauthenticated control connection");
        server.abort();
        peer.close().await;
    }
}
