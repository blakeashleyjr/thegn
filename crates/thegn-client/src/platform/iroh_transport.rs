//! The Iroh transport: the control API over one persistent Iroh QUIC
//! connection to a `thegn` host's control endpoint.
//!
//! The host serves the same HTTP/WebSocket router on its Iroh endpoint as on
//! its unix socket and TCP listener, one bidirectional QUIC stream per HTTP
//! exchange or WebSocket (`thegn_svc::control::iroh`). So this transport
//! differs from [`super::NativeTransport`] only in how it dials: instead of a
//! socket per request it keeps one QUIC connection (and one local Iroh
//! endpoint) for its whole life and opens a stream on it per request. The
//! request framing and the WebSocket wrapper are `native.rs`'s own.
//!
//! The connection is dialled lazily on first use and dialled again once it is
//! closed (the host expires a connection with no open stream). Open terminals
//! share it, so an exchange that times out or fails resets only its own stream;
//! the connection is closed only when a liveness probe on it then goes
//! unanswered, so a restarted host is still reached soon after.
//!
//! A wake from suspend also redials on the next call. Address lookup is never
//! enabled: the endpoint id and its direct addresses (and, when allowed, the
//! relay URL) come from the caller, normally from a pairing invitation. Every
//! request carries the bearer token: the host never treats an Iroh peer as
//! implicit admin. The one exception is [`pair`], which redeems an invitation's
//! code before a token exists.
//!
//! Requires a tokio runtime with the `net` and `time` drivers to be current
//! when the futures are polled.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime};

use iroh::TransportAddr;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use thegn_proto::stream_class::{StreamClass, woke_between};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::native::{
    BoxIo, DEFAULT_CONNECT_TIMEOUT, DEFAULT_MAX_RESPONSE, DEFAULT_REQUEST_TIMEOUT, exchange_over,
    ws_connection, ws_handshake, ws_request,
};
use super::{PairedToken, check_bearer_token, pair_via};
use crate::error::ClientError;
use crate::invitation::{Invitation, endpoint_addr_for};
use crate::transport::{BoxFuture, HttpRequest, HttpResponse, Transport, WsConnection};
use crate::transport::{WsIncoming, WsOutgoing};

/// The ALPN of the host's control endpoint (`thegn_svc::control::iroh`).
pub use thegn_proto::control_invite::CONTROL_ALPN as IROH_CONTROL_ALPN;

/// The `Host` header (and WebSocket URL authority) sent over Iroh. The peer is
/// named by its endpoint id, not a host name, so this is a fixed label.
const IROH_HOST: &str = "thegn-iroh";

/// How long the host may take to answer a liveness probe before the shared
/// connection, and every terminal on it, is given up.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether the transport may reach the host through a relay server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IrohRelay {
    /// Direct only: the address must carry a concrete IP socket address, and
    /// a relay URL in it is refused.
    #[default]
    Disabled,
    /// Also dial the relay URLs the address names (and only those); a relay
    /// URL that carries credentials or a query is refused.
    FromAddress,
}

/// The Iroh [`Transport`]. See the module docs.
pub struct IrohTransport {
    addr: iroh::EndpointAddr,
    secret_key: iroh::SecretKey,
    /// `None` only on the transport [`pair`] uses for its one request.
    token: Option<String>,
    relay: IrohRelay,
    #[cfg(feature = "iroh-test-relay")]
    trust_test_relay: bool,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub max_response: usize,
    probe_timeout: Duration,
    session: Arc<tokio::sync::Mutex<Session>>,
}

/// The local endpoint (bound once) and the current connection, if any.
#[derive(Default)]
struct Session {
    endpoint: Option<iroh::Endpoint>,
    connection: Option<Connection>,
    last_use: Option<ClockMark>,
}

/// The two clocks at the last use of the connection.
#[derive(Debug, Clone, Copy)]
struct ClockMark {
    monotonic: Instant,
    wall: SystemTime,
}

/// Record a use in `last_use` and report whether the machine slept since the
/// previous one.
fn note_use(last_use: &mut Option<ClockMark>) -> bool {
    let now = ClockMark {
        monotonic: Instant::now(),
        wall: SystemTime::now(),
    };
    last_use.replace(now).is_some_and(|previous| {
        // A wall clock that went backwards is a clock step, not a wake.
        now.wall
            .duration_since(previous.wall)
            .is_ok_and(|wall| woke_between(now.monotonic - previous.monotonic, wall))
    })
}

/// One bidirectional stream as a byte stream. While `reset_on_drop` is set,
/// dropping it (an expired deadline drops the exchange that owns it) resets the
/// stream in both directions, so the host stops working on it. The connection
/// and its other streams are not touched.
struct StreamIo {
    send: SendStream,
    recv: RecvStream,
    reset_on_drop: Arc<AtomicBool>,
}

impl Drop for StreamIo {
    fn drop(&mut self) {
        if self.reset_on_drop.load(Ordering::Acquire) {
            // The only error is a stream that is already closed: nothing to reset.
            self.send.reset(0u32.into()).unwrap_or_default();
            self.recv.stop(0u32.into()).unwrap_or_default();
        }
    }
}

impl AsyncRead for StreamIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        AsyncRead::poll_read(Pin::new(&mut self.recv), cx, buf)
    }
}

impl AsyncWrite for StreamIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.send), cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.send), cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.send), cx)
    }
}

/// A stream opened by [`IrohTransport`], and the connection it is on.
struct OpenedStream {
    io: BoxIo,
    connection: Connection,
    /// Set until the stream outlives its exchange (an upgraded WebSocket).
    reset_on_drop: Arc<AtomicBool>,
}

