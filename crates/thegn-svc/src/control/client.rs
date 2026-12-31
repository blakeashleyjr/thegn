//! The control-API client — what `thegn` CLI verbs and the compositor's
//! daemon-backed panes speak.
//!
//! Talks the HTTP surface ([`super::http`]) over a unix socket (local; peer
//! credentials are the auth), TCP (serve mode; bearer token required), or a
//! client-facing HTTP(S) origin. Unix/TCP unary calls remain one hyper
//! connection per request because the daemon is local and those callers are
//! one-shot CLI verbs. HTTP-origin calls reuse one reqwest pool. The
//! warm-attach stream rides a WebSocket (`tokio-tungstenite` over the same
//! stream types).

use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc as tokio_mpsc;

use thegn_core::client_timeouts;
use thegn_core::control_wire::{
    ApplyLayoutRequest, EventDecoder, EventFrame, FeedFilter, Hello, LayoutApplyReply,
    MAX_WIRE_FRAME, PROTO_VERSION, SessionModel,
};
use thegn_core::store::ControlStore;

use super::ControlErrorCode;
#[cfg(feature = "iroh")]
use super::iroh::RelayPolicy;
#[cfg(feature = "iroh")]
pub use super::iroh_session::IrohSessionStats;
#[cfg(feature = "iroh")]
use super::iroh_session::{IrohSession, StreamClass};
use super::{
    CiLogsReply, CiRunsReply, DispatchPage, EditorOpenRequest, ForkSpec, MAX_PTY_COLS,
    MAX_PTY_ROWS, OpenSpec, RecordStatus, SessionInfo,
};

/// Heartbeats older than this mark a daemon row stale for discovery.
pub const DAEMON_HEARTBEAT_TTL_MS: i64 = 60_000;
#[cfg(feature = "iroh")]
pub use thegn_core::control_invite::CONTROL_ALPN as IROH_CONTROL_ALPN;

/// A permanent failure while validating the control WebSocket greeting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootstrapError {
    VersionSkew {
        server: String,
        daemon_proto: u32,
        client_proto: u32,
    },
    Protocol(String),
}

impl std::fmt::Display for BootstrapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VersionSkew {
                server,
                daemon_proto,
                client_proto,
            } => write!(
                f,
                "pane daemon ({server}) speaks control protocol v{daemon_proto}, this thegn speaks v{client_proto} — restart the daemon (`thegn daemon`) or quit stale daemons"
            ),
            Self::Protocol(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for BootstrapError {}

/// Where the daemon is and how to authenticate to it.
#[derive(Clone)]
pub enum ControlAddr {
    /// Local unix socket (implicit auth only after the daemon verifies the
    /// accepted stream's effective uid).
    Unix(PathBuf),
    /// Remote serve-mode listener; every request carries the bearer token.
    Tcp { addr: String, token: String },
    /// Client-facing HTTP(S) origin exposed by a TLS terminator or encrypted
    /// tunnel. Unlike [`Self::Tcp`], this is an origin (`scheme://host:port`),
    /// not a socket address. HTTP requests use reqwest so `https` receives
    /// ordinary WebPKI certificate verification; WebSockets derive `ws`/`wss`
    /// from the same origin.
    HttpOrigin { origin: String, token: String },
    /// Authenticated Iroh endpoint. `Disabled` is direct-only and refuses
    /// relay addresses. `Custom` and `N0` may dial relay URLs in the address;
    /// `Custom` permits only its listed URLs. Custom and unknown transports
    /// are always refused, and address lookup is always cleared.
    #[cfg(feature = "iroh")]
    Iroh {
        endpoint: iroh::EndpointAddr,
        relay: RelayPolicy,
        token: String,
    },
}

/// The network path an Iroh control connection had selected when its reply arrived.
#[cfg(feature = "iroh")]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", content = "addr", rename_all = "lowercase")]
pub enum ControlPath {
    /// A direct IP connection.
    Direct(std::net::SocketAddr),
    /// A connection through the named relay URL.
    Relay(String),
}

#[cfg(feature = "iroh")]
impl std::fmt::Display for ControlPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Direct(addr) => write!(f, "direct {addr}"),
            Self::Relay(url) => write!(f, "relay {url}"),
        }
    }
}

/// A `/v1/me` reply together with the selected Iroh path, when available.
#[cfg(feature = "iroh")]
#[derive(Debug, Clone)]
pub struct MeWithPath {
    /// The identity and scopes returned by `/v1/me`.
    pub me: Value,
    /// The selected connection path; absent when no path was open at reply time.
    pub path: Option<ControlPath>,
}

impl std::fmt::Debug for ControlAddr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unix(path) => f.debug_tuple("Unix").field(path).finish(),
            Self::Tcp { addr, .. } => f
                .debug_struct("Tcp")
                .field("addr", addr)
                .field("token", &"[REDACTED]")
                .finish(),
            Self::HttpOrigin { origin, .. } => f
                .debug_struct("HttpOrigin")
                .field("origin", origin)
                .field("token", &"[REDACTED]")
                .finish(),
            #[cfg(feature = "iroh")]
            Self::Iroh {
                endpoint, relay, ..
            } => f
                .debug_struct("Iroh")
                .field("endpoint_id", &endpoint.id)
                .field("addresses", &endpoint.ip_addrs().collect::<Vec<_>>())
                .field("relay", &relay.describe_relays())
                .field("token", &"[REDACTED]")
                .finish(),
        }
    }
}

/// Whether a registry endpoint can be a bound unix socket path on this platform.
pub(crate) fn registry_endpoint_fits(endpoint: &str, max: usize, windows: bool) -> bool {
    thegn_core::config_daemon::check_socket_path_len(std::path::Path::new(endpoint), max, windows)
        .is_ok()
}

/// Whether a registry endpoint may be connected to: an absolute path (never a relative path or URL-shaped
/// string) that is missing or a socket owned by the current user. THE-246 default (A).
pub(crate) fn registry_endpoint_trusted(endpoint: &str) -> bool {
    let path = std::path::Path::new(endpoint);
    if endpoint.is_empty()
        || endpoint.contains('\0')
        || !path.has_root()
        || endpoint
            .chars()
            .any(thegn_core::terminal_text::is_terminal_sensitive)
    {
        return false;
    }
    matches!(
        thegn_core::fsperm::classify_endpoint_socket(path),
        thegn_core::fsperm::EndpointSocket::Missing | thegn_core::fsperm::EndpointSocket::Trusted
    )
}

/// Discover a live local daemon for `scope` (the canonical state dir) from the
/// registry: the freshest heartbeat wins. Endpoints exceeding the platform's
/// socket-path byte cap are ignored; an over-long freshest row does not fall
/// back to an older row. Relative, URL-shaped, or untrusted existing paths are
/// also ignored without falling back. Returns its unix-socket address; `None`
/// means no usable daemon was found (callers degrade gracefully).
pub fn discover(store: &dyn ControlStore, scope: &str, now_ms: i64) -> Option<ControlAddr> {
    let daemon = store
        .freshest_live_daemon(scope, now_ms, DAEMON_HEARTBEAT_TTL_MS)
        .ok()??;
    let max = thegn_core::config_daemon::max_socket_path_len(cfg!(target_os = "linux"));
    if !registry_endpoint_fits(&daemon.endpoint, max, cfg!(windows)) {
        tracing::debug!(
            target: "thegn::control",
            bytes = daemon.endpoint.len(),
            "daemon registry endpoint is longer than a socket path; ignoring it"
        );
        return None;
    }
    if !registry_endpoint_trusted(&daemon.endpoint) {
        tracing::debug!(
            target: "thegn::control",
            bytes = daemon.endpoint.len(),
            "daemon registry endpoint is not a socket path owned by this user; ignoring it"
        );
        return None;
    }
    Some(ControlAddr::Unix(PathBuf::from(daemon.endpoint)))
}

#[derive(Clone)]
pub struct ControlClient {
    addr: ControlAddr,
    /// Present only for [`ControlAddr::HttpOrigin`]. `reqwest::Client` is
    /// already internally shared, so cloning `ControlClient` also shares the
    /// connection pool without another wrapper or a global cache. The result
    /// is stored so a construction failure remains fail-closed when the
    /// request is made; it must never degrade to reqwest's policy-free
    /// default client.
    http_client: Option<std::result::Result<reqwest::Client, ControlTransportError>>,
    /// Present only for [`ControlAddr::Iroh`]. Clones share the session, so
    /// they share its endpoint and its one QUIC connection.
    #[cfg(feature = "iroh")]
    iroh_session: Option<std::sync::Arc<IrohSession>>,
    limits: ControlLimits,
    /// What the daemon is known to have received as each attach's size. Shared
    /// by clones, so it outlives the connection a reconnect replaces.
    attach_sizes: AttachSizes,
}

/// A policy-configured control transport could not be initialized.
///
/// This deliberately carries no builder detail: the request-facing error is
/// stable and contains no configuration or credential material. The detailed
/// reqwest error is logged at construction time for diagnostics.
#[derive(Debug, Clone, Copy)]
pub struct ControlTransportError;

impl std::fmt::Display for ControlTransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("could not initialize policy-configured control HTTP client")
    }
}

impl std::error::Error for ControlTransportError {}

pub(super) fn encoded_issue_path(id: &str, suffix: &str) -> Result<String> {
    crate::issue::validate_control_issue_id(id).map_err(|e| anyhow!(e.to_string()))?;
    let encoded = crate::issue::identity::encode_control_segment(id).map_err(|e| anyhow!(e))?;
    Ok(format!("/v1/issues/{encoded}{suffix}"))
}

/// An HTTP response rejected by the control API.
///
/// Keep the status alongside the server's message so callers that have a
/// narrow, protocol-defined recovery (for example, a session disappearing
/// after selection) do not have to classify an error by matching display text.
#[derive(Debug)]
pub struct ControlRequestError {
    status: u16,
    message: String,
    code: Option<ControlErrorCode>,
    request_id: Option<String>,
}

impl ControlRequestError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            code: None,
            request_id: None,
        }
    }

    pub fn with_code(
        status: u16,
        message: impl Into<String>,
        code: Option<ControlErrorCode>,
    ) -> Self {
        Self::with_code_and_request_id(status, message, code, None)
    }

    /// Construct an HTTP error with its machine-readable code and correlation ID.
    pub fn with_code_and_request_id(
        status: u16,
        message: impl Into<String>,
        code: Option<ControlErrorCode>,
        request_id: Option<String>,
    ) -> Self {
        Self {
            status,
            message: message.into(),
            code,
            request_id,
        }
    }

    pub fn status(&self) -> u16 {
        self.status
    }

    /// The server's stable error code, when supplied by a current server.
    /// `None` means the response came from an older server that sent none.
    /// `Some(ControlErrorCode::Unknown)` is a code a newer server added; both
    /// remain readable via status/message.
    pub fn code(&self) -> Option<ControlErrorCode> {
        self.code
    }

    /// The server's message. Callers should use this only for explicitly
    /// recognized protocol responses; arbitrary remote text is untrusted.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The daemon's correlation id for an internal error, when supplied.
    pub fn request_id(&self) -> Option<&str> {
        self.request_id.as_deref()
    }
}

impl std::fmt::Display for ControlRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (http {})", self.message, self.status)?;
        if let Some(request_id) = &self.request_id {
            write!(f, " [request id: {request_id}]")?;
        }
        Ok(())
    }
}

impl std::error::Error for ControlRequestError {}

/// A successful control response that violates the JSON protocol. Keep these
/// messages fixed: proxy bodies and content-type values are untrusted and must
/// never become part of an error shown or logged by callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlProtocolError {
    EmptySuccessBody,
    MissingJsonContentType,
    InvalidJson,
}

impl std::fmt::Display for ControlProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::EmptySuccessBody => "control protocol success response was empty",
            Self::MissingJsonContentType => {
                "control protocol success response was not declared as JSON"
            }
            Self::InvalidJson => "control protocol success response contained invalid JSON",
        };
        f.write_str(message)
    }
}

impl std::error::Error for ControlProtocolError {}

fn request_error(status: u16, value: &Value) -> ControlRequestError {
    let message = value
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("control request failed");
    let code = value
        .get("code")
        .and_then(|value| serde_json::from_value(value.clone()).ok());
    let request_id = value
        .get("request_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    ControlRequestError::with_code_and_request_id(status, message, code, request_id)
}

fn check_status(status: u16, value: Value) -> Result<Value> {
    if (200..300).contains(&status) {
        Ok(value)
    } else if (300..400).contains(&status) {
        // Redirects are never part of the control endpoint contract. Keep the
        // response body and Location header out of the error: both can be
        // attacker-controlled and state-changing requests must not be replayed
        // at a new destination.
        Err(anyhow::Error::new(ControlRequestError::new(
            status,
            "control endpoint redirect refused",
        )))
    } else {
        Err(anyhow::Error::new(request_error(status, &value)))
    }
}

fn required_field<'a>(value: &'a Value, field: &str) -> Result<&'a Value> {
    value
        .get(field)
        .ok_or_else(|| anyhow!("control response is missing required `{field}` field"))
}

fn required_array<'a>(value: &'a Value, field: &str) -> Result<&'a Value> {
    let value = required_field(value, field)?;
    anyhow::ensure!(
        value.is_array(),
        "control response field `{field}` was not an array"
    );
    Ok(value)
}

fn take_required_array(value: &mut Value, field: &str) -> Result<Value> {
    let field_value = value
        .get_mut(field)
        .ok_or_else(|| anyhow!("control response is missing required `{field}` field"))?;
    anyhow::ensure!(
        field_value.is_array(),
        "control response field `{field}` was not an array"
    );
    Ok(std::mem::take(field_value))
}

fn is_json_content_type(value: &str) -> bool {
    value
        .split(';')
        .next()
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/json"))
}

/// Parse a response body for the two HTTP control transports. Every current
/// JSON control route declares a JSON success body; there is no documented
/// empty-body success route to allow here. Non-success bodies remain best
/// effort because they feed the existing structured server-error fallback.
fn parse_response_body(status: u16, content_type: Option<&str>, bytes: &[u8]) -> Result<Value> {
    if !(200..300).contains(&status) {
        return Ok(if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(bytes).unwrap_or(Value::Null)
        });
    }
    if bytes.is_empty() {
        return Err(ControlProtocolError::EmptySuccessBody.into());
    }
    if !content_type.is_some_and(is_json_content_type) {
        return Err(ControlProtocolError::MissingJsonContentType.into());
    }
    serde_json::from_slice(bytes).map_err(|_| ControlProtocolError::InvalidJson.into())
}

/// Default time allowed to establish a control connection (socket connect,
/// and for streams the WebSocket upgrade).
pub const DEFAULT_CONNECT_TIMEOUT: Duration = client_timeouts::CONNECT;
/// Default total deadline for an ordinary finite control request.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = client_timeouts::REQUEST;
/// Total deadline for requests that legitimately run longer (session launch,
/// worktree creation, tool runs, CI logs, previews).
pub const DEFAULT_LONG_REQUEST_TIMEOUT: Duration = client_timeouts::LONG_REQUEST;
/// Extra time added to a caller-supplied `wait` timeout so the daemon's own
/// timed-out answer arrives before the client gives up.
pub const WAIT_GRACE: Duration = Duration::from_secs(30);
/// Cap for routes with legitimately large payloads (CI job logs, previews).
pub const DEFAULT_MAX_LARGE_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
/// Largest JSON response body the client will buffer.
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// The bounds applied to every control request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlLimits {
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub long_request_timeout: Duration,
    pub max_response_bytes: usize,
    /// Cap for routes whose payload is legitimately large (CI logs, previews).
    pub max_large_response_bytes: usize,
}

impl Default for ControlLimits {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            long_request_timeout: DEFAULT_LONG_REQUEST_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            max_large_response_bytes: DEFAULT_MAX_LARGE_RESPONSE_BYTES,
        }
    }
}

/// Which deadline a request runs under.
#[derive(Debug, Clone, Copy)]
enum Deadline {
    Default,
    Long,
    After(Duration),
    /// Explicitly unbounded long-poll (a `wait` with no caller timeout).
    /// Connect and body-size bounds still apply.
    Unbounded,
}

/// A transport-level bound was hit. Fixed messages: nothing from the peer is
/// ever included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlBoundError {
    ConnectTimeout,
    RequestTimeout,
    ResponseTooLarge,
}

impl std::fmt::Display for ControlBoundError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ConnectTimeout => "control connection timed out",
            Self::RequestTimeout => "control request timed out",
            Self::ResponseTooLarge => "control response exceeded the size limit",
        })
    }
}

impl std::error::Error for ControlBoundError {}

fn wait_deadline(timeout_ms: Option<i64>) -> Deadline {
    match timeout_ms {
        Some(ms) if ms >= 0 => Deadline::After(Duration::from_millis(ms as u64) + WAIT_GRACE),
        _ => Deadline::Unbounded,
    }
}

/// Aborts the spawned connection driver when dropped, so a timeout or size
/// failure never leaves detached connection work behind.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Run `fut` under `limit`, mapping expiry to `err`.
async fn bounded<T>(
    limit: Duration,
    err: ControlBoundError,
    fut: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    match tokio::time::timeout(limit, fut).await {
        Ok(out) => out,
        Err(_) => Err(anyhow::Error::new(err)),
    }
}

/// Collect a hyper body, rejecting a declared or streamed size over `max`.
async fn collect_capped<B>(mut body: B, max: usize) -> Result<Vec<u8>>
where
    B: hyper::body::Body<Data = hyper::body::Bytes> + Unpin,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    if body.size_hint().lower() > max as u64 {
        return Err(ControlBoundError::ResponseTooLarge.into());
    }
    let mut out = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.context("control response body")?;
        if let Ok(data) = frame.into_data() {
            if out.len().saturating_add(data.len()) > max {
                return Err(ControlBoundError::ResponseTooLarge.into());
            }
            out.extend_from_slice(&data);
        }
    }
    Ok(out)
}

/// Control messages for an attached session stream.
pub enum AttachControl {
    Input(Vec<u8>),
    Resize {
        rows: u16,
        cols: u16,
    },
    /// A JSON text command: how a view stream chooses its topics.
    Command(String),
    Close,
}

/// A live warm-attach: decoded frames in (snapshot first), control out.
pub struct AttachStream {
    pub frames: tokio_mpsc::Receiver<EventFrame>,
    pub control: tokio_mpsc::Sender<AttachControl>,
    pub end: tokio::sync::oneshot::Receiver<StreamEnd>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamEnd {
    CleanClose,
    TransportLost(String),
    LivenessTimeout,
    Protocol(String),
    IdentityMismatch { expected: String, got: String },
    SequenceGap { expected: u64, got: u64 },
    RevisionGap { expected: u64, got: u64 },
    ConsumerGone,
}

impl StreamEnd {
    pub fn reconnects(&self) -> bool {
        matches!(
            self,
            Self::TransportLost(_)
                | Self::LivenessTimeout
                | Self::SequenceGap { .. }
                | Self::RevisionGap { .. }
        )
    }
}

#[derive(Clone, Debug)]
enum StreamMode {
    Events { filter: FeedFilter },
    Attach { session: String },
    Layout { session: String },
    Views,
}

/// How many attaches' sizes one client remembers.
// mechanism: bounds a client's memory; a forgotten attach only loses its resend
const MAX_ATTACH_SIZES: usize = 256;

type AttachSizeCell = std::sync::Arc<std::sync::Mutex<Option<(u16, u16)>>>;

struct AttachSizeEntry {
    session: String,
    client_id: String,
    server: AttachSizeCell,
}

/// The size the daemon is known to have received from each interactive attach,
/// by session and attach client id, least recently attached first. A cell holds
/// `None` while a resize written to a socket is unproven.
#[derive(Clone, Default)]
struct AttachSizes(std::sync::Arc<std::sync::Mutex<Vec<AttachSizeEntry>>>);

impl AttachSizes {
    /// The remembered size cell of a reconnecting attach, if there is one.
    fn recall(&self, session: &str, client_id: &str) -> Option<AttachSizeCell> {
        let mut entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let at = entries
            .iter()
            .position(|e| e.session == session && e.client_id == client_id)?;
        let entry = entries.remove(at);
        let server = entry.server.clone();
        entries.push(entry);
        Some(server)
    }

    /// Start afresh, with nothing known yet, for a first attach.
    fn record(&self, session: &str, client_id: &str) -> AttachSizeCell {
        let server = AttachSizeCell::default();
        let mut entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|e| !(e.session == session && e.client_id == client_id));
        if entries.len() >= MAX_ATTACH_SIZES {
            entries.remove(0);
        }
        entries.push(AttachSizeEntry {
            session: session.to_owned(),
            client_id: client_id.to_owned(),
            server: server.clone(),
        });
        server
    }
}

/// One connection's part in tracking the size the daemon received. A write to a
/// dying socket succeeds, so each resize is followed by a ping carrying its
/// number: the daemon reads messages in order, and the pong proves it read the
/// resize.
struct ResizeProof {
    server: AttachSizeCell,
    written: u64,
    unproven: Option<(u16, u16)>,
}

impl ResizeProof {
    fn new(server: AttachSizeCell) -> Self {
        Self {
            server,
            written: 0,
            unproven: None,
        }
    }

    fn set(&self, size: Option<(u16, u16)>) {
        *self.server.lock().unwrap_or_else(|e| e.into_inner()) = size;
    }

    /// Called before the write: a failed one may still have been received.
    /// Repeating the size already known, or already waiting for its proof,
    /// leaves the daemon's last size from this client the same.
    fn writing(&mut self, size: (u16, u16)) {
        if *self.server.lock().unwrap_or_else(|e| e.into_inner()) == Some(size) {
            self.unproven = None;
            return;
        }
        if self.unproven == Some(size) {
            return;
        }
        self.written += 1;
        self.unproven = Some(size);
        self.set(None);
    }

    /// What a ping must carry. A peer may answer only the latest ping, so the
    /// liveness pings carry the outstanding number too.
    fn ping_payload(&self) -> Vec<u8> {
        match self.unproven {
            Some(_) => self.written.to_be_bytes().to_vec(),
            None => Vec::new(),
        }
    }

    fn pong(&mut self, payload: &[u8]) {
        if payload == self.written.to_be_bytes()
            && let Some(size) = self.unproven.take()
        {
            self.set(Some(size));
        }
    }
}

/// What one connection's pump sends upstream: the caller's queued controls and
/// the tracking of the resizes among them.
struct Upstream {
    ctrl: tokio_mpsc::Receiver<AttachControl>,
    proof: Option<ResizeProof>,
}

struct StreamGuard {
    mode: StreamMode,
    last_seq: Option<u64>,
    layout_revision: Option<u64>,
}

impl StreamGuard {
    fn new(mode: StreamMode) -> Self {
        Self {
            mode,
            last_seq: None,
            layout_revision: None,
        }
    }

    fn admit(&mut self, frame: &EventFrame) -> Result<(), StreamEnd> {
        let mode = &self.mode;
        if matches!(frame, EventFrame::Hello(_)) {
            return Err(StreamEnd::Protocol("duplicate Hello".into()));
        }
        match (mode, frame) {
            (_, EventFrame::Unknown { .. }) => Ok(()),
            (
                StreamMode::Events { .. },
                EventFrame::PaneSnapshot { .. } | EventFrame::PaneDelta { .. },
            ) => Err(StreamEnd::Protocol("pane frame on events stream".into())),
            (
                StreamMode::Views,
                EventFrame::ViewSnapshot { .. }
                | EventFrame::ViewDelta { .. }
                | EventFrame::ViewGone { .. },
            ) => Ok(()),
            (StreamMode::Views, _) => {
                Err(StreamEnd::Protocol("non-view frame on view stream".into()))
            }
            (
                StreamMode::Events { .. },
                EventFrame::ViewSnapshot { .. }
                | EventFrame::ViewDelta { .. }
                | EventFrame::ViewGone { .. },
            ) => Err(StreamEnd::Protocol("view frame on events stream".into())),
            (StreamMode::Events { .. }, EventFrame::Lagged { .. }) => Ok(()),
            (StreamMode::Events { filter }, frame) if filter.matches(frame) => Ok(()),
            (StreamMode::Events { filter }, frame) => {
                if let (Some(expected), Some(got)) = (&filter.session, frame.session_id())
                    && got != expected
                {
                    return Err(StreamEnd::IdentityMismatch {
                        expected: expected.clone(),
                        got: got.to_owned(),
                    });
                }
                Err(StreamEnd::Protocol(
                    "frame outside requested feed filter".into(),
                ))
            }
            (StreamMode::Attach { .. }, EventFrame::PaneSnapshot { session, seq, .. }) => {
                self.check_identity(session)?;
                self.last_seq = Some(*seq);
                Ok(())
            }
            (StreamMode::Layout { session }, EventFrame::SessionModel(model)) => {
                self.check_identity_for(session, &model.session_id)?;
                self.layout_revision = Some(model.revision);
                Ok(())
            }
            (StreamMode::Layout { session }, EventFrame::LayoutDelta(delta)) => {
                self.check_identity_for(session, &delta.session_id)?;
                let Some(revision) = self.layout_revision else {
                    return Err(StreamEnd::Protocol(
                        "layout delta before model snapshot".into(),
                    ));
                };
                if delta.base_revision != revision {
                    return Err(StreamEnd::RevisionGap {
                        expected: revision,
                        got: delta.base_revision,
                    });
                }
                if delta.revision <= delta.base_revision {
                    return Err(StreamEnd::Protocol(
                        "layout delta revision must advance its base".into(),
                    ));
                }
                self.layout_revision = Some(delta.revision);
                Ok(())
            }
            (StreamMode::Layout { session }, EventFrame::FocusChanged(focus)) => {
                self.check_identity_for(session, &focus.session_id)?;
                if self.layout_revision.is_none() {
                    return Err(StreamEnd::Protocol("focus before model snapshot".into()));
                }
                Ok(())
            }
            (StreamMode::Layout { .. }, _) => Err(StreamEnd::Protocol(
                "frame outside semantic layout stream vocabulary".into(),
            )),
            (StreamMode::Attach { .. }, EventFrame::InputAck { .. }) if self.last_seq.is_some() => {
                Ok(())
            }
            (StreamMode::Attach { .. }, EventFrame::PaneDelta { session, seq, .. }) => {
                self.check_identity(session)?;
                let Some(last_seq) = self.last_seq else {
                    return Err(StreamEnd::Protocol("delta before snapshot".into()));
                };
                let expected = last_seq.saturating_add(1);
                if *seq != expected {
                    return Err(StreamEnd::SequenceGap {
                        expected,
                        got: *seq,
                    });
                }
                self.last_seq = Some(*seq);
                Ok(())
            }
            (StreamMode::Attach { .. }, EventFrame::SessionExit { session, .. }) => {
                self.check_identity(session)?;
                if self.last_seq.is_none() {
                    Err(StreamEnd::Protocol("session exit before snapshot".into()))
                } else {
                    Ok(())
                }
            }
            (StreamMode::Attach { .. }, _) => Err(StreamEnd::Protocol(
                "non-pane vocabulary on attach stream".into(),
            )),
        }
    }

    fn check_identity(&self, got: &str) -> Result<(), StreamEnd> {
        let expected = match &self.mode {
            StreamMode::Attach { session } | StreamMode::Layout { session } => session,
            StreamMode::Events { .. } | StreamMode::Views => return Ok(()),
        };
        self.check_identity_for(expected, got)
    }

