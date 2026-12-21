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
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::http::{ControlState, router};
use crate::ipc::{IpcConnectInfo, PeerIdentity};

pub const CONTROL_ALPN: &[u8] = b"thegn/control/v1";
const MAX_DIRECT_CONNECTIONS: usize = 32;
const MAX_BIDI_STREAMS: usize = 64;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECTION_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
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
            .transport_config(
                iroh::endpoint::QuicTransportConfig::builder()
                    .max_concurrent_bidi_streams((MAX_BIDI_STREAMS as u32).into())
                    .build(),
            )
            .relay_mode(mode),
        policy,
    )
    .clear_address_lookup()
    .bind()
    .await
    .context("bind Iroh control endpoint")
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
pub async fn serve(endpoint: iroh::Endpoint, mut state: ControlState) -> Result<()> {
    state.local_admin = false;
    state.daemon_euid = None;
    let listener = IrohControlListener::new(endpoint);
    axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<IpcConnectInfo>(),
    )
    .await
    .context("serve direct Iroh control listener")
}

struct IrohControlListener {
    rx: mpsc::Receiver<(QuicControlIo, IpcConnectInfo)>,
    accept_task: tokio::task::JoinHandle<()>,
}

impl IrohControlListener {
    fn new(endpoint: iroh::Endpoint) -> Self {
        Self::with_limits(
            endpoint,
            MAX_DIRECT_CONNECTIONS,
            HANDSHAKE_TIMEOUT,
            CONNECTION_IDLE_TIMEOUT,
        )
    }

    fn with_limits(
        endpoint: iroh::Endpoint,
        max_connections: usize,
        handshake_timeout: Duration,
        idle_timeout: Duration,
    ) -> Self {
        let (tx, rx) = mpsc::channel(MAX_BIDI_STREAMS);
        let accept_task = tokio::spawn(async move {
            let connection_permits = std::sync::Arc::new(Semaphore::new(max_connections));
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
                            let peer = connection.remote_id().to_string();
                            let mut first_stream = true;
                            let active_streams = std::sync::Arc::new(AtomicUsize::new(0));
                            let stream_closed = std::sync::Arc::new(tokio::sync::Notify::new());
                            let idle_since = std::sync::Arc::new(std::sync::Mutex::new(None));
                            let mut idle_deadline = None;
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
}

impl Drop for QuicControlIo {
    fn drop(&mut self) {
        self.stream_permit.take();
        if self.active_streams.fetch_sub(1, Ordering::AcqRel) == 1 {
            *self
                .idle_since
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(tokio::time::Instant::now());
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
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {token}").parse().unwrap(),
        );
        let (websocket, response) = tokio_tungstenite::client_async(
            request,
            tokio::io::join(recv, send),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::SWITCHING_PROTOCOLS);
        websocket
    }

    #[tokio::test]
    async fn router_serves_websockets_and_http_siblings_on_one_connection() {
        use futures_util::{SinkExt, StreamExt};
        use iroh::endpoint::presets::Minimal;
        use tokio_tungstenite::tungstenite::Message;

        let rig = super::super::tests::rig(false);
        rig.api
            .keep_attach_open
            .store(true, Ordering::Relaxed);
        let token = super::super::tests::token(&rig, "admin");
        let server = bind_direct([32; 32]).await.unwrap();
        let address = direct_address(&server).unwrap();
        let app = super::super::http::router(rig.state.clone()).route(
            "/_lane/peer",
            axum::routing::get(test_peer),
        );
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
            send.write_all(
                b"GET /_lane/peer HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            send.shutdown().await.unwrap();
            let response = tokio::time::timeout(
                Duration::from_millis(50),
                recv.read_to_end(4096),
            )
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
        attach.send(Message::Ping(b"attach-sibling".to_vec().into()))
            .await
            .unwrap();
        events.send(Message::Ping(b"events-sibling".to_vec().into()))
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
}