impl OpenedStream {
    fn new(
        (send, recv): (SendStream, RecvStream),
        connection: Connection,
        priority: i32,
    ) -> Result<Self, ClientError> {
        send.set_priority(priority).map_err(|_| {
            ClientError::Connect("set Iroh stream priority on a closed stream".into())
        })?;
        let reset_on_drop = Arc::new(AtomicBool::new(true));
        Ok(Self {
            io: Box::new(StreamIo {
                send,
                recv,
                reset_on_drop: reset_on_drop.clone(),
            }),
            connection,
            reset_on_drop,
        })
    }
}

/// Whether the host still answers on `connection`: a small request on a stream
/// of its own gets any outcome (even a refusal) within `timeout`. A probe that
/// cannot get a stream says nothing about the host (every stream the host
/// allows may be a healthy terminal), so it does not count as a failure.
async fn answers(connection: &Connection, token: &str, timeout: Duration) -> bool {
    let Ok(opened) = tokio::time::timeout(timeout, connection.open_bi()).await else {
        return true;
    };
    let Ok(stream) = opened
        .map_err(|e| ClientError::Connect(e.to_string()))
        .and_then(|streams| OpenedStream::new(streams, connection.clone(), 10))
    else {
        return false;
    };
    let probe = HttpRequest {
        method: "GET",
        path: "/health".into(),
        body: None,
        timeout: None,
        idempotency_key: None,
    };
    let exchange = exchange_over(
        stream.io,
        &probe,
        IROH_HOST,
        Some(token),
        DEFAULT_MAX_RESPONSE,
    );
    tokio::time::timeout(timeout, exchange).await.is_ok() && connection.close_reason().is_none()
}