    fn check_identity_for(&self, expected: &str, got: &str) -> Result<(), StreamEnd> {
        if got != expected {
            return Err(StreamEnd::IdentityMismatch {
                expected: expected.to_owned(),
                got: got.to_owned(),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Liveness {
    ping_every: Duration,
    read_idle: Duration,
}

/// Remote peers are pinged every 15 seconds and must produce inbound traffic
/// (including Pong) within 45 seconds. Local Unix sockets use EOF instead.
const REMOTE_LIVENESS: Liveness = Liveness {
    ping_every: client_timeouts::PING_EVERY,
    read_idle: client_timeouts::READ_IDLE,
};

/// A remote stream's ping schedule. One timer lasts for the whole connection,
/// so a stalled consumer neither pauses nor restarts it.
struct PingTimer {
    interval: tokio::time::Interval,
    read_idle: Duration,
}

impl PingTimer {
    fn new(liveness: Liveness) -> Self {
        let mut interval = tokio::time::interval_at(
            tokio::time::Instant::now() + liveness.ping_every,
            liveness.ping_every,
        );
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Self {
            interval,
            read_idle: liveness.read_idle,
        }
    }
}

/// How long a write started now may block before the peer counts as dead.
fn write_deadline(timer: Option<&PingTimer>) -> Option<tokio::time::Instant> {
    timer.map(|timer| tokio::time::Instant::now() + timer.read_idle)
}

/// Wait until a ping is due. Local streams have no timer and never resolve.
async fn ping_due(timer: &mut Option<PingTimer>) {
    match timer {
        Some(timer) => {
            timer.interval.tick().await;
        }
        None => std::future::pending().await,
    }
}

/// The JSON envelope shared by SSE, plugin consumers, and CLI-facing client
/// code. The frame kind comes from [`EventFrame::kind`], so formatters cannot
/// drift from filter validation or SSE metadata.
pub fn frame_json(frame: &EventFrame) -> Value {
    let mut value = match frame {
        EventFrame::Hello(h) => {
            let mut hello = json!({
                "proto": h.proto, "proto_min": h.proto_min, "proto_max": h.proto_max,
                "server": h.server, "scopes": h.scopes, "features": h.features,
            });
            if !h.limits.is_empty() {
                hello["limits"] = json!(h.limits);
            }
            hello
        }
        EventFrame::SessionModel(model) => json!({
            "session_id": model.session_id, "revision": model.revision, "model": model.model,
        }),
        EventFrame::LayoutDelta(delta) => json!({
            "session_id": delta.session_id, "base_revision": delta.base_revision,
            "revision": delta.revision, "operations": delta.operations,
        }),
        EventFrame::FocusChanged(focus) => json!({
            "session_id": focus.session_id, "pane": focus.pane,
        }),
        EventFrame::PaneSnapshot {
            session,
            seq,
            cols,
            rows,
            bytes,
        } => json!({
            "session": session, "seq": seq, "cols": cols, "rows": rows,
            "ansi_b64": base64::engine::general_purpose::STANDARD.encode(bytes),
        }),
        EventFrame::PaneDelta {
            session,
            seq,
            bytes,
        } => json!({
            "session": session, "seq": seq,
            "b64": base64::engine::general_purpose::STANDARD.encode(bytes),
        }),
        EventFrame::Activity { json: j } => json!({
            "event": serde_json::from_str::<Value>(j)
                .unwrap_or_else(|_| Value::String(j.clone())),
        }),
        EventFrame::Lease {
            session,
            kind,
            expires_at,
        } => json!({
            "session": session, "event": kind, "expires_at": expires_at,
        }),
        EventFrame::Pairing {
            pairing_id,
            label,
            scope,
            state,
        } => json!({
            "pairing_id": pairing_id, "label": label,
            "scopes": scope, "state": state,
        }),
        EventFrame::Sessions => json!({}),
        EventFrame::SessionExit { session, code } => json!({
            "session": session, "code": code,
        }),
        EventFrame::Lagged { missed } => json!({ "missed": missed }),
        EventFrame::Notice { json: j, .. } => json!({
            "event": serde_json::from_str::<Value>(j)
                .unwrap_or_else(|_| Value::String(j.clone())),
        }),
        EventFrame::InputAck { seq } => json!({ "seq": seq }),
        EventFrame::ViewSnapshot {
            topic,
            epoch,
            incarnation,
            rev,
            schema,
            stale,
            stale_since_ms,
            body,
        } => {
            let mut frame = json!({
                "topic": topic, "epoch": epoch, "incarnation": incarnation, "rev": rev,
                "schema": schema, "stale": stale, "body": view_body_json(body),
            });
            if let Some(since) = stale_since_ms {
                frame["stale_since_ms"] = json!(since);
            }
            frame
        }
        EventFrame::ViewDelta {
            topic,
            epoch,
            incarnation,
            base_rev,
            rev,
            body,
        } => json!({
            "topic": topic, "epoch": epoch, "incarnation": incarnation,
            "base_rev": base_rev, "rev": rev, "body": view_body_json(body),
        }),
        EventFrame::ViewGone {
            topic,
            epoch,
            incarnation,
        } => json!({ "topic": topic, "epoch": epoch, "incarnation": incarnation }),
        EventFrame::Unknown { tag, len } => json!({ "tag": tag, "len": len }),
    };
    if let Value::Object(fields) = &mut value {
        fields.insert("kind".into(), Value::String(frame.kind().into()));
    }
    value
}

/// A view body as embedded JSON (falling back to the raw text if it is not).
/// A topic's wire form as one URL path segment. The wire form already
/// percent-encodes an embedded worktree path, so its `%` is encoded again here:
/// the router decodes the segment once and must recover the wire form.
fn topic_path_segment(topic: &thegn_core::view::TopicId) -> String {
    let mut out = String::new();
    for byte in topic.wire().bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn view_body_json(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or_else(|_| Value::String(body.to_owned()))
}

fn parse_session_roster(mut v: Value) -> Result<Vec<SessionInfo>> {
    let sessions_value = v
        .get_mut("sessions")
        .ok_or_else(|| anyhow!("session roster is missing sessions"))?;
    let sessions: Vec<SessionInfo> =
        serde_json::from_value(std::mem::take(sessions_value)).context("invalid session roster")?;
    anyhow::ensure!(
        sessions.iter().all(|session| !session.id.is_empty()),
        "session roster contains an empty identifier"
    );
    Ok(sessions)
}

impl ControlClient {
    pub fn new(addr: ControlAddr) -> Self {
        let limits = ControlLimits::default();
        let http_client = matches!(&addr, ControlAddr::HttpOrigin { .. })
            .then(|| build_http_client(limits.connect_timeout));
        #[cfg(feature = "iroh")]
        let iroh_session = matches!(&addr, ControlAddr::Iroh { .. })
            .then(|| std::sync::Arc::new(IrohSession::ephemeral()));
        Self {
            addr,
            http_client,
            #[cfg(feature = "iroh")]
            iroh_session,
            limits,
            attach_sizes: AttachSizes::default(),
        }
    }

    /// Present a persistent Iroh client identity instead of a key generated
    /// for this client, so the daemon sees the same endpoint ID after the
    /// client process restarts. It has no effect on other address kinds.
    ///
    /// Call it before the first request: it replaces the session, so an
    /// already open connection is not reused.
    #[cfg(feature = "iroh")]
    #[must_use]
    pub fn with_iroh_secret(mut self, secret: &[u8; 32]) -> Self {
        if self.iroh_session.is_some() {
            self.iroh_session = Some(std::sync::Arc::new(IrohSession::with_secret(secret)));
        }
        self
    }

    /// The state of this client's Iroh session: its endpoint ID, how many
    /// handshakes it has made, and the selected path and round-trip time of
    /// the open connection. `None` for other address kinds.
    #[cfg(feature = "iroh")]
    pub async fn iroh_session_stats(&self) -> Option<IrohSessionStats> {
        Some(self.iroh_session.as_ref()?.stats().await)
    }

    /// Finish this client's Iroh session while its async runtime is available.
    #[cfg(feature = "iroh")]
    pub async fn close_iroh_session(&self) {
        if let Some(session) = &self.iroh_session {
            session.shutdown().await;
        }
    }

    /// Make this client's session see a suspend of `slept` since its last use.
    #[cfg(all(test, feature = "iroh"))]
    pub(super) fn simulate_iroh_suspend(&self, slept: Duration) {
        if let Some(session) = &self.iroh_session {
            session.simulate_suspend(slept);
        }
    }

    /// The request peer for the Iroh listener, which has no Host policy: the
    /// authenticated endpoint ID names the daemon, so a fixed name will do.
    #[cfg(feature = "iroh")]
    fn iroh_peer(&self) -> RequestPeer<'_> {
        RequestPeer {
            host: "thegn-iroh",
            token: self.token(),
        }
    }

    /// Open one stream of `class` on the shared Iroh connection.
    #[cfg(feature = "iroh")]
    async fn iroh_stream(&self, class: StreamClass) -> Result<tokio::io::DuplexStream> {
        let (
            ControlAddr::Iroh {
                endpoint, relay, ..
            },
            Some(session),
        ) = (&self.addr, self.iroh_session.as_ref())
        else {
            anyhow::bail!("not an Iroh control address");
        };
        iroh_control_stream(std::sync::Arc::clone(session), endpoint, relay, class).await
    }

    /// Override the request bounds (tests, or callers with a tighter budget).
    ///
    /// For [`ControlAddr::HttpOrigin`] the HTTP transport is rebuilt when the
    /// connect timeout changes, because reqwest fixes it at build time.
    #[must_use]
    pub fn with_limits(mut self, limits: ControlLimits) -> Self {
        if self.http_client.is_some() && limits.connect_timeout != self.limits.connect_timeout {
            self.http_client = Some(build_http_client(limits.connect_timeout));
        }
        self.limits = limits;
        self
    }

    pub fn addr(&self) -> &ControlAddr {
        &self.addr
    }

    fn token(&self) -> Option<&str> {
        match &self.addr {
            ControlAddr::Unix(_) => None,
            ControlAddr::Tcp { token, .. } | ControlAddr::HttpOrigin { token, .. } => Some(token),
            #[cfg(feature = "iroh")]
            ControlAddr::Iroh { token, .. } => (!token.is_empty()).then_some(token),
        }
    }

    /// One HTTP request → parsed JSON body. Non-2xx returns the error message
    /// from the server's `{"error": …}` envelope.
    async fn request(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
        self.request_with(method, path, body, Deadline::Default)
            .await
    }

    async fn request_long(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
        self.request_with(method, path, body, Deadline::Long).await
    }

    /// Long deadline and the large-body cap, for CI logs and previews.
    async fn request_large(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
        self.request_sized(method, path, body, Deadline::Long, true)
            .await
    }

    async fn request_with(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        deadline: Deadline,
    ) -> Result<Value> {
        self.request_sized(method, path, body, deadline, false)
            .await
    }

    async fn request_sized(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        deadline: Deadline,
        large: bool,
    ) -> Result<Value> {
        let total = match deadline {
            Deadline::Default => Some(self.limits.request_timeout),
            Deadline::Long => Some(self.limits.long_request_timeout),
            Deadline::After(d) => Some(d),
            Deadline::Unbounded => None,
        };
        let exchange = self.exchange(method, path, body, self.body_cap(large));
        let (status, value) = match total {
            Some(total) => bounded(total, ControlBoundError::RequestTimeout, exchange).await?,
            None => exchange.await?,
        };
        check_status(status, value)
    }

    fn body_cap(&self, large: bool) -> usize {
        if large {
            self.limits.max_large_response_bytes
        } else {
            self.limits.max_response_bytes
        }
    }

    /// Connect, send one request and read the capped response.
    async fn exchange(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        max: usize,
    ) -> Result<(u16, Value)> {
        let connect = self.limits.connect_timeout;
        match &self.addr {
            ControlAddr::Unix(sock) => {
                let ep = crate::ipc::IpcEndpoint::for_socket_path(sock);
                let stream = bounded(connect, ControlBoundError::ConnectTimeout, async {
                    crate::ipc::connect(&ep)
                        .await
                        .with_context(|| format!("connect control endpoint {}", ep.display()))
                })
                .await?;
                // The unix listener has no Host policy; any fixed name will do.
                let peer = RequestPeer {
                    host: "thegn-daemon",
                    token: self.token(),
                };
                send_request(stream, method, path, peer, body, connect, max).await
            }
            ControlAddr::Tcp { addr, .. } => {
                let stream = bounded(connect, ControlBoundError::ConnectTimeout, async {
                    tokio::net::TcpStream::connect(addr)
                        .await
                        .with_context(|| format!("connect control addr {addr}"))
                })
                .await?;
                // Name what was dialled, like any HTTP client: the TCP
                // listener's Host policy (DNS-rebinding defence) admits an IP
                // literal, `localhost`, or the host the daemon advertises, and
                // refuses a Host it does not serve.
                let peer = RequestPeer {
                    host: addr,
                    token: self.token(),
                };
                send_request(stream, method, path, peer, body, connect, max).await
            }
            ControlAddr::HttpOrigin { origin, token } => {
                let client = self
                    .http_client
                    .as_ref()
                    .ok_or_else(|| anyhow!("HTTP-origin client has no configured transport"))?;
                let client = client
                    .as_ref()
                    .map_err(|error| anyhow::Error::new(*error))?;
                send_origin_request(client, origin, token, method, path, body, max).await
            }
            #[cfg(feature = "iroh")]
            ControlAddr::Iroh { .. } => {
                // A dial (bind, QUIC connect) and the bidirectional stream
                // all sit under the connect bound, even for an unbounded wait.
                let stream = bounded(
                    connect,
                    ControlBoundError::ConnectTimeout,
                    self.iroh_stream(StreamClass::Unary),
                )
                .await?;
                send_request(stream, method, path, self.iroh_peer(), body, connect, max).await
            }
        }
    }

    /// Generic request for the catalog-driven client (`thegn api call`):
    /// verb → route resolution happens in `routes::api_call_for`; this just
    /// performs it. Method is `GET`/`POST`/`DELETE`.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused).
    pub async fn call_raw(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
        // `sessions.wait` is a long-poll; derive its budget from the body.
        let http_origin = match &self.addr {
            ControlAddr::HttpOrigin { origin, .. } => Some(origin.as_str()),
            _ => None,
        };
        let deadline = if is_session_wait_route(method, path, http_origin) {
            wait_deadline(body.as_ref().and_then(|b| b.get("timeout_ms")?.as_i64()))
        } else {
            Deadline::Long
        };
        let sent = if is_sessions_open_route(method, path, http_origin) {
            body.as_ref()
                .and_then(|body| serde_json::from_value::<OpenSpec>(body.clone()).ok())
                .map(|spec| super::open_fields::OpenSpecSecurity::security_fields(&spec))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let response = self.request_with(method, path, body, deadline).await?;
        if sent.is_empty() {
            return Ok(response);
        }
        let info: SessionInfo = serde_json::from_value(response)?;
        let info = self.refuse_on_skew(&sent, info).await?;
        Ok(serde_json::to_value(info)?)
    }

    /// `GET /health` liveness probe.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused).
    pub async fn health(&self) -> Result<()> {
        self.request("GET", "/health", None).await.map(|_| ())
    }

    /// `GET /v1/me` — the caller identity and scope.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused).
    pub async fn me(&self) -> Result<Value> {
        self.request("GET", "/v1/me", None).await
    }

    /// `GET /v1/me` over Iroh, including the selected network path.
    ///
    /// # Errors
    ///
    /// Returns an error when the client is not using Iroh or when the request fails due to
    /// transport failure, a connect or request deadline, an over-cap response, or a non-2xx
    /// status; redirects are refused.
    #[cfg(feature = "iroh")]
    pub async fn me_with_path(&self) -> Result<MeWithPath> {
        let Some(session) = self.iroh_session.as_deref() else {
            anyhow::bail!("connection path is only reported for Iroh control addresses");
        };
        let connect = self.limits.connect_timeout;
        let (status, value, path) = bounded(
            self.limits.request_timeout,
            ControlBoundError::RequestTimeout,
            async {
                let stream = bounded(
                    connect,
                    ControlBoundError::ConnectTimeout,
                    self.iroh_stream(StreamClass::Unary),
                )
                .await?;
                let (status, value) = send_request(
                    stream,
                    "GET",
                    "/v1/me",
                    self.iroh_peer(),
                    None,
                    connect,
                    self.body_cap(false),
                )
                .await?;
                let path = session.stats().await.path;
                Ok((status, value, path))
            },
        )
        .await?;
        Ok(MeWithPath {
            me: check_status(status, value)?,
            path,
        })
    }

    /// `GET /v1/hello` — the greeting a stream opens with (protocol version,
    /// server label, features, the caller's scopes) as one call. A daemon that
    /// predates the route answers `404`, which callers treat as "ask a stream".
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply does not decode as a
    /// greeting.
    pub async fn hello(&self) -> Result<Hello> {
        let v = self.request("GET", "/v1/hello", None).await?;
        serde_json::from_value(v).context("decode the daemon's hello")
    }

    /// `GET /v1/sessions` — the session roster.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the roster reply is malformed.
    pub async fn sessions(&self) -> Result<Vec<SessionInfo>> {
        let v = self.request("GET", "/v1/sessions", None).await?;
        parse_session_roster(v)
    }

    /// Read the semantic session model snapshot for `session`.
    pub async fn session_model(&self, session: &str) -> Result<SessionModel> {
        let v = self
            .request("GET", &session_path(session, "/model")?, None)
            .await?;
        let model: SessionModel = serde_json::from_value(v)?;
        anyhow::ensure!(
            model.session_id == session,
            "session model identity did not match the request"
        );
        Ok(model)
    }

    /// Apply an ordered semantic layout operation batch.
    pub async fn apply_layout(&self, request: &ApplyLayoutRequest) -> Result<LayoutApplyReply> {
        let path = session_path(&request.session_id, "/layout/apply")?;
        let v = self
            .request("POST", &path, Some(serde_json::to_value(request)?))
            .await?;
        let reply: LayoutApplyReply = serde_json::from_value(v)?;
        if let LayoutApplyReply::Delta { delta } = &reply {
            anyhow::ensure!(
                delta.session_id == request.session_id,
                "layout delta identity did not match the request"
            );
        }
        Ok(reply)
    }

    /// Search daemon-retained terminal history; the daemon returns bounded hits only.
    pub async fn search_sessions(
        &self,
        query: &str,
        scope: &str,
        worktree: Option<&str>,
        regex: bool,
    ) -> Result<super::SessionSearchReply> {
        let mut params = serde_json::json!({
            "query": query,
            "scope": scope,
            "regex": regex,
        })
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("search parameters must be an object"))?;
        if let Some(worktree) = worktree {
            params.insert("worktree".into(), Value::String(worktree.to_string()));
        }
        let (method, path, body) = super::routes::build_call("sessions.search", params)
            .map_err(|error| anyhow::anyhow!(error))?;
        Ok(serde_json::from_value(
            self.request(method, &path, body).await?,
        )?)
    }

    /// `GET /v1/worktrees` — the worktrees registered with the instance.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply has no `worktrees` array or
    /// it does not decode.
    pub async fn worktrees(&self) -> Result<Vec<super::WorktreeInfo>> {
        let mut v = self.request_long("GET", "/v1/worktrees", None).await?;
        Ok(serde_json::from_value(take_required_array(
            &mut v,
            "worktrees",
        )?)?)
    }

    /// Open a session. Every client path that opens one goes through here, so
    /// this is where the daemon-skew rule (WS00-P1-11, [`super::open_fields`])
    /// is enforced: a security-relevant field the daemon did not echo in
    /// `honoured` kills the fresh session and refuses with `daemon-skew`.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply does not decode; or the
    /// daemon did not echo a security-relevant field in `honoured` (a typed
    /// [`DaemonSkew`](super::open_fields::DaemonSkew) refusal; the fresh session is killed).
    pub async fn open(&self, spec: &OpenSpec) -> Result<SessionInfo> {
        let v = self
            .request_long("POST", "/v1/sessions", Some(serde_json::to_value(spec)?))
            .await?;
        let info: SessionInfo = serde_json::from_value(v)?;
        let sent = super::open_fields::OpenSpecSecurity::security_fields(spec);
        self.refuse_on_skew(&sent, info).await
    }

    /// Return `info` when the daemon echoed every field in `sent`; otherwise
    /// kill the session it just opened (the daemon reaps it) and return the
    /// typed [`DaemonSkew`](super::open_fields::DaemonSkew) refusal.
    async fn refuse_on_skew(
        &self,
        sent: &[super::open_fields::OpenField],
        info: SessionInfo,
    ) -> Result<SessionInfo> {
        match super::open_fields::check_honoured(sent, &info.honoured) {
            Ok(()) => Ok(info),
            Err(skew) => {
                // best-effort: the refusal stands whether or not the kill
                // lands; a failed kill is logged so the stray is findable.
                if let Err(error) = self.kill(&info.id).await {
                    tracing::warn!(
                        target: "thegn::control",
                        session = %info.id,
                        "daemon-skew: killing the refused session failed: {error:#}"
                    );
                }
                Err(anyhow::Error::new(skew))
            }
        }
    }

    /// `POST /v1/sessions/fork` — fork a session.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply does not decode.
    pub async fn fork(&self, spec: &ForkSpec) -> Result<SessionInfo> {
        let v = self
            .request_long(
                "POST",
                "/v1/sessions/fork",
                Some(serde_json::to_value(spec)?),
            )
            .await?;
        Ok(serde_json::from_value(v)?)
    }

    /// One-shot snapshot: `(seq, rows, cols, ansi_bytes)`.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply lacks or mismatches the
    /// session identity, `seq`, `rows`, `cols` or `ansi_b64`, a dimension lies outside
    /// `1..=MAX_PTY_ROWS` by `1..=MAX_PTY_COLS`, or the payload is not valid base64.
    pub async fn snapshot(&self, session: &str) -> Result<(u64, u16, u16, Vec<u8>)> {
        let v = self
            .request_long("GET", &session_path(session, "/snapshot")?, None)
            .await?;
        let returned_session = required_field(&v, "session")?
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("snapshot response has no session identity"))?;
        anyhow::ensure!(
            returned_session == session,
            "snapshot response session identity did not match the request"
        );
        let seq = required_field(&v, "seq")?
            .as_u64()
            .ok_or_else(|| anyhow!("snapshot response has no valid sequence"))?;
        let rows = u16::try_from(
            required_field(&v, "rows")?
                .as_u64()
                .ok_or_else(|| anyhow!("snapshot response has no valid row count"))?,
        )
        .map_err(|_| anyhow!("snapshot response row count exceeded u16"))?;
        let cols = u16::try_from(
            required_field(&v, "cols")?
                .as_u64()
                .ok_or_else(|| anyhow!("snapshot response has no valid column count"))?,
        )
        .map_err(|_| anyhow!("snapshot response column count exceeded u16"))?;
        anyhow::ensure!(
            (1..=MAX_PTY_ROWS).contains(&rows) && (1..=MAX_PTY_COLS).contains(&cols),
            "snapshot response geometry {rows}x{cols} is outside 1..={MAX_PTY_ROWS} x 1..={MAX_PTY_COLS}"
        );
        let ansi_b64 = required_field(&v, "ansi_b64")?
            .as_str()
            .ok_or_else(|| anyhow!("snapshot response has no ANSI payload"))?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(ansi_b64)
            .context("snapshot base64")?;
        Ok((seq, rows, cols, bytes))
    }

    /// Send `bytes` to `session` as input, optionally followed by Enter.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused).
    pub async fn send_input(&self, session: &str, bytes: &[u8], enter: bool) -> Result<()> {
        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        // The daemon may hold an injected send while the user finishes a draft
        // (up to the input-hold cap), so it gets the long deadline, not the default.
        self.request_long(
            "POST",
            &session_path(session, "/input")?,
            Some(json!({ "b64": b64, "enter": enter })),
        )
        .await
        .map(|_| ())
    }

    /// Resize `session` to `rows` x `cols`.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused).
    pub async fn resize(&self, session: &str, rows: u16, cols: u16) -> Result<()> {
        self.request(
            "POST",
            &session_path(session, "/resize")?,
            Some(json!({ "rows": rows, "cols": cols })),
        )
        .await
        .map(|_| ())
    }

    /// Block until `session` reaches `condition` (a JSON `WaitCondition`), or
    /// `timeout_ms` elapses. Returns the `WaitOutcome` JSON (`matched`,
    /// `condition`, `exit_code`).
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused).
    pub async fn wait(
        &self,
        session: &str,
        condition: Value,
        timeout_ms: Option<i64>,
    ) -> Result<Value> {
        // The daemon treats an absent/negative timeout as "wait forever", so
        // that case is the one explicitly unbounded request; otherwise the
        // client allows the caller's timeout plus a grace period.
        self.request_with(
            "POST",
            &session_path(session, "/wait")?,
            Some(json!({ "condition": condition, "timeout_ms": timeout_ms })),
            wait_deadline(timeout_ms),
        )
        .await
    }

    /// Split `session`: open a sibling pane running `argv` (empty = a shell) in
    /// direction `dir` (`right`/`down`). Returns the new [`SessionInfo`].
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply does not decode.
    pub async fn split(&self, session: &str, dir: &str, argv: &[String]) -> Result<SessionInfo> {
        let v = self
            .request_long(
                "POST",
                &session_path(session, "/split")?,
                Some(json!({ "dir": dir, "argv": argv })),
            )
            .await?;
        Ok(serde_json::from_value(v)?)
    }

    /// Start/stop/query a daemon-side asciicast recording of `session`. `op` is
    /// `"start"`, `"stop"` or `"status"`. Returns the [`RecordStatus`] (path +
    /// byte count; never the recorded contents).
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply does not decode.
    pub async fn record(&self, session: &str, op: &str) -> Result<RecordStatus> {
        let v = self
            .request(
                "POST",
                &session_path(session, "/record")?,
                Some(json!({ "op": op })),
            )
            .await?;
        Ok(serde_json::from_value(v)?)
    }

    /// Detach `client_id` from `session`.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused).
    pub async fn detach(&self, session: &str, client_id: &str) -> Result<()> {
        self.request(
            "POST",
            &session_path(session, "/detach")?,
            Some(json!({ "client_id": client_id })),
        )
        .await
        .map(|_| ())
    }

    /// Kill `session`.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused).
    pub async fn kill(&self, session: &str) -> Result<()> {
        self.request_long("DELETE", &session_path(session, "")?, None)
            .await
            .map(|_| ())
    }

    /// `GET /v1/leases` — current control leases.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused).
    pub async fn leases(&self) -> Result<Value> {
        self.request("GET", "/v1/leases", None).await
    }

    /// Enqueue a worktree's branch on the (remote) host's merge queue — the
    /// `route_to_host` remote_mode path. `worktree` is the **host-canonical**
    /// path the host resolves (the sprite's `$THEGN_WORKTREE`), not the sprite's
    /// local mount. Returns the server's `{ "queued": … }` envelope.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused).
    pub async fn merge_add(&self, worktree: &str) -> Result<Value> {
        self.request_long(
            "POST",
            "/v1/merge/add",
            Some(json!({ "worktree": worktree })),
        )
        .await
    }

    /// `GET /v1/pr/status` — cached PR status, one row per worktree with a
    /// `pr_cache` entry.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply has no `prs` array or it
    /// does not decode.
    pub async fn pr_status(&self) -> Result<Vec<super::PrStatusRow>> {
        let mut v = self.request_long("GET", "/v1/pr/status", None).await?;
        Ok(serde_json::from_value(take_required_array(&mut v, "prs")?)?)
    }

    /// `GET /v1/ci/runs` — cache-first CI run history for a worktree.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply does not decode.
    pub async fn ci_runs(&self, worktree: &str, limit: Option<usize>) -> Result<CiRunsReply> {
        let mut path = format!("/v1/ci/runs?worktree={}", query_escape(worktree));
        if let Some(limit) = limit {
            write!(path, "&limit={limit}").expect("writing to String cannot fail");
        }
        let value = self.request_long("GET", &path, None).await?;
        Ok(serde_json::from_value(value)?)
    }

    /// `GET /v1/ci/logs` — one bounded, redacted job-log projection.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply does not decode.
    pub async fn ci_logs(
        &self,
        worktree: &str,
        run_id: &str,
        job_id: &str,
        tail_lines: Option<usize>,
    ) -> Result<CiLogsReply> {
        let mut path = format!(
            "/v1/ci/logs?worktree={}&run={}&job={}",
            query_escape(worktree),
            query_escape(run_id),
            query_escape(job_id),
        );
        if let Some(tail_lines) = tail_lines {
            write!(path, "&tail_lines={tail_lines}").expect("writing to String cannot fail");
        }
        let value = self.request_large("GET", &path, None).await?;
        Ok(serde_json::from_value(value)?)
    }

    /// `POST /v1/notify` — push a notification into the tray. Returns the
    /// stored notification's row id.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply carries no integer `id`.
    pub async fn notify_push(&self, note: &super::PushedNote) -> Result<i64> {
        let v = self
            .request("POST", "/v1/notify", Some(serde_json::to_value(note)?))
            .await?;
        v.get("id")
            .and_then(Value::as_i64)
            .ok_or_else(|| anyhow!("malformed notify reply: missing integer `id`"))
    }

    /// `GET /v1/automations` — the automation rules.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply has no `rules` array or it
    /// does not decode.
    pub async fn automations_list(&self) -> Result<Vec<super::AutomationRuleInfo>> {
        let mut value = self.request("GET", "/v1/automations", None).await?;
        Ok(serde_json::from_value(take_required_array(
            &mut value, "rules",
        )?)?)
    }

    /// `POST /v1/automations/test` — dry-run a rule against a sample event.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply does not decode.
    pub async fn automations_test(
        &self,
        request: &super::AutomationTestRequest,
    ) -> Result<super::AutomationTestReply> {
        let value = self
            .request_long(
                "POST",
                "/v1/automations/test",
                Some(serde_json::to_value(request)?),
            )
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    /// `POST /v1/tools/run` — run a tool in a new session.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply does not decode.
    pub async fn tools_run(&self, request: &super::ToolRunRequest) -> Result<SessionInfo> {
        let value = self
            .request_long(
                "POST",
                "/v1/tools/run",
                Some(serde_json::to_value(request)?),
            )
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    /// `GET /v1/mcp_proxy/status` — the mcp-proxy hub's per-upstream state.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply does not decode.
    pub async fn mcp_proxy_status(&self) -> Result<super::McpProxyStatus> {
        let v = self.request("GET", "/v1/mcp_proxy/status", None).await?;
        Ok(serde_json::from_value(v)?)
    }

    /// `POST /v1/mcp_proxy/reload` — re-read config and reconcile the hub.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply does not decode.
    pub async fn mcp_proxy_reload(&self) -> Result<super::McpProxyReloadReport> {
        let v = self
            .request_long("POST", "/v1/mcp_proxy/reload", None)
            .await?;
        Ok(serde_json::from_value(v)?)
    }

    /// `GET /v1/plugins/status` — the UI's published per-plugin counters.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply does not decode.
    pub async fn plugins_status(&self) -> Result<super::PluginsStatusReply> {
        let value = self.request("GET", "/v1/plugins/status", None).await?;
        Ok(serde_json::from_value(value)?)
    }

    /// `POST /v1/worktrees/open` — open a worktree.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused).
    pub async fn open_worktree(&self, repo: &str, branch: Option<&str>) -> Result<()> {
        self.request_long(
            "POST",
            "/v1/worktrees/open",
            Some(json!({ "repo": repo, "branch": branch })),
        )
        .await
        .map(|_| ())
    }

    /// Queue a safe editor handoff through `POST /v1/editor/open`.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or `request` is not a safe editor
    /// target; or the daemon does not confirm `queued: true`.
    pub async fn open_editor(&self, request: &EditorOpenRequest) -> Result<()> {
        request.target()?;
        let value = self
            .request_long(
                "POST",
                "/v1/editor/open",
                Some(serde_json::to_value(request)?),
            )
            .await?;
        if value.get("queued").and_then(Value::as_bool) == Some(true) {
            Ok(())
        } else {
            // Never echo the reply: it is peer-controlled and size-capped.
            Err(anyhow!(
                "malformed editor-open reply: `queued` was not true"
            ))
        }
    }

    /// `POST /v1/preview/fetch` — one bounded, credential-free preview GET.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply does not decode.
    pub async fn preview_fetch(
        &self,
        req: &super::PreviewFetchRequest,
    ) -> Result<super::PreviewFetchReply> {
        let v = self
            .request_large(
                "POST",
                "/v1/preview/fetch",
                Some(serde_json::to_value(req)?),
            )
            .await?;
        Ok(serde_json::from_value(v)?)
    }

    // --- agent orchestration (THE-57) ---------------------------------------

    /// `POST /v1/worktrees` — create a worktree, optionally from an issue.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply does not decode.
    pub async fn worktree_create(
        &self,
        req: &super::WorktreeCreateReq,
    ) -> Result<super::WorktreeInfo> {
        let v = self
            .request_long("POST", "/v1/worktrees", Some(serde_json::to_value(req)?))
            .await?;
        Ok(serde_json::from_value(v)?)
    }

    /// `POST /v1/worktrees/folder` — assign or clear a repo-local folder.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused).
    pub async fn folder_assign(&self, req: &super::FolderAssignReq) -> Result<()> {
        self.request(
            "POST",
            "/v1/worktrees/folder",
            Some(serde_json::to_value(req)?),
        )
        .await?;
        Ok(())
    }

    /// `GET /v1/worktrees/sandbox-profile` — a worktree's pinned sandbox profile.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply does not decode.
    pub async fn worktree_sandbox_profile(
        &self,
        worktree: &str,
    ) -> Result<super::SandboxProfileReply> {
        let path = format!(
            "/v1/worktrees/sandbox-profile?worktree={}",
            percent_encode(worktree)
        );
        let v = self.request("GET", &path, None).await?;
        Ok(serde_json::from_value(v)?)
    }

    /// `GET /v1/issues` — one page of tracker issues matching `filter`.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply has no `issues` array or it
    /// does not decode.
    pub async fn issues_list(
        &self,
        filter: &thegn_core::issue::IssueFilter,
        repo: Option<&str>,
    ) -> Result<super::IssueListing> {
        if filter.assignee_me || filter.repo.is_some() {
            return Err(anyhow!(ControlRequestError::with_code(
                400,
                "issues.list supports statuses, project, query, limit and cursor; assignee_me and the filter repository are unsupported (use the repo argument for configuration scope)",
                Some(super::ControlErrorCode::BadRequest),
            )));
        }
        let path = issue_list_path(filter, repo);
        let v = self.request_long("GET", &path, None).await?;
        Ok(serde_json::from_value(v)?)
    }

    /// `GET /v1/issues/{id}` — one issue with detail/comments.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or `id` is not a valid control issue id;
    /// or the reply does not decode.
    pub async fn issue_get(
        &self,
        id: &str,
        repo: Option<&str>,
    ) -> Result<thegn_core::issue::IssueDetail> {
        let path = with_repo_query(encoded_issue_path(id, "")?, repo);
        let v = self.request_long("GET", &path, None).await?;
        Ok(serde_json::from_value(v)?)
    }

    /// `POST /v1/issues/{id}` — patch an issue; returns the updated issue.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or `id` is not a valid control issue id;
    /// or the reply does not decode.
    pub async fn issue_update(
        &self,
        id: &str,
        patch: &thegn_core::issue::IssuePatch,
        repo: Option<&str>,
    ) -> Result<thegn_core::issue::Issue> {
        let path = with_repo_query(encoded_issue_path(id, "")?, repo);
        let v = self
            .request_long("POST", &path, Some(serde_json::to_value(patch)?))
            .await?;
        Ok(serde_json::from_value(v)?)
    }

    /// `POST /v1/issues/{id}/comment` — add a comment.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or `id` is not a valid control issue id.
    pub async fn issue_comment(&self, id: &str, body: &str, repo: Option<&str>) -> Result<()> {
        let path = with_repo_query(encoded_issue_path(id, "/comment")?, repo);
        self.request_long("POST", &path, Some(json!({ "body": body })))
            .await
            .map(|_| ())
    }

    /// `GET /v1/dispatches` — one page of the durable dispatch roster.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply has no `dispatches` array
    /// or it does not decode.
    pub async fn dispatches_list(
        &self,
        limit: Option<usize>,
        before: Option<i64>,
    ) -> Result<DispatchPage> {
        let path = Self::dispatches_path(limit, before);
        let v = self.request("GET", &path, None).await?;
        required_array(&v, "dispatches")?;
        Ok(serde_json::from_value(v)?)
    }

    fn dispatches_path(limit: Option<usize>, before: Option<i64>) -> String {
        let mut path = String::from("/v1/dispatches");
        let mut separator = '?';
        if let Some(limit) = limit {
            path.push(separator);
            write!(path, "limit={limit}").expect("writing to String cannot fail");
            separator = '&';
        }
        if let Some(before) = before {
            path.push(separator);
            write!(path, "before={before}").expect("writing to String cannot fail");
        }
        path
    }

    /// `POST /v1/dispatches` — record a new dispatch.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply does not decode.
    pub async fn dispatch_put(
        &self,
        req: &super::DispatchPutReq,
    ) -> Result<thegn_core::issue::AgentDispatch> {
        let v = self
            .request("POST", "/v1/dispatches", Some(serde_json::to_value(req)?))
            .await?;
        Ok(serde_json::from_value(v)?)
    }

    /// `POST /v1/dispatches/{id}/status` — advance a dispatch's status.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused).
    pub async fn dispatch_set_status(
        &self,
        id: i64,
        status: thegn_core::issue::AgentDispatchStatus,
    ) -> Result<()> {
        self.request(
            "POST",
            &format!("/v1/dispatches/{id}/status"),
            Some(json!({ "status": status.as_str() })),
        )
        .await
        .map(|_| ())
    }

    /// `POST /v1/dispatches/{id}/report` — worker report on a dispatch.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply does not decode.
    pub async fn dispatch_report(
        &self,
        id: i64,
        req: &super::DispatchWorkerWriteReq,
    ) -> Result<super::DispatchReportReply> {
        let value = self
            .request(
                "POST",
                &format!("/v1/dispatches/{id}/report"),
                Some(serde_json::to_value(req)?),
            )
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    /// `POST /v1/dispatches/{id}/note` — worker note on a dispatch.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused); or the reply does not decode.
    pub async fn dispatch_note(
        &self,
        id: i64,
        req: &super::DispatchWorkerWriteReq,
    ) -> Result<super::DispatchNoteReply> {
        let value = self
            .request(
                "POST",
                &format!("/v1/dispatches/{id}/note"),
                Some(serde_json::to_value(req)?),
            )
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    /// `POST /v1/pair` — redeem a pairing `code` for `label`.
    ///
    /// # Errors
    ///
    /// Returns an error when the request fails: transport failure, a connect or request deadline
    /// ([`ControlBoundError`]), an over-cap response, or a non-2xx status
    /// ([`ControlRequestError`]; redirects are refused).
    pub async fn pair(&self, code: &str, label: &str) -> Result<Value> {
        self.request(
            "POST",
            "/v1/pair",
            Some(json!({ "code": code, "label": label })),
        )
        .await
    }

    /// Subscribe to the broadcast event feed (`GET /v1/events` over WebSocket):
    /// activity, lease, pairing, session-list and exit frames (never pane
    /// bytes — those ride attach streams). Read scope. The returned stream's
    /// `frames` yield decoded [`EventFrame`]s (the daemon greets with `Hello`
    /// first); the `control` half is unused (the feed takes no client input) but
    /// keeping the [`AttachStream`] alive keeps the pump running. Dropping it
    /// ends the subscription.
    ///
    /// # Errors
    ///
    /// Returns an error under the same conditions as [`Self::subscribe_events_opts`].
    pub async fn subscribe_events(&self) -> Result<AttachStream> {
        self.subscribe_events_opts(&FeedFilter::default()).await
    }

    /// Subscribe with per-connection narrowing and optional lag signaling.
    /// The server-side filter is still constrained to the read-scoped feed;
    /// this method only adds query parameters and keeps the 256-frame buffer.
    ///
    /// # Errors
    ///
    /// Returns an error when the WebSocket upgrade cannot be set up: the endpoint is unreachable
    /// or the connect deadline elapses, the request cannot be built, the origin URL is invalid,
    /// or the server refuses the upgrade (for example a bad token or an unknown session).
    pub async fn subscribe_events_opts(&self, filter: &FeedFilter) -> Result<AttachStream> {
        self.subscribe_path(
            events_path(filter),
            StreamMode::Events {
                filter: filter.clone(),
            },
        )
        .await
    }

    /// Subscribe to one session's semantic model, layout deltas and focus
    /// notifications over its scoped WebSocket route.
    pub async fn subscribe_layout(&self, session: &str) -> Result<AttachStream> {
        self.subscribe_path(
            session_path(session, "/layout/subscribe")?,
            StreamMode::Layout {
                session: session.to_owned(),
            },
        )
        .await
    }

    /// Follow view topics (`GET /v1/views`): the daemon greets with `Hello`,
    /// then every topic arrives as a `ViewSnapshot` followed by `ViewDelta`s.
    /// Further topics are chosen with [`Self::view_command`] on the returned
    /// stream's `control`. Read scope.
    pub async fn subscribe_views(
        &self,
        topics: &[thegn_core::view::TopicId],
    ) -> Result<AttachStream> {
        let stream = self
            .subscribe_path("/v1/views".to_owned(), StreamMode::Views)
            .await?;
        if !topics.is_empty() {
            stream
                .control
                .send(AttachControl::Command(Self::view_command(
                    &thegn_core::view::ViewCommand::Subscribe {
                        topics: topics.to_vec(),
                    },
                )))
                .await
                .context("send view subscribe")?;
        }
        Ok(stream)
    }

    /// The control message that carries `command` on a view stream.
    pub fn view_command(command: &thegn_core::view::ViewCommand) -> String {
        serde_json::to_string(command).expect("view command serializes")
    }

    /// `GET /v1/views/{topic}` — one topic's current body.
    pub async fn view_get(
        &self,
        topic: &thegn_core::view::TopicId,
    ) -> Result<thegn_core::view::ViewReply> {
        let path = format!("/v1/views/{}", topic_path_segment(topic));
        Ok(serde_json::from_value(
            self.request("GET", &path, None).await?,
        )?)
    }

    async fn subscribe_path(&self, path: String, mode: StreamMode) -> Result<AttachStream> {
        let (host, token, uri) = match &self.addr {
            ControlAddr::Unix(_) => (
                "localhost".to_string(),
                None,
                format!("ws://localhost{path}"),
            ),
            ControlAddr::Tcp { addr, token } => (
                addr.clone(),
                Some(token.clone()),
                format!("ws://{addr}{path}"),
            ),
            ControlAddr::HttpOrigin { origin, token } => (
                origin_authority(origin)?,
                Some(token.clone()),
                websocket_url(origin, &path)?,
            ),
            #[cfg(feature = "iroh")]
            ControlAddr::Iroh { token, .. } => (
                "thegn-iroh".to_string(),
                Some(token.clone()),
                format!("ws://thegn-iroh{path}"),
            ),
        };
        let mut req = tokio_tungstenite::tungstenite::http::Request::builder()
            .method("GET")
            .uri(uri)
            .header("Host", &host)
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header(
                "Sec-WebSocket-Key",
                tokio_tungstenite::tungstenite::handshake::client::generate_key(),
            );
        if let Some(t) = token {
            req = req.header("Authorization", format!("Bearer {t}"));
        }
        let req = req.body(()).context("build events request")?;
        let connect = self.limits.connect_timeout;
        let (frame_tx, frame_rx) = tokio_mpsc::channel::<EventFrame>(256);
        let (ctrl_tx, ctrl_rx) = tokio_mpsc::channel::<AttachControl>(1);
        let liveness = match &self.addr {
            ControlAddr::Unix(_) => None,
            _ => Some(REMOTE_LIVENESS),
        };
        let (end_tx, end_rx) = tokio::sync::oneshot::channel();
        match &self.addr {
            ControlAddr::Unix(sock) => {
                let ep = crate::ipc::IpcEndpoint::for_socket_path(sock);
                let ws = bounded(connect, ControlBoundError::ConnectTimeout, async {
                    let stream = crate::ipc::connect(&ep)
                        .await
                        .with_context(|| format!("connect control endpoint {}", ep.display()))?;
                    let (ws, _) = tokio_tungstenite::client_async_with_config(
                        req,
                        stream,
                        Some(control_ws_config()),
                    )
                    .await
                    .context("events websocket handshake")?;
                    Ok(ws)
                })
                .await?;
                start_attach(ws, frame_tx, ctrl_rx, mode.clone(), liveness, end_tx, None).await?;
            }
            ControlAddr::Tcp { addr, .. } => {
                let ws = bounded(connect, ControlBoundError::ConnectTimeout, async {
                    let stream = tokio::net::TcpStream::connect(addr)
                        .await
                        .with_context(|| format!("connect control addr {addr}"))?;
                    let (ws, _) = tokio_tungstenite::client_async_with_config(
                        req,
                        stream,
                        Some(control_ws_config()),
                    )
                    .await
                    .context("events websocket handshake")?;
                    Ok(ws)
                })
                .await?;
                start_attach(ws, frame_tx, ctrl_rx, mode.clone(), liveness, end_tx, None).await?;
            }
            ControlAddr::HttpOrigin { .. } => {
                let ws = bounded(connect, ControlBoundError::ConnectTimeout, async {
                    let (ws, _) = tokio_tungstenite::connect_async_with_config(
                        req,
                        Some(control_ws_config()),
                        false,
                    )
                    .await
                    .context("events websocket handshake")?;
                    Ok(ws)
                })
                .await?;
                start_attach(ws, frame_tx, ctrl_rx, mode.clone(), liveness, end_tx, None).await?;
            }
            #[cfg(feature = "iroh")]
            ControlAddr::Iroh { .. } => {
                let ws = bounded(connect, ControlBoundError::ConnectTimeout, async {
                    let stream = self.iroh_stream(subscription_stream_class(&mode)).await?;
                    let (ws, _) = tokio_tungstenite::client_async_with_config(
                        req,
                        stream,
                        Some(control_ws_config()),
                    )
                    .await
                    .context("Iroh events websocket handshake")?;
                    Ok(ws)
                })
                .await?;
                start_attach(ws, frame_tx, ctrl_rx, mode.clone(), liveness, end_tx, None).await?;
            }
        }
        Ok(AttachStream {
            frames: frame_rx,
            control: ctrl_tx,
            end: end_rx,
        })
    }

    /// Owned-options convenience form for callers that construct a filter at
    /// the call site.
    ///
    /// # Errors
    ///
    /// Returns an error under the same conditions as [`Self::subscribe_events_opts`].
    pub async fn subscribe_events_with(&self, filter: FeedFilter) -> Result<AttachStream> {
        self.subscribe_events_opts(&filter).await
    }

    /// Warm-attach over WebSocket. The first frames on `frames` are `Hello`
    /// then the `PaneSnapshot`; live deltas follow. The snapshot carries the
    /// scrollback history tail (a fresh client emulator wants the context);
    /// reconnect paths use [`Self::attach_opts`] with `include_history =
    /// false`.
    ///
    /// # Errors
    ///
    /// Returns an error under the same conditions as [`Self::attach_opts`].
    pub async fn attach(
        &self,
        session: &str,
        client_id: &str,
        rows: u16,
        cols: u16,
        observer: bool,
    ) -> Result<AttachStream> {
        self.attach_opts(session, client_id, rows, cols, observer, true)
            .await
    }

    /// [`Self::attach`] with explicit control over the snapshot's scrollback
    /// context: a reconnect re-feeds an emulator that already holds the
    /// history, so it passes `include_history = false` and the daemon omits
    /// the tail (repaint only — no duplicated scrollback).
    ///
    /// # Errors
    ///
    /// Returns an error when the WebSocket upgrade cannot be set up: the endpoint is unreachable
    /// or the connect deadline elapses, the request cannot be built, the origin URL is invalid,
    /// or the server refuses the upgrade (for example a bad token or an unknown session).
    pub async fn attach_opts(
        &self,
        session: &str,
        client_id: &str,
        rows: u16,
        cols: u16,
        observer: bool,
        include_history: bool,
    ) -> Result<AttachStream> {
        // A reconnect (no history) must not resize the shared PTY.
        let keep = if include_history { "" } else { "&resize=keep" };
        let path = format!(
            "{}?client_id={}&rows={rows}&cols={cols}&observer={observer}&history={include_history}{keep}",
            session_path(session, "/attach")?,
            percent_encode(client_id),
        );
        let (host, token, uri) = match &self.addr {
            ControlAddr::Unix(_) => (
                "localhost".to_string(),
                None,
                format!("ws://localhost{path}"),
            ),
            ControlAddr::Tcp { addr, token } => (
                addr.clone(),
                Some(token.clone()),
                format!("ws://{addr}{path}"),
            ),
            ControlAddr::HttpOrigin { origin, token } => (
                origin_authority(origin)?,
                Some(token.clone()),
                websocket_url(origin, &path)?,
            ),
            #[cfg(feature = "iroh")]
            ControlAddr::Iroh { token, .. } => (
                "thegn-iroh".to_string(),
                Some(token.clone()),
                format!("ws://thegn-iroh{path}"),
            ),
        };
        let mut req = tokio_tungstenite::tungstenite::http::Request::builder()
            .method("GET")
            .uri(uri)
            .header("Host", &host)
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header(
                "Sec-WebSocket-Key",
                tokio_tungstenite::tungstenite::handshake::client::generate_key(),
            );
        if let Some(t) = token {
            req = req.header("Authorization", format!("Bearer {t}"));
        }
        let req = req.body(()).context("build attach request")?;

        // An observer never sizes the PTY.
        let server_size = match (observer, include_history) {
            (true, _) => None,
            (false, true) => Some(self.attach_sizes.record(session, client_id)),
            (false, false) => self.attach_sizes.recall(session, client_id),
        };
        let proof = server_size.clone().map(ResizeProof::new);

        let connect = self.limits.connect_timeout;
        let (frame_tx, frame_rx) = tokio_mpsc::channel::<EventFrame>(256);
        let (ctrl_tx, ctrl_rx) = tokio_mpsc::channel::<AttachControl>(64);
        let mode = StreamMode::Attach {
            session: session.to_owned(),
        };
        let liveness = match &self.addr {
            ControlAddr::Unix(_) => None,
            _ => Some(REMOTE_LIVENESS),
        };
        let (end_tx, end_rx) = tokio::sync::oneshot::channel();
        match &self.addr {
            ControlAddr::Unix(sock) => {
                let ep = crate::ipc::IpcEndpoint::for_socket_path(sock);
                let ws = bounded(connect, ControlBoundError::ConnectTimeout, async {
                    let stream = crate::ipc::connect(&ep)
                        .await
                        .with_context(|| format!("connect control endpoint {}", ep.display()))?;
                    let (ws, _) = tokio_tungstenite::client_async_with_config(
                        req,
                        stream,
                        Some(control_ws_config()),
                    )
                    .await
                    .context("attach websocket handshake")?;
                    Ok(ws)
                })
                .await?;
                start_attach(ws, frame_tx, ctrl_rx, mode.clone(), liveness, end_tx, proof).await?;
            }
            ControlAddr::Tcp { addr, .. } => {
                let ws = bounded(connect, ControlBoundError::ConnectTimeout, async {
                    let stream = tokio::net::TcpStream::connect(addr)
                        .await
                        .with_context(|| format!("connect control addr {addr}"))?;
                    let (ws, _) = tokio_tungstenite::client_async_with_config(
                        req,
                        stream,
                        Some(control_ws_config()),
                    )
                    .await
                    .context("attach websocket handshake")?;
                    Ok(ws)
                })
                .await?;
                start_attach(ws, frame_tx, ctrl_rx, mode.clone(), liveness, end_tx, proof).await?;
            }
            ControlAddr::HttpOrigin { .. } => {
                let ws = bounded(connect, ControlBoundError::ConnectTimeout, async {
                    let (ws, _) = tokio_tungstenite::connect_async_with_config(
                        req,
                        Some(control_ws_config()),
                        false,
                    )
                    .await
                    .context("attach websocket handshake")?;
                    Ok(ws)
                })
                .await?;
                start_attach(ws, frame_tx, ctrl_rx, mode, liveness, end_tx, proof).await?;
            }
            #[cfg(feature = "iroh")]
            ControlAddr::Iroh { .. } => {
                let ws = bounded(connect, ControlBoundError::ConnectTimeout, async {
                    let stream = self.iroh_stream(StreamClass::Attach).await?;
                    let (ws, _) = tokio_tungstenite::client_async_with_config(
                        req,
                        stream,
                        Some(control_ws_config()),
                    )
                    .await
                    .context("Iroh attach websocket handshake")?;
                    Ok(ws)
                })
                .await?;
                start_attach(ws, frame_tx, ctrl_rx, mode, liveness, end_tx, proof).await?;
            }
        }
        if let Some(server) = server_size {
            let mut known = server.lock().unwrap_or_else(|e| e.into_inner());
            if include_history {
                // The attach request itself carried this size.
                *known = Some((rows, cols));
            } else if *known != Some((rows, cols)) {
                // The attach kept the shared PTY's size, and this client's
                // latest one may never have arrived: send it once, first.
                if let Err(error) = ctrl_tx.try_send(AttachControl::Resize { rows, cols }) {
                    tracing::debug!(target: "thegn::control", %error, "missed resize not sent; the next reconnect retries it");
                }
            }
        }
        Ok(AttachStream {
            frames: frame_rx,
            control: ctrl_tx,
            end: end_rx,
        })
    }
}

/// Encode a query component without pulling URL policy into the core crate.
/// Paths and ids normally contain only safe ASCII, but worktree names can
/// contain spaces and the control endpoint must remain unambiguous there.
fn query_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/' | b'~') {
            out.push(byte as char);
        } else {
            write!(out, "%{byte:02X}").expect("writing to String cannot fail");
        }
    }
    out
}

fn events_path(filter: &FeedFilter) -> String {
    let mut params = Vec::new();
    if let Some(kinds) = &filter.kinds {
        params.push(format!("kinds={}", percent_encode(&kinds.join(","))));
    }
    if let Some(session) = &filter.session {
        params.push(format!("session={}", percent_encode(session)));
    }
    if filter.signal_lag {
        params.push("signal_lag=1".into());
    }
    if params.is_empty() {
        "/v1/events".into()
    } else {
        format!("/v1/events?{}", params.join("&"))
    }
}

/// `/v1/sessions/<id><suffix>` with `session` encoded as exactly one path
/// segment, so an id holding `/`, `?`, `#` or `%` cannot select a different
/// route than the verb names. Empty ids and the dot segments `.`/`..` are
/// refused before sending: HTTP stacks normalise even percent-encoded dot
/// segments, so they cannot be carried as data.
fn session_path(session: &str, suffix: &str) -> Result<String> {
    anyhow::ensure!(!session.is_empty(), "session id must not be empty");
    anyhow::ensure!(
        session != "." && session != "..",
        "session id must not be a dot segment"
    );
    Ok(format!("/v1/sessions/{}{suffix}", percent_encode(session)))
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Whether the transport sends `method path` to `sessions.wait`
/// (`POST /v1/sessions/{s}/wait`). HTTP-origin URLs normalize dot segments, so
/// classify their normalized path. Other transports send the path as supplied.
fn is_session_wait_route(method: &str, path: &str, http_origin: Option<&str>) -> bool {
    if method != "POST" {
        return false;
    }
    let normalized_path = match http_origin {
        Some(origin) => match origin_request_url(origin, path) {
            Ok(url) => url.path().to_owned(),
            Err(_) => return false,
        },
        None => path
            .split_once('?')
            .map_or(path, |(path, _)| path)
            .to_owned(),
    };
    normalized_path
        .strip_prefix("/v1/sessions/")
        .and_then(|rest| rest.strip_suffix("/wait"))
        .is_some_and(|session| {
            !session.is_empty()
                && session != "."
                && session != ".."
                && !session.contains(['/', '?', '#'])
        })
}

fn is_sessions_open_route(method: &str, path: &str, http_origin: Option<&str>) -> bool {
    if method != "POST" {
        return false;
    }
    let normalized_path = match http_origin {
        Some(origin) => match origin_request_url(origin, path) {
            Ok(url) => url.path().to_owned(),
            Err(_) => return false,
        },
        None => path
            .split_once('?')
            .map_or(path, |(path, _)| path)
            .to_owned(),
    };
    normalized_path == "/v1/sessions"
}

fn issue_list_path(filter: &thegn_core::issue::IssueFilter, repo: Option<&str>) -> String {
    let mut path = String::from("/v1/issues");
    let mut params: Vec<String> = Vec::new();
    if !filter.statuses.is_empty() {
        let csv = filter
            .statuses
            .iter()
            .map(|status| status.as_str())
            .collect::<Vec<_>>()
            .join(",");
        params.push(format!("status={csv}"));
    }
    if let Some(team) = filter.team.as_deref() {
        params.push(format!("team={}", percent_encode(team)));
    }
    if !filter.labels.is_empty() {
        let labels = filter.labels.join(",");
        params.push(format!("label={}", percent_encode(&labels)));
    }
    if filter.limit > 0 {
        params.push(format!("limit={}", filter.limit));
    }
    if let Some(project) = filter.project_id.as_deref() {
        params.push(format!("project={}", percent_encode(project)));
    }
    if let Some(query) = filter.query.as_deref() {
        params.push(format!("query={}", percent_encode(query)));
    }
    if let Some(cursor) = filter.cursor.as_deref() {
        params.push(format!("cursor={}", percent_encode(cursor)));
    }
    if let Some(repo) = repo {
        params.push(format!("repo={}", percent_encode(repo)));
    }
    if !params.is_empty() {
        path.push('?');
        path.push_str(&params.join("&"));
    }
    path
}

fn with_repo_query(mut path: String, repo: Option<&str>) -> String {
    if let Some(repo) = repo {
        path.push('?');
        path.push_str("repo=");
        path.push_str(&percent_encode(repo));
    }
    path
}

type Ws<S> = tokio_tungstenite::WebSocketStream<S>;

/// Keep transport allocations within the largest legal encoded control frame.
/// tungstenite 0.29 measures these limits in WebSocket payload bytes (excluding
/// the WebSocket framing header), which includes the five-byte control header.
fn control_ws_config() -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
    tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_frame_size(Some(MAX_WIRE_FRAME))
        .max_message_size(Some(MAX_WIRE_FRAME))
}

/// Longest we wait for the daemon's greeting after the WS handshake before
/// declaring the connect wedged. The `Hello` is sent immediately after the
/// server-side attach succeeds, so a healthy connect never comes near this.
const HELLO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Maximum encoded bytes retained in one svc-side stream queue.
const STREAM_BYTE_BUDGET: usize = 4 * MAX_WIRE_FRAME;

/// Sender-side accounting for frames still waiting in the downstream queue.
/// The sender reconciles against channel occupancy before each reservation so
/// frames already consumed by the receiver release their byte charges.
pub struct ByteBudget {
    limit: usize,
    sizes: VecDeque<usize>,
    queued: usize,
}

impl ByteBudget {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            sizes: VecDeque::new(),
            queued: 0,
        }
    }

    pub fn reconcile<T>(&mut self, frames: &tokio_mpsc::Sender<T>) {
        let in_queue = frames.max_capacity() - frames.capacity();
        while self.sizes.len() > in_queue {
            if let Some(size) = self.sizes.pop_front() {
                self.queued -= size;
            }
        }
    }

    pub async fn reserve<'a, T>(
        &mut self,
        frames: &'a tokio_mpsc::Sender<T>,
        charge: usize,
    ) -> Result<tokio_mpsc::Permit<'a, T>, tokio_mpsc::error::SendError<()>> {
        self.reconcile(frames);
        if self.queued + charge > self.limit && !self.sizes.is_empty() {
            let mut released = 0;
            let mut oldest = 0;
            for size in &self.sizes {
                released += size;
                oldest += 1;
                if self.queued - released + charge <= self.limit {
                    break;
                }
            }
            let permits = frames
                .reserve_many(frames.max_capacity() - self.sizes.len() + oldest)
                .await?;
            drop(permits);
            self.reconcile(frames);
        }

        let permit = frames.reserve().await?;
        self.sizes.push_back(charge);
        self.queued += charge;
        Ok(permit)
    }
}

