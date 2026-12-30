//! The native transport: tokio + tokio-tungstenite over the daemon's unix
//! socket / Windows named pipe, or TCP with a bearer token (over TLS for an
//! `https://` origin, with the `tls` feature).
//!
//! Mirrors `thegn_svc::control::client`: the WebSocket handshake is a manual
//! upgrade request over an already-connected stream (`client_async_with_config`),
//! so a unix socket and a TCP socket take the same path, and message size is
//! capped at the largest legal control frame. Remote (TCP) connections are
//! pinged and must show inbound traffic within a read-idle window, since a
//! half-open TCP connection never reports EOF; the unix socket relies on EOF.
//!
//! Requires a tokio runtime with the `net` and `time` drivers to be current
//! when the futures are polled.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures::channel::oneshot;
use futures::{SinkExt as _, StreamExt as _};
use thegn_proto::client_timeouts;
use thegn_proto::control_wire::MAX_WIRE_FRAME;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::{self, Message};

use crate::client::Endpoint;
use crate::error::ClientError;
use crate::http::{
    decode_framed_response, decode_response, encode_request, error_for, partial_body,
};
use crate::platform::{WebOrigin, check_bearer_token};
use crate::transport::{
    BoxFuture, HttpRequest, HttpResponse, Transport, WsConnection, WsIncoming, WsOutgoing,
};

/// Default connect (and handshake) bound.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = client_timeouts::CONNECT;
/// Default bound on one whole HTTP exchange.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = client_timeouts::REQUEST;
/// Default cap on one HTTP response.
pub const DEFAULT_MAX_RESPONSE: usize = 8 * 1024 * 1024;
/// Remote liveness: ping this often…
const PING_EVERY: Duration = client_timeouts::PING_EVERY;
/// …and give up when nothing arrives for this long.
const READ_IDLE: Duration = client_timeouts::READ_IDLE;
/// Cap on the body read from a refused WebSocket upgrade (the daemon's error
/// envelope is far smaller).
const MAX_REFUSAL_BODY: usize = 64 * 1024;
/// How long to wait for the rest of that body, within what is left of the
/// connect bound.
const REFUSAL_BODY_WAIT: Duration = Duration::from_secs(2);

pub(super) trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
pub(super) type BoxIo = Box<dyn Io>;

/// Why a plaintext connection to a non-loopback daemon is refused, naming the
/// opt-in that overrides it. A refusal that did not say how to proceed was the
/// whole M13 regression: the owner could not tell that a switch existed.
pub const PLAINTEXT_REFUSED: &str = "plaintext http:// to a non-loopback daemon is refused by default (the token and every keystroke would cross the network unencrypted); use an SSH forward or a unix socket, or on a trusted private network (tailnet, WireGuard) opt in with TransportOptions::allow_plaintext_remote, the GUI's --allow-plaintext-remote, or THEGN_ALLOW_PLAINTEXT_REMOTE=1";

/// Opens the byte stream a request or WebSocket rides on, in place of dialling
/// the endpoint (see [`NativeTransport::with_in_process_dialer`]).
#[derive(Clone)]
struct Dialer(
    Arc<dyn Fn() -> BoxFuture<'static, Result<tokio::io::DuplexStream, ClientError>> + Send + Sync>,
);

impl std::fmt::Debug for Dialer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Dialer")
    }
}

/// The native [`Transport`].
#[derive(Debug, Clone)]
pub struct NativeTransport {
    endpoint: Endpoint,
    dialer: Option<Dialer>,
    allow_plaintext_non_loopback: bool,
    /// A test CA's configuration, in place of the bundled roots.
    #[cfg(all(test, feature = "tls"))]
    pub(super) tls_config: Option<Arc<tokio_rustls::rustls::ClientConfig>>,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub max_response: usize,
}