impl std::fmt::Debug for IrohTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IrohTransport")
            .field("endpoint_id", &self.addr.id)
            .field("relay", &self.relay)
            .field("token", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl IrohTransport {
    /// A transport for the host at `addr`, authenticating with `token` and
    /// using `secret_key` as the stable local Iroh identity. The address and
    /// token are checked here, before anything is dialled.
    pub fn new(
        addr: iroh::EndpointAddr,
        token: impl Into<String>,
        relay: IrohRelay,
        secret_key: iroh::SecretKey,
    ) -> Result<Self, ClientError> {
        let token = token.into();
        if token.is_empty() {
            return Err(ClientError::InvalidCredential(
                "an Iroh control endpoint needs a bearer token",
            ));
        }
        check_bearer_token(&token)?;
        Self::build(addr, Some(token), relay, secret_key)
    }

    /// A transport for `addr` with an already checked `token`, or none.
    fn build(
        addr: iroh::EndpointAddr,
        token: Option<String>,
        relay: IrohRelay,
        secret_key: iroh::SecretKey,
    ) -> Result<Self, ClientError> {
        check_address(&addr, relay)?;
        Ok(Self {
            addr,
            secret_key,
            token,
            relay,
            #[cfg(feature = "iroh-test-relay")]
            trust_test_relay: false,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            max_response: DEFAULT_MAX_RESPONSE,
            probe_timeout: PROBE_TIMEOUT,
            session: Arc::new(tokio::sync::Mutex::new(Session::default())),
        })
    }

    /// Test only: accept the self-signed certificate of an in-process relay.
    #[cfg(feature = "iroh-test-relay")]
    #[must_use]
    pub fn trust_test_relay(mut self) -> Self {
        self.trust_test_relay = true;
        self
    }

    /// The host's endpoint id.
    pub fn endpoint_id(&self) -> iroh::EndpointId {
        self.addr.id
    }

    fn relay_mode(&self) -> iroh::endpoint::RelayMode {
        use iroh::endpoint::RelayMode;

        // Iroh probes every relay in its map, so the map holds only the relays
        // this address names.
        let relays = self.addr.relay_urls().cloned().collect::<iroh::RelayMap>();
        match self.relay {
            IrohRelay::FromAddress if !relays.is_empty() => RelayMode::Custom(relays),
            _ => RelayMode::Disabled,
        }
    }

    async fn bind(&self) -> Result<iroh::Endpoint, ClientError> {
        use iroh::endpoint::presets::Minimal;

        // `Minimal`, not the n0 preset: that would turn on n0 DNS lookup.
        let builder = iroh::Endpoint::builder(Minimal)
            .secret_key(self.secret_key.clone())
            .alpns(vec![IROH_CONTROL_ALPN.to_vec()])
            .relay_mode(self.relay_mode());
        #[cfg(feature = "iroh-test-relay")]
        let builder = if self.trust_test_relay {
            builder.ca_tls_config(iroh::tls::CaTlsConfig::insecure_skip_verify())
        } else {
            builder
        };
        builder
            .clear_address_lookup()
            .bind()
            .await
            .map_err(|e| ClientError::Connect(format!("bind Iroh client endpoint: {e}")))
    }

    /// The live connection, dialling one when there is none, the host closed
    /// the last one, or the machine slept since its last use.
    async fn connection(&self) -> Result<Connection, ClientError> {
        let mut session = self.session.lock().await;
        // Under the session lock, so a concurrent open cannot pick up the
        // stale connection.
        if note_use(&mut session.last_use)
            && let Some(stale) = session.connection.take()
        {
            stale.close(0u32.into(), b"client resumed from suspend");
        }
        if let Some(live) = session
            .connection
            .as_ref()
            .filter(|c| c.close_reason().is_none())
        {
            return Ok(live.clone());
        }
        session.connection = None;
        let endpoint = match &session.endpoint {
            Some(endpoint) => endpoint.clone(),
            None => {
                let endpoint = self.bind().await?;
                session.endpoint = Some(endpoint.clone());
                endpoint
            }
        };
        let connection = endpoint
            .connect(self.addr.clone(), IROH_CONTROL_ALPN)
            .await
            .map_err(|e| ClientError::Connect(format!("connect to Iroh control endpoint: {e}")))?;
        session.connection = Some(connection.clone());
        Ok(connection)
    }

    /// An exchange on `connection` timed out or failed. Its stream is already
    /// reset; check in the background (the caller's deadline has passed) whether
    /// the host still answers, and close the connection only when it does not.
    /// The next call dials afresh once the connection is closed.
    fn check_liveness(&self, connection: &Connection) {
        // Without a token this is `pair`'s single-use transport: it sends
        // nothing but the pairing request, and closes its connection on drop.
        let Some(token) = self.token.clone() else {
            return;
        };
        if connection.close_reason().is_some() {
            return;
        }
        let connection = connection.clone();
        let timeout = self.probe_timeout;
        tokio::spawn(async move {
            if !answers(&connection, &token, timeout).await {
                connection.close(0u32.into(), b"liveness probe failed");
            }
        });
    }

    /// Close `failed` and drop it from the cache if it is still the cached
    /// connection. A later call then dials afresh without waiting on a dial.
    fn forget(&self, failed: &Connection) {
        failed.close(0u32.into(), b"exchange failed");
        let Ok(mut session) = self.session.try_lock() else {
            return;
        };
        if session
            .connection
            .as_ref()
            .is_some_and(|c| c.stable_id() == failed.stable_id())
        {
            session.connection = None;
        }
    }

    /// One fresh bidirectional stream, and the connection it is on. A stream
    /// that cannot be opened on the cached connection gets one retry on a
    /// fresh connection: the host may have expired it a moment ago.
    async fn open_stream(
        &self,
        priority: i32,
        used_connection: &mut Option<Connection>,
    ) -> Result<OpenedStream, ClientError> {
        let open = async {
            let connection = self.connection().await?;
            *used_connection = Some(connection.clone());
            match connection.open_bi().await {
                Ok(streams) => return OpenedStream::new(streams, connection, priority),
                Err(_) => self.forget(&connection),
            }
            let connection = self.connection().await?;
            *used_connection = Some(connection.clone());
            let streams = connection
                .open_bi()
                .await
                .map_err(|e| ClientError::Connect(format!("open Iroh control stream: {e}")))?;
            OpenedStream::new(streams, connection, priority)
        };
        tokio::time::timeout(self.connect_timeout, open)
            .await
            .map_err(|_| {
                ClientError::Connect(format!("timed out after {:?}", self.connect_timeout))
            })?
    }

    async fn exchange(
        &self,
        req: HttpRequest,
        used_connection: &mut Option<Connection>,
    ) -> Result<HttpResponse, ClientError> {
        let stream = self
            .open_stream(StreamClass::Unary.priority(), used_connection)
            .await?;
        let result = exchange_over(
            stream.io,
            &req,
            IROH_HOST,
            self.token.as_deref(),
            self.max_response,
        )
        .await;
        if matches!(result, Err(ClientError::Transport(_))) {
            self.check_liveness(&stream.connection);
        }
        result
    }

    async fn open_ws(&self, path: String) -> Result<Box<dyn WsConnection>, ClientError> {
        let req = ws_request(IROH_HOST, &path, self.token.as_deref())?;
        let priority = StreamClass::for_websocket_path(&path).priority();
        let mut used_connection = None;
        let started = tokio::time::Instant::now();
        let handshake = async {
            let stream = self.open_stream(priority, &mut used_connection).await?;
            let result = ws_handshake(req, stream.io).await;
            match &result {
                // An open WebSocket ends with its own close handshake.
                Ok(Ok(_)) => stream.reset_on_drop.store(false, Ordering::Release),
                Err(ClientError::Connect(_)) => self.check_liveness(&stream.connection),
                Ok(Err(_)) | Err(_) => {}
            }
            result
        };
        let ws = match tokio::time::timeout(self.connect_timeout, handshake).await {
            Ok(result) => result?,
            Err(_) => {
                if let Some(connection) = used_connection.as_ref() {
                    self.check_liveness(connection);
                }
                return Err(ClientError::Connect(format!(
                    "timed out after {:?}",
                    self.connect_timeout
                )));
            }
        };
        let ws = match ws {
            Ok(ws) => ws,
            Err(refused) => {
                let budget = self.connect_timeout.saturating_sub(started.elapsed());
                return Err(refused.into_error(budget).await);
            }
        };
        // QUIC has its own idle timeout, but a host that stops answering
        // while the connection lingers is found by the same ping/read-idle
        // bound the TCP transport uses.
        Ok(Box::new(IrohWs {
            inner: ws_connection(ws, true),
            connection: used_connection
                .ok_or_else(|| ClientError::Connect("Iroh WebSocket has no connection".into()))?,
            session: self.session.clone(),
        }))
    }
}

impl Transport for IrohTransport {
    fn request(&self, req: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, ClientError>> {
        Box::pin(async move {
            let timeout = req.timeout.unwrap_or(self.request_timeout);
            let mut used_connection = None;
            match tokio::time::timeout(timeout, self.exchange(req, &mut used_connection)).await {
                Ok(result) => result,
                Err(_) => {
                    if let Some(connection) = used_connection.as_ref() {
                        self.check_liveness(connection);
                    }
                    Err(ClientError::RequestTimeout { timeout })
                }
            }
        })
    }

    fn websocket(&self, path: String) -> BoxFuture<'_, Result<Box<dyn WsConnection>, ClientError>> {
        Box::pin(self.open_ws(path))
    }

    fn sleep(&self, delay: Duration) -> BoxFuture<'_, ()> {
        Box::pin(tokio::time::sleep(delay))
    }
}