/// The HTTP status a [`ControlErrorCode`] is served with, so an attach refusal
/// received as a socket text frame (which carries no status) classifies the
/// same as the same refusal from an HTTP route.
fn status_for_code(code: ControlErrorCode) -> u16 {
    match code {
        ControlErrorCode::NotFound => 404,
        ControlErrorCode::NoScope => 403,
        ControlErrorCode::ForbiddenTopic => 403,
        ControlErrorCode::Conflict => 409,
        ControlErrorCode::InProgress | ControlErrorCode::AlreadyApplied => 409,
        ControlErrorCode::Gone => 410,
        ControlErrorCode::RateLimited => 429,
        ControlErrorCode::Unimplemented
        | ControlErrorCode::ActionLocal
        | ControlErrorCode::ActionHostOnly
        | ControlErrorCode::ActionCatalogMissing => 501,
        ControlErrorCode::Internal => 500,
        ControlErrorCode::Unknown => 500,
        ControlErrorCode::Unauthorized | ControlErrorCode::PendingApproval => 401,
        ControlErrorCode::BadRequest => 400,
        ControlErrorCode::FailedPrecondition => 412,
        ControlErrorCode::ResourceExhausted => 413,
        ControlErrorCode::Unavailable => 503,
        ControlErrorCode::OutcomeUnknown => 503,
    }
}