impl NativeTransport {
    pub fn new(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            dialer: None,
            allow_plaintext_non_loopback: false,
            #[cfg(all(test, feature = "tls"))]
            tls_config: None,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            max_response: DEFAULT_MAX_RESPONSE,
        }
    }

    /// Reach a daemon in the same process: every connection (HTTP or
    /// WebSocket) takes its byte stream from `dial` instead of dialling the
    /// endpoint, which then only supplies the `Host` header and the bearer
    /// token. Used by the conformance suite for its in-process transport.
    /// Not part of the supported embedding API.
    #[doc(hidden)]
    #[must_use]
    pub fn with_in_process_dialer<F>(mut self, dial: F) -> Self
    where
        F: Fn() -> BoxFuture<'static, Result<tokio::io::DuplexStream, ClientError>>
            + Send
            + Sync
            + 'static,
    {
        self.dialer = Some(Dialer(Arc::new(dial)));
        self
    }

    /// Opt in to sending the bearer token over plaintext to a trusted private
    /// network (for example a tailnet). The connection is not encrypted; use
    /// an SSH forward when that risk is not acceptable.
    #[must_use]
    pub fn allow_plaintext_non_loopback(mut self) -> Self {
        self.allow_plaintext_non_loopback = true;
        self
    }

    /// The `Host` header value (and the authority of the WebSocket URL).
    fn host(&self) -> String {
        match &self.endpoint {
            Endpoint::Unix(_) | Endpoint::Pipe(_) => "localhost".into(),
            Endpoint::Tcp { addr, .. } => addr.clone(),
            Endpoint::Web { origin, .. } => WebOrigin::parse(origin)
                .map(|o| o.authority().to_owned())
                .unwrap_or_else(|_| origin.clone()),
        }
    }

    fn token(&self) -> Option<&str> {
        match &self.endpoint {
            Endpoint::Unix(_) | Endpoint::Pipe(_) => None,
            Endpoint::Tcp { token, .. } => Some(token),
            // An empty web token is the unauthenticated pairing endpoint.
            Endpoint::Web { token, .. } => (!token.is_empty()).then_some(token.as_str()),
        }
    }

    /// The token, once it is known to be safe to put in a header. Every path
    /// that writes it (HTTP and the WebSocket upgrade) goes through here, so
    /// a token with a line break is refused before anything is dialled.
    fn checked_token(&self) -> Result<Option<&str>, ClientError> {
        let token = self.token();
        if let Some(t) = token {
            check_bearer_token(t)?;
        }
        Ok(token)
    }

    /// Whether this is a network peer (pinged, read-idle bounded).
    fn remote(&self) -> bool {
        !matches!(self.endpoint, Endpoint::Unix(_) | Endpoint::Pipe(_))
    }

    /// The TCP address for a web origin the policy allows. A build without the
    /// `tls` feature refuses `https://` rather than sending it in clear.
    fn web_addr(origin: &str, allow_plaintext_non_loopback: bool) -> Result<String, ClientError> {
        let origin = WebOrigin::parse(origin)?;
        if origin.secure() {
            if !super::NATIVE_TLS {
                return Err(ClientError::Unsupported(
                    "https:// origins in this build of the native transport (no TLS; use http:// on a trusted link)",
                ));
            }
        } else if !origin.is_loopback() && !allow_plaintext_non_loopback {
            return Err(ClientError::Unsupported(PLAINTEXT_REFUSED));
        }
        Ok(origin.tcp_addr())
    }

    fn tcp_addr(addr: &str, allow_plaintext_non_loopback: bool) -> Result<(), ClientError> {
        let origin = format!("http://{addr}");
        Self::web_addr(&origin, allow_plaintext_non_loopback).map(|_| ())
    }

    async fn dial(&self) -> Result<BoxIo, ClientError> {
        let dial = async {
            if let Some(dialer) = &self.dialer {
                return Ok(Box::new((dialer.0)().await?) as BoxIo);
            }
            match &self.endpoint {
                Endpoint::Unix(path) => dial_unix(path).await,
                Endpoint::Pipe(name) => dial_pipe(name).await,
                Endpoint::Tcp { addr, .. } => {
                    Self::tcp_addr(addr, self.allow_plaintext_non_loopback)?;
                    dial_tcp(addr).await
                }
                Endpoint::Web { origin, .. } => {
                    let addr = Self::web_addr(origin, self.allow_plaintext_non_loopback)?;
                    self.secure(origin, dial_tcp(&addr).await?).await
                }
            }
        };
        tokio::time::timeout(self.connect_timeout, dial)
            .await
            .map_err(|_| {
                ClientError::Connect(format!("timed out after {:?}", self.connect_timeout))
            })?
    }

    /// Wrap `io` in TLS when `origin` is `https://`; plaintext passes through
    /// ([`Self::web_addr`] has already applied the plaintext policy).
    #[cfg(feature = "tls")]
    async fn secure(&self, origin: &str, io: BoxIo) -> Result<BoxIo, ClientError> {
        let origin = WebOrigin::parse(origin)?;
        if !origin.secure() {
            return Ok(io);
        }
        #[cfg(test)]
        if let Some(config) = &self.tls_config {
            return super::tls::connect(io, &origin, config.clone()).await;
        }
        super::tls::connect(io, &origin, super::tls::default_config()?).await
    }

    /// Without the `tls` feature [`Self::web_addr`] refused `https://` already.
    #[cfg(not(feature = "tls"))]
    async fn secure(&self, _origin: &str, io: BoxIo) -> Result<BoxIo, ClientError> {
        Ok(io)
    }

    async fn exchange(&self, req: HttpRequest) -> Result<HttpResponse, ClientError> {
        let token = self.checked_token()?;
        let io = self.dial().await?;
        exchange_over(io, &req, &self.host(), token, self.max_response).await
    }

    async fn open_ws(&self, path: String) -> Result<Box<dyn WsConnection>, ClientError> {
        let token = self.checked_token()?;
        let req = ws_request(&self.host(), &path, token)?;
        let started = Instant::now();
        let handshake = async {
            let io = self.dial().await?;
            ws_handshake(req, io).await
        };
        let ws = tokio::time::timeout(self.connect_timeout, handshake)
            .await
            .map_err(|_| {
                ClientError::Connect(format!("timed out after {:?}", self.connect_timeout))
            })??;
        match ws {
            Ok(ws) => Ok(ws_connection(ws, self.remote())),
            Err(refused) => {
                let budget = self.connect_timeout.saturating_sub(started.elapsed());
                Err(refused.into_error(budget).await)
            }
        }
    }
}