impl Drop for IrohTransport {
    fn drop(&mut self) {
        let session = self
            .session
            .try_lock()
            .ok()
            .map(|mut session| (session.connection.take(), session.endpoint.take()));
        let Some((connection, endpoint)) = session else {
            return;
        };
        if let Some(connection) = connection {
            connection.close(0u32.into(), b"client closed");
        }
        // Closing the endpoint is async; hand it to the runtime when there is
        // one. Without a runtime the endpoint's own drop releases the socket.
        if let Some(endpoint) = endpoint
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move { endpoint.close().await });
        }
    }
}

struct IrohWs {
    inner: Box<dyn WsConnection>,
    connection: Connection,
    session: Arc<tokio::sync::Mutex<Session>>,
}

impl WsConnection for IrohWs {
    fn recv(&mut self) -> BoxFuture<'_, WsIncoming> {
        Box::pin(async move {
            loop {
                tokio::select! {
                    incoming = self.inner.recv() => return incoming,
                    () = tokio::time::sleep(Duration::from_secs(1)) => {
                        let mut session = self.session.lock().await;
                        if note_use(&mut session.last_use)
                            && session.connection.as_ref().is_some_and(|cached| {
                                cached.stable_id() == self.connection.stable_id()
                            })
                        {
                            if let Some(stale) = session.connection.take() {
                                stale.close(0u32.into(), b"client resumed from suspend");
                            }
                            return WsIncoming::Closed {
                                clean: false,
                                reason: "client resumed from suspend".into(),
                            };
                        }
                    }
                }
            }
        })
    }

    fn send(&mut self, msg: WsOutgoing) -> BoxFuture<'_, Result<(), ClientError>> {
        Box::pin(async move {
            let mut session = self.session.lock().await;
            if note_use(&mut session.last_use)
                && session
                    .connection
                    .as_ref()
                    .is_some_and(|cached| cached.stable_id() == self.connection.stable_id())
            {
                if let Some(stale) = session.connection.take() {
                    stale.close(0u32.into(), b"client resumed from suspend");
                }
                return Err(ClientError::Transport(
                    "client resumed from suspend; reconnect the WebSocket".into(),
                ));
            }
            drop(session);
            self.inner.send(msg).await
        })
    }
}

/// An [`IrohTransport`] for `addr` as a shareable [`Transport`], using the
/// caller's stable local Iroh `secret_key`.
pub fn iroh_transport(
    addr: iroh::EndpointAddr,
    token: impl Into<String>,
    relay: IrohRelay,
    secret_key: iroh::SecretKey,
) -> Result<Arc<dyn Transport>, ClientError> {
    Ok(Arc::new(IrohTransport::new(
        addr, token, relay, secret_key,
    )?))
}

/// Redeem `invitation`'s single-use code over Iroh and return the control token,
/// whether it is `approved` yet, and the device policy it was issued with.
///
/// The code is the credential, so this sends `POST /v1/pair` without a bearer
/// and nothing else. `label` names the device in `thegn pair list`. The host
/// binds a device token to `secret_key`'s endpoint id: store the key with the
/// token and build the [`IrohTransport`] from both. Only the invitation's own
/// relays are dialled, and none when it names none.
///
/// An invalid invitation or code is refused before anything is dialled. After
/// a timeout or a lost connection the host may already have redeemed the code,
/// in which case a retry is refused and a new invitation is needed.
pub async fn pair(
    invitation: &Invitation,
    label: &str,
    secret_key: iroh::SecretKey,
) -> Result<PairedToken, ClientError> {
    let addr = endpoint_addr_for(invitation)
        .map_err(|e| ClientError::InvalidRequest(format!("pairing invitation: {e}")))?;
    let relay = if invitation.relay_urls.is_empty() {
        IrohRelay::Disabled
    } else {
        IrohRelay::FromAddress
    };
    let transport = IrohTransport::build(addr, None, relay, secret_key)?;
    pair_via(&transport, &invitation.code, label).await
}