/// Bound and sanitize peer-controlled refusal text before it reaches an error
/// line or UI: control characters could inject terminal escapes and an
/// unbounded reason could flood the caller.
fn sanitize_peer_error(text: &str) -> String {
    const MAX_CHARS: usize = 512;
    let mut out = String::new();
    let mut truncated = false;
    for (kept, ch) in text.chars().filter(|ch| !ch.is_control()).enumerate() {
        if kept == MAX_CHARS {
            truncated = true;
            break;
        }
        out.push(ch);
    }
    if truncated {
        out.push_str("...");
    }
    out
}

/// The error for the server's attach-failure envelope (a JSON text frame sent
/// instead of the greeting). A current server sends `{"error","code"}` and the
/// result is a typed [`ControlRequestError`] — the same type an HTTP refusal
/// produces, so the in-process and socket transports agree. An older server
/// sends `{"error"}` alone; that stays an untyped error.
fn attach_refusal(text: &str) -> anyhow::Error {
    // best-effort: malformed refusal envelopes stay readable as raw text.
    let body = serde_json::from_str::<Value>(text).ok();
    let message = sanitize_peer_error(
        &body
            .as_ref()
            .and_then(|v| v.get("error").and_then(Value::as_str))
            .map_or_else(|| text.to_string(), str::to_string),
    );
    let code = body
        .as_ref()
        .and_then(|v| v.get("code"))
        .and_then(|c| serde_json::from_value::<ControlErrorCode>(c.clone()).ok());
    match code {
        Some(code) => anyhow::Error::new(ControlRequestError::with_code(
            status_for_code(code),
            message,
            Some(code),
        )),
        None => anyhow!("attach refused: {message}"),
    }
}

/// Read the daemon's greeting, enforce protocol compatibility, forward the
/// initial frame(s), then hand the socket to the long-lived pump.
///
/// This is the version-skew guard: the daemon greets every attach with
/// [`EventFrame::Hello`] carrying its `PROTO_VERSION`, and an incompatible
/// daemon (an old binary surviving an upgrade, or vice versa) is refused HERE
/// with an actionable error instead of misdecoding frames mid-session. The
/// same-version path pays no extra round trip — the greeting bytes are
/// already in flight behind the handshake.
async fn start_attach<S>(
    mut ws: Ws<S>,
    frames: tokio_mpsc::Sender<EventFrame>,
    ctrl: tokio_mpsc::Receiver<AttachControl>,
    mode: StreamMode,
    liveness: Option<Liveness>,
    end_tx: tokio::sync::oneshot::Sender<StreamEnd>,
    proof: Option<ResizeProof>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    use tokio_tungstenite::tungstenite::Message;
    let deadline = tokio::time::Instant::now() + HELLO_TIMEOUT;
    let hello = loop {
        let msg = tokio::time::timeout_at(deadline, ws.next())
            .await
            .map_err(|_| anyhow!("pane daemon sent no greeting within {HELLO_TIMEOUT:?}"))?;
        match msg {
            Some(Ok(Message::Binary(bytes))) => {
                let frame = EventDecoder::decode_message(&bytes).map_err(|e| {
                    anyhow::Error::new(BootstrapError::Protocol(format!(
                        "undecodable greeting from the pane daemon ({e}) — likely a \
                         protocol-incompatible daemon; restart it (`thegn daemon`) or \
                         quit stale daemons"
                    )))
                })?;
                match frame {
                    EventFrame::Unknown { .. } => continue,
                    EventFrame::Hello(hello) => break hello,
                    _ => {
                        return Err(anyhow::Error::new(BootstrapError::Protocol(
                            "expected Hello as the first control frame from the pane daemon".into(),
                        )));
                    }
                }
            }
            // The server's attach-failure envelope (a JSON text frame).
            Some(Ok(Message::Text(text))) => return Err(attach_refusal(&text)),
            // A refusal can also arrive as a Close frame (for example the
            // daemon's connection cap); keep its code and reason.
            Some(Ok(Message::Close(Some(frame)))) => {
                // Reading the peer's Close only queues tungstenite's Close
                // reply. Flush it under a bounded deadline so the daemon sees
                // the closing handshake complete instead of a reset; a failed
                // or timed-out flush must not replace the refusal diagnostic.
                match tokio::time::timeout(HELLO_TIMEOUT, ws.flush()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => tracing::debug!(
                        target: "thegn::control",
                        "attach close reply failed: {error}"
                    ),
                    Err(_) => tracing::debug!(
                        target: "thegn::control",
                        "attach close reply timed out"
                    ),
                }
                return Err(anyhow!(
                    "attach refused: {}",
                    close_frame_description(&frame)
                ));
            }
            Some(Ok(_)) => continue, // ping/pong
            Some(Err(e)) => return Err(anyhow!("attach websocket error: {e}")),
            None => return Err(anyhow!("attach stream closed before the daemon's greeting")),
        }
    };
    let (proto_min, proto_max) = hello.version_range();
    if !(proto_min..=proto_max).contains(&PROTO_VERSION) {
        return Err(anyhow::Error::new(BootstrapError::VersionSkew {
            server: hello.server,
            daemon_proto: hello.proto,
            client_proto: PROTO_VERSION,
        }));
    }
    // Queue the greeting before starting the data pump: Hello is the first
    // client-visible attach frame, even if the daemon has already sent a
    // snapshot while we were validating its greeting.
    let pump_frames = frames.clone();
    queue_hello_before_pump(&frames, hello, move || {
        tokio::spawn(async move {
            let upstream = Upstream { ctrl, proof };
            let end = pump_attach_inner(ws, &pump_frames, upstream, mode, liveness).await;
            Result::ok(end_tx.send(end));
        });
    })
    .await;
    Ok(())
}

/// Map a daemon Close frame to a stream outcome. Only a close without a status,
/// a normal (1000) close or a going-away (1001) close is clean. The daemon
/// closes with the policy code for revocation, layout revision gaps and its
/// connection cap; those must not read as a successful end of the stream.
fn close_frame_end(
    frame: Option<&tokio_tungstenite::tungstenite::protocol::CloseFrame>,
) -> StreamEnd {
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    match frame {
        None => StreamEnd::CleanClose,
        Some(frame) if matches!(frame.code, CloseCode::Normal | CloseCode::Away) => {
            StreamEnd::CleanClose
        }
        Some(frame) => StreamEnd::Protocol(close_frame_description(frame)),
    }
}

/// A fixed-shape description of a peer Close frame. The reason is peer text:
/// control characters are dropped and the length stays within the WebSocket
/// close-reason limit.
fn close_frame_description(frame: &tokio_tungstenite::tungstenite::protocol::CloseFrame) -> String {
    let code = u16::from(frame.code);
    let reason: String = frame
        .reason
        .as_str()
        .chars()
        .filter(|c| !c.is_control())
        .take(123)
        .collect();
    if reason.is_empty() {
        format!("daemon closed the stream (close code {code})")
    } else {
        format!("daemon closed the stream (close code {code}): {reason}")
    }
}

/// Put the validated greeting into the stream before allowing the socket pump
/// to publish frames. Kept separate so the single-slot ordering invariant can
/// be tested deterministically without relying on scheduler timing.
async fn queue_hello_before_pump(
    frames: &tokio_mpsc::Sender<EventFrame>,
    hello: Hello,
    start_pump: impl FnOnce(),
) {
    if frames.send(EventFrame::Hello(hello)).await.is_ok() {
        start_pump();
    }
}

async fn pump_attach_inner<S>(
    mut ws: Ws<S>,
    frames: &tokio_mpsc::Sender<EventFrame>,
    mut upstream: Upstream,
    mode: StreamMode,
    liveness: Option<Liveness>,
) -> StreamEnd
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use tokio_tungstenite::tungstenite::Message;
    let mut guard = StreamGuard::new(mode);
    let mut budget = ByteBudget::new(STREAM_BYTE_BUDGET);
    let mut idle_deadline = liveness.map(|l| tokio::time::Instant::now() + l.read_idle);
    let mut ping = liveness.map(PingTimer::new);
    loop {
        tokio::select! {
            msg = ws.next() => match msg {
                Some(Ok(Message::Binary(bytes))) => {
                    let charge = bytes.len();
                    match EventDecoder::decode_message(&bytes) {
                        Ok(frame) => {
                            if matches!(&frame, EventFrame::Unknown { .. }) { continue; }
                            if let Err(end) = guard.admit(&frame) { return end; }
                            match send_frame_while_servicing_control(
                                frames,
                                frame,
                                charge,
                                &mut budget,
                                &mut ws,
                                &mut upstream,
                                &mut ping,
                            )
                            .await
                            {
                                Ok(true) => {}
                                Ok(false) => return StreamEnd::ConsumerGone,
                                Err(end) => return end,
                            }
                            idle_deadline = liveness.map(|l| tokio::time::Instant::now() + l.read_idle);
                        }
                        Err(e) => {
                            tracing::warn!(target: "thegn::control", "attach stream decode error: {e}");
                            return StreamEnd::Protocol(e.to_string());
                        }
                    }
                }
                Some(Ok(Message::Close(frame))) => return close_frame_end(frame.as_ref()),
                None => return StreamEnd::TransportLost("websocket ended without a close frame".into()),
                Some(Ok(Message::Text(_))) => return StreamEnd::Protocol("text message on control stream".into()),
                Some(Ok(message @ (Message::Ping(_) | Message::Pong(_) | Message::Frame(_)))) => {
                    if let (Message::Pong(payload), Some(proof)) = (&message, &mut upstream.proof) {
                        proof.pong(payload);
                    }
                    idle_deadline = liveness.map(|l| tokio::time::Instant::now() + l.read_idle);
                }
                Some(Err(e)) => {
                    tracing::debug!(target: "thegn::control", "attach websocket error: {e}");
                    let message = e.to_string();
                    return match e {
                        tokio_tungstenite::tungstenite::Error::Capacity(_) => {
                            StreamEnd::Protocol(message)
                        }
                        _ => StreamEnd::TransportLost(message),
                    };
                }
            },
            c = upstream.ctrl.recv() => {
                let sent = match idle_deadline {
                    Some(deadline) => match tokio::time::timeout_at(deadline, send_attach_control(&mut ws, c, &mut upstream.proof)).await {
                        Ok(sent) => sent,
                        Err(_) => return StreamEnd::LivenessTimeout,
                    },
                    None => send_attach_control(&mut ws, c, &mut upstream.proof).await,
                };
                if !sent {
                    return StreamEnd::ConsumerGone;
                }
            },
            _ = async { tokio::time::sleep_until(idle_deadline.expect("enabled with liveness")).await }, if liveness.is_some() => return StreamEnd::LivenessTimeout,
            _ = ping_due(&mut ping) => {
                if let Err(end) = send_liveness_ping(&mut ws, upstream.proof.as_ref(), idle_deadline).await {
                    return end;
                }
            },
        }
    }
}

/// Send one liveness ping. A write still blocked at `deadline` means the peer
/// has stopped reading; a failed one means the transport is gone.
async fn send_liveness_ping<S>(
    ws: &mut Ws<S>,
    proof: Option<&ResizeProof>,
    deadline: Option<tokio::time::Instant>,
) -> Result<(), StreamEnd>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use tokio_tungstenite::tungstenite::Message;
    let payload = proof.map(ResizeProof::ping_payload).unwrap_or_default();
    let send = ws.send(Message::Ping(payload.into()));
    let sent = match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, send)
            .await
            .map_err(|_| StreamEnd::LivenessTimeout)?,
        None => send.await,
    };
    sent.map_err(|_| StreamEnd::TransportLost("failed to send websocket ping".into()))
}

/// Deliver an already-decoded frame without blocking the pump's ability to
/// service local control. `reserve` leaves ownership of the frame here while
/// Close (and other controls) remain selectable under downstream backpressure.
///
/// Pings keep going out too: the daemon closes a remote stream it hears nothing
/// from. The socket is not read here, so backpressure still reaches the daemon.
/// That also means a missing pong proves nothing during the stall (it may sit
/// behind unread frames); a dead peer shows up as a failed or blocked write.
async fn send_frame_while_servicing_control<S>(
    frames: &tokio_mpsc::Sender<EventFrame>,
    frame: EventFrame,
    charge: usize,
    budget: &mut ByteBudget,
    ws: &mut Ws<S>,
    upstream: &mut Upstream,
    ping: &mut Option<PingTimer>,
) -> Result<bool, StreamEnd>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        tokio::select! {
            permit = budget.reserve(frames, charge) => match permit {
                Ok(permit) => {
                    permit.send(frame);
                    return Ok(true);
                }
                Err(_) => return Ok(false),
            },
            control = upstream.ctrl.recv() => {
                let sent = match write_deadline(ping.as_ref()) {
                    Some(deadline) => {
                        match tokio::time::timeout_at(deadline, send_attach_control(ws, control, &mut upstream.proof)).await {
                            Ok(sent) => sent,
                            Err(_) => return Err(StreamEnd::LivenessTimeout),
                        }
                    }
                    None => send_attach_control(ws, control, &mut upstream.proof).await,
                };
                if !sent {
                    return Ok(false);
                }
            }
            _ = ping_due(ping) => {
                send_liveness_ping(ws, upstream.proof.as_ref(), write_deadline(ping.as_ref())).await?;
            }
        }
    }
}

async fn send_attach_control<S>(
    ws: &mut Ws<S>,
    control: Option<AttachControl>,
    proof: &mut Option<ResizeProof>,
) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use tokio_tungstenite::tungstenite::Message;
    match control {
        Some(AttachControl::Input(bytes)) => ws.send(Message::Binary(bytes.into())).await.is_ok(),
        Some(AttachControl::Resize { rows, cols }) => {
            if let Some(proof) = proof {
                proof.writing((rows, cols));
            }
            let text = json!({ "type": "resize", "rows": rows, "cols": cols });
            if ws
                .send(Message::Text(text.to_string().into()))
                .await
                .is_err()
            {
                return false;
            }
            match proof {
                Some(proof) if proof.unproven.is_some() => ws
                    .send(Message::Ping(proof.ping_payload().into()))
                    .await
                    .is_ok(),
                _ => true,
            }
        }
        Some(AttachControl::Command(text)) => ws.send(Message::Text(text.into())).await.is_ok(),
        Some(AttachControl::Close) | None => {
            let _ = ws.send(Message::Close(None)).await; // best-effort: peer may be gone
            false
        }
    }
}

/// Parse the client-facing endpoint contract. A remote endpoint is an HTTP(S)
/// *origin*, never a raw socket address and never a URL with caller-controlled
/// path/query state. Keeping that distinction explicit prevents a value such as
/// `https://control.example:443` from being handed to `TcpStream::connect`.
fn parse_http_origin(origin: &str) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(origin)
        .with_context(|| format!("invalid control HTTP origin {origin:?}"))?;
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https"),
        "control HTTP origin must use http or https"
    );
    anyhow::ensure!(url.host_str().is_some(), "control HTTP origin has no host");
    anyhow::ensure!(
        url.username().is_empty() && url.password().is_none(),
        "control HTTP origin must not contain credentials"
    );
    anyhow::ensure!(
        url.path().is_empty() || url.path() == "/",
        "control HTTP origin must not contain a path"
    );
    anyhow::ensure!(
        url.query().is_none() && url.fragment().is_none(),
        "control HTTP origin must not contain a query or fragment"
    );
    // Normalize the one accepted path spelling so request paths join exactly.
    url.set_path("/");
    Ok(url)
}

fn origin_request_url(origin: &str, path: &str) -> Result<reqwest::Url> {
    let mut url = parse_http_origin(origin)?;
    let (request_path, query) = path
        .split_once('?')
        .map_or((path, None), |(path, query)| (path, Some(query)));
    anyhow::ensure!(
        request_path.starts_with('/'),
        "control request path must be absolute"
    );
    url.set_path(request_path);
    url.set_query(query);
    Ok(url)
}

fn origin_authority(origin: &str) -> Result<String> {
    let url = parse_http_origin(origin)?;
    let host = url.host().context("control HTTP origin has no host")?;
    Ok(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

fn websocket_url(origin: &str, path: &str) -> Result<String> {
    let mut url = origin_request_url(origin, path)?;
    let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
    url.set_scheme(scheme)
        .map_err(|()| anyhow!("could not derive WebSocket control origin"))?;
    Ok(url.to_string())
}

/// Build the one unary HTTP transport for an HTTP-origin client.
///
/// Keep every reqwest transport policy here. The current contract is exactly
/// redirects are disabled and connects are time-bounded. The total request
/// deadline and response-size cap are enforced by the caller
/// (`ControlClient::request_with` and `send_origin_request`).
///
/// `ControlClient::new` remains infallible for existing command paths, but a
/// builder failure is retained as a typed error and surfaced by the first
/// request. There is deliberately no fallback: `crate::reqwest_client()` would
/// restore the default redirect policy and violate the control transport
/// contract.
fn build_http_client(
    connect_timeout: Duration,
) -> std::result::Result<reqwest::Client, ControlTransportError> {
    crate::reqwest_client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout)
        .build()
        .map_err(|error| {
            tracing::warn!(
                target: "thegn::control",
                %error,
                "could not build policy-configured control HTTP client"
            );
            ControlTransportError
        })
}

/// Send one request to the client-facing HTTP(S) origin. Redirects are
/// explicitly disabled: a 307/308 must never replay an authenticated command
/// body at a second origin. Reqwest supplies the normal WebPKI verification
/// path for `https`; TLS termination remains outside thegn's plaintext loopback
/// backend.
async fn send_origin_request(
    client: &reqwest::Client,
    origin: &str,
    token: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
    max_body: usize,
) -> Result<(u16, Value)> {
    let method = reqwest::Method::from_bytes(method.as_bytes())
        .with_context(|| format!("invalid control HTTP method {method:?}"))?;
    let url = origin_request_url(origin, path)?;
    let mut request = client.request(method, url).bearer_auth(token);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.map_err(|error| {
        if error.is_connect() && error.is_timeout() {
            anyhow::Error::new(ControlBoundError::ConnectTimeout)
        } else {
            anyhow::Error::new(error).context("control HTTP request")
        }
    })?;
    let status = response.status().as_u16();
    if (300..400).contains(&status) {
        // Do not parse or size-check a redirect body. The caller turns this
        // into a fixed error, and dropping the response is sufficient to
        // release it. This matches the unix/TCP transport, which classifies
        // a redirect before it looks at the body.
        return Ok((status, Value::Null));
    }
    if response
        .content_length()
        .is_some_and(|len| len > max_body as u64)
    {
        return Err(ControlBoundError::ResponseTooLarge.into());
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let mut response = response;
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("control HTTP response body")?
    {
        if bytes.len().saturating_add(chunk.len()) > max_body {
            return Err(ControlBoundError::ResponseTooLarge.into());
        }
        bytes.extend_from_slice(&chunk);
    }
    let value = parse_response_body(status, content_type.as_deref(), &bytes)?;
    Ok((status, value))
}

/// Who one raw request is addressed to: the `Host` it names and the bearer
/// token it carries.
pub(super) struct RequestPeer<'a> {
    pub(super) host: &'a str,
    pub(super) token: Option<&'a str>,
}

/// Open one stream on the client's shared Iroh connection and bridge it to
/// an in-memory byte stream. The address is checked against the relay policy
/// on every call, before the session binds or dials anything.
#[cfg(feature = "iroh")]
async fn iroh_control_stream(
    session: std::sync::Arc<IrohSession>,
    addr: &iroh::EndpointAddr,
    policy: &RelayPolicy,
    class: StreamClass,
) -> Result<tokio::io::DuplexStream> {
    let relay_mode = checked_relay_mode(addr, policy)?;
    let (mut send, mut recv) = session.open(addr, policy, relay_mode, class).await?;
    let (client_io, bridge_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let (mut client_read, mut client_write) = tokio::io::split(bridge_io);
        // Scoped so the copies release `send` before it is finished below.
        {
            let upstream = tokio::io::copy(&mut client_read, &mut send);
            let downstream = tokio::io::copy(&mut recv, &mut client_write);
            tokio::pin!(upstream, downstream);
            let mut wake_check = tokio::time::interval(std::time::Duration::from_secs(1));
            loop {
                tokio::select! {
                    _ = wake_check.tick() => session.check_wake().await,
                    _ = &mut upstream => break,
                    _ = &mut downstream => break,
                }
            }
        }
        // End only this stream: the connection stays open for the next one.
        drop(send.finish());
        drop(session);
    });
    Ok(client_io)
}

#[cfg(feature = "iroh")]
fn subscription_stream_class(mode: &StreamMode) -> StreamClass {
    match mode {
        StreamMode::Views => StreamClass::Unary,
        StreamMode::Events { .. } | StreamMode::Attach { .. } | StreamMode::Layout { .. } => {
            StreamClass::Events
        }
    }
}

/// Refuse an address the relay policy does not allow, and return the relay
/// map the client endpoint may use for it.
#[cfg(feature = "iroh")]
fn checked_relay_mode(
    addr: &iroh::EndpointAddr,
    policy: &RelayPolicy,
) -> Result<iroh::endpoint::RelayMode> {
    use iroh::TransportAddr;

    let mut dialable = 0usize;
    for address in &addr.addrs {
        match address {
            TransportAddr::Ip(socket) if !socket.ip().is_unspecified() && socket.port() != 0 => {
                dialable += 1
            }
            TransportAddr::Ip(_) => {
                anyhow::bail!("Iroh direct address must have a concrete IP and port")
            }
            TransportAddr::Relay(url) => match policy {
                RelayPolicy::Disabled => {
                    anyhow::bail!("Iroh direct control refuses relay addresses")
                }
                RelayPolicy::Custom(urls) => {
                    anyhow::ensure!(
                        urls.contains(url),
                        "Iroh control relay {} is not in the custom relay policy ({})",
                        super::iroh::describe_relay_urls([url]),
                        policy.describe_relays()
                    );
                    dialable += 1;
                }
                RelayPolicy::N0 => dialable += 1,
            },
            TransportAddr::Custom(_) => {
                anyhow::bail!("Iroh direct control refuses custom addresses")
            }
            _ => anyhow::bail!("Iroh direct control refuses unknown address transports"),
        }
    }
    if *policy == RelayPolicy::Disabled {
        anyhow::ensure!(
            dialable > 0,
            "Iroh direct control needs an explicit IP socket address"
        );
    } else {
        anyhow::ensure!(
            dialable > 0,
            "Iroh control address needs a direct IP socket address or a relay URL"
        );
    }

    // Iroh probes every relay in its configured map, even when the peer
    // address has no relay entry. Keep the client map scoped to this address.
    for url in addr.relay_urls() {
        anyhow::ensure!(
            !relay_url_has_credentials(url),
            "Iroh control relay URLs must not contain credentials"
        );
    }
    if let RelayPolicy::Custom(urls) = policy {
        for url in urls {
            anyhow::ensure!(
                !relay_url_has_credentials(url),
                "Iroh control relay URLs must not contain credentials"
            );
        }
    }
    client_relay_mode(policy, addr)
}

#[cfg(feature = "iroh")]
pub(super) fn selected_control_path<'a>(
    mut paths: impl Iterator<Item = (bool, &'a iroh::TransportAddr)>,
) -> Option<ControlPath> {
    let (_, address) = paths.find(|(selected, _)| *selected)?;
    match address {
        iroh::TransportAddr::Ip(addr) => Some(ControlPath::Direct(*addr)),
        iroh::TransportAddr::Relay(url) => Some(ControlPath::Relay(url.to_string())),
        _ => None,
    }
}

#[cfg(feature = "iroh")]
fn relay_url_has_credentials(url: &iroh::RelayUrl) -> bool {
    !url.username().is_empty() || url.password().is_some() || url.query().is_some()
}

#[cfg(feature = "iroh")]
fn client_relay_mode(
    policy: &RelayPolicy,
    addr: &iroh::EndpointAddr,
) -> Result<iroh::endpoint::RelayMode> {
    use iroh::endpoint::RelayMode;

    if *policy == RelayPolicy::Disabled {
        return super::iroh::relay_mode(policy);
    }
    let relays = addr.relay_urls().cloned().collect::<iroh::RelayMap>();
    if relays.is_empty() {
        Ok(RelayMode::Disabled)
    } else {
        Ok(RelayMode::Custom(relays))
    }
}