/// One `Connection: close` HTTP exchange over an already-connected stream:
/// write the request, read to EOF (at most `max_response` bytes), decode.
pub(super) async fn exchange_over(
    mut io: BoxIo,
    req: &HttpRequest,
    host: &str,
    token: Option<&str>,
    max_response: usize,
) -> Result<HttpResponse, ClientError> {
    let bytes = encode_request(req, host, token)?;
    io.write_all(&bytes)
        .await
        .map_err(|e| ClientError::Transport(format!("send request: {e}")))?;
    // A TLS stream may still hold the last record when `write_all` returns.
    io.flush()
        .await
        .map_err(|e| ClientError::Transport(format!("send request: {e}")))?;
    let mut raw = Vec::new();
    let cap = max_response as u64 + 1;
    let read = (&mut io).take(cap).read_to_end(&mut raw).await;
    if raw.len() > max_response {
        return Err(ClientError::InvalidResponse(format!(
            "response exceeds {max_response} bytes"
        )));
    }
    if let Err(e) = read {
        // A TLS peer may close TCP without a `close_notify`, which rustls
        // reports as an error after the data. The reply still counts when its
        // own framing shows it is whole; anything else may be truncated.
        return decode_framed_response(&raw)
            .ok_or_else(|| ClientError::Transport(format!("read response: {e}")));
    }
    decode_response(&raw)
}

/// The WebSocket upgrade request for `path` on `host`, with the bearer token
/// when there is one (already checked by the caller).
pub(super) fn ws_request(
    host: &str,
    path: &str,
    token: Option<&str>,
) -> Result<tungstenite::http::Request<()>, ClientError> {
    let mut req = tungstenite::http::Request::builder()
        .method("GET")
        .uri(format!("ws://{host}{path}"))
        .header("Host", host)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header(
            "Sec-WebSocket-Key",
            tungstenite::handshake::client::generate_key(),
        );
    if let Some(token) = token {
        req = req.header("Authorization", format!("Bearer {token}"));
    }
    req.body(())
        .map_err(|e| ClientError::Connect(format!("build websocket request: {e}")))
}

/// A stream lent to the upgrade: dropping it hands the stream back through
/// `back` while the lender still listens. tungstenite drops its stream when an
/// upgrade is refused, having read only the part of the body that arrived with
/// the headers; this is how the rest is still read.
struct Lent {
    io: BoxIo,
    back: Option<oneshot::Sender<BoxIo>>,
}

impl Drop for Lent {
    fn drop(&mut self) {
        if let Some(back) = self.back.take() {
            let io = std::mem::replace(&mut self.io, Box::new(tokio::io::empty()));
            // After a successful upgrade nobody listens: the stream closes here.
            drop(back.send(io));
        }
    }
}