/// Refuse an address the transport could not, or must not, dial: an
/// unspecified IP or port, a relay URL under [`IrohRelay::Disabled`] or one
/// that carries credentials, or a custom or unknown transport. At least one
/// dialable path must remain.
fn check_address(addr: &iroh::EndpointAddr, relay: IrohRelay) -> Result<(), ClientError> {
    let refuse = |why: &str| Err(ClientError::Connect(format!("Iroh control address: {why}")));
    let mut dialable = 0usize;
    for address in &addr.addrs {
        match address {
            TransportAddr::Ip(socket) if !socket.ip().is_unspecified() && socket.port() != 0 => {
                dialable += 1;
            }
            TransportAddr::Ip(_) => return refuse("a direct address needs a concrete IP and port"),
            TransportAddr::Relay(url) => {
                if relay == IrohRelay::Disabled {
                    return refuse("a relay URL is refused while relays are disabled");
                }
                if !url.username().is_empty() || url.password().is_some() || url.query().is_some() {
                    return refuse("relay URLs must not contain credentials");
                }
                dialable += 1;
            }
            _ => return refuse("custom and unknown address transports are refused"),
        }
    }
    if dialable == 0 {
        return refuse(match relay {
            IrohRelay::Disabled => "direct control needs an explicit IP socket address",
            IrohRelay::FromAddress => "needs a direct IP socket address or a relay URL",
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> iroh::EndpointId {
        iroh::SecretKey::from_bytes(&[7; 32]).public()
    }

    fn key() -> iroh::SecretKey {
        iroh::SecretKey::from_bytes(&[8; 32])
    }

    fn addr(parts: Vec<TransportAddr>) -> iroh::EndpointAddr {
        iroh::EndpointAddr::from_parts(id(), parts)
    }

    fn ip(s: &str) -> TransportAddr {
        TransportAddr::Ip(s.parse().unwrap())
    }

    fn relay(s: &str) -> TransportAddr {
        TransportAddr::Relay(s.parse().unwrap())
    }

    #[test]
    fn a_direct_address_is_accepted_and_needs_a_concrete_ip() {
        assert!(
            IrohTransport::new(
                addr(vec![ip("192.0.2.1:4000")]),
                "tgc1_a",
                IrohRelay::Disabled,
                key(),
            )
            .is_ok()
        );
        for bad in [vec![], vec![ip("0.0.0.0:4000")], vec![ip("192.0.2.1:0")]] {
            assert!(
                matches!(
                    IrohTransport::new(addr(bad.clone()), "tgc1_a", IrohRelay::Disabled, key()),
                    Err(ClientError::Connect(_))
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn relays_are_refused_unless_allowed_and_never_with_credentials() {
        let via_relay = || addr(vec![relay("https://relay.example./")]);
        assert!(matches!(
            IrohTransport::new(via_relay(), "tgc1_a", IrohRelay::Disabled, key()),
            Err(ClientError::Connect(m)) if m.contains("relays are disabled")
        ));
        let t = IrohTransport::new(via_relay(), "tgc1_a", IrohRelay::FromAddress, key()).unwrap();
        assert!(matches!(
            t.relay_mode(),
            iroh::endpoint::RelayMode::Custom(_)
        ));
        for secret in [
            "https://user:pw@relay.example./",
            "https://relay.example./?key=1",
        ] {
            assert!(matches!(
                IrohTransport::new(
                    addr(vec![relay(secret)]),
                    "tgc1_a",
                    IrohRelay::FromAddress,
                    key(),
                ),
                Err(ClientError::Connect(m)) if m.contains("credentials")
            ));
        }
        // A direct-only address under FromAddress still has relays off.
        let direct = IrohTransport::new(
            addr(vec![ip("192.0.2.1:4000")]),
            "tgc1_a",
            IrohRelay::FromAddress,
            key(),
        )
        .unwrap();
        assert!(matches!(
            direct.relay_mode(),
            iroh::endpoint::RelayMode::Disabled
        ));
    }

    #[test]
    fn the_token_is_required_checked_and_never_printed() {
        let a = || addr(vec![ip("192.0.2.1:4000")]);
        assert!(matches!(
            IrohTransport::new(a(), "", IrohRelay::Disabled, key()),
            Err(ClientError::InvalidCredential(_))
        ));
        assert!(matches!(
            IrohTransport::new(a(), "tgc1_a\r\nX: y", IrohRelay::Disabled, key()),
            Err(ClientError::InvalidCredential(_))
        ));
        let t = IrohTransport::new(a(), "tgc1_secret", IrohRelay::Disabled, key()).unwrap();
        assert!(!format!("{t:?}").contains("tgc1_secret"));
        assert_eq!(t.endpoint_id(), id());
    }

    #[test]
    fn stream_priorities_rank_attach_over_unary_over_events() {
        let priority = |path| StreamClass::for_websocket_path(path).priority();
        let unary = StreamClass::Unary.priority();
        // The path the client really attaches on, not a hand-written one.
        let attach = crate::stream::StreamTarget::Attach {
            session: "pane-1".into(),
            client_id: "gui".into(),
            kind: crate::AttachKind::Interactive,
            rows: 24,
            cols: 80,
        }
        .path(true);
        assert!(priority(&attach) > unary, "{attach}");
        assert!(unary > priority("/v1/events"));
        assert!(unary > priority("/v1/events?caps=x"));
        assert_eq!(priority("/v1/views"), unary);
        assert_eq!(priority("/v1/views?caps=x"), unary);
    }

    /// A host that answers every stream with `200 {}` and records each QUIC
    /// connection it accepted and each request's head.
    struct Host {
        endpoint: iroh::Endpoint,
        connections: Arc<std::sync::Mutex<Vec<Connection>>>,
        heads: Arc<std::sync::Mutex<Vec<String>>>,
        task: tokio::task::JoinHandle<()>,
    }

    async fn host() -> Host {
        use thegn_svc::control::iroh::bind_direct;
        use tokio::io::AsyncWriteExt as _;

        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret).unwrap();
        let endpoint = bind_direct(secret).await.unwrap();
        let connections = Arc::new(std::sync::Mutex::new(Vec::new()));
        let heads = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (ep, conns, seen) = (endpoint.clone(), connections.clone(), heads.clone());
        let task = tokio::spawn(async move {
            while let Some(incoming) = ep.accept().await {
                let Ok(connection) = incoming.await else {
                    continue;
                };
                conns.lock().unwrap().push(connection.clone());
                let seen = seen.clone();
                tokio::spawn(async move {
                    while let Ok((mut send, mut recv)) = connection.accept_bi().await {
                        let seen = seen.clone();
                        tokio::spawn(async move {
                            let mut head = Vec::new();
                            let mut buf = [0u8; 1024];
                            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                                match recv.read(&mut buf).await {
                                    Ok(Some(n)) if n > 0 => head.extend_from_slice(&buf[..n]),
                                    _ => return,
                                }
                            }
                            seen.lock()
                                .unwrap()
                                .push(String::from_utf8_lossy(&head).into_owned());
                            let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                            send.write_all(reply).await.unwrap();
                            send.shutdown().await.unwrap();
                        });
                    }
                });
            }
        });
        Host {
            endpoint,
            connections,
            heads,
            task,
        }
    }

    /// The request head on a host-side stream, or `None` if it ended first.
    async fn read_head(recv: &mut RecvStream) -> Option<String> {
        let mut head = Vec::new();
        let mut buf = [0u8; 1024];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            match recv.read(&mut buf).await {
                Ok(Some(n)) if n > 0 => head.extend_from_slice(&buf[..n]),
                _ => return None,
            }
        }
        Some(String::from_utf8_lossy(&head).into_owned())
    }

    /// The `101` answer to the WebSocket upgrade request `head`.
    fn upgrade_response(head: &str) -> String {
        let key = head
            .lines()
            .find_map(|line| {
                line.strip_prefix("Sec-WebSocket-Key: ")
                    .or_else(|| line.strip_prefix("sec-websocket-key: "))
            })
            .unwrap_or("")
            .trim();
        let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
        format!(
            "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        )
    }

    fn get() -> HttpRequest {
        HttpRequest {
            method: "GET",
            path: "/v1/sessions".into(),
            body: None,
            timeout: Some(Duration::from_secs(5)),
            idempotency_key: None,
        }
    }

    #[tokio::test]
    async fn requests_share_one_connection_and_a_closed_one_is_redialled() {
        let host = host().await;
        let addr = thegn_svc::control::iroh::direct_address(&host.endpoint).unwrap();
        let t = IrohTransport::new(addr, "tgc1_secret", IrohRelay::Disabled, key()).unwrap();

        for _ in 0..3 {
            assert_eq!(t.request(get()).await.unwrap().status, 200);
        }
        assert_eq!(
            host.connections.lock().unwrap().len(),
            1,
            "every request rides the one persistent connection"
        );
        for head in host.heads.lock().unwrap().iter() {
            assert!(head.contains("Authorization: Bearer tgc1_secret"), "{head}");
            assert!(head.contains("Host: thegn-iroh"), "{head}");
        }

        // The host expires the connection (as its idle timer does). The next
        // request dials a fresh one instead of failing.
        let first = host.connections.lock().unwrap()[0].clone();
        first.close(0u32.into(), b"idle control connection");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(t.request(get()).await.unwrap().status, 200);
        assert_eq!(t.request(get()).await.unwrap().status, 200);
        assert_eq!(host.connections.lock().unwrap().len(), 2);

        drop(t);
        host.task.abort();
        host.endpoint.close().await;
    }

    #[tokio::test]
    async fn a_resume_from_suspend_dials_a_fresh_connection() {
        let host = host().await;
        let addr = thegn_svc::control::iroh::direct_address(&host.endpoint).unwrap();
        let t = IrohTransport::new(addr, "tgc1_secret", IrohRelay::Disabled, key()).unwrap();
        for _ in 0..2 {
            assert_eq!(t.request(get()).await.unwrap().status, 200);
        }
        assert_eq!(host.connections.lock().unwrap().len(), 1);

        // Move the recorded wall clock back, as if the machine had slept since.
        let stale = {
            let mut session = t.session.lock().await;
            session.last_use.as_mut().unwrap().wall -= Duration::from_secs(60);
            session.connection.clone().unwrap()
        };
        assert!(stale.close_reason().is_none());
        assert_eq!(t.request(get()).await.unwrap().status, 200);
        assert_eq!(
            host.connections.lock().unwrap().len(),
            2,
            "a resume must not reuse the connection from before the suspend"
        );
        assert!(stale.close_reason().is_some());

        // The wake is consumed: the fresh connection is shared again.
        assert_eq!(t.request(get()).await.unwrap().status, 200);
        assert_eq!(host.connections.lock().unwrap().len(), 2);

        drop(t);
        host.task.abort();
        host.endpoint.close().await;
    }

    #[tokio::test]
    async fn pairing_sends_one_request_without_a_bearer() {
        let host = host().await;
        let addr = thegn_svc::control::iroh::direct_address(&host.endpoint).unwrap();
        let mut invitation = Invitation {
            endpoint_id: addr.id.to_string(),
            addresses: addr.ip_addrs().copied().collect(),
            relay_urls: Vec::new(),
            code: "tgc1_not-a-pairing-code".into(),
            label: String::new(),
        };
        assert!(pair(&invitation, "phone", key()).await.is_err());
        assert!(
            host.connections.lock().unwrap().is_empty(),
            "a malformed code is refused before dialling"
        );

        invitation.code = format!("tgp1_{}_{}", "a".repeat(8), "b".repeat(64));
        // `relay_urls` is public: a disallowed relay added after parsing is
        // refused locally, even with a direct address beside it.
        for bad in [
            "http://relay.example/",
            "https://relay.example/#fragment",
            "https://user:secret@relay.example/",
            "https://relay.example/?token=secret",
        ] {
            invitation.relay_urls = vec![bad.into()];
            assert!(
                matches!(
                    pair(&invitation, "phone", key()).await,
                    Err(ClientError::InvalidRequest(m))
                        if m.contains("relay URL at index 0") && !m.contains("secret")
                ),
                "{bad}"
            );
        }
        assert!(
            host.connections.lock().unwrap().is_empty(),
            "a disallowed relay is refused before dialling"
        );
        invitation.relay_urls.clear();

        // The fake host answers `{}`, which carries no token.
        assert!(matches!(
            pair(&invitation, "phone", key()).await,
            Err(ClientError::InvalidResponse(_))
        ));
        let heads = host.heads.lock().unwrap().clone();
        assert_eq!(heads.len(), 1, "{heads:?}");
        assert!(heads[0].starts_with("POST /v1/pair "), "{}", heads[0]);
        assert!(
            !heads[0].to_ascii_lowercase().contains("authorization"),
            "{}",
            heads[0]
        );

        host.task.abort();
        host.endpoint.close().await;
    }

    #[tokio::test]
    async fn deadline_expiring_while_waiting_for_session_keeps_the_live_connection() {
        let host = host().await;
        let addr = thegn_svc::control::iroh::direct_address(&host.endpoint).unwrap();
        let t =
            Arc::new(IrohTransport::new(addr, "tgc1_secret", IrohRelay::Disabled, key()).unwrap());
        assert_eq!(t.request(get()).await.unwrap().status, 200);
        let old_id = t
            .session
            .lock()
            .await
            .connection
            .as_ref()
            .unwrap()
            .stable_id();
        let guard = t.session.lock().await;
        let mut req = get();
        req.timeout = Some(Duration::from_millis(20));
        let start = tokio::time::Instant::now();
        let result = t.request(req).await;
        assert!(matches!(result, Err(ClientError::RequestTimeout { .. })));
        assert!(start.elapsed() < Duration::from_millis(100));
        drop(guard);
        assert_eq!(
            t.session
                .lock()
                .await
                .connection
                .as_ref()
                .unwrap()
                .stable_id(),
            old_id,
            "a request that never acquired the session must not clear its connection"
        );
        host.task.abort();
        host.endpoint.close().await;
    }

    #[tokio::test]
    async fn an_old_timed_out_exchange_cannot_clear_a_replacement_connection() {
        let host = host().await;
        let addr = thegn_svc::control::iroh::direct_address(&host.endpoint).unwrap();
        let t = IrohTransport::new(addr, "tgc1_secret", IrohRelay::Disabled, key()).unwrap();
        assert_eq!(t.request(get()).await.unwrap().status, 200);
        let old = t.session.lock().await.connection.as_ref().unwrap().clone();
        t.session.lock().await.connection = None;
        assert_eq!(t.request(get()).await.unwrap().status, 200);
        let replacement_id = t
            .session
            .lock()
            .await
            .connection
            .as_ref()
            .unwrap()
            .stable_id();
        t.forget(&old);
        assert_eq!(
            t.session
                .lock()
                .await
                .connection
                .as_ref()
                .unwrap()
                .stable_id(),
            replacement_id
        );
        host.task.abort();
        host.endpoint.close().await;
    }

    #[tokio::test]
    async fn an_unanswered_liveness_probe_redials_after_a_timed_out_upgrade() {
        use tokio::io::AsyncWriteExt as _;

        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret).unwrap();
        let endpoint = thegn_svc::control::iroh::bind_direct(secret).await.unwrap();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (ep, accepted_count) = (endpoint.clone(), accepted.clone());
        let task = tokio::spawn(async move {
            while let Some(incoming) = ep.accept().await {
                let Ok(connection) = incoming.await else {
                    continue;
                };
                accepted_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let count = accepted_count.clone();
                tokio::spawn(async move {
                    while let Ok((mut send, mut recv)) = connection.accept_bi().await {
                        let count = count.clone();
                        tokio::spawn(async move {
                            let Some(head) = read_head(&mut recv).await else {
                                return;
                            };
                            if count.load(std::sync::atomic::Ordering::SeqCst) == 1 {
                                // The first connection never answers anything,
                                // the liveness probe included.
                                std::future::pending::<()>().await;
                            }
                            let response = upgrade_response(&head);
                            send.write_all(response.as_bytes()).await.unwrap();
                            send.shutdown().await.unwrap();
                        });
                    }
                });
            }
        });
        let addr = thegn_svc::control::iroh::direct_address(&endpoint).unwrap();
        let mut t = IrohTransport::new(addr, "tgc1_secret", IrohRelay::Disabled, key()).unwrap();
        t.connect_timeout = Duration::from_millis(500);
        t.probe_timeout = Duration::from_millis(200);
        assert!(matches!(
            t.websocket("/v1/views".into()).await,
            Err(ClientError::Connect(message)) if message.contains("timed out")
        ));
        let dead = t.session.lock().await.connection.clone().unwrap();
        tokio::time::timeout(Duration::from_secs(5), dead.closed())
            .await
            .expect("an unanswered probe closes the connection");
        assert!(t.websocket("/v1/views".into()).await.is_ok());
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 2);
        task.abort();
        endpoint.close().await;
    }

    #[tokio::test]
    async fn an_established_websocket_detects_resume_and_reconnects() {
        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret).unwrap();
        let endpoint = thegn_svc::control::iroh::bind_direct(secret).await.unwrap();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (ep, accepted_count) = (endpoint.clone(), accepted.clone());
        let task = tokio::spawn(async move {
            while let Some(incoming) = ep.accept().await {
                let Ok(connection) = incoming.await else {
                    continue;
                };
                accepted_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    while let Ok((mut send, mut recv)) = connection.accept_bi().await {
                        tokio::spawn(async move {
                            let mut head = Vec::new();
                            let mut buf = [0u8; 1024];
                            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                                match recv.read(&mut buf).await {
                                    Ok(Some(n)) if n > 0 => head.extend_from_slice(&buf[..n]),
                                    _ => return,
                                }
                            }
                            let text = String::from_utf8_lossy(&head);
                            let key = text
                                .lines()
                                .find_map(|line| {
                                    line.strip_prefix("Sec-WebSocket-Key: ")
                                        .or_else(|| line.strip_prefix("sec-websocket-key: "))
                                })
                                .unwrap_or("")
                                .trim();
                            let accept =
                                tokio_tungstenite::tungstenite::handshake::derive_accept_key(
                                    key.as_bytes(),
                                );
                            let response = format!(
                                "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                            );
                            if send.write_all(response.as_bytes()).await.is_err() {
                                return;
                            }
                            // Hold the socket open: dropping `send` would end it.
                            while let Ok(Some(_)) = recv.read(&mut buf).await {}
                        });
                    }
                });
            }
        });
        let addr = thegn_svc::control::iroh::direct_address(&endpoint).unwrap();
        let t = IrohTransport::new(addr, "tgc1_secret", IrohRelay::Disabled, key()).unwrap();
        let mut ws = t.websocket("/v1/views".into()).await.unwrap();
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 1);

        t.session.lock().await.last_use.as_mut().unwrap().wall -= Duration::from_secs(60);
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), ws.recv()).await.unwrap(),
            WsIncoming::Closed { reason, .. } if reason.contains("resumed from suspend")
        ));
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 1);

        let _replacement = t.websocket("/v1/views".into()).await.unwrap();
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 2);
        task.abort();
        endpoint.close().await;
    }

    /// A stalled request and a stalled WebSocket upgrade each reset only their
    /// own stream: the attach stream opened before them still delivers output,
    /// on the one connection the host ever accepted.
    #[tokio::test]
    async fn a_timed_out_exchange_keeps_the_attach_stream_on_the_same_connection() {
        use crate::transport::WsIncoming;
        use tokio::io::AsyncWriteExt as _;

        let wait = Duration::from_secs(5);
        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret).unwrap();
        let endpoint = thegn_svc::control::iroh::bind_direct(secret).await.unwrap();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // One permit lets the attach stream send one more frame.
        let output = Arc::new(tokio::sync::Semaphore::new(0));
        // Whether each stalled stream ended in a reset (not a clean finish).
        let (reset_tx, mut resets) = tokio::sync::mpsc::unbounded_channel();
        let (ep, accepted_count, attach_output) =
            (endpoint.clone(), accepted.clone(), output.clone());
        let task = tokio::spawn(async move {
            while let Some(incoming) = ep.accept().await {
                let Ok(connection) = incoming.await else {
                    continue;
                };
                accepted_count.fetch_add(1, Ordering::SeqCst);
                let (output, reset_tx) = (attach_output.clone(), reset_tx.clone());
                tokio::spawn(async move {
                    while let Ok((mut send, mut recv)) = connection.accept_bi().await {
                        let (output, reset_tx) = (output.clone(), reset_tx.clone());
                        tokio::spawn(async move {
                            let Some(head) = read_head(&mut recv).await else {
                                return;
                            };
                            if head.starts_with("GET /v1/attach/stalled ")
                                || head.starts_with("GET /v1/stalled ")
                            {
                                let mut buf = [0u8; 16];
                                let ended = recv.read(&mut buf).await;
                                reset_tx.send(ended.is_err()).unwrap();
                            } else if head.starts_with("GET /v1/attach/") {
                                let upgrade = upgrade_response(&head);
                                send.write_all(upgrade.as_bytes()).await.unwrap();
                                loop {
                                    output.acquire().await.unwrap().forget();
                                    // One unmasked text frame.
                                    if send.write_all(b"\x81\x06output").await.is_err() {
                                        return;
                                    }
                                }
                            } else {
                                let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                                send.write_all(reply).await.unwrap();
                                send.shutdown().await.unwrap();
                            }
                        });
                    }
                });
            }
        });
        let addr = thegn_svc::control::iroh::direct_address(&endpoint).unwrap();
        let mut t = IrohTransport::new(addr, "tgc1_secret", IrohRelay::Disabled, key()).unwrap();
        let mut attach = t.websocket("/v1/attach/pane-1".into()).await.unwrap();
        let connection = t.session.lock().await.connection.clone().unwrap();

        let mut stalled = get();
        stalled.path = "/v1/stalled".into();
        stalled.timeout = Some(Duration::from_millis(500));
        assert!(matches!(
            t.request(stalled).await,
            Err(ClientError::RequestTimeout { .. })
        ));
        t.connect_timeout = Duration::from_millis(500);
        assert!(matches!(
            t.websocket("/v1/attach/stalled".into()).await,
            Err(ClientError::Connect(message)) if message.contains("timed out")
        ));
        for _ in 0..2 {
            let reset = tokio::time::timeout(wait, resets.recv()).await.unwrap();
            assert_eq!(reset, Some(true), "a timed-out exchange resets its stream");
        }
        assert!(
            answers(&connection, "tgc1_secret", wait).await,
            "the probe finds the host alive"
        );

        output.add_permits(1);
        assert_eq!(
            tokio::time::timeout(wait, attach.recv()).await.unwrap(),
            WsIncoming::Text("output".into())
        );
        assert_eq!(t.request(get()).await.unwrap().status, 200);
        assert!(connection.close_reason().is_none());
        assert_eq!(accepted.load(Ordering::SeqCst), 1);

        drop(attach);
        drop(t);
        task.abort();
        endpoint.close().await;
    }
}