/// Send one HTTP/1.1 request over `stream` and collect the JSON body.
pub(super) async fn send_request<S>(
    stream: S,
    method: &str,
    path: &str,
    peer: RequestPeer<'_>,
    body: Option<Value>,
    handshake_timeout: Duration,
    max_body: usize,
) -> Result<(u16, Value)>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let io = hyper_util::rt::TokioIo::new(stream);
    let (mut sender, conn) = bounded(
        handshake_timeout,
        ControlBoundError::ConnectTimeout,
        async {
            hyper::client::conn::http1::handshake(io)
                .await
                .context("control http handshake")
        },
    )
    .await?;
    // The connection task ends when the request completes (no pool); the
    // guard aborts it on every early exit (timeout, size cap, error).
    let _conn_task = AbortOnDrop(tokio::spawn(async move {
        let _ = conn.await; // best-effort: conn error surfaces via the request path
    }));

    let mut req = hyper::Request::builder()
        .method(method)
        .uri(path)
        .header(hyper::header::HOST, peer.host);
    if let Some(t) = peer.token {
        req = req.header(hyper::header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let req = match body {
        Some(v) => req
            .header(hyper::header::CONTENT_TYPE, "application/json")
            .body(http_body_util::Full::new(hyper::body::Bytes::from(
                serde_json::to_vec(&v)?,
            )))?,
        None => req.body(http_body_util::Full::new(hyper::body::Bytes::new()))?,
    };

    let res = sender.send_request(req).await.context("control request")?;
    let status = res.status().as_u16();
    if (300..400).contains(&status) {
        // Hyper does not follow redirects, but keep the transport contract
        // explicit so this path cannot grow replay behavior later.
        return Ok((status, Value::Null));
    }
    let content_type = res
        .headers()
        .get(hyper::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    let content_type = content_type.map(str::to_owned);
    let bytes = collect_capped(res.into_body(), max_body).await?;
    let value = parse_response_body(status, content_type.as_deref(), &bytes)?;
    Ok((status, value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::control_wire::{LayoutDelta, MAX_WIRE_PAYLOAD};
    use thegn_core::db::Db;
    use thegn_core::store::DaemonRow;

    #[test]
    fn default_timeouts_come_from_the_shared_definition() {
        use thegn_core::client_timeouts as shared;
        assert_eq!(super::DEFAULT_CONNECT_TIMEOUT, shared::CONNECT);
        assert_eq!(super::DEFAULT_REQUEST_TIMEOUT, shared::REQUEST);
        assert_eq!(super::DEFAULT_LONG_REQUEST_TIMEOUT, shared::LONG_REQUEST);
        assert_eq!(super::REMOTE_LIVENESS.ping_every, shared::PING_EVERY);
        assert_eq!(super::REMOTE_LIVENESS.read_idle, shared::READ_IDLE);
    }

    #[cfg(feature = "iroh")]
    #[test]
    fn selected_control_path_ignores_open_unselected_paths() {
        let paths = [
            (
                false,
                iroh::TransportAddr::Ip("192.0.2.10:4000".parse().unwrap()),
            ),
            (
                true,
                iroh::TransportAddr::Ip("192.0.2.20:5000".parse().unwrap()),
            ),
        ];
        assert_eq!(
            selected_control_path(paths.iter().map(|(selected, addr)| (*selected, addr))),
            Some(ControlPath::Direct("192.0.2.20:5000".parse().unwrap()))
        );
        assert_eq!(
            selected_control_path(paths.iter().map(|(_, addr)| (false, addr))),
            None
        );
    }

    #[cfg(feature = "iroh")]
    #[test]
    fn view_subscriptions_get_unary_priority_and_events_stay_lower() {
        let views = subscription_stream_class(&StreamMode::Views);
        let events = subscription_stream_class(&StreamMode::Events {
            filter: FeedFilter::default(),
        });
        assert_eq!(views, StreamClass::Unary);
        assert_eq!(events, StreamClass::Events);
        assert!(views.priority() > events.priority());
    }

    #[test]
    fn issue_list_path_preserves_linear_team_and_label_filters() {
        let path = issue_list_path(
            &thegn_core::issue::IssueFilter {
                team: Some("THE".into()),
                labels: vec!["Dogfood".into(), "needs review".into()],
                ..Default::default()
            },
            None,
        );

        assert!(path.contains("team=THE"), "{path}");
        assert!(path.contains("label=Dogfood%2Cneeds%20review"), "{path}");
    }

    /// The attach-failure envelope keeps its stable code across the socket, and
    /// an older server's code-less envelope stays untyped.
    #[test]
    fn attach_refusal_envelope_is_typed_when_it_carries_a_code() {
        let typed = attach_refusal(r#"{"error":"not found: session nope","code":"not_found"}"#);
        let refusal = typed
            .downcast_ref::<ControlRequestError>()
            .expect("a coded envelope is a typed refusal");
        assert_eq!(refusal.code(), Some(ControlErrorCode::NotFound));
        assert_eq!(refusal.status(), 404);
        assert_eq!(
            refusal.to_string(),
            "not found: session nope (http 404)",
            "the message is the server's, unprefixed"
        );
        for code in ControlErrorCode::ALL {
            let body = serde_json::json!({ "error": "x", "code": code }).to_string();
            let err = attach_refusal(&body);
            assert_eq!(
                err.downcast_ref::<ControlRequestError>().unwrap().code(),
                Some(*code)
            );
        }
        let future = attach_refusal(r#"{"error":"future refusal","code":"future_code"}"#);
        let future = future.downcast_ref::<ControlRequestError>().unwrap();
        assert_eq!(future.code(), Some(ControlErrorCode::Unknown));
        assert_eq!(future.status(), 500);
        let old = attach_refusal(r#"{"error":"no such session"}"#);
        assert!(old.downcast_ref::<ControlRequestError>().is_none());
        assert_eq!(old.to_string(), "attach refused: no such session");
        assert_eq!(attach_refusal("plain").to_string(), "attach refused: plain");
    }

    #[test]
    fn attach_refusal_strips_control_characters_and_bounds_peer_text() {
        let typed = attach_refusal("{\"error\":\"bad\\u001b[31mred\",\"code\":\"bad_request\"}");
        let message = typed.to_string();
        assert!(!message.chars().any(char::is_control), "{message:?}");
        assert!(message.contains("bad[31mred"), "{message:?}");

        let plain = attach_refusal(&format!("\u{1b}[2J{}", "x".repeat(2048)));
        let message = plain.to_string();
        assert!(!message.chars().any(char::is_control), "{message:?}");
        assert!(message.chars().count() < 600, "{message}");
    }

    #[tokio::test]
    async fn start_attach_publishes_hello_before_buffered_snapshot() {
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let hello = EventFrame::Hello(Hello {
                proto: PROTO_VERSION,
                proto_min: PROTO_VERSION,
                proto_max: PROTO_VERSION,
                server: "test daemon".into(),
                features: Vec::new(),
                scopes: vec![],
                limits: Box::default(),
            });
            let snapshot = EventFrame::PaneSnapshot {
                session: "session-1".into(),
                seq: 0,
                cols: 80,
                rows: 24,
                bytes: Vec::new(),
            };
            ws.send(Message::Binary(hello.encode().into()))
                .await
                .unwrap();
            ws.send(Message::Binary(snapshot.encode().into()))
                .await
                .unwrap();
            matches!(ws.next().await, Some(Ok(Message::Close(_))))
        });
        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        let (frames, mut receiver) = tokio_mpsc::channel(1);
        let (control, ctrl) = tokio_mpsc::channel(1);

        let (end_tx, _end_rx) = tokio::sync::oneshot::channel();
        start_attach(
            ws,
            frames,
            ctrl,
            StreamMode::Attach {
                session: "session-1".into(),
            },
            None,
            end_tx,
            None,
        )
        .await
        .unwrap();

        let first = tokio::time::timeout(std::time::Duration::from_secs(2), receiver.recv())
            .await
            .unwrap();
        assert!(matches!(first, Some(EventFrame::Hello(_))));
        control.send(AttachControl::Close).await.unwrap();
        assert!(
            server.await.unwrap(),
            "the attach pump must close its socket"
        );
    }

    /// Serve one WebSocket that sends `close` as its first message. The
    /// server task reports whether the client answered with a Close frame
    /// before the socket ended.
    async fn close_first_server(
        close: Option<tokio_tungstenite::tungstenite::protocol::CloseFrame>,
    ) -> (
        Ws<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
        tokio::task::JoinHandle<bool>,
    ) {
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(Message::Close(close)).await.unwrap();
            // A close reply is the only success: EOF or a protocol error
            // means the client dropped the socket with the reply queued.
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    match ws.next().await {
                        Some(Ok(Message::Close(_))) => break true,
                        Some(Ok(_)) => continue,
                        Some(Err(_)) | None => break false,
                    }
                }
            })
            .await
            .unwrap_or(false)
        });
        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        (ws, server)
    }

    fn policy_close(reason: &str) -> tokio_tungstenite::tungstenite::protocol::CloseFrame {
        tokio_tungstenite::tungstenite::protocol::CloseFrame {
            code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy,
            reason: reason.into(),
        }
    }

    #[tokio::test]
    async fn pump_reports_policy_close_as_failure_not_clean_close() {
        // The daemon closes revoked, gapped and over-cap streams with the
        // policy code. That must not end the stream as a success.
        let (ws, server) =
            close_first_server(Some(policy_close("pairing revoked or expired"))).await;
        let (frames, _rx) = tokio_mpsc::channel(4);
        let (_ctrl_tx, ctrl_rx) = tokio_mpsc::channel(1);
        let end = pump_attach_inner(
            ws,
            &frames,
            Upstream {
                ctrl: ctrl_rx,
                proof: None,
            },
            StreamMode::Layout {
                session: "s1".into(),
            },
            None,
        )
        .await;
        match &end {
            StreamEnd::Protocol(message) => {
                assert!(message.contains("1008"), "{message}");
                assert!(message.contains("pairing revoked or expired"), "{message}");
            }
            other => panic!("policy close must not be clean: {other:?}"),
        }
        assert!(!end.reconnects());
        let _close_reply = server.await.unwrap();
    }

    #[tokio::test]
    async fn pump_keeps_normal_and_statusless_close_clean() {
        for close in [
            None,
            Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
                code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Normal,
                reason: "".into(),
            }),
            Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
                code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Away,
                reason: "".into(),
            }),
        ] {
            let (ws, server) = close_first_server(close).await;
            let (frames, _rx) = tokio_mpsc::channel(4);
            let (_ctrl_tx, ctrl_rx) = tokio_mpsc::channel(1);
            let end = pump_attach_inner(
                ws,
                &frames,
                Upstream {
                    ctrl: ctrl_rx,
                    proof: None,
                },
                StreamMode::Events {
                    filter: FeedFilter::default(),
                },
                None,
            )
            .await;
            assert_eq!(end, StreamEnd::CleanClose);
            let _close_reply = server.await.unwrap();
        }
    }

    #[test]
    fn close_frame_description_strips_control_characters() {
        let text = close_frame_description(&policy_close("bad\x1b[2Jreason\r\n"));
        assert_eq!(
            text,
            "daemon closed the stream (close code 1008): bad[2Jreason"
        );
    }

    #[tokio::test]
    async fn start_attach_reports_close_before_hello_with_its_reason() {
        let (ws, server) =
            close_first_server(Some(policy_close("event stream connection limit reached"))).await;
        let (frames, _rx) = tokio_mpsc::channel(4);
        let (_ctrl_tx, ctrl_rx) = tokio_mpsc::channel(1);
        let (end_tx, _end_rx) = tokio::sync::oneshot::channel();
        let error = start_attach(
            ws,
            frames,
            ctrl_rx,
            StreamMode::Events {
                filter: FeedFilter::default(),
            },
            None,
            end_tx,
            None,
        )
        .await
        .expect_err("a close before Hello is a refusal");
        let message = format!("{error:#}");
        assert!(
            message.contains("event stream connection limit reached"),
            "{message}"
        );
        assert!(
            server.await.unwrap(),
            "the client must answer the refusal Close with its own Close frame"
        );
    }

    #[tokio::test]
    async fn attach_greeting_occupies_single_slot_before_publisher_starts() {
        let (frames, mut receiver) = tokio_mpsc::channel(1);
        let hello = Hello {
            proto: PROTO_VERSION,
            proto_min: PROTO_VERSION,
            proto_max: PROTO_VERSION,
            server: "test daemon".into(),
            features: Vec::new(),
            scopes: vec![],
            limits: Box::default(),
        };
        let publisher_tx = frames.clone();
        let mut publisher_observed_full = false;

        queue_hello_before_pump(&frames, hello, || {
            let snapshot = EventFrame::PaneSnapshot {
                session: "session-1".into(),
                seq: 0,
                cols: 80,
                rows: 24,
                bytes: Vec::new(),
            };
            publisher_observed_full = matches!(
                publisher_tx.try_send(snapshot),
                Err(tokio_mpsc::error::TrySendError::Full(_))
            );
        })
        .await;

        assert!(publisher_observed_full, "publisher must start behind Hello");
        assert!(matches!(receiver.recv().await, Some(EventFrame::Hello(_))));
    }

    #[tokio::test]
    async fn attach_close_is_sent_while_downstream_frame_queue_is_full() {
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            matches!(ws.next().await, Some(Ok(Message::Close(_))))
        });
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        let (frames, _receiver) = tokio_mpsc::channel(1);
        frames.send(EventFrame::Sessions).await.unwrap();
        let (ctrl_tx, ctrl_rx) = tokio_mpsc::channel(1);
        ctrl_tx.send(AttachControl::Close).await.unwrap();

        let delivered = send_frame_while_servicing_control(
            &frames,
            EventFrame::Sessions,
            0,
            &mut ByteBudget::new(STREAM_BYTE_BUDGET),
            &mut ws,
            &mut Upstream {
                ctrl: ctrl_rx,
                proof: None,
            },
            &mut None,
        )
        .await;

        assert!(
            matches!(delivered, Ok(false)),
            "Close ends the pump without waiting for capacity"
        );
        assert!(server.await.unwrap(), "the peer must receive Close");
    }

    /// Both ends of an in-memory WebSocket, so a paused clock drives everything.
    async fn duplex_ws(
        buffer: usize,
    ) -> (
        Ws<tokio::io::DuplexStream>,
        tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream>,
    ) {
        use tokio_tungstenite::WebSocketStream;
        use tokio_tungstenite::tungstenite::protocol::Role;
        let (client, server) = tokio::io::duplex(buffer);
        (
            WebSocketStream::from_raw_socket(client, Role::Client, None).await,
            WebSocketStream::from_raw_socket(server, Role::Server, None).await,
        )
    }

    fn numbered_pane_frame(seq: u64) -> EventFrame {
        let session = "s1".to_string();
        if seq == 0 {
            return EventFrame::PaneSnapshot {
                session,
                seq,
                cols: 80,
                rows: 24,
                bytes: Vec::new(),
            };
        }
        EventFrame::PaneDelta {
            session,
            seq,
            bytes: vec![b'x'; 8],
        }
    }

    #[tokio::test(start_paused = true)]
    async fn consumer_stalled_for_two_minutes_keeps_its_stream_and_frame_order() {
        use tokio_tungstenite::tungstenite::Message;
        const FRAMES: u64 = 6;
        /// The daemon's release ping interval (`http_liveness::PING_INTERVAL`
        /// is shortened under test).
        const SERVER_TICK: Duration = Duration::from_secs(25);

        let (ws, mut server) = duplex_ws(64 * 1024).await;
        let daemon = tokio::spawn(async move {
            for seq in 0..FRAMES {
                let bytes = numbered_pane_frame(seq).encode();
                server.send(Message::Binary(bytes.into())).await.unwrap();
            }
            let start = tokio::time::Instant::now();
            let mut tick = tokio::time::interval_at(start + SERVER_TICK, SERVER_TICK);
            let mut heard = true;
            // Same rule as the daemon: silence between two ticks is death.
            while start.elapsed() < Duration::from_secs(180) {
                tokio::select! {
                    msg = server.next() => match msg {
                        Some(Ok(_)) => heard = true,
                        _ => return Err("client went away"),
                    },
                    _ = tick.tick() => {
                        if !std::mem::take(&mut heard) {
                            return Err("silent peer");
                        }
                        server.send(Message::Ping(Vec::new().into())).await.unwrap();
                    }
                }
            }
            server.send(Message::Close(None)).await.unwrap();
            Ok(())
        });

        let (frames, mut rx) = tokio_mpsc::channel(1);
        let (_ctrl_tx, ctrl) = tokio_mpsc::channel(1);
        let pump = tokio::spawn(async move {
            let mode = StreamMode::Attach {
                session: "s1".into(),
            };
            let upstream = Upstream { ctrl, proof: None };
            pump_attach_inner(ws, &frames, upstream, mode, Some(REMOTE_LIVENESS)).await
        });

        tokio::time::sleep(Duration::from_secs(120)).await;
        assert!(!pump.is_finished(), "the stream must survive the stall");
        assert_eq!(rx.len(), 1, "the queue must stay at its capacity");
        for want in 0..FRAMES {
            match rx.recv().await {
                Some(EventFrame::PaneSnapshot { seq, .. } | EventFrame::PaneDelta { seq, .. }) => {
                    assert_eq!(seq, want)
                }
                other => panic!("expected frame {want}, got {other:?}"),
            }
        }
        assert_eq!(daemon.await.unwrap(), Ok(()));
        assert!(matches!(pump.await.unwrap(), StreamEnd::CleanClose));
    }

    #[tokio::test(start_paused = true)]
    async fn closed_peer_is_detected_while_the_consumer_is_stalled() {
        use tokio_tungstenite::tungstenite::Message;
        let (ws, mut server) = duplex_ws(64 * 1024).await;
        for seq in 0..3 {
            let bytes = numbered_pane_frame(seq).encode();
            server.send(Message::Binary(bytes.into())).await.unwrap();
        }
        drop(server);

        let start = tokio::time::Instant::now();
        // Held but never read: the consumer is stalled, not gone.
        let (frames, _rx) = tokio_mpsc::channel(1);
        let (_ctrl_tx, ctrl) = tokio_mpsc::channel(1);
        let mode = StreamMode::Attach {
            session: "s1".into(),
        };
        let upstream = Upstream { ctrl, proof: None };
        let end = tokio::time::timeout(
            Duration::from_secs(600),
            pump_attach_inner(ws, &frames, upstream, mode, Some(REMOTE_LIVENESS)),
        )
        .await
        .expect("a dead peer must end a stalled stream");
        assert!(matches!(end, StreamEnd::TransportLost(_)), "{end:?}");
        assert_eq!(start.elapsed(), REMOTE_LIVENESS.ping_every);
    }

    #[tokio::test(start_paused = true)]
    async fn unresponsive_peer_is_detected_while_the_consumer_is_stalled() {
        // Room for one masked empty ping (6 bytes) but not two, and the peer
        // never reads.
        let (mut ws, _server) = duplex_ws(8).await;
        let (frames, _rx) = tokio_mpsc::channel(1);
        frames.send(EventFrame::Sessions).await.unwrap();
        let (_ctrl_tx, ctrl) = tokio_mpsc::channel(1);
        let start = tokio::time::Instant::now();
        let delivered = tokio::time::timeout(
            Duration::from_secs(600),
            send_frame_while_servicing_control(
                &frames,
                EventFrame::Sessions,
                0,
                &mut ByteBudget::new(STREAM_BYTE_BUDGET),
                &mut ws,
                &mut Upstream { ctrl, proof: None },
                &mut Some(PingTimer::new(REMOTE_LIVENESS)),
            ),
        )
        .await
        .expect("a dead peer must end a stalled stream");
        assert!(
            matches!(delivered, Err(StreamEnd::LivenessTimeout)),
            "{delivered:?}"
        );
        assert_eq!(
            start.elapsed(),
            REMOTE_LIVENESS.ping_every * 2 + REMOTE_LIVENESS.read_idle
        );
    }

    #[tokio::test(start_paused = true)]
    async fn pinging_through_a_stall_reads_no_frames_and_keeps_the_byte_budget() {
        use tokio_tungstenite::tungstenite::Message;
        let (mut ws, mut server) = duplex_ws(64 * 1024).await;
        let unread = Message::Binary(numbered_pane_frame(7).encode().into());
        server.send(unread.clone()).await.unwrap();

        // Plenty of slots: the byte budget is what blocks delivery.
        let (frames, mut rx) = tokio_mpsc::channel(256);
        let mut budget = ByteBudget::new(10);
        let first = budget.reserve(&frames, 6).await.unwrap();
        first.send(EventFrame::Sessions);
        let (_ctrl_tx, ctrl) = tokio_mpsc::channel(1);
        let consumer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(120)).await;
            assert_eq!(rx.len(), 1, "nothing may be queued past the budget");
            assert!(rx.recv().await.is_some());
            rx
        });

        let delivered = send_frame_while_servicing_control(
            &frames,
            EventFrame::Sessions,
            6,
            &mut budget,
            &mut ws,
            &mut Upstream { ctrl, proof: None },
            &mut Some(PingTimer::new(REMOTE_LIVENESS)),
        )
        .await;
        assert!(matches!(delivered, Ok(true)), "{delivered:?}");
        assert_eq!(budget.queued, 6);
        assert_eq!(consumer.await.unwrap().len(), 1);

        let heard = tokio::time::timeout(Duration::from_secs(1), server.next()).await;
        assert!(
            matches!(heard, Ok(Some(Ok(Message::Ping(_))))),
            "the peer must hear pings during the stall: {heard:?}"
        );
        assert_eq!(
            ws.next().await.unwrap().unwrap(),
            unread,
            "the socket must not be read during the stall"
        );
    }

    #[tokio::test]
    async fn byte_budget_blocks_until_oldest_frames_drain() {
        let (frames, mut rx) = tokio_mpsc::channel(256);
        let mut budget = ByteBudget::new(10);
        let first = budget.reserve(&frames, 6).await.unwrap();
        first.send(EventFrame::Sessions);

        assert!(
            tokio::time::timeout(Duration::from_millis(50), budget.reserve(&frames, 6))
                .await
                .is_err()
        );

        assert!(matches!(rx.recv().await, Some(EventFrame::Sessions)));
        let second = tokio::time::timeout(Duration::from_secs(1), budget.reserve(&frames, 6))
            .await
            .unwrap()
            .unwrap();
        second.send(EventFrame::Sessions);
    }

    #[tokio::test]
    async fn byte_budget_admits_a_maximum_wire_frame_when_empty() {
        let frame = EventFrame::Activity {
            json: "x".repeat(MAX_WIRE_PAYLOAD),
        };
        let charge = frame.encode().len();
        assert_eq!(charge, MAX_WIRE_FRAME);

        let (frames, _rx) = tokio_mpsc::channel(256);
        let mut budget = ByteBudget::new(STREAM_BYTE_BUDGET);
        budget.reserve(&frames, charge).await.unwrap().send(frame);
        assert_eq!(budget.queued, MAX_WIRE_FRAME);
    }

    #[tokio::test]
    async fn attach_close_is_sent_while_byte_budget_is_full() {
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            matches!(ws.next().await, Some(Ok(Message::Close(_))))
        });
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        let (frames, _receiver) = tokio_mpsc::channel(256);
        let mut budget = ByteBudget::new(10);
        budget
            .reserve(&frames, 6)
            .await
            .unwrap()
            .send(EventFrame::Sessions);
        let (ctrl_tx, ctrl_rx) = tokio_mpsc::channel(1);
        ctrl_tx.send(AttachControl::Close).await.unwrap();

        let delivered = send_frame_while_servicing_control(
            &frames,
            EventFrame::Sessions,
            6,
            &mut budget,
            &mut ws,
            &mut Upstream {
                ctrl: ctrl_rx,
                proof: None,
            },
            &mut None,
        )
        .await;

        assert!(
            matches!(delivered, Ok(false)),
            "Close ends the pump while the byte budget blocks delivery"
        );
        assert!(server.await.unwrap(), "the peer must receive Close");
    }

    #[tokio::test]
    async fn attach_byte_budget_bounds_maximum_payload_frames() {
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let count = STREAM_BYTE_BUDGET / (MAX_WIRE_PAYLOAD / 2) + 3;
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            for seq in 0..count {
                let frame = if seq == 0 {
                    EventFrame::PaneSnapshot {
                        session: "s1".into(),
                        seq: 0,
                        cols: 80,
                        rows: 24,
                        bytes: vec![b'x'; MAX_WIRE_PAYLOAD / 2],
                    }
                } else {
                    EventFrame::PaneDelta {
                        session: "s1".into(),
                        seq: seq as u64,
                        bytes: vec![b'x'; MAX_WIRE_PAYLOAD / 2],
                    }
                };
                ws.send(Message::Binary(frame.encode().into()))
                    .await
                    .unwrap();
            }
            ws.send(Message::Close(None)).await.unwrap();
        });
        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        let (frames, mut rx) = tokio_mpsc::channel(256);
        let (_ctrl_tx, ctrl_rx) = tokio_mpsc::channel(1);
        let pump = tokio::spawn(async move {
            pump_attach_inner(
                ws,
                &frames,
                Upstream {
                    ctrl: ctrl_rx,
                    proof: None,
                },
                StreamMode::Attach {
                    session: "s1".into(),
                },
                None,
            )
            .await
        });
        let encoded_len = EventFrame::PaneSnapshot {
            session: "s1".into(),
            seq: 0,
            cols: 80,
            rows: 24,
            bytes: vec![b'x'; MAX_WIRE_PAYLOAD / 2],
        }
        .encode()
        .len();

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            rx.len() * encoded_len <= STREAM_BYTE_BUDGET,
            "queued wire-frame bytes must stay within the stream budget"
        );

        for seq in 0..count {
            let frame = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            if seq == 0 {
                assert!(matches!(frame, EventFrame::PaneSnapshot { seq: 0, .. }));
            } else {
                assert!(
                    matches!(frame, EventFrame::PaneDelta { seq: got, .. } if got == seq as u64)
                );
            }
        }
        assert!(matches!(pump.await.unwrap(), StreamEnd::CleanClose));
        server.await.unwrap();
    }

    #[test]
    fn stream_guard_enforces_vocabulary_identity_and_sequence() {
        let snapshot = EventFrame::PaneSnapshot {
            session: "s1".into(),
            seq: 4,
            cols: 80,
            rows: 24,
            bytes: vec![],
        };
        let mut attach = StreamGuard::new(StreamMode::Attach {
            session: "s1".into(),
        });
        assert!(matches!(
            attach.admit(&EventFrame::Hello(Hello {
                proto: PROTO_VERSION,
                proto_min: PROTO_VERSION,
                proto_max: PROTO_VERSION,
                server: "d".into(),
                features: Vec::new(),
                scopes: vec![],
                limits: Box::default(),
            })),
            Err(StreamEnd::Protocol(_))
        ));
        assert!(attach.admit(&snapshot).is_ok());
        assert!(
            attach
                .admit(&EventFrame::PaneSnapshot {
                    session: "s1".into(),
                    seq: 1,
                    cols: 80,
                    rows: 24,
                    bytes: vec![]
                })
                .is_ok(),
            "snapshot resets sequence"
        );

        let mut guard = StreamGuard::new(StreamMode::Attach {
            session: "s1".into(),
        });
        assert!(matches!(
            guard.admit(&EventFrame::Activity { json: "{}".into() }),
            Err(StreamEnd::Protocol(_))
        ));
        assert!(matches!(
            guard.admit(&EventFrame::PaneSnapshot {
                session: "s2".into(),
                seq: 0,
                cols: 80,
                rows: 24,
                bytes: vec![]
            }),
            Err(StreamEnd::IdentityMismatch { .. })
        ));
        assert!(matches!(
            guard.admit(&EventFrame::PaneDelta {
                session: "s1".into(),
                seq: 1,
                bytes: vec![]
            }),
            Err(StreamEnd::Protocol(_))
        ));
        guard.admit(&snapshot).unwrap();
        assert!(matches!(
            guard.admit(&EventFrame::PaneDelta {
                session: "s1".into(),
                seq: 6,
                bytes: vec![]
            }),
            Err(StreamEnd::SequenceGap {
                expected: 5,
                got: 6
            })
        ));

        let mut events = StreamGuard::new(StreamMode::Events {
            filter: FeedFilter::default(),
        });
        assert!(matches!(
            events.admit(&snapshot),
            Err(StreamEnd::Protocol(_))
        ));
    }

    #[test]
    fn layout_stream_accepts_only_its_session_model_vocabulary() {
        let mut stream = StreamGuard::new(StreamMode::Layout {
            session: "s1".into(),
        });
        let model = EventFrame::SessionModel(SessionModel {
            session_id: "s1".into(),
            revision: 1,
            model: serde_json::json!({"groups": []}),
        });
        assert!(stream.admit(&model).is_ok());
        assert!(matches!(
            stream.admit(&EventFrame::FocusChanged(
                thegn_core::control_wire::FocusChanged {
                    session_id: "s2".into(),
                    pane: Some(3),
                }
            )),
            Err(StreamEnd::IdentityMismatch { .. })
        ));
        assert!(matches!(
            stream.admit(&EventFrame::Sessions),
            Err(StreamEnd::Protocol(_))
        ));
    }

    #[test]
    fn layout_stream_requires_a_snapshot_and_contiguous_delta_revisions() {
        let delta = EventFrame::LayoutDelta(LayoutDelta {
            session_id: "s1".into(),
            base_revision: 3,
            revision: 4,
            operations: vec![],
        });
        let mut stream = StreamGuard::new(StreamMode::Layout {
            session: "s1".into(),
        });
        assert!(matches!(
            stream.admit(&delta),
            Err(StreamEnd::Protocol(message)) if message == "layout delta before model snapshot"
        ));
        stream
            .admit(&EventFrame::SessionModel(SessionModel {
                session_id: "s1".into(),
                revision: 2,
                model: serde_json::json!({}),
            }))
            .unwrap();
        assert!(matches!(
            stream.admit(&delta),
            Err(StreamEnd::RevisionGap {
                expected: 2,
                got: 3
            })
        ));
        assert!(matches!(
            stream.admit(&EventFrame::LayoutDelta(LayoutDelta {
                session_id: "s1".into(),
                base_revision: 2,
                revision: 2,
                operations: vec![],
            })),
            Err(StreamEnd::Protocol(message))
                if message == "layout delta revision must advance its base"
        ));
    }

    #[test]
    fn events_stream_rejects_a_hello_after_bootstrap_without_reconnecting() {
        let mut events = StreamGuard::new(StreamMode::Events {
            filter: FeedFilter::default(),
        });
        let end = events
            .admit(&EventFrame::Hello(Hello {
                proto: PROTO_VERSION,
                proto_min: PROTO_VERSION,
                proto_max: PROTO_VERSION,
                server: "test daemon".into(),
                features: Vec::new(),
                scopes: vec![],
                limits: Box::default(),
            }))
            .unwrap_err();
        assert!(matches!(end, StreamEnd::Protocol(_)));
        assert!(!end.reconnects());
    }

    #[test]
    fn events_stream_enforces_the_requested_feed_filter() {
        use thegn_core::control_wire::LeaseEventKind;

        let session_filter = FeedFilter::parse(None, Some("s1"), true).unwrap();
        let mut events = StreamGuard::new(StreamMode::Events {
            filter: session_filter,
        });
        let other_lease = EventFrame::Lease {
            session: "s2".into(),
            kind: LeaseEventKind::Opened,
            expires_at: None,
        };
        assert!(matches!(
            events.admit(&other_lease),
            Err(StreamEnd::IdentityMismatch { expected, got })
                if expected == "s1" && got == "s2"
        ));

        let mut events = StreamGuard::new(StreamMode::Events {
            filter: FeedFilter::parse(None, Some("s1"), true).unwrap(),
        });
        assert!(matches!(
            events.admit(&EventFrame::Activity {
                json: r#"{"session":"s2"}"#.into(),
            }),
            Err(StreamEnd::Protocol(message)) if message == "frame outside requested feed filter"
        ));
        assert!(events.admit(&EventFrame::Sessions).is_ok());
        assert!(events.admit(&EventFrame::Lagged { missed: 3 }).is_ok());

        let mut events = StreamGuard::new(StreamMode::Events {
            filter: FeedFilter::parse(Some("exit"), None, false).unwrap(),
        });
        assert!(matches!(
            events.admit(&EventFrame::Lease {
                session: "s1".into(),
                kind: LeaseEventKind::Opened,
                expires_at: None,
            }),
            Err(StreamEnd::Protocol(message)) if message == "frame outside requested feed filter"
        ));
    }

    #[tokio::test]
    async fn events_socket_rejects_a_frame_for_another_session() {
        use thegn_core::control_wire::LeaseEventKind;
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            for frame in [
                EventFrame::Hello(Hello {
                    proto: PROTO_VERSION,
                    proto_min: PROTO_VERSION,
                    proto_max: PROTO_VERSION,
                    server: "daemon".into(),
                    features: Vec::new(),
                    scopes: vec![],
                    limits: Box::default(),
                }),
                EventFrame::Lease {
                    session: "s2".into(),
                    kind: LeaseEventKind::Opened,
                    expires_at: None,
                },
            ] {
                ws.send(Message::Binary(frame.encode().into()))
                    .await
                    .unwrap();
            }
        });
        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        let (frames, mut rx) = tokio_mpsc::channel(4);
        let (_ctrl_tx, ctrl_rx) = tokio_mpsc::channel(1);
        let (end_tx, end_rx) = tokio::sync::oneshot::channel();
        start_attach(
            ws,
            frames,
            ctrl_rx,
            StreamMode::Events {
                filter: FeedFilter::parse(None, Some("s1"), false).unwrap(),
            },
            None,
            end_tx,
            None,
        )
        .await
        .unwrap();

        assert!(matches!(rx.recv().await, Some(EventFrame::Hello(_))));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), end_rx)
                .await
                .unwrap()
                .unwrap(),
            StreamEnd::IdentityMismatch { expected, got }
                if expected == "s1" && got == "s2"
        ));
        assert!(
            rx.try_recv().is_err(),
            "the unrelated lease must not be delivered"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn websocket_accepts_maximum_size_frames_and_classifies_oversize_as_protocol() {
        use tokio_tungstenite::tungstenite::Message;

        let mut largest = EventFrame::PaneSnapshot {
            session: "s1".into(),
            seq: 0,
            cols: 80,
            rows: 24,
            bytes: Vec::new(),
        };
        let mut encoded_len = largest.encode().len();
        loop {
            if let EventFrame::PaneSnapshot { bytes, .. } = &mut largest {
                bytes.push(b'x');
            }
            let next_encoded_len = largest.encode().len();
            if next_encoded_len == encoded_len {
                if let EventFrame::PaneSnapshot { bytes, .. } = &mut largest {
                    bytes.pop();
                }
                break;
            }
            encoded_len = next_encoded_len;
        }
        let expected_bytes = match &largest {
            EventFrame::PaneSnapshot { bytes, .. } => bytes.len(),
            _ => unreachable!(),
        };
        let largest_encoded_len = largest.encode().len();
        assert!(largest_encoded_len < MAX_WIRE_FRAME);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            for frame in [
                EventFrame::Hello(Hello {
                    proto: PROTO_VERSION,
                    proto_min: PROTO_VERSION,
                    proto_max: PROTO_VERSION,
                    server: "daemon".into(),
                    features: Vec::new(),
                    scopes: vec![],
                    limits: Box::default(),
                }),
                largest,
            ] {
                ws.send(Message::Binary(frame.encode().into()))
                    .await
                    .unwrap();
            }
        });
        let (ws, _) = tokio_tungstenite::connect_async_with_config(
            format!("ws://{addr}"),
            Some(control_ws_config()),
            false,
        )
        .await
        .unwrap();
        let (frames, mut rx) = tokio_mpsc::channel(4);
        let (_ctrl_tx, ctrl_rx) = tokio_mpsc::channel(1);
        let (end_tx, end_rx) = tokio::sync::oneshot::channel();
        start_attach(
            ws,
            frames,
            ctrl_rx,
            StreamMode::Attach {
                session: "s1".into(),
            },
            None,
            end_tx,
            None,
        )
        .await
        .unwrap();
        assert!(matches!(rx.recv().await, Some(EventFrame::Hello(_))));
        assert!(matches!(
            rx.recv().await,
            Some(EventFrame::PaneSnapshot { bytes, .. })
                if bytes.len() == expected_bytes && bytes.iter().all(|byte| *byte == b'x')
        ));
        drop(rx);
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(30), end_rx)
                .await
                .unwrap()
                .unwrap(),
            StreamEnd::TransportLost(_) | StreamEnd::ConsumerGone | StreamEnd::CleanClose
        ));
        server.await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(Message::Binary(
                EventFrame::Hello(Hello {
                    proto: PROTO_VERSION,
                    proto_min: PROTO_VERSION,
                    proto_max: PROTO_VERSION,
                    server: "daemon".into(),
                    features: Vec::new(),
                    scopes: vec![],
                    limits: Box::default(),
                })
                .encode()
                .into(),
            ))
            .await
            .unwrap();
            if let Err(error) = ws
                .send(Message::Binary(vec![0u8; MAX_WIRE_FRAME + 1].into()))
                .await
            {
                tracing::debug!(%error, "client closed on oversize frame, as expected");
            }
        });
        let (ws, _) = tokio_tungstenite::connect_async_with_config(
            format!("ws://{addr}"),
            Some(control_ws_config()),
            false,
        )
        .await
        .unwrap();
        let (frames, _rx) = tokio_mpsc::channel(1);
        let (_ctrl_tx, ctrl_rx) = tokio_mpsc::channel(1);
        let (end_tx, end_rx) = tokio::sync::oneshot::channel();
        start_attach(
            ws,
            frames,
            ctrl_rx,
            StreamMode::Events {
                filter: FeedFilter::default(),
            },
            None,
            end_tx,
            None,
        )
        .await
        .unwrap();
        let end = tokio::time::timeout(Duration::from_secs(30), end_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(&end, StreamEnd::Protocol(_)));
        assert!(!end.reconnects());
        server.await.unwrap();
    }

    #[test]
    fn stream_end_reconnect_classification_is_explicit() {
        assert!(StreamEnd::TransportLost("eof".into()).reconnects());
        assert!(StreamEnd::LivenessTimeout.reconnects());
        assert!(
            StreamEnd::SequenceGap {
                expected: 2,
                got: 4
            }
            .reconnects()
        );
        assert!(!StreamEnd::CleanClose.reconnects());
        assert!(!StreamEnd::Protocol("bad".into()).reconnects());
        assert!(
            !StreamEnd::IdentityMismatch {
                expected: "a".into(),
                got: "b".into()
            }
            .reconnects()
        );
    }

    #[tokio::test]
    async fn remote_liveness_timeout_ends_stream() {
        use tokio_tungstenite::tungstenite::Message;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let hello = EventFrame::Hello(Hello {
                proto: PROTO_VERSION,
                proto_min: PROTO_VERSION,
                proto_max: PROTO_VERSION,
                server: "daemon".into(),
                features: Vec::new(),
                scopes: vec![],
                limits: Box::default(),
            });
            ws.send(Message::Binary(hello.encode().into()))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(400)).await;
        });
        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        let (frames, mut rx) = tokio_mpsc::channel(2);
        let (ctrl_tx, ctrl_rx) = tokio_mpsc::channel(1);
        let (end_tx, end_rx) = tokio::sync::oneshot::channel();
        start_attach(
            ws,
            frames,
            ctrl_rx,
            StreamMode::Events {
                filter: FeedFilter::default(),
            },
            Some(Liveness {
                ping_every: Duration::from_millis(50),
                read_idle: Duration::from_millis(150),
            }),
            end_tx,
            None,
        )
        .await
        .unwrap();
        assert!(matches!(rx.recv().await, Some(EventFrame::Hello(_))));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), end_rx)
                .await
                .unwrap()
                .unwrap(),
            StreamEnd::LivenessTimeout
        ));
        drop(ctrl_tx);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn sequence_gap_is_terminal_before_the_bad_delta_is_delivered() {
        use tokio_tungstenite::tungstenite::Message;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let frames = [
                EventFrame::Hello(Hello {
                    proto: PROTO_VERSION,
                    proto_min: PROTO_VERSION,
                    proto_max: PROTO_VERSION,
                    server: "daemon".into(),
                    features: Vec::new(),
                    scopes: vec![],
                    limits: Box::default(),
                }),
                EventFrame::PaneSnapshot {
                    session: "s1".into(),
                    seq: 0,
                    cols: 80,
                    rows: 24,
                    bytes: vec![],
                },
                EventFrame::PaneDelta {
                    session: "s1".into(),
                    seq: 2,
                    bytes: b"bad".to_vec(),
                },
            ];
            for frame in frames {
                ws.send(Message::Binary(frame.encode().into()))
                    .await
                    .unwrap();
            }
        });
        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        let (frames, mut rx) = tokio_mpsc::channel(4);
        let (_ctrl_tx, ctrl_rx) = tokio_mpsc::channel(1);
        let (end_tx, end_rx) = tokio::sync::oneshot::channel();
        start_attach(
            ws,
            frames,
            ctrl_rx,
            StreamMode::Attach {
                session: "s1".into(),
            },
            None,
            end_tx,
            None,
        )
        .await
        .unwrap();
        assert!(matches!(rx.recv().await, Some(EventFrame::Hello(_))));
        assert!(matches!(
            rx.recv().await,
            Some(EventFrame::PaneSnapshot { .. })
        ));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), end_rx)
                .await
                .unwrap()
                .unwrap(),
            StreamEnd::SequenceGap {
                expected: 1,
                got: 2
            }
        ));
        assert!(
            rx.try_recv().is_err(),
            "the invalid delta must never reach the consumer"
        );
        server.await.unwrap();
    }

    #[test]
    fn issue_repo_context_is_encoded_as_a_distinct_query_parameter() {
        let path = encoded_issue_path("linear:TEAM-1", "").unwrap();
        assert_eq!(
            with_repo_query(path, Some("/repo with space")),
            "/v1/issues/linear%3ATEAM-1?repo=%2Frepo%20with%20space"
        );
        assert_eq!(with_repo_query("/v1/issues".into(), None), "/v1/issues");
    }

    #[test]
    fn dispatches_path_carries_limit_and_before() {
        assert_eq!(ControlClient::dispatches_path(None, None), "/v1/dispatches");
        assert_eq!(
            ControlClient::dispatches_path(Some(5), None),
            "/v1/dispatches?limit=5"
        );
        assert_eq!(
            ControlClient::dispatches_path(Some(5), Some(7)),
            "/v1/dispatches?limit=5&before=7"
        );
        assert_eq!(
            ControlClient::dispatches_path(None, Some(7)),
            "/v1/dispatches?before=7"
        );
    }

    #[test]
    fn dispatch_page_without_metadata_parses_as_untruncated() {
        assert_eq!(
            serde_json::from_value::<super::super::DispatchPage>(json!({"dispatches": []}))
                .unwrap(),
            super::super::DispatchPage::default()
        );
    }

    async fn one_response_client(
        origin: bool,
        content_type: Option<&str>,
        body: &[u8],
        path: &str,
    ) -> Result<Value> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let body = body.to_vec();
        let content_type = content_type.map(str::to_owned);
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            const MAX_HEADERS: usize = 64 * 1024;
            let mut request = Vec::with_capacity(4096);
            loop {
                let mut chunk = [0; 1024];
                let n = stream.read(&mut chunk).await.unwrap();
                assert!(n > 0, "client closed before complete request headers");
                request.extend_from_slice(&chunk[..n]);
                assert!(
                    request.len() <= MAX_HEADERS,
                    "request headers exceeded bound"
                );
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let content_type = content_type
                .as_deref()
                .map_or(String::new(), |value| format!("Content-Type: {value}\r\n"));
            let header = format!(
                "HTTP/1.1 200 OK\r\n{content_type}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(header.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
        });
        let client = if origin {
            ControlClient::new(ControlAddr::HttpOrigin {
                origin: format!("http://{addr}"),
                token: "protocol-token".into(),
            })
        } else {
            ControlClient::new(ControlAddr::Tcp {
                addr: addr.to_string(),
                token: "protocol-token".into(),
            })
        };
        let result = match path {
            "/v1/worktrees" => client.worktrees().await.map(|_| Value::Bool(true)),
            "/v1/pr/status" => client.pr_status().await.map(|_| Value::Bool(true)),
            "/v1/automations" => client.automations_list().await.map(|_| Value::Bool(true)),
            "/v1/issues" => client
                .issues_list(&thegn_core::issue::IssueFilter::default(), None)
                .await
                .map(|_| Value::Bool(true)),
            "/v1/dispatches" => client
                .dispatches_list(None, None)
                .await
                .map(|_| Value::Bool(true)),
            "/v1/notify" => client
                .notify_push(&super::super::PushedNote {
                    title: "test".into(),
                    body: String::new(),
                    urgency: None,
                    source: None,
                    kind: None,
                    worktree: None,
                    automation_origin: None,
                })
                .await
                .map(Value::from),
            "/v1/editor/open" => client
                .open_editor(&super::super::EditorOpenRequest {
                    worktree: "/tmp".into(),
                    path: None,
                    line: None,
                    col: None,
                })
                .await
                .map(|()| Value::Null),
            path if path.ends_with("/snapshot") => {
                client.snapshot("s1").await.map(|_| Value::Bool(true))
            }
            "/v1/sessions/s1/model" => client.session_model("s1").await.map(|_| Value::Bool(true)),
            "/v1/sessions/s1/layout/apply" => client
                .apply_layout(&ApplyLayoutRequest {
                    session_id: "s1".into(),
                    expected_epoch: "epoch".into(),
                    base_revision: 1,
                    operation_id: "op".into(),
                    operations: Vec::new(),
                })
                .await
                .map(|_| Value::Bool(true)),
            _ => client.call_raw("GET", path, None).await,
        };
        server.await.unwrap();
        result
    }

    #[tokio::test]
    async fn http_origin_reuses_one_connection_across_client_clones() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let accepted_by_server = Arc::clone(&accepted);
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                accepted_by_server.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    for request_no in 0..2 {
                        let mut line = Vec::new();
                        loop {
                            line.clear();
                            if stream.read_until(b'\n', &mut line).await.unwrap() == 0 {
                                return;
                            }
                            if line == b"\r\n" {
                                break;
                            }
                        }
                        let connection = if request_no == 0 {
                            "keep-alive"
                        } else {
                            "close"
                        };
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: {connection}\r\n\r\n{{}}"
                        );
                        stream
                            .get_mut()
                            .write_all(response.as_bytes())
                            .await
                            .unwrap();
                    }
                });
            }
        });

        let client = ControlClient::new(ControlAddr::HttpOrigin {
            origin: format!("http://{addr}"),
            token: "pool-token".into(),
        });
        client.clone().health().await.unwrap();
        client.health().await.unwrap();

        assert_eq!(accepted.load(Ordering::Relaxed), 1);
        server.abort();
    }

    #[test]
    fn only_http_origins_construct_a_reqwest_transport() {
        let unix = ControlClient::new(ControlAddr::Unix("/tmp/thegn-control.sock".into()));
        assert!(unix.http_client.is_none());

        let tcp = ControlClient::new(ControlAddr::Tcp {
            addr: "127.0.0.1:5380".into(),
            token: "tcp-token".into(),
        });
        assert!(tcp.http_client.is_none());

        let http = ControlClient::new(ControlAddr::HttpOrigin {
            origin: "http://127.0.0.1:5380".into(),
            token: "http-token".into(),
        });
        assert!(http.http_client.is_some());
    }

    #[tokio::test]
    async fn failed_http_transport_initialization_is_fail_closed_and_typed() {
        let client = ControlClient {
            addr: ControlAddr::HttpOrigin {
                origin: "http://127.0.0.1:1".into(),
                token: "must-not-be-sent".into(),
            },
            http_client: Some(Err(ControlTransportError)),
            #[cfg(feature = "iroh")]
            iroh_session: None,
            limits: ControlLimits::default(),
            attach_sizes: AttachSizes::default(),
        };

        let error = client
            .health()
            .await
            .expect_err("a failed transport must not use a degraded client");
        assert!(
            error.downcast_ref::<ControlTransportError>().is_some(),
            "transport initialization failures must remain typed: {error:#}"
        );
    }

    #[tokio::test]
    async fn different_http_origin_clients_keep_in_flight_work_on_old_client() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn serve_one(listener: tokio::net::TcpListener, delay: std::time::Duration) {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                let mut chunk = [0; 1024];
                let n = stream.read(&mut chunk).await.unwrap();
                assert!(n > 0, "client closed before sending request");
                request.extend_from_slice(&chunk[..n]);
                assert!(request.len() <= 64 * 1024, "request headers exceeded bound");
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            tokio::time::sleep(delay).await;
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                )
                .await
                .unwrap();
        }

        let old_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let old_addr = old_listener.local_addr().unwrap();
        let old_server = tokio::spawn(serve_one(
            old_listener,
            std::time::Duration::from_millis(20),
        ));
        let old_client = ControlClient::new(ControlAddr::HttpOrigin {
            origin: format!("http://{old_addr}"),
            token: "old-token".into(),
        });
        let old_request = tokio::spawn({
            let client = old_client.clone();
            async move { client.health().await }
        });
        drop(old_client);

        let replacement_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let replacement_addr = replacement_listener.local_addr().unwrap();
        let replacement_server =
            tokio::spawn(serve_one(replacement_listener, std::time::Duration::ZERO));
        let replacement = ControlClient::new(ControlAddr::HttpOrigin {
            origin: format!("http://{replacement_addr}"),
            token: "new-token".into(),
        });

        // This branch has no config-reload owner to exercise. The property
        // established here is limited to independently constructed clients
        // for different effective origins: replacing the caller's handle
        // does not cancel work already using the old client.
        assert_ne!(old_addr, replacement_addr);
        replacement.health().await.unwrap();
        old_request.await.unwrap().unwrap();
        old_server.await.unwrap();
        replacement_server.await.unwrap();
    }

    /// WS00-P1-11: a reply that does not echo a sent security field kills the
    /// session it just opened and refuses with the typed `daemon-skew` error.
    #[tokio::test]
    async fn client_kills_session_on_skew() {
        use super::super::open_fields::{DaemonSkew, OpenField};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // A scripted daemon: answer one request and report its request line.
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                let mut chunk = [0; 1024];
                let n = stream.read(&mut chunk).await.unwrap();
                assert!(n > 0, "client closed before sending request");
                request.extend_from_slice(&chunk[..n]);
                assert!(request.len() <= 64 * 1024, "request headers exceeded bound");
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                )
                .await
                .unwrap();
            String::from_utf8_lossy(&request)
                .lines()
                .next()
                .unwrap_or_default()
                .to_string()
        });
        let client = ControlClient::new(ControlAddr::HttpOrigin {
            origin: format!("http://{addr}"),
            token: "skew-token".into(),
        });

        // Nothing sent: the reply passes through untouched, with no request.
        let info = SessionInfo {
            id: "s-skew".into(),
            ..Default::default()
        };
        let passed = client.refuse_on_skew(&[], info.clone()).await.unwrap();
        assert_eq!(passed, info);

        // An older daemon's reply (no `honoured`) to a spec that sent a field.
        let error = client
            .refuse_on_skew(&[OpenField::EnvScrub], info)
            .await
            .expect_err("an unechoed security field must refuse");
        let skew = error
            .downcast_ref::<DaemonSkew>()
            .expect("the refusal stays typed");
        assert_eq!(skew.missing, vec![OpenField::EnvScrub]);
        assert!(error.to_string().starts_with("daemon-skew:"), "{error:#}");
        let request_line = server.await.unwrap();
        assert!(
            request_line.starts_with("DELETE /v1/sessions/s-skew "),
            "the refused session must be killed: {request_line}"
        );
    }

    /// A security-relevant `OpenSpec` field sent the generic way
    /// (`thegn api call sessions.open`, MCP, plugin `host.call`) must still
    /// require the daemon's `honoured` echo: an older daemon ignores the field,
    /// so `call_raw` kills the fresh session and refuses with `daemon-skew`.
    #[tokio::test]
    async fn call_raw_sessions_open_refuses_unhonoured_security_field() {
        use super::super::open_fields::{DaemonSkew, OpenField};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let reply = serde_json::to_string(&SessionInfo {
            id: "s-skew".into(),
            ..Default::default()
        })
        .unwrap();
        let server = tokio::spawn(async move {
            let mut lines = Vec::new();
            for index in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let header_end = loop {
                    let mut chunk = [0; 1024];
                    let n = stream.read(&mut chunk).await.unwrap();
                    assert!(n > 0, "client closed before sending request");
                    request.extend_from_slice(&chunk[..n]);
                    assert!(request.len() <= 64 * 1024, "request headers exceeded bound");
                    if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let content_length = String::from_utf8_lossy(&request[..header_end])
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("Content-Length:")
                            .or_else(|| line.strip_prefix("content-length:"))
                    })
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                let needed = header_end.saturating_add(content_length);
                assert!(needed <= 64 * 1024, "request body exceeded bound");
                while request.len() < needed {
                    let mut chunk = [0; 1024];
                    let n = stream.read(&mut chunk).await.unwrap();
                    assert!(n > 0, "client closed before sending request body");
                    request.extend_from_slice(&chunk[..n]);
                    assert!(request.len() <= 64 * 1024, "request body exceeded bound");
                }
                let body = if index == 0 { reply.as_str() } else { "{}" };
                let header = format!(
                    concat!(
                        "HTTP/1.1 200 OK\r\n",
                        "Content-Type: application/json\r\n",
                        "Content-Length: {}\r\n",
                        "Connection: close\r\n\r\n"
                    ),
                    body.len()
                );
                stream.write_all(header.as_bytes()).await.unwrap();
                stream.write_all(body.as_bytes()).await.unwrap();
                lines.push(
                    String::from_utf8_lossy(&request)
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_string(),
                );
            }
            lines
        });
        let client = ControlClient::new(ControlAddr::HttpOrigin {
            origin: format!("http://{addr}"),
            token: "skew-token".into(),
        });
        let body = serde_json::to_value(&OpenSpec {
            rows: 24,
            cols: 80,
            secret_env_file_path: Some("/state/thegn/run/sandbox-env/pane.env".into()),
            ..Default::default()
        })
        .unwrap();
        let error = client
            .call_raw("POST", "/v1/sessions", Some(body))
            .await
            .expect_err("an unhonoured security field must refuse through call_raw");
        let skew = error
            .downcast_ref::<DaemonSkew>()
            .expect("the refusal stays typed");
        assert_eq!(skew.missing, vec![OpenField::SecretEnvFile]);
        let lines = server.await.unwrap();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("POST /v1/sessions "), "{lines:?}");
        assert!(
            lines[1].starts_with("DELETE /v1/sessions/s-skew "),
            "the refused session must be killed: {lines:?}"
        );
    }

    /// THE-3309: a session id is one path segment. `thegn session close
    /// 'x/../../other'` must hit the kill route for that literal id, not a
    /// different route the traversal would select.
    #[tokio::test]
    async fn session_ids_are_encoded_as_one_path_segment() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut lines = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let header_end = loop {
                    let mut chunk = [0; 1024];
                    let n = stream.read(&mut chunk).await.unwrap();
                    assert!(n > 0, "client closed before sending request");
                    request.extend_from_slice(&chunk[..n]);
                    assert!(request.len() <= 64 * 1024, "request headers exceeded bound");
                    if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let content_length = String::from_utf8_lossy(&request[..header_end])
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("Content-Length:")
                            .or_else(|| line.strip_prefix("content-length:"))
                    })
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                let needed = header_end.saturating_add(content_length);
                assert!(needed <= 64 * 1024, "request body exceeded bound");
                while request.len() < needed {
                    let mut chunk = [0; 1024];
                    let n = stream.read(&mut chunk).await.unwrap();
                    assert!(n > 0, "client closed before sending request body");
                    request.extend_from_slice(&chunk[..n]);
                    assert!(request.len() <= 64 * 1024, "request body exceeded bound");
                }
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    )
                    .await
                    .unwrap();
                lines.push(
                    String::from_utf8_lossy(&request)
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_string(),
                );
            }
            lines
        });
        let client = ControlClient::new(ControlAddr::HttpOrigin {
            origin: format!("http://{addr}"),
            token: "segment-token".into(),
        });

        client.kill("x/../../other").await.unwrap();
        client
            .wait("a?b#c", json!({ "kind": "exit" }), Some(0))
            .await
            .unwrap();

        // Dot segments are normalised even when encoded, so they never leave.
        for refused in ["", ".", ".."] {
            let error = client.kill(refused).await.unwrap_err().to_string();
            assert!(error.contains("session id"), "{refused:?}: {error}");
        }

        let lines = server.await.unwrap();
        assert!(
            lines[0].starts_with("DELETE /v1/sessions/x%2F..%2F..%2Fother "),
            "{}",
            lines[0]
        );
        assert!(
            lines[1].starts_with("POST /v1/sessions/a%3Fb%23c/wait "),
            "{}",
            lines[1]
        );
    }

    #[test]
    fn response_parser_keeps_success_protocol_errors_typed_and_fixed() {
        let valid = parse_response_body(200, Some("application/json; charset=utf-8"), br#"{}"#)
            .expect("valid JSON success response");
        assert_eq!(valid, Value::Object(Default::default()));

        for (content_type, body, expected) in [
            (
                Some("application/json"),
                b"".as_slice(),
                ControlProtocolError::EmptySuccessBody,
            ),
            (
                Some("text/html"),
                br#"{}"#.as_slice(),
                ControlProtocolError::MissingJsonContentType,
            ),
            (
                None,
                br#"{}"#.as_slice(),
                ControlProtocolError::MissingJsonContentType,
            ),
            (
                Some("application/json"),
                b"{truncated".as_slice(),
                ControlProtocolError::InvalidJson,
            ),
        ] {
            let error = parse_response_body(200, content_type, body).unwrap_err();
            assert_eq!(
                error.downcast_ref::<ControlProtocolError>(),
                Some(&expected)
            );
            let rendered = format!("{error:#}");
            assert!(!rendered.contains("truncated"));
            assert!(!rendered.contains("text/html"));
        }

        assert_eq!(
            parse_response_body(404, Some("text/html"), b"not-json").unwrap(),
            Value::Null
        );
        assert_eq!(
            parse_response_body(404, Some("application/json"), br#"{"error":"gone"}"#).unwrap(),
            serde_json::json!({"error": "gone"})
        );
        let redirect = ControlRequestError::new(307, "control endpoint redirect refused");
        assert_eq!(
            redirect.to_string(),
            "control endpoint redirect refused (http 307)"
        );
    }

    #[tokio::test]
    async fn successful_control_replies_require_json_and_do_not_fabricate_envelopes() {
        for (path, valid, missing) in [
            (
                "/v1/worktrees",
                br#"{"worktrees":[]}"#.as_slice(),
                br#"{}"#.as_slice(),
            ),
            (
                "/v1/pr/status",
                br#"{"prs":[]}"#.as_slice(),
                br#"{}"#.as_slice(),
            ),
            (
                "/v1/automations",
                br#"{"rules":[]}"#.as_slice(),
                br#"{}"#.as_slice(),
            ),
            (
                "/v1/issues",
                br#"{"issues":[],"complete":true,"incomplete":[]}"#.as_slice(),
                br#"{}"#.as_slice(),
            ),
            (
                "/v1/dispatches",
                br#"{"dispatches":[]}"#.as_slice(),
                br#"{}"#.as_slice(),
            ),
        ] {
            for origin in [false, true] {
                let valid_result = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    one_response_client(origin, Some("application/json"), valid, path),
                )
                .await
                .expect("valid collection probe exceeded timeout");
                assert!(
                    valid_result.is_ok(),
                    "origin={origin}, path={path}, result={valid_result:?}"
                );

                let missing_result = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    one_response_client(origin, Some("application/json"), missing, path),
                )
                .await
                .expect("missing collection envelope probe exceeded timeout");
                assert!(
                    missing_result.is_err(),
                    "origin={origin}, path={path}, result={missing_result:?}"
                );
            }
        }

        for origin in [false, true] {
            for (content_type, body, expected, protocol_error) in [
                (
                    Some("application/json"),
                    br#"{"worktrees": []}"#.as_slice(),
                    true,
                    None,
                ),
                (
                    Some("application/json"),
                    b"{truncated".as_slice(),
                    false,
                    Some(ControlProtocolError::InvalidJson),
                ),
                (
                    Some("text/html"),
                    br#"{"worktrees": []}"#.as_slice(),
                    false,
                    Some(ControlProtocolError::MissingJsonContentType),
                ),
                (Some("application/json"), br#"{}"#.as_slice(), false, None),
                (
                    None,
                    br#"{"worktrees": []}"#.as_slice(),
                    false,
                    Some(ControlProtocolError::MissingJsonContentType),
                ),
                (
                    Some("application/json"),
                    b"".as_slice(),
                    false,
                    Some(ControlProtocolError::EmptySuccessBody),
                ),
            ] {
                let result = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    one_response_client(origin, content_type, body, "/v1/worktrees"),
                )
                .await
                .expect("protocol response probe exceeded timeout");
                assert_eq!(
                    result.is_ok(),
                    expected,
                    "origin={origin}, body={body:?}, result={result:?}"
                );
                if !expected {
                    let error = result.unwrap_err();
                    assert_eq!(
                        error.downcast_ref::<ControlProtocolError>().copied(),
                        protocol_error,
                        "origin={origin}, body={body:?}"
                    );
                    let error = format!("{error:#}");
                    assert!(!error.contains("truncated"));
                }
            }
        }
    }

    #[tokio::test]
    async fn snapshot_requires_identity_dimensions_and_payload_on_both_transports() {
        for origin in [false, true] {
            for (body, expected) in [
                (
                    br#"{"session":"s1","seq":7,"rows":24,"cols":80,"ansi_b64":""}"#.as_slice(),
                    true,
                ),
                (
                    br#"{"session":"other","seq":7,"rows":24,"cols":80,"ansi_b64":""}"#.as_slice(),
                    false,
                ),
                (
                    br#"{"session":"s1","seq":7,"rows":65536,"cols":80,"ansi_b64":""}"#.as_slice(),
                    false,
                ),
                (
                    br#"{"session":"s1","seq":7,"rows":1001,"cols":2,"ansi_b64":""}"#.as_slice(),
                    false,
                ),
                (
                    br#"{"session":"s1","seq":7,"rows":2,"cols":1001,"ansi_b64":""}"#.as_slice(),
                    false,
                ),
                (
                    br#"{"session":"s1","seq":7,"rows":0,"cols":2,"ansi_b64":""}"#.as_slice(),
                    false,
                ),
                (
                    br#"{"session":"s1","seq":7,"rows":2,"cols":0,"ansi_b64":""}"#.as_slice(),
                    false,
                ),
                (
                    br#"{"session":"s1","seq":7,"rows":24,"cols":80}"#.as_slice(),
                    false,
                ),
            ] {
                let result = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    one_response_client(
                        origin,
                        Some("application/json"),
                        body,
                        "/v1/sessions/s1/snapshot",
                    ),
                )
                .await
                .expect("snapshot protocol probe exceeded timeout");
                assert_eq!(
                    result.is_ok(),
                    expected,
                    "origin={origin}, body={body:?}, result={result:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn session_model_and_layout_delta_require_matching_session_identity() {
        let model_match = br#"{"session_id":"s1","revision":1,"model":{}}"#;
        let model_other = br#"{"session_id":"s2","revision":1,"model":{}}"#;
        let delta_match = br#"{
            "outcome":"delta",
            "delta":{
                "session_id":"s1",
                "base_revision":1,
                "revision":2,
                "operations":[]
            }
        }"#;
        let delta_other = br#"{
            "outcome":"delta",
            "delta":{
                "session_id":"s2",
                "base_revision":1,
                "revision":2,
                "operations":[]
            }
        }"#;
        for origin in [false, true] {
            for (path, body, expected) in [
                ("/v1/sessions/s1/model", model_match.as_slice(), true),
                ("/v1/sessions/s1/model", model_other.as_slice(), false),
                ("/v1/sessions/s1/layout/apply", delta_match.as_slice(), true),
                (
                    "/v1/sessions/s1/layout/apply",
                    delta_other.as_slice(),
                    false,
                ),
            ] {
                let result = tokio::time::timeout(
                    Duration::from_secs(3),
                    one_response_client(origin, Some("application/json"), body, path),
                )
                .await
                .expect("identity probe exceeded timeout");
                assert_eq!(result.is_ok(), expected, "origin={origin}, path={path}");
            }
        }
    }

    #[test]
    fn authoritative_roster_rejects_missing_malformed_or_empty_identities() {
        assert!(
            parse_session_roster(serde_json::json!({"sessions": []}))
                .unwrap()
                .is_empty()
        );
        let session = SessionInfo {
            id: "live".into(),
            ..Default::default()
        };
        assert_eq!(
            parse_session_roster(serde_json::json!({"sessions": [session]}))
                .unwrap()
                .len(),
            1
        );
        for invalid in [
            serde_json::json!({}),
            serde_json::json!({"sessions": null}),
            serde_json::json!({"sessions": [{}]}),
            serde_json::json!({"sessions": [SessionInfo::default()]}),
        ] {
            assert!(parse_session_roster(invalid).is_err());
        }
    }

    #[test]
    fn session_roster_moves_owned_sessions_without_copying_ids() {
        let session = SessionInfo {
            id: "roster-session-id-retained".into(),
            ..Default::default()
        };
        let response = serde_json::json!({"sessions": [session]});
        let source_ptr = response["sessions"][0]["id"]
            .as_str()
            .expect("fixture id is a string")
            .as_ptr();
        let parsed = parse_session_roster(response).unwrap();
        assert_eq!(parsed[0].id.as_ptr(), source_ptr);
    }

    #[test]
    fn take_required_array_moves_the_field_and_preserves_shape_errors() {
        let mut response = serde_json::json!({"items": [{"name": "retained-name"}]});
        let source_ptr = response["items"][0]["name"]
            .as_str()
            .expect("fixture name is a string")
            .as_ptr();
        let moved = take_required_array(&mut response, "items").unwrap();
        assert_eq!(moved[0]["name"].as_str().unwrap().as_ptr(), source_ptr);
        assert!(response["items"].is_null());

        let mut missing = serde_json::json!({});
        assert!(
            take_required_array(&mut missing, "items")
                .unwrap_err()
                .to_string()
                .contains("missing required `items` field")
        );
        let mut wrong_shape = serde_json::json!({"items": {}});
        assert!(
            take_required_array(&mut wrong_shape, "items")
                .unwrap_err()
                .to_string()
                .contains("was not an array")
        );
    }

    #[test]
    fn remote_address_debug_redacts_the_bearer() {
        let token = "tgc1_public_secret";
        let rendered = format!(
            "{:?}",
            ControlAddr::Tcp {
                addr: "control.example.test:443".into(),
                token: token.into(),
            }
        );
        assert!(rendered.contains("control.example.test:443"));
        assert!(rendered.contains("[REDACTED]"));
        assert!(!rendered.contains(token));

        let rendered = format!(
            "{:?}",
            ControlAddr::HttpOrigin {
                origin: "https://control.example.test:443".into(),
                token: token.into(),
            }
        );
        assert!(rendered.contains("https://control.example.test:443"));
        assert!(rendered.contains("[REDACTED]"));
        assert!(!rendered.contains(token));
    }

    #[test]
    fn http_origin_is_an_origin_not_a_socket_or_arbitrary_url() {
        assert!(parse_http_origin("https://control.example.test:443").is_ok());
        assert!(parse_http_origin("control.example.test:443").is_err());
        assert!(parse_http_origin("ssh://control.example.test:443").is_err());
        assert!(parse_http_origin("https://user@control.example.test:443").is_err());
        assert!(parse_http_origin("https://control.example.test:443/prefix").is_err());
        assert!(parse_http_origin("https://control.example.test:443?token=nope").is_err());
        assert_eq!(
            websocket_url("https://control.example.test:443", "/v1/events").unwrap(),
            "wss://control.example.test/v1/events"
        );
        assert_eq!(
            websocket_url("http://127.0.0.1:5380", "/v1/events?kinds=exit").unwrap(),
            "ws://127.0.0.1:5380/v1/events?kinds=exit"
        );
    }

    #[test]
    fn http_origin_authority_matches_unary_and_websocket_endpoints() {
        for (origin, authority, request_url, websocket) in [
            (
                "https://[::1]:8443",
                "[::1]:8443",
                "https://[::1]:8443/v1/events",
                "wss://[::1]:8443/v1/events",
            ),
            (
                "https://[::1]",
                "[::1]",
                "https://[::1]/v1/events",
                "wss://[::1]/v1/events",
            ),
            (
                "https://[::1]:443",
                "[::1]",
                "https://[::1]/v1/events",
                "wss://[::1]/v1/events",
            ),
            (
                "http://[::1]:8080",
                "[::1]:8080",
                "http://[::1]:8080/v1/events",
                "ws://[::1]:8080/v1/events",
            ),
            (
                "http://[::1]",
                "[::1]",
                "http://[::1]/v1/events",
                "ws://[::1]/v1/events",
            ),
            (
                "http://[::1]:80",
                "[::1]",
                "http://[::1]/v1/events",
                "ws://[::1]/v1/events",
            ),
            (
                "http://127.0.0.1",
                "127.0.0.1",
                "http://127.0.0.1/v1/events",
                "ws://127.0.0.1/v1/events",
            ),
            (
                "http://127.0.0.1:80",
                "127.0.0.1",
                "http://127.0.0.1/v1/events",
                "ws://127.0.0.1/v1/events",
            ),
            (
                "http://127.0.0.1:5380",
                "127.0.0.1:5380",
                "http://127.0.0.1:5380/v1/events",
                "ws://127.0.0.1:5380/v1/events",
            ),
            (
                "https://control.example.test",
                "control.example.test",
                "https://control.example.test/v1/events",
                "wss://control.example.test/v1/events",
            ),
            (
                "https://control.example.test:8443",
                "control.example.test:8443",
                "https://control.example.test:8443/v1/events",
                "wss://control.example.test:8443/v1/events",
            ),
        ] {
            assert_eq!(origin_authority(origin).unwrap(), authority, "{origin}");
            assert_eq!(
                origin_request_url(origin, "/v1/events")
                    .unwrap()
                    .to_string(),
                request_url,
                "{origin} unary endpoint"
            );
            assert_eq!(
                websocket_url(origin, "/v1/events").unwrap(),
                websocket,
                "{origin}"
            );
        }
    }

    #[test]
    fn http_origin_rejects_scoped_ipv6_zone_ids_with_url_2_5_8() {
        assert!(parse_http_origin("https://[fe80::1%25eth0]/").is_err());
    }

    #[tokio::test]
    async fn http_origin_merge_add_crosses_a_real_tcp_listener_with_bearer() {
        use axum::Json;
        use axum::extract::Request;
        use axum::routing::post;

        async fn echo(request: Request) -> Json<Value> {
            let authorization = request
                .headers()
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();
            let bytes = axum::body::to_bytes(request.into_body(), 8 * 1024)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            Json(json!({
                "authorization": authorization,
                "worktree": body["worktree"],
            }))
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                axum::Router::new().route("/v1/merge/add", post(echo)),
            )
            .await
            .unwrap();
        });
        let client = ControlClient::new(ControlAddr::HttpOrigin {
            origin: format!("http://{addr}"),
            token: "route-token".into(),
        });
        let reply = client.merge_add("/registered/remote").await.unwrap();
        assert_eq!(reply["authorization"], "Bearer route-token");
        assert_eq!(reply["worktree"], "/registered/remote");
        server.abort();
    }

    /// A redirect whose declared body exceeds the response cap is still
    /// reported as a refused redirect on the HTTP-origin transport, as it is
    /// on the unix/TCP transport, not as an oversized response.
    #[tokio::test]
    async fn http_origin_reports_oversized_redirect_as_redirect() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let mut chunk = [0; 1024];
                let n = stream.read(&mut chunk).await.unwrap();
                assert!(n > 0, "client closed before request headers");
                request.extend_from_slice(&chunk[..n]);
            }
            let body = "x".repeat(4096);
            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://build-host-1/elsewhere\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            // best-effort: the redirect client may drop the body right after
            // reading the headers, closing the socket mid-write.
            let _ = stream.write_all(response.as_bytes()).await;
        });
        let client = ControlClient::new(ControlAddr::HttpOrigin {
            origin: format!("http://{addr}"),
            token: "route-token".into(),
        })
        .with_limits(ControlLimits {
            max_response_bytes: 64,
            ..ControlLimits::default()
        });
        let error = client.health().await.expect_err("redirects are refused");
        assert!(
            error.downcast_ref::<ControlBoundError>().is_none(),
            "an oversized redirect must not read as a size-limit failure: {error:#}"
        );
        let request = error
            .downcast_ref::<ControlRequestError>()
            .expect("a redirect is a refused control request");
        assert_eq!(request.status(), 302);
        assert_eq!(request.message(), "control endpoint redirect refused");
        server.await.unwrap();
    }

    /// A redirect is an endpoint-contract error for both client transports.
    /// The second listener is deliberately a different authority so this
    /// catches the sensitive-body replay that 307/308 would otherwise permit.
    #[tokio::test]
    async fn control_requests_never_follow_redirects_or_replay_credentials() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn probe(status: u16, origin: bool) -> (bool, Vec<u8>, String) {
            async fn consume_request(stream: &mut tokio::net::TcpStream) {
                const MAX_REQUEST: usize = 64 * 1024;
                let mut request = Vec::with_capacity(4096);
                let header_end = loop {
                    let mut chunk = [0; 1024];
                    let n = stream.read(&mut chunk).await.unwrap();
                    assert!(n > 0, "redirect source closed before request headers");
                    request.extend_from_slice(&chunk[..n]);
                    assert!(
                        request.len() <= MAX_REQUEST,
                        "fixture request exceeded bound"
                    );
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let content_length = String::from_utf8_lossy(&request[..header_end])
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("Content-Length:")
                            .or_else(|| line.strip_prefix("content-length:"))
                    })
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                let needed = header_end.saturating_add(content_length);
                assert!(needed <= MAX_REQUEST, "fixture request body exceeded bound");
                while request.len() < needed {
                    let mut chunk = [0; 1024];
                    let n = stream.read(&mut chunk).await.unwrap();
                    assert!(n > 0, "redirect source closed before request body");
                    request.extend_from_slice(&chunk[..n]);
                    assert!(
                        request.len() <= MAX_REQUEST,
                        "fixture request exceeded bound"
                    );
                }
            }

            let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let target_addr = target.local_addr().unwrap();
            let source = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let source_addr = source.local_addr().unwrap();
            let (tx, rx) = tokio::sync::oneshot::channel();
            let reason = match status {
                301 => "Moved Permanently",
                302 => "Found",
                303 => "See Other",
                307 => "Temporary Redirect",
                308 => "Permanent Redirect",
                _ => unreachable!(),
            };
            tokio::spawn(async move {
                let (mut stream, _) = source.accept().await.unwrap();
                consume_request(&mut stream).await;
                let location = format!("http://{target_addr}/replay-target");
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nLocation: {location}\r\nContent-Type: text/plain\r\nContent-Length: 20\r\nConnection: close\r\n\r\nredirect-body-secret"
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                drop(stream);
                let replay =
                    tokio::time::timeout(std::time::Duration::from_millis(300), target.accept())
                        .await
                        .ok()
                        .and_then(Result::ok);
                let followed = replay.is_some();
                let mut bytes = Vec::new();
                if let Some((mut stream, _)) = replay {
                    let mut request = [0; 4096];
                    if let Ok(n) = stream.read(&mut request).await {
                        bytes.extend_from_slice(&request[..n]);
                    }
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                }
                let _ = tx.send((followed, bytes));
            });

            let client = if origin {
                ControlClient::new(ControlAddr::HttpOrigin {
                    origin: format!("http://{source_addr}"),
                    token: "redirect-token".into(),
                })
            } else {
                ControlClient::new(ControlAddr::Tcp {
                    addr: source_addr.to_string(),
                    token: "redirect-token".into(),
                })
            };
            let error = client
                .call_raw(
                    "POST",
                    "/v1/tools/run",
                    Some(json!({"sentinel": "redirect-body-secret"})),
                )
                .await
                .expect_err("3xx must be rejected");
            let error = format!("{error:#}");
            let (followed, bytes) = rx.await.unwrap();
            (followed, bytes, error)
        }

        for status in [301, 302, 303, 307, 308] {
            for origin in [false, true] {
                let (followed, bytes, error) =
                    tokio::time::timeout(std::time::Duration::from_secs(3), probe(status, origin))
                        .await
                        .expect("redirect probe exceeded timeout");
                assert!(!followed, "{status} followed on origin={origin}: {error}");
                assert!(bytes.is_empty(), "redirect target received a request");
                assert!(error.contains("control endpoint redirect refused"));
                assert!(error.contains(&format!("http {status}")));
                assert!(!error.contains("redirect-token"));
                assert!(!error.contains("replay-target"));
                assert!(!error.contains("redirect-body-secret"));
            }
        }
    }

    #[test]
    fn control_error_request_code_is_optional_for_old_servers() {
        let old = request_error(404, &serde_json::json!({ "error": "not found" }));
        assert_eq!(old.code(), None);

        let current = request_error(
            404,
            &serde_json::json!({ "error": "not found", "code": "not_found" }),
        );
        assert_eq!(current.code(), Some(ControlErrorCode::NotFound));

        let internal = request_error(
            500,
            &serde_json::json!({
                "error": "internal failure",
                "code": "internal",
                "request_id": "abc-123"
            }),
        );
        assert_eq!(internal.request_id(), Some("abc-123"));
        assert!(internal.to_string().contains("request id: abc-123"));

        let future = request_error(
            500,
            &serde_json::json!({ "error": "failure", "code": "future_code" }),
        );
        // A code a newer server added is "supplied but not understood", which
        // is different from no code at all.
        assert_eq!(future.code(), Some(ControlErrorCode::Unknown));
    }

    #[test]
    fn fragmented_websocket_binary_frame_reassembles_to_one_control_frame() {
        use std::io::Cursor;
        use tokio_tungstenite::tungstenite::{Message, protocol::Role};

        let encoded = EventFrame::Sessions.encode();
        let split = 2;
        // Deterministic server-to-client WebSocket frames: non-final Binary,
        // then final Continuation. Tungstenite reassembles them as one message.
        let mut wire = vec![0x02, split as u8];
        wire.extend_from_slice(&encoded[..split]);
        wire.push(0x80);
        wire.push((encoded.len() - split) as u8);
        wire.extend_from_slice(&encoded[split..]);

        let mut ws = tokio_tungstenite::tungstenite::WebSocket::from_raw_socket(
            Cursor::new(wire),
            Role::Client,
            Some(control_ws_config()),
        );
        let Message::Binary(message) = ws.read().unwrap() else {
            panic!("expected reassembled binary websocket message");
        };
        assert_eq!(
            EventDecoder::decode_message(&message),
            Ok(EventFrame::Sessions)
        );
    }

    fn daemon_row(id: &str, scope: &str, endpoint: &str, heartbeat_at: i64) -> DaemonRow {
        DaemonRow {
            daemon_id: id.into(),
            pid: 1,
            scope: scope.into(),
            endpoint: endpoint.into(),
            tcp_addr: None,
            control_origin: None,
            hostname: "h".into(),
            version: "0".into(),
            started_at: 0,
            heartbeat_at,
        }
    }

    /// Discovery is scope-bound and freshness-bound: a stale-heartbeat row and
    /// a fresh row for ANOTHER scope must both lose to the fresh same-scope
    /// daemon (freshest heartbeat wins among candidates).
    #[test]
    fn discover_picks_the_fresh_same_scope_daemon() {
        let db = Db::open_memory().unwrap();
        let now = 1_000_000;
        db.put_daemon(&daemon_row(
            "stale-same",
            "/scope/a",
            "/run/stale.sock",
            now - DAEMON_HEARTBEAT_TTL_MS - 1,
        ))
        .unwrap();
        db.put_daemon(&daemon_row(
            "fresh-other",
            "/scope/b",
            "/run/other.sock",
            now - 1,
        ))
        .unwrap();
        db.put_daemon(&daemon_row(
            "fresh-same",
            "/scope/a",
            "/run/fresh.sock",
            now - 10,
        ))
        .unwrap();

        let got = discover(&db, "/scope/a", now).expect("a live same-scope daemon exists");
        match got {
            ControlAddr::Unix(p) => assert_eq!(p, PathBuf::from("/run/fresh.sock")),
            other => panic!("expected a unix addr, got {other:?}"),
        }
    }

    /// All same-scope heartbeats stale ⇒ `None` (callers degrade gracefully —
    /// no daemon is spawned as a side effect of discovery).
    #[test]
    fn discover_returns_none_when_every_heartbeat_is_stale() {
        let db = Db::open_memory().unwrap();
        let now = 1_000_000;
        db.put_daemon(&daemon_row(
            "stale-1",
            "/scope/a",
            "/run/1.sock",
            now - DAEMON_HEARTBEAT_TTL_MS - 1,
        ))
        .unwrap();
        db.put_daemon(&daemon_row("stale-2", "/scope/a", "/run/2.sock", 0))
            .unwrap();
        assert!(discover(&db, "/scope/a", now).is_none());
    }

    // Positive controls: the fresh-same-scope winner and all-stale behavior
    // above are unchanged while the many-row path exercises bounded lookup.
    #[test]
    fn discover_reads_the_freshest_row_among_thousands_of_live_rows() {
        let db = Db::open_memory().unwrap();
        let now = 1_000_000;
        for n in 0..5_000 {
            db.put_daemon(&daemon_row(
                &format!("d{n:05}"),
                "/scope/a",
                &format!("/run/{n}.sock"),
                now - 5_000 + n,
            ))
            .unwrap();
        }
        db.put_daemon(&daemon_row(
            "winner",
            "/scope/a",
            "/run/fresh.sock",
            now - 1,
        ))
        .unwrap();

        let got = discover(&db, "/scope/a", now).expect("live daemon exists");
        match got {
            ControlAddr::Unix(path) => assert_eq!(path, PathBuf::from("/run/fresh.sock")),
            other => panic!("expected a unix addr, got {other:?}"),
        }
    }

    #[test]
    fn registry_endpoint_fits_checks_bytes_not_chars() {
        assert!(registry_endpoint_fits(&"a".repeat(107), 107, false));
        assert!(!registry_endpoint_fits(&"a".repeat(108), 107, false));
        assert!(registry_endpoint_fits(&"a".repeat(103), 103, false));
        assert!(!registry_endpoint_fits(&"a".repeat(104), 103, false));
        assert!(!registry_endpoint_fits(&"\u{1F600}".repeat(40), 107, false));
        assert!(registry_endpoint_fits(&"a".repeat(4096), 107, true));
    }

    #[test]
    fn registry_endpoint_trusted_rejects_terminal_control_paths() {
        assert!(!registry_endpoint_trusted("/run/thegn/daemon\nforged.sock"));
        assert!(!registry_endpoint_trusted(
            "/run/thegn/daemon\u{1b}[2J.sock"
        ));
        assert!(!registry_endpoint_trusted("/run/thegn/daemon\u{202e}.sock"));
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let normal = temp.path().join("missing.sock");
        assert!(registry_endpoint_trusted(normal.to_str().unwrap()));
    }

    #[test]
    fn discover_ignores_a_registry_endpoint_longer_than_a_socket_path() {
        if cfg!(windows) {
            return;
        }
        let db = Db::open_memory().unwrap();
        let now = 1_000_000;
        let endpoint = format!("/run/{}", "x".repeat(4096));
        db.put_daemon(&daemon_row("long", "/scope/a", &endpoint, now - 1))
            .unwrap();

        assert!(discover(&db, "/scope/a", now).is_none());
    }

    #[test]
    fn discover_still_returns_a_normal_endpoint_beside_the_cap() {
        let db = Db::open_memory().unwrap();
        let now = 1_000_000;
        db.put_daemon(&daemon_row(
            "normal",
            "/scope/a",
            "/run/fresh.sock",
            now - 1,
        ))
        .unwrap();

        let got = discover(&db, "/scope/a", now).expect("a live same-scope daemon exists");
        match got {
            ControlAddr::Unix(p) => assert_eq!(p, PathBuf::from("/run/fresh.sock")),
            other => panic!("expected a unix addr, got {other:?}"),
        }
    }

    #[test]
    fn discover_does_not_fall_back_past_an_overlong_freshest_row() {
        if cfg!(windows) {
            return;
        }
        let db = Db::open_memory().unwrap();
        let now = 1_000_000;
        db.put_daemon(&daemon_row("old", "/scope/a", "/run/old.sock", now - 100))
            .unwrap();
        let endpoint = format!("/run/{}", "x".repeat(4096));
        db.put_daemon(&daemon_row("new", "/scope/a", &endpoint, now - 1))
            .unwrap();

        assert!(discover(&db, "/scope/a", now).is_none());
    }

    #[test]
    fn discover_ignores_a_relative_registry_endpoint() {
        let db = Db::open_memory().unwrap();
        let now = 1_000_000;
        db.put_daemon(&daemon_row(
            "relative",
            "/scope/a",
            "relative.sock",
            now - 1,
        ))
        .unwrap();

        assert!(discover(&db, "/scope/a", now).is_none());
    }

    #[test]
    fn discover_ignores_a_url_shaped_registry_endpoint() {
        let db = Db::open_memory().unwrap();
        let now = 1_000_000;
        db.put_daemon(&daemon_row("url", "/scope/a", "tcp://127.0.0.1:1", now - 1))
            .unwrap();

        assert!(discover(&db, "/scope/a", now).is_none());
    }

    #[test]
    fn discover_ignores_a_regular_file_registry_endpoint() {
        if !cfg!(unix) {
            return;
        }
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let endpoint = temp.path().join("regular");
        std::fs::File::create(&endpoint).unwrap();
        let db = Db::open_memory().unwrap();
        let now = 1_000_000;
        db.put_daemon(&daemon_row(
            "regular",
            "/scope/a",
            endpoint.to_str().unwrap(),
            now - 1,
        ))
        .unwrap();

        assert!(discover(&db, "/scope/a", now).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn phone_code_over_unix_is_401_and_ordinary_code_still_redeems() {
        use crate::control::tests::rig;
        use crate::ipc::IpcListener;
        use thegn_core::control::{ScopeSet, TokenKind};
        use thegn_core::store::ControlStore;

        let r = rig(false);
        let phone_code = super::super::auth::mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read"),
            "",
            None,
            None,
            1_000,
        );
        let mut phone_row = phone_code.row.clone();
        phone_row.device_kind = Some("phone".into());
        phone_row.device_policy =
            Some(r#"{"capabilities":["sessions.list"],"worktree_limit":1}"#.into());
        let ordinary_code = super::super::auth::mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read"),
            "",
            None,
            None,
            1_000,
        );
        {
            let db = r.db.lock().unwrap();
            db.put_pairing(&phone_row).unwrap();
            db.put_pairing(&ordinary_code.row).unwrap();
        }

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("control.sock");
        let unix_listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let listener = IpcListener::Unix(unix_listener);
        let app = super::super::http::router(r.state.clone())
            .into_make_service_with_connect_info::<crate::ipc::IpcConnectInfo>();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = ControlClient::new(ControlAddr::Unix(socket));

        let error = client
            .pair(&phone_code.token, "phone")
            .await
            .expect_err("Unix cannot redeem a phone code");
        assert_eq!(
            error
                .downcast_ref::<ControlRequestError>()
                .map(ControlRequestError::status),
            Some(401)
        );
        assert_eq!(
            r.db.lock()
                .unwrap()
                .pairing_by_id(&phone_code.row.pairing_id)
                .unwrap()
                .unwrap()
                .redeemed_at,
            None
        );

        let ordinary_reply = client
            .pair(&ordinary_code.token, "desktop")
            .await
            .expect("Unix ordinary code redeems");
        assert_eq!(ordinary_reply["approved"], true);
        server.abort();
    }

    #[test]
    #[cfg(unix)]
    fn discover_ignores_a_symlinked_registry_endpoint() {
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;

        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let socket = temp.path().join("s.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        let link = temp.path().join("link");
        symlink(&socket, &link).unwrap();
        let db = Db::open_memory().unwrap();
        let now = 1_000_000;
        db.put_daemon(&daemon_row(
            "symlink",
            "/scope/a",
            link.to_str().unwrap(),
            now - 1,
        ))
        .unwrap();

        assert!(discover(&db, "/scope/a", now).is_none());
    }

    #[test]
    #[cfg(unix)]
    fn discover_accepts_a_live_same_user_socket_endpoint() {
        use std::os::unix::net::UnixListener;

        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let endpoint = temp.path().join("s.sock");
        let _listener = UnixListener::bind(&endpoint).unwrap();
        let db = Db::open_memory().unwrap();
        let now = 1_000_000;
        db.put_daemon(&daemon_row(
            "live",
            "/scope/a",
            endpoint.to_str().unwrap(),
            now - 1,
        ))
        .unwrap();

        assert!(matches!(
            discover(&db, "/scope/a", now),
            Some(ControlAddr::Unix(path)) if path == endpoint
        ));
    }

    #[test]
    fn discover_accepts_a_missing_absolute_socket_path() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let endpoint = temp.path().join("never-created.sock");
        let db = Db::open_memory().unwrap();
        let now = 1_000_000;
        db.put_daemon(&daemon_row(
            "missing",
            "/scope/a",
            endpoint.to_str().unwrap(),
            now - 1,
        ))
        .unwrap();

        assert!(matches!(
            discover(&db, "/scope/a", now),
            Some(ControlAddr::Unix(path)) if path == endpoint
        ));
    }

    #[test]
    fn discover_does_not_fall_back_past_an_untrusted_freshest_row() {
        let db = Db::open_memory().unwrap();
        let now = 1_000_000;
        db.put_daemon(&daemon_row("old", "/scope/a", "/run/old.sock", now - 100))
            .unwrap();
        db.put_daemon(&daemon_row("new", "/scope/a", "relative.sock", now - 1))
            .unwrap();

        assert!(discover(&db, "/scope/a", now).is_none());
    }

    async fn reject_first_frame(payload: Vec<u8>, events: bool) -> anyhow::Error {
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(Message::Binary(payload.into())).await.unwrap();
        });

        let client = ControlClient::new(ControlAddr::Tcp {
            addr,
            token: "t".into(),
        });
        let result = if events {
            client.subscribe_events().await.map(|_| ())
        } else {
            client.attach("s1", "c1", 24, 80, false).await.map(|_| ())
        };
        server.await.unwrap();
        result.expect_err("a non-Hello first frame must fail bootstrap")
    }

    /// The version-skew guard: a daemon greeting with an incompatible
    /// `Hello.proto` must fail the attach with an actionable error instead of
    /// handing the caller a stream it will misdecode.
    #[tokio::test(flavor = "multi_thread")]
    async fn attach_refuses_an_incompatible_daemon_proto() {
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let hello = EventFrame::Hello(thegn_core::control_wire::Hello {
                proto: PROTO_VERSION + 1,
                proto_min: PROTO_VERSION + 1,
                proto_max: PROTO_VERSION + 1,
                server: "oldhost thegn 0.0".into(),
                features: Vec::new(),
                scopes: vec![],
                limits: Box::default(),
            });
            let _ = ws.send(Message::Binary(hello.encode().into())).await; // best-effort: test fixture; client may be gone
            let _ = ws.next().await; // hold the socket open until the client reacts // best-effort: hold open; client may be gone
        });

        let client = ControlClient::new(ControlAddr::Tcp {
            addr,
            token: "t".into(),
        });
        let err = client
            .attach("s1", "c1", 24, 80, false)
            .await
            .err()
            .expect("a proto mismatch must refuse the connect");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("restart the daemon"),
            "error must be actionable: {msg}"
        );
        assert!(matches!(
            err.downcast_ref::<BootstrapError>(),
            Some(BootstrapError::VersionSkew {
                daemon_proto,
                client_proto,
                ..
            }) if *daemon_proto == PROTO_VERSION + 1 && *client_proto == PROTO_VERSION
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn event_and_attach_streams_reject_invalid_first_frames() {
        let invalid_frames = [
            EventFrame::PaneSnapshot {
                session: "s1".into(),
                seq: 0,
                cols: 80,
                rows: 24,
                bytes: vec![],
            }
            .encode(),
            EventFrame::PaneDelta {
                session: "s1".into(),
                seq: 0,
                bytes: vec![],
            }
            .encode(),
            EventFrame::Activity { json: "{}".into() }.encode(),
            Vec::new(),
            vec![0xff, 0x00, 0x7f],
        ];
        for events in [false, true] {
            for payload in &invalid_frames {
                let error = reject_first_frame(payload.clone(), events).await;
                assert!(
                    matches!(
                        error.downcast_ref::<BootstrapError>(),
                        Some(BootstrapError::Protocol(_))
                    ),
                    "invalid first frame should be a typed protocol error, got: {error:#}"
                );
            }
        }
    }

    #[test]
    fn issue_path_encodes_complete_identity_once_for_server_decode() {
        let id = "plugin:demo:客户/任务#7";
        let path = encoded_issue_path(id, "").unwrap();
        assert!(path.starts_with("/v1/issues/plugin%3Ademo%3A"));
        assert!(path.contains("%2F") && path.contains("%23"));
        let encoded = path.strip_prefix("/v1/issues/").unwrap();
        let mut out = Vec::new();
        let bytes = encoded.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap();
                out.push(u8::from_str_radix(hex, 16).unwrap());
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        let decoded = String::from_utf8(out).unwrap();
        assert_eq!(decoded, id);
        assert!(crate::issue::validate_control_issue_id(&decoded).is_ok());
    }

    #[test]
    fn issue_path_rejects_malformed_identity_before_encoding() {
        assert!(encoded_issue_path("linear:bad key", "").is_err());
        assert!(encoded_issue_path(&format!("plugin:demo:{}", "x".repeat(500)), "").is_err());
    }

    /// Accept one connection, answer 200 `{}` and return its request line.
    async fn capture_request_line() -> (std::net::SocketAddr, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 512];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut chunk).await.unwrap();
                assert!(n > 0, "client closed before request head");
                buf.extend_from_slice(&chunk[..n]);
            }
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                )
                .await
                .unwrap();
            let head = String::from_utf8_lossy(&buf).into_owned();
            head.lines().next().unwrap_or_default().to_owned()
        });
        (addr, task)
    }

    #[tokio::test]
    async fn session_ids_are_one_encoded_path_segment_on_both_http_transports() {
        for origin in [false, true] {
            let (addr, task) = capture_request_line().await;
            let [tcp, http] = clients(addr);
            let client = if origin { http } else { tcp };
            client.kill("a/../../worktrees?x=1#f").await.unwrap();
            assert_eq!(
                task.await.unwrap(),
                "DELETE /v1/sessions/a%2F..%2F..%2Fworktrees%3Fx%3D1%23f HTTP/1.1",
                "origin={origin}"
            );
        }
        let client = ControlClient::new(ControlAddr::Tcp {
            addr: "127.0.0.1:9".into(),
            token: "t".into(),
        });
        for bad in ["", ".", ".."] {
            let error = client.kill(bad).await.unwrap_err().to_string();
            assert!(error.contains("session id"), "{bad:?}: {error}");
        }
        assert_eq!(
            session_path("s 1", "/attach").unwrap(),
            "/v1/sessions/s%201/attach"
        );
    }

    #[tokio::test]
    async fn attach_opts_encodes_session_and_client_ids_in_the_websocket_request() {
        let (addr, task) = capture_request_line().await;
        let client = ControlClient::new(ControlAddr::Tcp {
            addr: addr.to_string(),
            token: "t".into(),
        });
        let result = client
            .attach_opts(
                "session/name?x",
                "client+&observer=true",
                31,
                97,
                true,
                false,
            )
            .await;
        assert!(result.is_err());
        assert_eq!(
            task.await.unwrap(),
            "GET /v1/sessions/session%2Fname%3Fx/attach?client_id=client%2B%26observer%3Dtrue&rows=31&cols=97&observer=true&history=false&resize=keep HTTP/1.1"
        );
    }

    // ---- THE-4628: the latest size survives a reconnect ----

    /// What one scripted attach connection does after its greeting.
    #[derive(Clone, Copy)]
    enum SizeServer {
        /// Read up to the first resize and vanish without answering its ping.
        DieAfterResize,
        /// Read the first resize, answer its ping, then close.
        ProveResize,
        /// Read up to the first keystroke, then close.
        UntilInput,
    }

    /// Serve one connection per script entry and return the resizes each read.
    async fn size_server(
        script: Vec<SizeServer>,
    ) -> (ControlClient, tokio::task::JoinHandle<Vec<Vec<Value>>>) {
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for step in script {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let hello = EventFrame::Hello(Hello {
                    proto: PROTO_VERSION,
                    proto_min: PROTO_VERSION,
                    proto_max: PROTO_VERSION,
                    server: "daemon".into(),
                    features: Vec::new(),
                    scopes: vec![],
                    limits: Box::default(),
                });
                ws.send(Message::Binary(hello.encode().into()))
                    .await
                    .unwrap();
                let mut resizes = Vec::new();
                loop {
                    match ws.next().await.unwrap().unwrap() {
                        Message::Text(text) => {
                            resizes.push(serde_json::from_str(&text).unwrap());
                            if matches!(step, SizeServer::DieAfterResize) {
                                break;
                            }
                        }
                        Message::Ping(_) if matches!(step, SizeServer::ProveResize) => {
                            // Reading the ping queued its pong; send that first.
                            ws.flush().await.unwrap();
                            ws.close(None).await.unwrap();
                            break;
                        }
                        Message::Binary(_) => break,
                        _ => {}
                    }
                }
                seen.push(resizes);
            }
            seen
        });
        let client = ControlClient::new(ControlAddr::Tcp {
            addr: addr.to_string(),
            token: "t".into(),
        });
        (client, server)
    }

    fn resize_json(rows: u16, cols: u16) -> Value {
        json!({ "type": "resize", "rows": rows, "cols": cols })
    }

    async fn type_and_wait(stream: AttachStream) {
        stream
            .control
            .send(AttachControl::Input(b"x".to_vec()))
            .await
            .unwrap();
        stream.end.await.unwrap();
    }

    #[tokio::test]
    async fn reconnect_sends_a_size_changed_while_disconnected_exactly_once() {
        let (client, server) = size_server(vec![SizeServer::UntilInput; 3]).await;
        type_and_wait(client.attach("s1", "c1", 24, 80, false).await.unwrap()).await;
        // A clone, as the pane source hands out for every reconnect.
        let again = client.clone();
        type_and_wait(
            again
                .attach_opts("s1", "c1", 50, 132, false, false)
                .await
                .unwrap(),
        )
        .await;
        // Another attach client id never inherits this one's size.
        type_and_wait(
            again
                .attach_opts("s1", "c2", 9, 9, false, false)
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            server.await.unwrap(),
            vec![vec![], vec![resize_json(50, 132)], vec![]]
        );
    }

    #[tokio::test]
    async fn reconnect_without_a_size_change_sends_no_resize() {
        let (client, server) = size_server(vec![SizeServer::UntilInput; 2]).await;
        type_and_wait(client.attach("s1", "c1", 24, 80, false).await.unwrap()).await;
        type_and_wait(
            client
                .attach_opts("s1", "c1", 24, 80, false, false)
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(server.await.unwrap(), vec![Vec::<Value>::new(), vec![]]);
    }

    #[tokio::test]
    async fn reconnect_resends_only_a_resize_the_daemon_never_proved() {
        for (first, written, latest, resent) in [
            // Even back at the size of the first attach: the daemon may hold
            // the size in between.
            (
                SizeServer::DieAfterResize,
                (50, 132),
                (24, 80),
                vec![resize_json(24, 80)],
            ),
            (SizeServer::ProveResize, (50, 132), (50, 132), vec![]),
            // An unproven repeat of the first attach's size changes nothing.
            (SizeServer::DieAfterResize, (24, 80), (24, 80), vec![]),
        ] {
            let (client, server) = size_server(vec![first, SizeServer::UntilInput]).await;
            let stream = client.attach("s1", "c1", 24, 80, false).await.unwrap();
            stream
                .control
                .send(AttachControl::Resize {
                    rows: written.0,
                    cols: written.1,
                })
                .await
                .unwrap();
            stream.end.await.unwrap();
            type_and_wait(
                client
                    .attach_opts("s1", "c1", latest.0, latest.1, false, false)
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(
                server.await.unwrap(),
                vec![vec![resize_json(written.0, written.1)], resent]
            );
        }
    }

    #[tokio::test]
    async fn an_observer_reconnect_never_sends_its_size() {
        let (client, server) = size_server(vec![SizeServer::UntilInput; 2]).await;
        type_and_wait(client.attach("s1", "c1", 24, 80, true).await.unwrap()).await;
        type_and_wait(
            client
                .attach_opts("s1", "c1", 50, 132, true, false)
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(server.await.unwrap(), vec![Vec::<Value>::new(), vec![]]);
    }

    #[test]
    fn remembered_attach_sizes_are_bounded_and_drop_the_oldest() {
        let sizes = AttachSizes::default();
        for n in 0..MAX_ATTACH_SIZES {
            sizes.record("s", &n.to_string());
        }
        assert!(sizes.recall("s", "0").is_some(), "recall also refreshes");
        sizes.record("s", "new");
        assert_eq!(sizes.0.lock().unwrap().len(), MAX_ATTACH_SIZES);
        assert!(sizes.recall("s", "0").is_some());
        assert!(sizes.recall("s", "1").is_none());
    }

    // ---- THE-273: deadlines and response-size bounds ----

    fn tiny_limits() -> ControlLimits {
        ControlLimits {
            connect_timeout: Duration::from_millis(200),
            request_timeout: Duration::from_millis(300),
            long_request_timeout: Duration::from_millis(300),
            max_response_bytes: 1024,
            max_large_response_bytes: 1024 * 1024,
        }
    }

    fn bound_of(err: &anyhow::Error) -> Option<ControlBoundError> {
        err.downcast_ref::<ControlBoundError>().copied()
    }

    /// Serve one connection: read the request head, then run `respond`.
    async fn raw_server<F, Fut>(respond: F) -> std::net::SocketAddr
    where
        F: FnOnce(tokio::net::TcpStream) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 512];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            respond(stream).await;
        });
        addr
    }

    fn clients(addr: std::net::SocketAddr) -> [ControlClient; 2] {
        [
            ControlClient::new(ControlAddr::Tcp {
                addr: addr.to_string(),
                token: "t".into(),
            }),
            ControlClient::new(ControlAddr::HttpOrigin {
                origin: format!("http://{addr}"),
                token: "t".into(),
            }),
        ]
    }

    #[tokio::test]
    async fn stalled_peer_hits_request_deadline_on_both_http_transports() {
        for origin in [false, true] {
            let addr = raw_server(|stream| async move {
                let _stream = stream;
                tokio::time::sleep(Duration::from_secs(30)).await;
            })
            .await;
            let client = clients(addr)[usize::from(origin)]
                .clone()
                .with_limits(tiny_limits());
            let err = client.health().await.unwrap_err();
            assert_eq!(bound_of(&err), Some(ControlBoundError::RequestTimeout));
        }
    }

    #[tokio::test]
    async fn call_raw_bounds_only_actual_wait_routes() {
        let origin = "http://control.example.test";
        assert!(is_session_wait_route(
            "POST",
            "/v1/sessions/s1/wait",
            Some(origin)
        ));
        assert!(is_session_wait_route("POST", "/v1/sessions/s1/wait", None));
        assert!(!is_session_wait_route(
            "post",
            "/v1/sessions/s1/wait",
            Some(origin)
        ));
        assert!(!is_session_wait_route(
            "DELETE",
            "/v1/sessions/wait",
            Some(origin)
        ));
        assert!(!is_session_wait_route(
            "GET",
            "/v1/issues/wait",
            Some(origin)
        ));
        assert!(!is_session_wait_route(
            "POST",
            "/v1/sessions/a/b/wait",
            Some(origin)
        ));
        assert!(!is_session_wait_route(
            "POST",
            "/v1/sessions/../wait",
            Some(origin)
        ));
        assert!(!is_session_wait_route("POST", "/v1/sessions/../wait", None));
        // A session literally named `wait` is killed under the long deadline,
        // not an unbounded long-poll.
        let addr = raw_server(|stream| async move {
            let _stream = stream;
            tokio::time::sleep(Duration::from_secs(30)).await;
        })
        .await;
        let client = clients(addr)[0].clone().with_limits(tiny_limits());
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            client.call_raw("DELETE", "/v1/sessions/wait", None),
        )
        .await
        .expect("call_raw must not be unbounded")
        .unwrap_err();
        assert_eq!(bound_of(&err), Some(ControlBoundError::RequestTimeout));
    }

    #[tokio::test]
    async fn call_raw_false_wait_positives_keep_the_request_deadline() {
        for (origin, method, path) in [
            (false, "post", "/v1/sessions/s1/wait"),
            (true, "POST", "/v1/sessions/../wait"),
        ] {
            let addr = raw_server(|stream| async move {
                let _stream = stream;
                tokio::time::sleep(Duration::from_secs(30)).await;
            })
            .await;
            let client = clients(addr)[usize::from(origin)]
                .clone()
                .with_limits(tiny_limits());
            let err =
                tokio::time::timeout(Duration::from_secs(5), client.call_raw(method, path, None))
                    .await
                    .expect("false wait-route match must keep a finite request deadline")
                    .unwrap_err();
            assert_eq!(bound_of(&err), Some(ControlBoundError::RequestTimeout));
        }
    }

    #[tokio::test]
    async fn malformed_success_replies_do_not_disclose_peer_fields() {
        let malformed = br#"{"peer_secret":"do-not-disclose"}"#;
        for origin in [false, true] {
            for path in ["/v1/notify", "/v1/editor/open"] {
                let err = one_response_client(origin, Some("application/json"), malformed, path)
                    .await
                    .unwrap_err();
                let rendered = format!("{err:#}");
                assert!(rendered.contains("malformed"), "{rendered}");
                assert!(!rendered.contains("do-not-disclose"), "{rendered}");
            }
        }
    }

    #[tokio::test]
    async fn slow_body_hits_request_deadline() {
        use tokio::io::AsyncWriteExt;
        for origin in [false, true] {
            let addr = raw_server(|mut stream| async move {
                let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{";
                stream.write_all(head.as_bytes()).await.unwrap();
                tokio::time::sleep(Duration::from_secs(30)).await;
            })
            .await;
            let client = clients(addr)[usize::from(origin)]
                .clone()
                .with_limits(tiny_limits());
            let err = client.health().await.unwrap_err();
            assert_eq!(bound_of(&err), Some(ControlBoundError::RequestTimeout));
        }
    }

    #[tokio::test]
    async fn declared_oversize_body_is_rejected_early() {
        use tokio::io::AsyncWriteExt;
        for origin in [false, true] {
            let addr = raw_server(|mut stream| async move {
                // Promise far more than the cap but send almost nothing and
                // stall: only an early Content-Length check can pass this.
                let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 99999999\r\n\r\n{";
                stream.write_all(head.as_bytes()).await.unwrap();
                tokio::time::sleep(Duration::from_secs(30)).await;
            })
            .await;
            let mut limits = tiny_limits();
            limits.request_timeout = Duration::from_secs(20);
            let client = clients(addr)[usize::from(origin)]
                .clone()
                .with_limits(limits);
            let err = client.health().await.unwrap_err();
            assert_eq!(bound_of(&err), Some(ControlBoundError::ResponseTooLarge));
        }
    }

    #[tokio::test]
    async fn chunked_oversize_body_is_aborted_mid_stream() {
        use tokio::io::AsyncWriteExt;
        for origin in [false, true] {
            let addr = raw_server(|mut stream| async move {
                let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n";
                stream.write_all(head.as_bytes()).await.unwrap();
                let payload = "a".repeat(512);
                for _ in 0..64 {
                    let chunk = format!("{:x}\r\n{payload}\r\n", payload.len());
                    if stream.write_all(chunk.as_bytes()).await.is_err() {
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_secs(30)).await;
            })
            .await;
            let mut limits = tiny_limits();
            limits.request_timeout = Duration::from_secs(20);
            let client = clients(addr)[usize::from(origin)]
                .clone()
                .with_limits(limits);
            let err = client.health().await.unwrap_err();
            assert_eq!(bound_of(&err), Some(ControlBoundError::ResponseTooLarge));
        }
    }

    #[tokio::test]
    async fn stalled_websocket_upgrade_hits_connect_deadline() {
        let addr = raw_server(|stream| async move {
            let _stream = stream;
            tokio::time::sleep(Duration::from_secs(30)).await;
        })
        .await;
        let client = ControlClient::new(ControlAddr::Tcp {
            addr: addr.to_string(),
            token: "t".into(),
        })
        .with_limits(tiny_limits());
        let Err(err) = client.subscribe_events().await else {
            panic!("stalled upgrade must fail");
        };
        assert_eq!(bound_of(&err), Some(ControlBoundError::ConnectTimeout));
    }

    #[tokio::test]
    async fn http_origin_unary_honours_configured_connect_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = AbortOnDrop(tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        }));
        let mut limits = tiny_limits();
        limits.request_timeout = Duration::from_secs(3);
        let client = ControlClient::new(ControlAddr::HttpOrigin {
            origin: format!("https://{addr}"),
            token: "t".into(),
        })
        .with_limits(limits);
        let err = client.health().await.unwrap_err();
        assert_eq!(
            bound_of(&err),
            Some(ControlBoundError::ConnectTimeout),
            "unexpected error: {err:#}"
        );
    }

    #[cfg(feature = "iroh")]
    #[tokio::test]
    async fn iroh_unary_stream_setup_is_under_the_connect_bound() {
        use iroh::endpoint::presets::Minimal;
        use iroh::endpoint::{QuicTransportConfig, RelayMode, VarInt};

        // A peer that completes the QUIC handshake but grants no
        // bidirectional stream credit, so `open_bi` can never finish.
        let server = iroh::Endpoint::builder(Minimal)
            .alpns(vec![IROH_CONTROL_ALPN.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .clear_address_lookup()
            .transport_config(
                QuicTransportConfig::builder()
                    .max_concurrent_bidi_streams(VarInt::from_u32(0))
                    .build(),
            )
            .bind()
            .await
            .unwrap();
        let address = crate::control::iroh::direct_address(&server).unwrap();
        let accept = server.clone();
        let _peer = AbortOnDrop(tokio::spawn(async move {
            let mut held = Vec::new();
            while let Some(incoming) = accept.accept().await {
                if let Ok(connection) = incoming.await {
                    held.push(connection);
                }
            }
        }));

        let client = ControlClient::new(ControlAddr::Iroh {
            endpoint: address,
            relay: RelayPolicy::Disabled,
            token: "t".into(),
        })
        .with_limits(tiny_limits());
        // `Deadline::Unbounded` is the `wait(session, cond, None)` budget.
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            client.request_with("GET", "/v1/health", None, Deadline::Unbounded),
        )
        .await
        .expect("an unbounded request must still fail at the connect bound");
        let err = result.unwrap_err();
        assert_eq!(
            bound_of(&err),
            Some(ControlBoundError::ConnectTimeout),
            "unexpected error: {err:#}"
        );
        server.close().await;
    }

    #[tokio::test]
    async fn malformed_success_replies_never_echo_the_peer_body() {
        use tokio::io::AsyncWriteExt;
        const MARKER: &str = "peer-controlled-reply-marker";
        for editor in [false, true] {
            let addr = raw_server(|mut stream| async move {
                let body = format!("{{\"unexpected\":\"{MARKER}\"}}");
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).await.unwrap();
                stream.write_all(body.as_bytes()).await.unwrap();
            })
            .await;
            let client = clients(addr)[0].clone();
            let err = if editor {
                client
                    .open_editor(&EditorOpenRequest {
                        worktree: std::env::current_dir()
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                        path: None,
                        line: None,
                        col: None,
                    })
                    .await
                    .unwrap_err()
            } else {
                client
                    .notify_push(&super::super::PushedNote {
                        title: "t".into(),
                        body: String::new(),
                        urgency: None,
                        source: None,
                        kind: None,
                        worktree: None,
                        automation_origin: None,
                    })
                    .await
                    .unwrap_err()
            };
            let expected = if editor {
                "malformed editor-open reply: `queued` was not true"
            } else {
                "malformed notify reply: missing integer `id`"
            };
            assert_eq!(err.to_string(), expected);
            let shown = format!("{err:#} {err:?}");
            assert!(
                !shown.contains(MARKER),
                "malformed reply leaked the peer body: {shown}"
            );
        }
    }

    #[test]
    fn wait_budget_is_unbounded_only_without_a_caller_timeout() {
        assert!(matches!(wait_deadline(None), Deadline::Unbounded));
        assert!(matches!(wait_deadline(Some(-1)), Deadline::Unbounded));
        match wait_deadline(Some(5_000)) {
            Deadline::After(d) => assert_eq!(d, Duration::from_secs(5) + WAIT_GRACE),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn collect_capped_rejects_stream_over_cap_and_accepts_under() {
        let ok = http_body_util::Full::new(hyper::body::Bytes::from(vec![b'x'; 10]));
        assert_eq!(collect_capped(ok, 10).await.unwrap().len(), 10);
        let big = http_body_util::Full::new(hyper::body::Bytes::from(vec![b'x'; 11]));
        let err = collect_capped(big, 10).await.unwrap_err();
        assert_eq!(bound_of(&err), Some(ControlBoundError::ResponseTooLarge));
    }

    #[tokio::test]
    async fn large_routes_use_the_larger_body_cap() {
        use tokio::io::AsyncWriteExt;
        for large in [false, true] {
            let addr = raw_server(|mut stream| async move {
                let body = format!("{{\"pad\":\"{}\"}}", "a".repeat(4000));
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).await.unwrap();
                stream.write_all(body.as_bytes()).await.unwrap();
            })
            .await;
            let client = clients(addr)[0].clone().with_limits(tiny_limits());
            let result = if large {
                client.request_large("GET", "/x", None).await
            } else {
                client.request_long("GET", "/x", None).await
            };
            if large {
                assert!(
                    result.is_ok(),
                    "large route must accept 4 KB over a 1 KB cap"
                );
            } else {
                let err = result.unwrap_err();
                assert_eq!(bound_of(&err), Some(ControlBoundError::ResponseTooLarge));
            }
        }
        assert_eq!(
            ControlLimits::default().max_large_response_bytes,
            64 * 1024 * 1024
        );
        assert_eq!(ControlLimits::default().max_response_bytes, 8 * 1024 * 1024);
    }
}