impl AsyncRead for Lent {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for Lent {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// Run the client upgrade over `io`. A refused upgrade is not a connect failure:
/// it comes back as the inner error. The caller bounds this future by its
/// connect timeout, then reads the refusal outside that bound (with
/// [`RefusedUpgrade::into_error`]), so a slow body cannot cost the status.
pub(super) async fn ws_handshake(
    req: tungstenite::http::Request<()>,
    io: BoxIo,
) -> Result<Result<tokio_tungstenite::WebSocketStream<BoxIo>, RefusedUpgrade>, ClientError> {
    let (back, mut returned) = oneshot::channel();
    let lent: BoxIo = Box::new(Lent {
        io,
        back: Some(back),
    });
    match tokio_tungstenite::client_async_with_config(req, lent, Some(ws_config())).await {
        Ok((ws, _)) => Ok(Ok(ws)),
        Err(tungstenite::Error::Http(resp)) => Ok(Err(RefusedUpgrade {
            resp,
            io: returned.try_recv().ok().flatten(),
        })),
        Err(other) => Err(ClientError::Connect(format!(
            "websocket handshake: {other}"
        ))),
    }
}

/// The daemon's HTTP answer to a refused upgrade. `resp` carries the body bytes
/// that arrived with the headers; the rest is still to be read from `io`.
pub(super) struct RefusedUpgrade {
    resp: Box<tungstenite::http::Response<Option<Vec<u8>>>>,
    io: Option<BoxIo>,
}

impl RefusedUpgrade {
    /// The daemon's HTTP error (its status, stable code and message, as for an
    /// ordinary call). Reads at most `MAX_REFUSAL_BODY` bytes, for at most
    /// `budget` (what is left of the connect timeout) and `REFUSAL_BODY_WAIT`.
    /// Whatever cuts the body short, the status stands; but an incomplete body
    /// is only text, never a source of the stable code.
    pub(super) async fn into_error(self, budget: Duration) -> ClientError {
        let Self { resp, io } = self;
        let header = |name: &str| resp.headers().get(name).and_then(|v| v.to_str().ok());
        // An unreadable length can never be satisfied: the body stays incomplete.
        let length =
            header("content-length").map(|v| v.trim().parse::<usize>().unwrap_or(usize::MAX));
        let chunked = header("transfer-encoding").is_some_and(|v| {
            v.split(',')
                .any(|v| v.trim().eq_ignore_ascii_case("chunked"))
        });
        let status = resp.status().as_u16();
        let mut raw = resp.into_body().unwrap_or_default();
        raw.truncate(MAX_REFUSAL_BODY);
        let mut eof = false;
        if let Some(mut io) = io {
            let rest = async {
                let mut buf = [0; 4096];
                while raw.len() < MAX_REFUSAL_BODY && !partial_body(&raw, length, chunked).1 {
                    let room = buf.len().min(MAX_REFUSAL_BODY - raw.len());
                    match io.read(&mut buf[..room]).await {
                        Ok(0) => return true,
                        Ok(n) => raw.extend_from_slice(&buf[..n]),
                        Err(_) => return false,
                    }
                }
                false
            };
            // A timeout keeps what arrived so far.
            eof = tokio::time::timeout(budget.min(REFUSAL_BODY_WAIT), rest)
                .await
                .unwrap_or(false);
        }
        let (body, framed) = partial_body(&raw, length, chunked);
        // Without framing, a clean EOF is what ends the body.
        if framed || (eof && length.is_none() && !chunked) {
            return error_for(&HttpResponse { status, body });
        }
        ClientError::Http {
            status,
            code: None,
            message: String::from_utf8_lossy(&body).trim().to_string(),
        }
    }
}

/// Wrap an upgraded stream; a `remote` peer is pinged and read-idle bounded.
pub(super) fn ws_connection(
    ws: tokio_tungstenite::WebSocketStream<BoxIo>,
    remote: bool,
) -> Box<dyn WsConnection> {
    let liveness = remote.then(|| Liveness {
        next_ping: Instant::now() + PING_EVERY,
        idle_deadline: Instant::now() + READ_IDLE,
    });
    Box::new(NativeWs { ws, liveness })
}

async fn dial_tcp(addr: &str) -> Result<BoxIo, ClientError> {
    // Enable OS keepalive before connect and disable Nagle on the connected
    // stream; unix-domain sockets keep their existing EOF-based idle behavior.
    let addresses = tokio::net::lookup_host(addr)
        .await
        .map_err(|e| ClientError::Connect(format!("{addr}: {e}")))?;
    let mut last_error = None;
    for address in addresses {
        let socket = if address.is_ipv4() {
            tokio::net::TcpSocket::new_v4()
        } else {
            tokio::net::TcpSocket::new_v6()
        }
        .map_err(|e| ClientError::Connect(format!("{addr}: {e}")))?;
        socket
            .set_keepalive(true)
            .map_err(|e| ClientError::Connect(format!("{addr}: {e}")))?;
        match socket.connect(address).await {
            Ok(stream) => {
                stream
                    .set_nodelay(true)
                    .map_err(|e| ClientError::Connect(format!("{addr}: {e}")))?;
                return Ok(Box::new(stream) as BoxIo);
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(ClientError::Connect(format!(
        "{addr}: {}",
        last_error
            .map(|error| error.to_string())
            .unwrap_or_else(|| "address resolved to no endpoints".to_owned())
    )))
}

/// Dial the daemon's unix socket, then check who answered: the parent
/// directory must be ours and closed to others, and the peer must run as this
/// user (see [`super::unix_peer`]). The directory is checked first so a
/// planted socket is never even connected to.
#[cfg(unix)]
async fn dial_unix(path: &std::path::Path) -> Result<BoxIo, ClientError> {
    use super::unix_peer::{effective_uid, peer_allowed, verify_socket_parent};
    let refuse = |e: std::io::Error| ClientError::Connect(format!("{}: {e}", path.display()));
    let euid = effective_uid();
    verify_socket_parent(path, euid).map_err(refuse)?;
    let stream = tokio::net::UnixStream::connect(path)
        .await
        .map_err(refuse)?;
    let peer = stream.peer_cred().map_err(refuse)?;
    peer_allowed(Some(peer.uid()), euid).map_err(refuse)?;
    Ok(Box::new(stream) as BoxIo)
}

#[cfg(not(unix))]
async fn dial_unix(_path: &std::path::Path) -> Result<BoxIo, ClientError> {
    Err(ClientError::Unsupported(
        "unix-socket endpoints on this platform (use TCP)",
    ))
}

#[cfg(windows)]
async fn dial_pipe(name: &str) -> Result<BoxIo, ClientError> {
    use tokio::net::windows::named_pipe::ClientOptions;

    // Defence in depth: `default_transport_with` already refused a bad name,
    // but this is where the name reaches CreateFile.
    crate::validate_pipe_name(name)
        .map_err(|why| ClientError::Connect(format!("refusing pipe endpoint {name:?}: {why}")))?;

    // ERROR_PIPE_BUSY means the daemon is alive and all instances are busy;
    // retry briefly while its listener creates the next instance.
    const ERROR_PIPE_BUSY: i32 = 231;
    let mut delay_ms = 1u64;
    loop {
        match ClientOptions::new().open(name) {
            Ok(pipe) => return Ok(Box::new(pipe) as BoxIo),
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) && delay_ms <= 64 => {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                delay_ms *= 2;
            }
            Err(error) => {
                return Err(ClientError::Connect(format!("{name}: {error}")));
            }
        }
    }
}

#[cfg(not(windows))]
async fn dial_pipe(name: &str) -> Result<BoxIo, ClientError> {
    Err(ClientError::Unsupported(
        if name.starts_with(r"\\.\pipe\") {
            "Windows named-pipe endpoints on this platform"
        } else {
            "named-pipe endpoints on this platform"
        },
    ))
}

impl Transport for NativeTransport {
    fn request(&self, req: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, ClientError>> {
        Box::pin(async move {
            let timeout = req.timeout.unwrap_or(self.request_timeout);
            tokio::time::timeout(timeout, self.exchange(req))
                .await
                .map_err(|_| ClientError::RequestTimeout { timeout })?
        })
    }

    fn websocket(&self, path: String) -> BoxFuture<'_, Result<Box<dyn WsConnection>, ClientError>> {
        Box::pin(self.open_ws(path))
    }

    fn sleep(&self, delay: Duration) -> BoxFuture<'_, ()> {
        Box::pin(tokio::time::sleep(delay))
    }
}

/// Keep transport allocations within the largest legal encoded control frame
/// (the same limits `thegn-svc` applies).
fn ws_config() -> tungstenite::protocol::WebSocketConfig {
    tungstenite::protocol::WebSocketConfig::default()
        .max_frame_size(Some(MAX_WIRE_FRAME))
        .max_message_size(Some(MAX_WIRE_FRAME))
}

#[derive(Debug, Clone, Copy)]
struct Liveness {
    next_ping: Instant,
    idle_deadline: Instant,
}

struct NativeWs {
    ws: tokio_tungstenite::WebSocketStream<BoxIo>,
    /// Ping/read-idle deadlines for remote peers. Kept on the connection, not
    /// in the `recv` future, so a cancelled `recv` loses no state.
    liveness: Option<Liveness>,
}

impl NativeWs {
    async fn next_message(&mut self) -> Option<Result<Message, tungstenite::Error>> {
        loop {
            let Some(live) = self.liveness else {
                return self.ws.next().await;
            };
            let wake = live.next_ping.min(live.idle_deadline);
            tokio::select! {
                msg = self.ws.next() => return msg,
                () = tokio::time::sleep_until(wake) => {
                    let now = Instant::now();
                    if now >= live.idle_deadline {
                        return Some(Err(tungstenite::Error::Io(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!("no traffic from the daemon for {READ_IDLE:?}"),
                        ))));
                    }
                    if let Some(l) = self.liveness.as_mut() {
                        l.next_ping = now + PING_EVERY;
                    }
                    if let Err(e) = self.ws.send(Message::Ping(Vec::new().into())).await {
                        return Some(Err(e));
                    }
                }
            }
        }
    }

    fn saw_traffic(&mut self) {
        if let Some(l) = self.liveness.as_mut() {
            l.idle_deadline = Instant::now() + READ_IDLE;
        }
    }
}

impl WsConnection for NativeWs {
    fn recv(&mut self) -> BoxFuture<'_, WsIncoming> {
        Box::pin(async move {
            loop {
                let msg = self.next_message().await;
                if matches!(msg, Some(Ok(_))) {
                    self.saw_traffic();
                }
                return match msg {
                    Some(Ok(Message::Binary(bytes))) => WsIncoming::Binary(bytes.to_vec()),
                    Some(Ok(Message::Text(text))) => WsIncoming::Text(text.to_string()),
                    Some(Ok(Message::Close(frame))) => WsIncoming::Closed {
                        clean: true,
                        reason: frame
                            .map(|f| format!("closed by the daemon ({}): {}", f.code, f.reason))
                            .unwrap_or_else(|| "closed by the daemon".into()),
                    },
                    Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => continue,
                    Some(Err(tungstenite::Error::Capacity(e))) => {
                        WsIncoming::Oversized(e.to_string())
                    }
                    Some(Err(e)) => WsIncoming::Closed {
                        clean: false,
                        reason: e.to_string(),
                    },
                    None => WsIncoming::Closed {
                        clean: false,
                        reason: "the connection ended without a close frame".into(),
                    },
                };
            }
        })
    }

    fn send(&mut self, msg: WsOutgoing) -> BoxFuture<'_, Result<(), ClientError>> {
        Box::pin(async move {
            let msg = match msg {
                WsOutgoing::Binary(bytes) => Message::Binary(bytes.into()),
                WsOutgoing::Text(text) => Message::Text(text.into()),
                WsOutgoing::Close => Message::Close(None),
            };
            self.ws
                .send(msg)
                .await
                .map_err(|e| ClientError::Transport(format!("send: {e}")))
        })
    }
}

/// The native default: [`NativeTransport`] for `endpoint`. A token that
/// cannot safely go in a header is refused here, at construction.
pub fn default_transport(endpoint: Endpoint) -> Result<Arc<dyn Transport>, ClientError> {
    default_transport_with(endpoint, crate::TransportOptions::default())
}

/// [`default_transport`] with the caller's [`crate::TransportOptions`].
pub fn default_transport_with(
    endpoint: Endpoint,
    options: crate::TransportOptions,
) -> Result<Arc<dyn Transport>, ClientError> {
    let mut transport = NativeTransport::new(endpoint);
    if options.allow_plaintext_remote {
        transport = transport.allow_plaintext_non_loopback();
    }
    transport.checked_token()?;
    // A pipe is trusted like a unix socket (no token), so a name that could
    // leave the local pipe namespace is refused before anything dials it.
    if let Endpoint::Pipe(name) = &transport.endpoint {
        Endpoint::pipe(name)?;
    }
    Ok(Arc::new(transport))
}

/// A uniform sample in `[0, 1)` for reconnect jitter. Not cryptographic: the
/// process-random seed of the standard library's hasher is enough to keep a
/// fleet of clients from retrying in lock step. Under this crate's own unit
/// tests it is pinned to 1.0 (no jitter) so scripted-sleep assertions stay
/// exact.
pub fn jitter_unit() -> f64 {
    if cfg!(test) {
        return 1.0;
    }
    use std::hash::{BuildHasher as _, Hasher as _, RandomState};
    let bits = RandomState::new().build_hasher().finish() >> 11;
    bits as f64 / (1u64 << 53) as f64
}

/// Milliseconds on a monotonic clock, from an arbitrary per-process origin.
pub fn monotonic_ms() -> u64 {
    // Unit tests only: a test that froze its thread's clock (see
    // `platform::test_clock`) reads that instead.
    #[cfg(test)]
    if let Some(frozen) = super::test_clock::now() {
        return frozen;
    }
    use std::sync::OnceLock;
    static ORIGIN: OnceLock<std::time::Instant> = OnceLock::new();
    u64::try_from(
        ORIGIN
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

/// Milliseconds on a clock that keeps counting while the machine is suspended,
/// for input freshness. Never compare it with [`monotonic_ms`].
pub fn input_clock_ms() -> u64 {
    #[cfg(test)]
    if let Some(frozen) = super::test_clock::now() {
        return frozen.saturating_add(super::test_clock::suspended());
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    {
        let mut ts = std::mem::MaybeUninit::<libc::timespec>::uninit();
        // SAFETY: `clock_gettime` only writes the timespec we own; a bad clock id
        // returns -1, which we handle.
        let result = unsafe {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            let clock = libc::CLOCK_BOOTTIME;
            #[cfg(target_vendor = "apple")]
            // Darwin CLOCK_MONOTONIC counts suspend time; CLOCK_UPTIME_RAW (used by Instant) does not.
            let clock = libc::CLOCK_MONOTONIC;
            libc::clock_gettime(clock, ts.as_mut_ptr())
        };
        if result == 0 {
            // SAFETY: successful `clock_gettime` initialized `ts`.
            let ts = unsafe { ts.assume_init() };
            let seconds = u64::try_from(ts.tv_sec).unwrap_or(0);
            let millis = u64::try_from(ts.tv_nsec / 1_000_000).unwrap_or(0);
            return seconds.saturating_mul(1_000).saturating_add(millis);
        }
    }
    monotonic_ms()
}

/// Attach client ids are `thegn-gui-<pid>-<nanos>-<n>`: unique per process
/// and distinct across restarts, so a reattach after a crash never collides
/// with a stale subscription.
pub fn client_id_prefix() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!("thegn-gui-{}-{nanos:x}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_plaintext_transport_is_loopback_only() {
        assert!(NativeTransport::web_addr("http://127.0.0.1:8080", false).is_ok());
        assert!(matches!(
            NativeTransport::web_addr("http://daemon.example:8080", false),
            Err(ClientError::Unsupported(_))
        ));
        assert!(NativeTransport::web_addr("http://daemon.example:8080", true).is_ok());
    }

    #[test]
    fn an_https_origin_needs_the_tls_feature_and_no_plaintext_opt_in() {
        let addr = NativeTransport::web_addr("https://daemon.example", false);
        if cfg!(feature = "tls") {
            assert_eq!(addr.unwrap(), "daemon.example:443");
        } else {
            assert!(matches!(addr, Err(ClientError::Unsupported(_))));
            assert!(
                NativeTransport::web_addr("https://daemon.example", true).is_err(),
                "the plaintext opt-in must not downgrade https"
            );
        }
    }

    #[test]
    fn the_refusal_names_the_opt_in_the_owner_can_use() {
        let Err(ClientError::Unsupported(message)) =
            NativeTransport::web_addr("http://box.tailnet:8484", false)
        else {
            panic!("a non-loopback plaintext origin is refused by default");
        };
        for needle in [
            "allow_plaintext_remote",
            "--allow-plaintext-remote",
            "THEGN_ALLOW_PLAINTEXT_REMOTE",
        ] {
            assert!(message.contains(needle), "{needle} missing from: {message}");
        }
        // The opt-in goes through the public constructor too.
        let remote = || Endpoint::Web {
            origin: "http://box.tailnet:8484".into(),
            token: "tgc1_abc".into(),
        };
        assert!(
            default_transport(remote()).is_ok(),
            "refusal happens at dial, not construction"
        );
        assert!(
            crate::default_transport_with(
                remote(),
                crate::TransportOptions {
                    allow_plaintext_remote: true
                }
            )
            .is_ok()
        );
    }

    #[test]
    fn tcp_endpoint_obeys_the_same_plaintext_loopback_policy_as_web_origin() {
        assert!(NativeTransport::tcp_addr("127.0.0.1:8484", false).is_ok());
        assert!(matches!(
            NativeTransport::tcp_addr("daemon.example:8484", false),
            Err(ClientError::Unsupported(_))
        ));
        assert!(NativeTransport::tcp_addr("daemon.example:8484", true).is_ok());
    }

    fn tcp(token: &str) -> Endpoint {
        Endpoint::Tcp {
            // Nothing listens here: a refused token must fail before any dial.
            addr: "127.0.0.1:9".into(),
            token: token.into(),
        }
    }

    #[test]
    fn a_token_that_could_forge_headers_is_refused_at_construction() {
        for bad in ["tgc1_a\r\nX-Evil: 1", "tgc1_a\nx", "has space", "caf\u{e9}"] {
            for ep in [
                tcp(bad),
                Endpoint::Web {
                    origin: "http://127.0.0.1:9".into(),
                    token: bad.into(),
                },
            ] {
                assert!(
                    matches!(
                        default_transport(ep),
                        Err(ClientError::InvalidCredential(_))
                    ),
                    "{bad:?}"
                );
            }
        }
        assert!(default_transport(tcp("tgc1_abc_def")).is_ok());
        // An empty web token is the unauthenticated pairing endpoint.
        let web = Endpoint::web("http://127.0.0.1:9", "").unwrap();
        assert!(default_transport(web).is_ok());
    }

    #[tokio::test]
    async fn a_bad_token_never_reaches_the_wire_on_either_path() {
        // `new` does not validate (it cannot fail); the I/O paths still do.
        let t = NativeTransport::new(tcp("tok\r\nX: y"));
        let req = HttpRequest {
            method: "GET",
            path: "/v1/sessions".into(),
            body: None,
            timeout: None,
            idempotency_key: None,
        };
        assert!(matches!(
            t.request(req).await,
            Err(ClientError::InvalidCredential(_))
        ));
        assert!(matches!(
            t.websocket("/v1/events".into()).await,
            Err(ClientError::InvalidCredential(_))
        ));
    }

    #[tokio::test]
    async fn a_sleeping_daemon_yields_outcome_unknown_for_a_timed_out_mutation() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let transport = NativeTransport::new(Endpoint::Tcp {
            addr,
            token: String::new(),
        });
        let client = crate::Client::new(Arc::new(transport));
        let daemon = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let _read = socket.read(&mut request).await.unwrap();
            tokio::time::sleep(Duration::from_millis(250)).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
        };
        let call = client.call_json_with(
            "POST",
            "/v1/worktrees".into(),
            None,
            crate::CallOptions {
                timeout: Some(Duration::from_millis(100)),
                idempotency_key: None,
            },
        );
        let ((), result) = tokio::join!(daemon, call);
        assert_eq!(
            result,
            Err(ClientError::OutcomeUnknown {
                capability: "/v1/worktrees".into(),
            })
        );
    }

    /// What the listener does with the connection once it has answered.
    #[derive(Clone, Copy, PartialEq)]
    enum Then {
        /// Only the framing or a bound can end the body.
        Hold,
        Close,
    }

    /// The client's error when a real listener answers the upgrade with
    /// `parts`, each written on its own, and then holds the connection open.
    async fn refused_by_a_listener(parts: Vec<Vec<u8>>) -> ClientError {
        refused_with(parts, Then::Hold, DEFAULT_CONNECT_TIMEOUT).await
    }

    async fn refused_with(
        parts: Vec<Vec<u8>>,
        then: Then,
        connect_timeout: Duration,
    ) -> ClientError {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let daemon = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                assert_ne!(socket.read_buf(&mut request).await.unwrap(), 0);
            }
            for part in parts {
                // The client may hang up once it has read enough.
                if socket.write_all(&part).await.is_err() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            if then == Then::Hold {
                std::future::pending::<()>().await;
            }
        });
        let mut transport = NativeTransport::new(Endpoint::Tcp {
            addr,
            token: "tgc1_abc".into(),
        });
        transport.connect_timeout = connect_timeout;
        let error = transport.websocket("/v1/events".into()).await.err();
        daemon.abort();
        error.expect("the upgrade was refused")
    }

    fn unauthorized() -> ClientError {
        ClientError::Http {
            status: 401,
            code: Some("unauthorized".into()),
            message: "token revoked".into(),
        }
    }

    const CODED: &str = r#"{"error":"token revoked","code":"unauthorized"}"#;

    #[tokio::test]
    async fn a_refused_upgrade_carries_the_daemons_code_and_message() {
        let head = format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\n\r\n",
            CODED.len()
        );
        // In one write, and with the body split from the headers and itself.
        let (a, b) = CODED.split_at(20);
        for parts in [
            vec![format!("{head}{CODED}").into_bytes()],
            vec![head.clone().into_bytes(), a.into(), b.into()],
        ] {
            assert_eq!(refused_by_a_listener(parts).await, unauthorized());
        }
    }

    #[tokio::test]
    async fn a_chunked_refusal_is_decoded_like_any_response() {
        let (a, b) = CODED.split_at(20);
        let error = refused_by_a_listener(vec![
            b"HTTP/1.1 401 Unauthorized\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec(),
            format!("{:x}\r\n{a}\r\n", a.len()).into_bytes(),
            format!("{:x}\r\n{b}\r\n0\r\n\r\n", b.len()).into_bytes(),
        ])
        .await;
        assert_eq!(error, unauthorized());
    }

    #[tokio::test]
    async fn an_oversized_or_non_json_refusal_is_bounded_and_keeps_its_status() {
        let error = refused_by_a_listener(vec![
            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 12\r\n\r\nbad gateway\n".to_vec(),
        ])
        .await;
        assert_eq!(
            error,
            ClientError::Http {
                status: 502,
                code: None,
                message: "bad gateway".into()
            }
        );
        // Far more than the cap, with a length no client should wait for.
        let mut huge = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 99999999\r\n\r\n".to_vec();
        huge.resize(huge.len() + 4 * MAX_REFUSAL_BODY, b'x');
        let ClientError::Http {
            status: 401,
            code: None,
            message,
        } = refused_by_a_listener(vec![huge]).await
        else {
            panic!("an oversized refusal keeps its status");
        };
        assert_eq!(message.len(), MAX_REFUSAL_BODY);
    }

    #[tokio::test]
    async fn a_refusal_whose_body_stalls_still_gives_its_status() {
        let error = refused_by_a_listener(vec![
            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 50\r\n\r\npart".to_vec(),
        ])
        .await;
        assert_eq!(
            error,
            ClientError::Http {
                status: 401,
                code: None,
                message: "part".into()
            }
        );
    }

    #[tokio::test]
    async fn a_connect_deadline_during_a_stalled_refusal_body_keeps_the_status() {
        let connect_timeout = Duration::from_secs(1);
        assert!(connect_timeout < REFUSAL_BODY_WAIT);
        let started = Instant::now();
        let error = refused_with(
            vec![b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 50\r\n\r\npart".to_vec()],
            Then::Hold,
            connect_timeout,
        )
        .await;
        assert_eq!(
            error,
            ClientError::Http {
                status: 401,
                code: None,
                message: "part".into()
            }
        );
        assert!(started.elapsed() < REFUSAL_BODY_WAIT, "the deadline holds");
    }

    #[tokio::test]
    async fn an_incomplete_refusal_never_yields_a_stable_code() {
        let short = format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\n\r\n{CODED}",
            CODED.len() + 5
        );
        let unfinished = format!(
            "HTTP/1.1 401 Unauthorized\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{CODED}\r\n",
            CODED.len()
        );
        // No framing: only EOF, which never comes here, would complete it.
        let unframed = format!("HTTP/1.1 401 Unauthorized\r\n\r\n{CODED}");
        for (answer, then) in [
            (&short, Then::Close),
            (&short, Then::Hold),
            (&unfinished, Then::Close),
            (&unframed, Then::Hold),
        ] {
            let parts = vec![answer.clone().into_bytes()];
            assert_eq!(
                refused_with(parts, then, DEFAULT_CONNECT_TIMEOUT).await,
                ClientError::Http {
                    status: 401,
                    code: None,
                    message: CODED.into()
                },
                "{answer}"
            );
        }
    }

    #[tokio::test]
    async fn eof_completes_a_close_delimited_refusal() {
        let answer = format!("HTTP/1.1 401 Unauthorized\r\n\r\n{CODED}").into_bytes();
        assert_eq!(
            refused_with(vec![answer], Then::Close, DEFAULT_CONNECT_TIMEOUT).await,
            unauthorized()
        );
    }

    #[test]
    fn jitter_is_a_unit_sample_and_the_clock_never_runs_backwards() {
        assert_eq!(jitter_unit(), 1.0, "pinned under test");
        let a = monotonic_ms();
        let b = monotonic_ms();
        assert!(b >= a);
    }

    #[test]
    fn input_clock_never_runs_backwards_and_is_at_least_monotonic() {
        let m = monotonic_ms();
        let a = input_clock_ms();
        let b = input_clock_ms();
        assert!(b >= a);
        assert!(a >= m);
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::fs::PermissionsExt as _;

        /// A listener in a directory with `mode`, and the socket path.
        fn listener(
            mode: u32,
        ) -> (
            tempfile::TempDir,
            std::path::PathBuf,
            std::os::unix::net::UnixListener,
        ) {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("rt");
            std::fs::create_dir(&dir).unwrap();
            let path = dir.join("daemon.sock");
            let l = std::os::unix::net::UnixListener::bind(&path).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
            (tmp, path, l)
        }

        #[tokio::test]
        async fn a_socket_in_our_private_directory_is_dialled() {
            let (_tmp, path, _l) = listener(0o700);
            assert!(dial_unix(&path).await.is_ok());
        }

        #[tokio::test]
        async fn a_socket_in_a_world_writable_directory_is_refused_before_connecting() {
            let (_tmp, path, l) = listener(0o777);
            l.set_nonblocking(true).unwrap();
            let err = dial_unix(&path).await.err().expect("must refuse");
            assert!(
                matches!(&err, ClientError::Connect(m) if m.contains("without group/other write")),
                "{err}"
            );
            // The squatter never saw a connection.
            assert!(l.accept().is_err(), "no connection may have been made");
        }

        #[tokio::test]
        async fn a_symlinked_parent_directory_is_refused() {
            let (tmp, path, _l) = listener(0o700);
            let link = tmp.path().join("via-link");
            std::os::unix::fs::symlink(path.parent().unwrap(), &link).unwrap();
            let err = dial_unix(&link.join("daemon.sock"))
                .await
                .err()
                .expect("must refuse");
            assert!(
                matches!(&err, ClientError::Connect(m) if m.contains("symlink")),
                "{err}"
            );
        }
    }
}
