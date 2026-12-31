//! The control API's axum HTTP + WebSocket/SSE surface — a thin adapter over
//! [`ControlApi`] (the same seam the CLI client uses).
//!
//! Auth: every handler resolves the caller's [`AuthCtx`] and checks
//! [`required_scope`] through one helper (`authed`) *before* touching the
//! API, so an under-scoped request performs no action (the spec's "rejected
//! without performing the action"). On a unix-socket listener with
//! `local_admin`, same-uid peers get implicit admin; on TCP a bearer token is
//! always required. `/health` and `POST /v1/pair` (where the single-use code
//! IS the credential) are the only unauthenticated routes.

use axum::{
    Router,
    extract::{
        ConnectInfo, FromRequestParts, OriginalUri, Path, Query, Request, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap as HttpHeaderMap, HeaderValue, StatusCode, header, request::Parts},
    middleware::Next,
    response::{IntoResponse, Response, sse},
};
use base64::Engine as _;
use futures_util::{SinkExt as _, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use thegn_core::control::{
    Scope, ScopeSet, TokenKind, Verb, required_attach_scope, required_scope,
};
use thegn_core::control_audit::{AuditOutcome, AuditRecord, bounded_target, is_audited};
use thegn_core::control_wire::{
    EventFrame, FeedFilter, Hello, HelloLimits, PROTO_VERSION, PairingState,
};
use thegn_core::lead_confine::RequestShape;
use thegn_core::store::ControlStore;

use super::auth::{self, AuthCtx};
use super::stream_guard::{PairingWatch, ReauthCache, still_authorised};
use super::ws_policy::{HostPolicy, origin_allowed};
use super::{
    ApplyLayoutRequest, AttachKind, ControlApi, ControlError, ControlErrorCode, EditorOpenRequest,
    ForkSpec, LaunchOpenReq, LayoutDelta, LayoutUpdate, OpenSpec, PlacementInspectQuery,
    PreviewFetchRequest, RecordSpec, SessionModel, SplitDir, WaitCondition,
};
// Declared in `thegn-proto` so clients build the same requests; still named here.
pub use super::{CommitBody, IssuesQuery, MergeBody, PrQueueQuery, StageBody, WorktreeQuery};
use crate::ipc::{IpcConnectInfo, PeerIdentity};

fn audit_resource(target: &str) -> &str {
    bounded_target(target)
}

#[cfg(test)]
pub(super) static AUDIT_CAPTURE_SETUP: Mutex<()> = Mutex::new(());
const MAX_ATTACH_INPUT_BYTES: usize = 64 * 1024;

fn attach_input_allowed(bytes: usize) -> bool {
    bytes <= MAX_ATTACH_INPUT_BYTES
}

/// Shared state for the control router. One instance per listener, so the
/// unix-socket listener can carry `local_admin` while the TCP one never does.
#[derive(Clone)]
pub struct ControlState {
    pub api: Arc<dyn ControlApi>,
    pub store: Arc<Mutex<dyn ControlStore + Send>>,
    /// Stops long-lived event streams when the owning daemon shuts down.
    pub shutdown: tokio_util::sync::CancellationToken,
    /// This listener's peers get implicit admin (unix socket, same uid).
    pub local_admin: bool,
    /// Daemon EUID captured when this listener is built. Unix implicit admin
    /// requires an exact match with the accepted stream's peer EUID.
    pub daemon_euid: Option<u32>,
    /// `[serve] require_approval`: redeemed tokens park until approved.
    pub require_approval: bool,
    /// Human-readable server identity for `Hello` frames.
    pub server_label: String,
    /// `[serve] cors_origins`: exact origins a browser-hosted client may fetch
    /// from. Empty = no cross-origin access (the default). Applied as a CORS
    /// layer on the TCP listener only.
    pub cors_origins: Vec<String>,
    /// Per-listener WebSocket event-stream admission and lifecycle counters.
    pub event_streams: EventStreamMetrics,
    /// Shared in-memory replay cache for HTTP session input keys.
    pub input_idempotency: super::idempotency::InputIdempotency,
    /// This is the Lead's dedicated listener: every caller on it is
    /// Lead-confined ([`thegn_core::lead_confine`]), whatever its token's
    /// label. Set by the daemon when it builds that listener, never by a
    /// request.
    pub lead_listener: bool,
    /// `[lead] token_ttl_secs`: a Lead-confined token in use slides its
    /// expiry forward ([`auth::slide_lead_expiry`]). `0` = no slide.
    pub lead_token_ttl_secs: u64,
    /// `[serve] device_token_idle_days` converted to seconds. `0` disables
    /// device-token expiry and sliding.
    pub device_token_idle_secs: u64,
    /// `[serve] device_token_max_days` converted to seconds. `0` disables
    /// device-token expiry and sliding.
    pub device_token_max_secs: u64,
}

/// Per-listener state: the event stream lifecycle counters (test-visible) and
/// pairing admission, shared by every clone, and the listener's [`HostPolicy`].
///
/// The Host policy rides here rather than as a `ControlState` field because
/// `ControlState` is built by struct literal in several external test rigs, so
/// a new field would break them; `Default` (no policy) keeps every existing
/// literal valid and means "no Host check", which is what the unix-socket
/// listener wants.
#[derive(Clone, Default)]
pub struct EventStreamMetrics {
    counts: Arc<EventStreamCounts>,
    host_policy: Option<Arc<HostPolicy>>,
}

#[derive(Default)]
struct EventStreamCounts {
    active: AtomicUsize,
    rejected: AtomicUsize,
    pair: PairLimiter,
}

/// Unauthenticated `/v1/pair` admission (THE-4122): refill rate, burst, and
/// concurrent redeems that may hold the control store at once.
pub(super) const PAIR_REDEEMS_PER_SEC: f64 = 10.0;
pub(super) const PAIR_REDEEM_BURST: f64 = 20.0;
const PAIR_REDEEM_CONCURRENCY: usize = 2;

struct PairBucket {
    tokens: f64,
    last: std::time::Instant,
}

/// Token bucket plus a concurrency semaphore guarding the pairing redeem.
struct PairLimiter {
    bucket: Mutex<PairBucket>,
    inflight: Arc<tokio::sync::Semaphore>,
}

impl Default for PairLimiter {
    fn default() -> Self {
        Self {
            bucket: Mutex::new(PairBucket {
                tokens: PAIR_REDEEM_BURST,
                last: std::time::Instant::now(),
            }),
            inflight: Arc::new(tokio::sync::Semaphore::new(PAIR_REDEEM_CONCURRENCY)),
        }
    }
}

impl PairLimiter {
    /// Refill for the time since `last`, then take one token. Pure in `now`
    /// so tests need not sleep.
    fn take_token_at(&self, now: std::time::Instant) -> bool {
        let mut b = self
            .bucket
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let elapsed = now.saturating_duration_since(b.last).as_secs_f64();
        b.tokens = (b.tokens + elapsed * PAIR_REDEEMS_PER_SEC).min(PAIR_REDEEM_BURST);
        if now > b.last {
            b.last = now;
        }
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// One admission: a concurrency permit first, then a token. A refused
    /// token releases the permit. Never blocks or awaits.
    fn try_admit(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        let permit = Arc::clone(&self.inflight).try_acquire_owned().ok()?;
        self.take_token_at(std::time::Instant::now())
            .then_some(permit)
    }
}

impl EventStreamMetrics {
    /// Counters for a listener that refuses requests whose `Host` is not
    /// allowed by `policy` (DNS-rebinding defence for the TCP listener).
    pub fn with_host_policy(policy: HostPolicy) -> Self {
        Self {
            counts: Arc::default(),
            host_policy: Some(Arc::new(policy)),
        }
    }

    /// The same listener state for a sibling listener that also answers to
    /// `name`. Counters and pairing admission stay shared, because both
    /// listeners guard one credential store; every other foreign Host is still
    /// refused. Without a policy there is nothing to widen.
    #[must_use]
    pub fn admitting_host(&self, name: &str) -> Self {
        Self {
            counts: Arc::clone(&self.counts),
            host_policy: self
                .host_policy
                .as_ref()
                .map(|policy| Arc::new(policy.with_name(name))),
        }
    }

    /// The Host policy this listener enforces, if any.
    pub fn host_policy(&self) -> Option<&HostPolicy> {
        self.host_policy.as_deref()
    }

    /// Admission for one unauthenticated pairing redeem (THE-4122).
    /// `None` means refuse with 429.
    fn admit_pair_redeem(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.counts.pair.try_admit()
    }

    pub fn active(&self) -> usize {
        self.counts.active.load(Ordering::Relaxed)
    }

    pub fn rejected(&self) -> usize {
        self.counts.rejected.load(Ordering::Relaxed)
    }

    fn try_admit(&self, ctx: &AuthCtx) -> Option<EventStreamGuard> {
        if ctx.is_local_owner() {
            return Some(EventStreamGuard(None));
        }
        let mut active = self.counts.active.load(Ordering::Relaxed);
        loop {
            if active >= EVENT_STREAM_CONNECTION_CAP {
                self.counts.rejected.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            match self.counts.active.compare_exchange_weak(
                active,
                active + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(EventStreamGuard(Some(self.clone()))),
                Err(observed) => active = observed,
            }
        }
    }
}

// 128 concurrent feeds leaves ample room for local monitoring clients while
// bounding per-connection sockets, tasks, and broadcast receivers on a listener.
const EVENT_STREAM_CONNECTION_CAP: usize = 128;

struct EventStreamGuard(Option<EventStreamMetrics>);

impl Drop for EventStreamGuard {
    fn drop(&mut self) {
        if let Some(metrics) = &self.0 {
            metrics.counts.active.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Authentication inputs extracted from transport-owned request extensions
/// plus the ordinary HTTP headers. Missing connect metadata is represented as
/// unknown (and therefore fails closed to token auth), not as an extractor
/// rejection.
pub(super) struct RequestAuth {
    pub(super) headers: HttpHeaderMap,
    pub(super) peer: Option<PeerIdentity>,
    pub(super) admitted_capability: Option<String>,
    /// Capability the OWNER's in-process handle is calling ([`dispatch_owner`]).
    /// It is only the routed-verb cross-check: the caller stays the local
    /// owner. Never accepted from an external HTTP peer.
    pub(super) owner_capability: Option<String>,
    /// Set by the Iroh listener; promoted once a request passes credential auth (THE-4101).
    pub(super) iroh_promotion: Option<super::promotion::IrohPromotion>,
}

impl RequestAuth {
    /// Whether the request came from this machine: the local socket or pipe, or
    /// the owner's in-process handle. A dispatch admitted for a remote sender
    /// and a peer the transport could not identify are not local.
    fn is_local_peer(&self) -> bool {
        self.admitted_capability.is_none()
            && matches!(
                self.peer,
                Some(
                    PeerIdentity::UnixEuid(_)
                        | PeerIdentity::WindowsPipeSids { .. }
                        | PeerIdentity::TrustedInternal
                )
            )
    }
}

/// Capability admitted by the authenticated push-inbox envelope. It is an
/// in-process request extension, never accepted from an external HTTP peer.
#[derive(Clone)]
struct AdmittedCapability(String);

/// Capability the owner's own in-process handle is calling, set by
/// [`dispatch_owner`]; a private request extension like [`AdmittedCapability`].
#[derive(Clone)]
struct OwnerCapability(String);

impl<S> FromRequestParts<S> for RequestAuth
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<IpcConnectInfo>>()
            .map(|ConnectInfo(info)| info.peer.clone());
        Ok(Self {
            headers: parts.headers.clone(),
            peer,
            admitted_capability: parts
                .extensions
                .get::<AdmittedCapability>()
                .map(|cap| cap.0.clone()),
            owner_capability: parts
                .extensions
                .get::<OwnerCapability>()
                .map(|cap| cap.0.clone()),
            iroh_promotion: parts
                .extensions
                .get::<super::promotion::IrohPromotion>()
                .cloned(),
        })
    }
}

// Keep handler signatures compact: every former bare HeaderMap extractor now
// also carries non-spoofable connection identity.
type HeaderMap = RequestAuth;

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(d.as_millis()))
        .unwrap_or(0)
}

/// Build the control router bound to `state` — a fold over the
/// [`ROUTES`](super::routes::ROUTES) table, so every path names the
/// capability (and therefore the verb + scope) it serves and the catalog
/// coverage test can see it.
pub fn router(state: ControlState) -> Router {
    let cors = cors_layer(&state.cors_origins);
    let router = super::routes::ROUTES
        .iter()
        .fold(Router::new(), |r, route| {
            r.route(route.path, (route.build)())
        });
    // Same-uid CLI management remains available when the public Unix control
    // listener has local-admin disabled. This path is not part of the public
    // capability surface and always requires authenticated Unix peer identity.
    let router = router.route(
        "/_local/pairings/{id}",
        axum::routing::delete(revoke_pairing_local),
    );
    let router = router.layer(axum::middleware::from_fn(normalize_http_rejection));
    let router = router.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        super::lead_audit::middleware,
    ));
    let router = match cors {
        Some(layer) => router.layer(layer),
        None => router,
    };
    let router = router.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        super::idempotency_http::middleware,
    ));
    // Outermost, so a rebound Host is refused before CORS or any handler runs.
    let router = match state.event_streams.host_policy().cloned() {
        Some(policy) => router.layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let policy = policy.clone();
                async move {
                    let host = req
                        .headers()
                        .get(header::HOST)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string)
                        .or_else(|| req.uri().authority().map(|a| a.to_string()));
                    if policy.allows(host.as_deref()) {
                        next.run(req).await
                    } else {
                        error_json(
                            StatusCode::MISDIRECTED_REQUEST,
                            ControlErrorCode::BadRequest,
                            "this host name is not served by this daemon",
                        )
                    }
                }
            },
        )),
        None => router,
    };
    router.with_state(state)
}

/// Add HTTP rejection normalization around a fully assembled daemon router.
///
/// The host may add a browser bundle after `router`, which replaces the
/// control router's fallback. Wrapping the assembled router keeps unknown
/// HTTP paths in the control error envelope while leaving browser assets
/// intact.
pub fn normalize_assembled_router(router: Router) -> Router {
    router.layer(axum::middleware::from_fn(normalize_http_rejection))
}

/// Give framework-generated client errors the same stable JSON envelope as
/// handler errors. Axum's extractors and router fallback otherwise return
/// plain text, which leaves HTTP clients without a machine-readable code.
async fn normalize_http_rejection(request: Request, next: Next) -> Response {
    let response = next.run(request).await;
    if response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"))
    {
        return response;
    }

    let (code, fallback_message) = match response.status() {
        StatusCode::BAD_REQUEST
        | StatusCode::UNSUPPORTED_MEDIA_TYPE
        | StatusCode::UNPROCESSABLE_ENTITY => (ControlErrorCode::BadRequest, "malformed request"),
        StatusCode::NOT_FOUND => (ControlErrorCode::NotFound, "unknown route"),
        StatusCode::PAYLOAD_TOO_LARGE => (
            ControlErrorCode::ResourceExhausted,
            "request body is too large",
        ),
        _ => return response,
    };
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap_or_default();
    let message = std::str::from_utf8(&body)
        .ok()
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .unwrap_or(fallback_message);
    error_json(status, code, message)
}

/// Apply the required TCP Host policy after all HTTP routes have been
/// merged. Keeping this as an explicit outer wrapper prevents newly merged
/// services from escaping the rebinding check.
pub fn apply_host_policy(router: Router, policy: HostPolicy) -> Router {
    router.layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let policy = policy.clone();
            async move {
                let host = req
                    .headers()
                    .get(header::HOST)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string)
                    .or_else(|| req.uri().authority().map(|a| a.to_string()));
                if policy.allows(host.as_deref()) {
                    next.run(req).await
                } else {
                    error_json(
                        StatusCode::MISDIRECTED_REQUEST,
                        ControlErrorCode::BadRequest,
                        "this host name is not served by this daemon",
                    )
                }
            }
        },
    ))
}

/// Build the CORS layer for a `cors_origins` allowlist, or `None` when it is
/// empty (no cross-origin access — the default). Browsers preflight a
/// bearer-token `/v1` request (the `Authorization` header is non-simple), so
/// the layer must allow that header and the verbs the API uses; a wildcard
/// origin is refused at config validation, never reaching here.
fn cors_layer(origins: &[String]) -> Option<tower_http::cors::CorsLayer> {
    use axum::http::{HeaderValue, Method, header};
    use tower_http::cors::{AllowOrigin, CorsLayer};
    let allowed: Vec<HeaderValue> = origins
        .iter()
        .filter(|o| o.trim() != "*")
        .filter_map(|o| HeaderValue::from_str(o).ok())
        .collect();
    if allowed.is_empty() {
        return None;
    }
    Some(
        CorsLayer::new()
            .allow_origin(AllowOrigin::list(allowed))
            .allow_methods([Method::GET, Method::POST, Method::DELETE, Method::OPTIONS])
            // `Idempotency-Key` is sent by the client library on a mutation that
            // asks for one (R8 A); without it a browser's preflight refuses the
            // call. `Retry-After` must be exposed or a browser cannot read the
            // 429/503 hint the error envelope also carries.
            .allow_headers([
                header::AUTHORIZATION,
                header::CONTENT_TYPE,
                header::HeaderName::from_static("idempotency-key"),
            ])
            .expose_headers([header::RETRY_AFTER]),
    )
}

pub(super) fn error_json(status: StatusCode, code: ControlErrorCode, message: &str) -> Response {
    error_json_with_request_id(status, code, message, None)
}

fn error_json_with_request_id(
    status: StatusCode,
    code: ControlErrorCode,
    message: &str,
    request_id: Option<String>,
) -> Response {
    let retryable = matches!(
        code,
        ControlErrorCode::InProgress | ControlErrorCode::RateLimited
    );
    let retry_after_ms = retryable.then_some(1_000);
    error_json_full(status, code, message, retryable, retry_after_ms, request_id)
}

pub(super) fn error_json_with_retry(
    status: StatusCode,
    code: ControlErrorCode,
    message: &str,
    retryable: bool,
    retry_after_ms: Option<u64>,
) -> Response {
    error_json_full(status, code, message, retryable, retry_after_ms, None)
}

fn error_json_full(
    status: StatusCode,
    code: ControlErrorCode,
    message: &str,
    retryable: bool,
    retry_after_ms: Option<u64>,
    request_id: Option<String>,
) -> Response {
    let mut response = (
        status,
        axum::Json(super::ErrorBody {
            error: message.to_string(),
            code,
            request_id,
            retryable,
            retry_after_ms,
        }),
    )
        .into_response();
    if let Some(delay) = retry_after_ms {
        let seconds = delay.saturating_add(999) / 1000;
        if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
    }
    response
}

fn rate_limited_response(message: &str) -> Response {
    error_json_with_retry(
        StatusCode::TOO_MANY_REQUESTS,
        ControlErrorCode::RateLimited,
        message,
        true,
        Some(1_000),
    )
}

static INTERNAL_REQUEST_SEQUENCE: AtomicUsize = AtomicUsize::new(1);

fn internal_request_id() -> String {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let sequence = INTERNAL_REQUEST_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("{timestamp:x}-{sequence:x}")
}

#[cfg(test)]
pub(super) fn valid_internal_request_id(value: &str) -> bool {
    let Some((timestamp, sequence)) = value.split_once('-') else {
        return false;
    };
    !timestamp.is_empty()
        && !sequence.is_empty()
        && value.len() <= 64
        && timestamp.bytes().all(|byte| byte.is_ascii_hexdigit())
        && sequence.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) fn log_internal_error(error: &anyhow::Error) -> String {
    log_internal_error_with_sink(error, |line| {
        thegn_core::msg::write_stderr_line(line);
    })
}

pub(super) fn log_internal_error_with_sink(
    error: &anyhow::Error,
    write_line: impl FnOnce(&str),
) -> String {
    let request_id = internal_request_id();
    let line = internal_error_log_line(&request_id, error);
    tracing::error!(
        target: "thegn::daemon",
        request_id = %request_id,
        error = ?error,
        "internal control request failed"
    );
    write_line(&thegn_core::msg::terminal_safe(&line));
    request_id
}

pub(super) fn internal_error_log_line(request_id: &str, error: &anyhow::Error) -> String {
    let safe_cause =
        thegn_core::log_redact::redact_text(&format!("{error:?}")).replace(['\n', '\r'], " ");
    format!(
        "thegn daemon internal control request failed request_id={request_id} cause={safe_cause}"
    )
}

fn correlated_internal_response(error: anyhow::Error, message: &str) -> Response {
    let request_id = log_internal_error(&error);
    error_json_with_request_id(
        StatusCode::INTERNAL_SERVER_ERROR,
        ControlErrorCode::Internal,
        message,
        Some(request_id),
    )
}

fn correlated_internal_input_failure(
    error: anyhow::Error,
    message: &str,
) -> (Response, super::idempotency::ReplayResponse) {
    correlated_internal_input_failure_with_logger(error, message, log_internal_error)
}

fn correlated_internal_input_failure_with_logger(
    error: anyhow::Error,
    message: &str,
    log: impl FnOnce(&anyhow::Error) -> String,
) -> (Response, super::idempotency::ReplayResponse) {
    let request_id = log(&error);
    let code = ControlErrorCode::Internal;
    let body = json!({ "error": message, "code": code, "request_id": request_id.clone() });
    let response = error_json_with_request_id(
        StatusCode::INTERNAL_SERVER_ERROR,
        code,
        message,
        Some(request_id),
    );
    (
        response,
        super::idempotency::ReplayResponse {
            status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
            body,
        },
    )
}

/// Maximum bytes read back from an in-process dispatch response body — the same
/// bound the reply-truncation cap sits behind, so a listing can't balloon here
/// either.
const DISPATCH_BODY_LIMIT: usize = 1024 * 1024;

/// Dispatch a control call in-process through the SAME axum router the control
/// API serves (`ServiceExt::oneshot`), returning `(status, json)`.
///
/// This is the push command inbox's executor: an admitted envelope
/// (`thegn_core::push_inbox` already enforced allowlist ∩ scope ∩
/// unconditional-admin-deny) is turned into `(method, path, body)` by
/// [`super::routes::build_call`] and run through the real handlers + `ControlApi`
/// — one capability dispatch, never a second policy table. `state` must be built
/// with `local_admin = true` (the inbox is the authenticator; the handler's
/// transport-auth is satisfied in-process), so callers outside the daemon must
/// not expose this. The admitted capability is carried in a private request
/// extension and rechecked against the handler's routed verb before the API is
/// invoked.
///
/// The caller is NOT the local owner: the envelope came from a REMOTE sender,
/// so the handlers see [`AuthCtx::admitted`] (the one admitted capability, at
/// its scope, no user-level topics, never the whole report). The owner's own
/// in-process handle uses [`dispatch_owner`] instead.
pub async fn dispatch_local(
    state: ControlState,
    admitted_capability: &str,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    dispatch_in_process(
        state,
        InProcessGrant::Admitted(admitted_capability.to_string()),
        method,
        path,
        body,
    )
    .await
}

/// [`dispatch_local`] for the machine OWNER's own in-process handle (the
/// pairing approve/revoke handlers over the pairing store): the caller is
/// [`AuthCtx::local_admin`], exactly as a unix-socket peer with the daemon's
/// uid, and `capability` is only the routed-verb cross-check. Not for any
/// envelope that came from a remote sender.
pub async fn dispatch_owner(
    state: ControlState,
    capability: &str,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    dispatch_in_process(
        state,
        InProcessGrant::Owner(capability.to_string()),
        method,
        path,
        body,
    )
    .await
}

/// Who an in-process dispatch speaks for.
enum InProcessGrant {
    /// A remote sender admitted for one capability by the push inbox.
    Admitted(String),
    /// The local owner's own handle.
    Owner(String),
}

impl InProcessGrant {
    fn capability(&self) -> &str {
        match self {
            InProcessGrant::Admitted(capability) | InProcessGrant::Owner(capability) => capability,
        }
    }
}

async fn dispatch_in_process(
    state: ControlState,
    grant: InProcessGrant,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    use tower::ServiceExt;
    // A stream never completes under `oneshot` and would pin the caller (the
    // inbox executor is sequential): refuse streaming capabilities outright.
    if thegn_core::capability::lookup(grant.capability()).is_some_and(|cap| cap.verb.is_streaming())
    {
        return (
            StatusCode::BAD_REQUEST,
            serde_json::to_value(super::ErrorBody {
                error: "streaming capabilities cannot be dispatched in-process".into(),
                code: ControlErrorCode::BadRequest,
                retryable: false,
                request_id: None,
                retry_after_ms: None,
            })
            .expect("ErrorBody serialization is infallible"),
        );
    }
    let builder = axum::http::Request::builder().method(method).uri(path);
    let request = match body {
        Some(b) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(b.to_string())),
        None => builder.body(axum::body::Body::empty()),
    };
    let Ok(mut request) = request else {
        return (
            StatusCode::BAD_REQUEST,
            serde_json::to_value(super::ErrorBody {
                error: "could not build request".into(),
                code: ControlErrorCode::BadRequest,
                request_id: None,
                retryable: false,
                retry_after_ms: None,
            })
            .expect("ErrorBody serialization is infallible"),
        );
    };
    request
        .extensions_mut()
        .insert(ConnectInfo(IpcConnectInfo::trusted_internal()));
    match grant {
        InProcessGrant::Admitted(capability) => {
            request
                .extensions_mut()
                .insert(AdmittedCapability(capability));
        }
        InProcessGrant::Owner(capability) => {
            request.extensions_mut().insert(OwnerCapability(capability));
        }
    }
    let response = match router(state).oneshot(request).await {
        Ok(r) => r,
        // The router service is infallible (`Error = Infallible`); this arm is
        // unreachable but keeps the call total rather than panicking the daemon.
        Err(_) => {
            let error = anyhow::anyhow!("in-process control dispatch failed");
            let request_id = log_internal_error(&error);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::to_value(super::ErrorBody {
                    error: "dispatch failed".into(),
                    code: ControlErrorCode::Internal,
                    request_id: Some(request_id),
                    retryable: false,
                    retry_after_ms: None,
                })
                .expect("ErrorBody serialization is infallible"),
            );
        }
    };
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), DISPATCH_BODY_LIMIT)
        .await
        .unwrap_or_default();
    let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, value)
}

impl IntoResponse for ControlError {
    fn into_response(self) -> Response {
        let status = match &self {
            ControlError::NotFound(_) => StatusCode::NOT_FOUND,
            ControlError::InvalidArgument(_) => StatusCode::BAD_REQUEST,
            ControlError::NoScope { .. } => StatusCode::FORBIDDEN,
            ControlError::Conflict(_) => StatusCode::CONFLICT,
            ControlError::FailedPrecondition(_) => StatusCode::PRECONDITION_FAILED,
            ControlError::ResourceExhausted(_) => StatusCode::PAYLOAD_TOO_LARGE,
            ControlError::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            ControlError::Unimplemented(_) => StatusCode::NOT_IMPLEMENTED,
            ControlError::ActionRouteRefused { .. } => StatusCode::NOT_IMPLEMENTED,
            ControlError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let message = self.to_string();
        if matches!(&self, ControlError::Unavailable(_))
            && super::BUSY_MESSAGES
                .iter()
                .any(|busy| message.contains(busy))
        {
            return rate_limited_response(&message);
        }
        if let ControlError::Internal(error) = &self {
            // The Display of an internal error is the generic daemon-health
            // message; the cause decides the one internal error that is
            // really a refused precondition.
            let cause = format!("{error:#}");
            if cause.to_ascii_lowercase().contains("nothing to commit") {
                return error_json(
                    StatusCode::PRECONDITION_FAILED,
                    ControlErrorCode::FailedPrecondition,
                    &format!("failed precondition: {cause}"),
                );
            }
            let request_id = log_internal_error(error);
            return error_json_with_request_id(status, self.code(), &message, Some(request_id));
        }
        error_json(status, self.code(), &message)
    }
}

/// Extract the bearer token (`Authorization: Bearer` or `x-api-key` — the
/// proxy's convention). The auth scheme is case-insensitive (RFC 9110
/// §11.1), so `bearer` and `BEARER` are accepted too.
fn bearer(headers: &HeaderMap) -> Option<String> {
    if let Some(v) = headers
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        && let Some(rest) = auth::strip_bearer_scheme(v)
    {
        return Some(rest.to_string());
    }
    headers
        .headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
}

/// Authenticate the request and enforce the verb's required scope — the single
/// chokepoint every authenticated handler goes through. Read handlers call
/// this; mutating handlers call `authed_target` with the acted-on resource so
/// the audit record names it.
// The Err IS the handler's whole response (a rejection short-circuits the
// request); it's produced once per request, so its size is irrelevant.
#[allow(clippy::result_large_err)]
async fn authed(
    state: &ControlState,
    headers: &HeaderMap,
    verb: Verb,
) -> Result<AuthCtx, Response> {
    authed_target(state, headers, verb, "").await
}

/// `authed` carrying the target resource (session id / worktree path /
/// pairing id) for the audit record. Every mutating verb (write/git/admin) and
/// every auth/scope rejection emits one record on `thegn::control::audit`.
#[allow(clippy::result_large_err)]
pub(super) async fn authed_target(
    state: &ControlState,
    headers: &HeaderMap,
    verb: Verb,
    target: &str,
) -> Result<AuthCtx, Response> {
    authed_shaped(state, headers, verb, target, &RequestShape::Opaque).await
}

/// `authed_target` for the verbs whose Lead confinement depends on the
/// request body (`sessions.open`, `dispatches.put`): the handler describes the
/// parsed body as a [`RequestShape`]. Every authenticated route reaches the
/// Lead check through [`authed_with`], so a Lead-confined caller
/// ([`AuthCtx::lead_confined`]) is held to [`thegn_core::lead_confine::check`]
/// on every verb; any other caller is untouched.
#[allow(clippy::result_large_err)]
pub(super) async fn authed_shaped(
    state: &ControlState,
    headers: &HeaderMap,
    verb: Verb,
    target: &str,
    shape: &RequestShape<'_>,
) -> Result<AuthCtx, Response> {
    authed_with(
        state,
        headers,
        verb,
        &[required_scope(verb)],
        target,
        false,
        shape,
    )
    .await
}

/// `authed_shaped` for a verb whose handler demands one scope more than its
/// `required_scope` row (`workers.approve`: a write capability only an
/// admin may use). The catalog scope and the device-policy and Lead gates
/// keep their original order; `also` is enforced after them and before the
/// `ok` audit, so an operator-scope refusal is audited as `no_scope` without
/// replacing a policy or confinement refusal.
#[allow(clippy::result_large_err)]
pub(super) async fn authed_shaped_also(
    state: &ControlState,
    headers: &HeaderMap,
    verb: Verb,
    also: Scope,
    target: &str,
    shape: &RequestShape<'_>,
) -> Result<AuthCtx, Response> {
    authed_with(
        state,
        headers,
        verb,
        &[required_scope(verb), also],
        target,
        false,
        shape,
    )
    .await
}

/// [`authed_target`] for a WebSocket upgrade: additionally accepts a
/// single-use ticket (`auth.ws_ticket`) offered in `Sec-WebSocket-Protocol`
/// when no bearer header is present — the only credential a browser can attach
/// to a WebSocket. Never reads the URL: a token or ticket in a query string is
/// not a credential.
#[allow(clippy::result_large_err)]
pub(super) async fn authed_ws(
    state: &ControlState,
    headers: &HeaderMap,
    verb: Verb,
    target: &str,
) -> Result<AuthCtx, Response> {
    authed_with(
        state,
        headers,
        verb,
        &[required_scope(verb)],
        target,
        true,
        &RequestShape::Opaque,
    )
    .await
}

/// [`authed_ws`] with the scope decided by the caller — only for a verb whose
/// requirement depends on the request, which today is attach
/// ([`required_attach_scope`]). Everything else goes through the verb table.
#[allow(clippy::result_large_err)]
async fn authed_ws_needing(
    state: &ControlState,
    headers: &HeaderMap,
    verb: Verb,
    need: Scope,
    target: &str,
) -> Result<AuthCtx, Response> {
    authed_with(
        state,
        headers,
        verb,
        &[need],
        target,
        true,
        &RequestShape::Opaque,
    )
    .await
}

/// Refuse a WebSocket upgrade whose `Origin` is a browser page this listener
/// does not trust (cross-site WebSocket hijacking). Runs before the ticket is
/// redeemed, so a refused page does not even learn whether its ticket was good.
#[allow(clippy::result_large_err)]
fn check_ws_origin(
    state: &ControlState,
    headers: &HeaderMap,
    verb: Verb,
    target: &str,
) -> Result<(), Response> {
    let get = |name: header::HeaderName| headers.headers.get(name).and_then(|v| v.to_str().ok());
    if origin_allowed(
        get(header::ORIGIN),
        get(header::HOST),
        &state.cors_origins,
        state.event_streams.host_policy(),
    ) {
        return Ok(());
    }
    audit_anon(verb, target, AuditOutcome::Unauthorized);
    Err(error_json(
        StatusCode::FORBIDDEN,
        ControlErrorCode::BadRequest,
        "this web origin may not open a control WebSocket",
    ))
}

/// Close a stream whose credential has been revoked, expired or un-approved.
async fn close_revoked(socket: &mut WebSocket) {
    // best-effort: the peer may already be gone, and the pump returns immediately afterward
    let _ = super::http_liveness::send(
        socket,
        Message::Close(Some(axum::extract::ws::CloseFrame {
            code: axum::extract::ws::close_code::POLICY,
            reason: "credential revoked".into(),
        })),
    )
    .await;
}

/// Redeem a WebSocket ticket offered in the subprotocol list. `None` when no
/// ticket was offered; `Some(Err)` when one was offered and refused (unknown,
/// already used, expired, or its minting token has since been revoked). The
/// ticket is consumed by this call whatever happens next.
///
/// Ticket-table and control-store work runs on the blocking pool: redemption
/// takes a std mutex and token-backed tickets query SQLite, neither of which
/// may stall an async worker.
async fn ws_ticket_auth(state: &ControlState, headers: &HeaderMap) -> Option<Result<AuthCtx, ()>> {
    let offered = headers
        .headers
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|v| v.to_str().ok());
    let ticket = super::ws_ticket::ticket_from_subprotocols(offered)?.to_string();
    let now = now_ms();
    let api = Arc::clone(&state.api);
    let store = Arc::clone(&state.store);
    let redeemed = tokio::task::spawn_blocking(move || {
        let tickets = api.ws_tickets()?;
        let grant = tickets.redeem(&ticket, now).ok()?;
        if grant.token_backed {
            let store = store.lock().expect("control store lock");
            if !matches!(
                store.pairing_for_auth(&grant.ctx.pairing_id, now),
                Ok(Some(_))
            ) {
                return None;
            }
        }
        Some(grant.ctx)
    })
    .await;
    Some(match redeemed {
        Ok(Some(ctx)) => Ok(ctx),
        Ok(None) | Err(_) => Err(()),
    })
}

/// Authenticate the caller of `verb` without deciding its scope: the
/// credential check, and the admitted-capability check, but not the
/// requirement list. For the one verb whose requirement depends on the request
/// body and is decided by [`super::action_authz`] — which also audits it.
#[allow(clippy::result_large_err)]
pub(super) async fn authenticate(
    state: &ControlState,
    headers: &RequestAuth,
    verb: Verb,
    target: &str,
    allow_ticket: bool,
) -> Result<AuthCtx, Response> {
    let audit_target = audit_resource(target);
    let token = bearer(headers);
    let ticket_ctx = if allow_ticket && token.is_none() {
        ws_ticket_auth(state, headers).await
    } else {
        None
    };
    // The transport's own answer, whatever `[serve] local_admin` says; only the
    // implicit admin below also needs that setting.
    let same_user_peer = auth::implicit_local_admin(true, state.daemon_euid, headers.peer.as_ref());
    let in_process = token.is_none() && state.local_admin && same_user_peer;
    // An admitted capability only ever rides an in-process dispatch. If one
    // shows up on any other path, refuse rather than guess: the ctx below would
    // not carry the admission.
    if headers.admitted_capability.is_some() && !in_process {
        audit_anon(verb, audit_target, AuditOutcome::Unauthorized);
        return Err(error_json(
            StatusCode::UNAUTHORIZED,
            ControlErrorCode::Unauthorized,
            "an admitted capability is only valid in-process",
        ));
    }
    let mut ctx = if in_process {
        match headers.admitted_capability.as_deref() {
            // On behalf of a remote sender: the admitted capability alone.
            Some(capability) => AuthCtx::admitted(capability),
            None => AuthCtx::local_admin(),
        }
    } else if let Some(ticket) = ticket_ctx {
        match ticket {
            // A ticket redeemed on the Lead's dedicated listener is confined
            // too (only ever tightens; the minting token's own bit is carried).
            // Tickets are never minted for a device (they carry no peer to
            // bind); refuse one at redemption too rather than trust that.
            Ok(ctx) if ctx.device.is_none() => ctx.on_listener(state.lead_listener),
            Ok(_) | Err(()) => {
                audit_anon(verb, audit_target, AuditOutcome::Unauthorized);
                return Err(error_json(
                    StatusCode::UNAUTHORIZED,
                    ControlErrorCode::Unauthorized,
                    "invalid, expired or already-used websocket ticket",
                ));
            }
        }
    } else {
        let Some(token) = token else {
            audit_anon(verb, audit_target, AuditOutcome::Unauthorized);
            return Err(error_json(
                StatusCode::UNAUTHORIZED,
                ControlErrorCode::Unauthorized,
                "missing bearer token",
            ));
        };
        // SQLite reads (and token expiry-slide writes) under the std Mutex: run
        // them off the async worker so a slow disk never stalls tokio.
        let store = Arc::clone(&state.store);
        let lead_listener = state.lead_listener;
        let lead_token_ttl_secs = state.lead_token_ttl_secs;
        let device_token_idle_secs = state.device_token_idle_secs;
        let device_token_max_secs = state.device_token_max_secs;
        let peer = headers.peer.clone();
        let verified = tokio::task::spawn_blocking(
            move || -> Result<Result<AuthCtx, auth::AuthFailure>, ()> {
                let store = store.lock().map_err(|_| ())?;
                let now = now_ms();
                // One row read serves verification, the hard cap and both
                // slides: the store stays locked for this whole closure.
                Ok(
                    auth::verify_detailed_with_lifetime(&*store, &token, now).and_then(
                        |(ctx, lifetime)| {
                            let mut ctx = ctx.on_listener(lead_listener);
                            if ctx.lead_confined && lead_token_ttl_secs > 0 {
                                auth::slide_lead_expiry_from(
                                    &*store,
                                    &ctx,
                                    lifetime,
                                    now,
                                    lead_token_ttl_secs,
                                );
                            }
                            if !auth::within_device_hard_cap(
                                ctx.device.is_some(),
                                lifetime.created_at,
                                now,
                                device_token_max_secs,
                            ) {
                                return Err(auth::AuthFailure::Invalid);
                            }
                            // A peer-mismatched device request is refused below; it
                            // must not move the expiry first (a copied bearer would
                            // otherwise keep the phone's token alive).
                            if let Some(device) = &ctx.device
                                && device_token_idle_secs > 0
                                && device_token_max_secs > 0
                                && device_peer_matches(device, peer.as_ref())
                            {
                                auth::slide_device_expiry_from(
                                    &*store,
                                    &ctx,
                                    lifetime,
                                    now,
                                    device_token_idle_secs,
                                    device_token_max_secs,
                                );
                            }
                            if let Some(device) = &mut ctx.device
                                && !device.policy.workspaces.is_empty()
                            {
                                match store.worktree_repo_roots() {
                                    Ok(rows) => {
                                        thegn_core::device_policy::admit_workspace_worktrees(
                                            &mut device.policy,
                                            rows.iter().map(|(worktree, root)| {
                                                (worktree.as_str(), root.as_str())
                                            }),
                                        );
                                    }
                                    Err(error) => {
                                        tracing::warn!(%error, "device workspace registry lookup failed");
                                    }
                                }
                            }
                            Ok(ctx)
                        },
                    ),
                )
            },
        )
        .await;
        let verified = match verified {
            Ok(Ok(verified)) => verified,
            Ok(Err(())) => {
                return Err(correlated_internal_response(
                    anyhow::anyhow!("control store mutex was poisoned during authentication"),
                    "control store is unavailable",
                ));
            }
            Err(join) => {
                return Err(correlated_internal_response(
                    anyhow::Error::new(join).context("authentication task failed"),
                    "control store is unavailable",
                ));
            }
        };
        match verified {
            Ok(ctx) => {
                if let Some(device) = &ctx.device
                    && !device_peer_matches(device, headers.peer.as_ref())
                {
                    audit(&ctx, verb, audit_target, AuditOutcome::DevicePolicy);
                    return Err(error_json(
                        StatusCode::UNAUTHORIZED,
                        ControlErrorCode::Unauthorized,
                        "invalid or revoked token",
                    ));
                }
                ctx
            }
            Err(failure) => {
                audit_anon(verb, audit_target, AuditOutcome::Unauthorized);
                return Err(match failure {
                    auth::AuthFailure::PendingApproval => error_json(
                        StatusCode::UNAUTHORIZED,
                        ControlErrorCode::PendingApproval,
                        "this token is awaiting operator approval",
                    ),
                    auth::AuthFailure::Invalid => error_json(
                        StatusCode::UNAUTHORIZED,
                        ControlErrorCode::Unauthorized,
                        "invalid or revoked token",
                    ),
                });
            }
        }
    };
    if let Some(routed) = headers
        .admitted_capability
        .as_deref()
        .or(headers.owner_capability.as_deref())
        && thegn_core::capability::lookup(routed).is_none_or(|cap| cap.verb != verb)
    {
        audit(&ctx, verb, audit_target, AuditOutcome::NoScope);
        return Err(error_json(
            StatusCode::BAD_REQUEST,
            ControlErrorCode::BadRequest,
            "admitted capability does not match the routed method",
        ));
    }
    if let Some(promotion) = &headers.iroh_promotion {
        promotion.promote();
    }
    // Set for every caller: a redeemed ticket carries the ctx of the request
    // that minted it, not of this one.
    ctx.same_user_peer = same_user_peer;
    Ok(ctx)
}

#[allow(clippy::result_large_err)]
async fn authed_with(
    state: &ControlState,
    headers: &HeaderMap,
    verb: Verb,
    needs: &[Scope],
    target: &str,
    allow_ticket: bool,
    shape: &RequestShape<'_>,
) -> Result<AuthCtx, Response> {
    let audit_target = audit_resource(target);
    let ctx = authenticate(state, headers, verb, target, allow_ticket).await?;
    // `needs` is positional: the first entry is the verb's catalog (or
    // caller-decided) scope, enforced here; any later entries are additional
    // operator scopes enforced after the device-policy and Lead gates below,
    // so those refusals keep precedence.
    if let Some((first, _)) = needs.split_first()
        && let Err(error) = ctx.require(*first)
    {
        audit(&ctx, verb, audit_target, AuditOutcome::NoScope);
        return Err(error.into_response());
    }
    // THE-111: the semantic session model carries pane content, so it needs a
    // real read (or write/admin) grant; the read that git and exec scopes
    // imply for their own routes does not extend to it.
    if matches!(verb, Verb::SessionModel | Verb::SubscribeLayout)
        && ![Scope::Read, Scope::Write, Scope::Admin]
            .into_iter()
            .any(|scope| ctx.scopes.contains(scope))
    {
        audit(&ctx, verb, audit_target, AuditOutcome::NoScope);
        return Err(error_json(
            StatusCode::FORBIDDEN,
            ControlErrorCode::NoScope,
            "the session model needs read scope",
        ));
    }
    // The capability allowlist, then the worktree fence for verbs that name a
    // worktree (git.*) or span every worktree (views, events); session verbs
    // are fenced later by `device_target_gate`.
    if let Some(device) = &ctx.device
        && let Err(refusal) = thegn_core::device_policy::check(&device.policy, verb, shape)
            .and_then(|()| {
                thegn_core::device_policy::check_worktree_fence(&device.policy, verb, target)
            })
    {
        audit(&ctx, verb, audit_target, AuditOutcome::DevicePolicy);
        return Err(error_json(
            StatusCode::FORBIDDEN,
            ControlErrorCode::NoScope,
            &refusal.to_string(),
        ));
    }
    if matches!(verb, Verb::MergeAdd | Verb::MergeDrain) && !ctx.may_route_merge(target) {
        audit(&ctx, verb, audit_target, AuditOutcome::NoScope);
        return Err(error_json(
            StatusCode::FORBIDDEN,
            ControlErrorCode::NoScope,
            "route-to-host token is not authorized for this worktree",
        ));
    }
    lead_gate(&ctx, verb, audit_target, shape)?;
    if let Some((_, extra)) = needs.split_first() {
        for need in extra {
            if let Err(error) = ctx.require(*need) {
                audit(&ctx, verb, audit_target, AuditOutcome::NoScope);
                return Err(error.into_response());
            }
        }
    }
    // A mutating call that authorized: record its attribution. (The action's
    // own errors surface in the handler's response; this record proves who was
    // allowed to invoke what, against which resource.)
    // Device target verbs record success after their session facts pass the
    // device fence; doing it here would emit `ok` before a later refusal.
    if is_audited(verb) && !(ctx.device.is_some() && device_target_verb(verb)) {
        audit(&ctx, verb, audit_target, AuditOutcome::Ok);
    }
    Ok(ctx)
}

fn device_target_verb(verb: Verb) -> bool {
    matches!(
        verb,
        Verb::Snapshot
            | Verb::Wait
            | Verb::SendInput
            | Verb::ApprovalsAnswer
            | Verb::NotifyMarkRead
            | Verb::NotifyMarkAllRead
    )
}

fn device_refusal(
    ctx: &AuthCtx,
    verb: Verb,
    target: &str,
    refusal: &thegn_core::device_policy::DeviceRefusal,
) -> Response {
    audit(
        ctx,
        verb,
        audit_resource(target),
        AuditOutcome::DevicePolicy,
    );
    error_json(
        StatusCode::FORBIDDEN,
        ControlErrorCode::NoScope,
        &refusal.to_string(),
    )
}

/// `actions.invoke` authenticates without [`authed_with`] (its scope is decided
/// by [`super::action_authz`]), so it applies the device policy here: a device
/// caller is held to [`thegn_core::device_policy::check`] for the verb, with
/// the same refusal shape and audit record as every other route. The default
/// phone policy does not grant `actions.invoke`.
#[allow(clippy::result_large_err)]
pub(super) fn device_actions_invoke_gate(ctx: &AuthCtx, target: &str) -> Result<(), Response> {
    let Some(device) = &ctx.device else {
        return Ok(());
    };
    thegn_core::device_policy::check(&device.policy, Verb::ActionsInvoke, &RequestShape::Opaque)
        .map_err(|refusal| device_refusal(ctx, Verb::ActionsInvoke, target, &refusal))
}

/// M-POL-6: resolve a device caller's target session and fence it to the
/// worktrees (and agent panes for input) in the device policy. Non-device
/// callers take the existing path without a session-facts lookup.
#[allow(clippy::result_large_err)]
async fn device_target_gate(
    state: &ControlState,
    ctx: &AuthCtx,
    verb: Verb,
    session: &str,
    wait_uses_regex: bool,
) -> Result<(), Response> {
    let Some(device) = &ctx.device else {
        return Ok(());
    };
    let facts = match state.api.session_facts(session).await {
        Ok(facts) => facts,
        Err(error) => {
            if matches!(&error, ControlError::Internal(_)) {
                tracing::warn!(%error, "device target session facts lookup failed");
            }
            return Err(device_refusal(
                ctx,
                verb,
                session,
                &thegn_core::device_policy::DeviceRefusal::WorktreeNotAllowed { verb },
            ));
        }
    };
    let target_facts = thegn_core::device_policy::TargetFacts {
        verb,
        worktree: facts.worktree.as_deref(),
        is_agent_pane: facts.is_agent_pane,
        wait_uses_regex,
    };
    if let Err(refusal) = thegn_core::device_policy::check_target(&device.policy, &target_facts) {
        return Err(device_refusal(ctx, verb, session, &refusal));
    }
    if verb == Verb::SendInput && !facts.is_agent_pane {
        return Err(device_refusal(
            ctx,
            verb,
            session,
            &thegn_core::device_policy::DeviceRefusal::NotAgentPane { verb },
        ));
    }
    if is_audited(verb) {
        audit(ctx, verb, audit_resource(session), AuditOutcome::Ok);
    }
    Ok(())
}

/// A copied device bearer is useless without the phone's bound Iroh key.
fn device_peer_matches(device: &auth::DeviceCtx, peer: Option<&PeerIdentity>) -> bool {
    match (device.bound_peer.as_deref(), peer) {
        (Some(bound), Some(PeerIdentity::IrohEndpointId(id))) => bound == id.as_str(),
        _ => false,
    }
}

/// The Lead confinement for one authenticated caller: a Lead-confined caller
/// ([`AuthCtx::lead_confined`]) is held to [`thegn_core::lead_confine::check`]
/// for `verb` and the request `shape`; any other caller passes untouched.
/// Every route reaches this through [`authed_with`]; the one handler that
/// authenticates without it (`actions.invoke`, whose scope is decided by
/// [`super::action_authz`]) calls it directly, so no authenticated verb skips it.
#[allow(clippy::result_large_err)]
fn lead_gate(
    ctx: &AuthCtx,
    verb: Verb,
    target: &str,
    shape: &RequestShape<'_>,
) -> Result<(), Response> {
    if ctx.lead_confined
        && let Err(refusal) = thegn_core::lead_confine::check(verb, shape)
    {
        audit(ctx, verb, target, AuditOutcome::LeadConfined);
        return Err(error_json(
            StatusCode::FORBIDDEN,
            ControlErrorCode::NoScope,
            &refusal.to_string(),
        ));
    }
    Ok(())
}

/// Small adapter helper shared by the split-out CI handlers.
pub(super) fn bad_request(message: &str) -> Response {
    error_json(
        StatusCode::BAD_REQUEST,
        ControlErrorCode::BadRequest,
        message,
    )
}

/// Emit one audit record for an authenticated caller. A Lead-confined caller's
/// record also feeds the Lead call log ([`super::lead_audit`]).
pub(super) fn audit(ctx: &AuthCtx, verb: Verb, target: &str, outcome: AuditOutcome) {
    emit_audit(&ctx.pairing_id, &ctx.label, verb, target, outcome);
    if ctx.lead_confined {
        super::lead_audit::note(&ctx.pairing_id, &ctx.label, verb, target, outcome);
    }
}

/// Audit a Lead-confinement refusal decided after authentication (the
/// daemon's registered-worktree and sandbox checks on `sessions.open`, and
/// Lead-authored automation rules), on the same `thegn::control::audit` path
/// the transports use.
pub fn audit_lead_refusal(pairing_id: &str, label: &str, verb: Verb, target: &str) {
    emit_audit(pairing_id, label, verb, target, AuditOutcome::LeadConfined);
    super::lead_audit::note(pairing_id, label, verb, target, AuditOutcome::LeadConfined);
}

/// Audit a device-policy refusal decided by a handler after authentication.
pub fn audit_device_refusal(pairing_id: &str, label: &str, verb: Verb, target: &str) {
    emit_audit(pairing_id, label, verb, target, AuditOutcome::DevicePolicy);
}

/// Audit a Lead-confined call the daemon allowed after its own check (a
/// `sessions.input` into a worker the Lead opened), on the same path.
pub fn audit_lead_allowed(pairing_id: &str, label: &str, verb: Verb, target: &str) {
    emit_audit(pairing_id, label, verb, target, AuditOutcome::Ok);
    super::lead_audit::note(pairing_id, label, verb, target, AuditOutcome::Ok);
}

pub(super) fn request_auth_from_parts(parts: &Parts) -> RequestAuth {
    RequestAuth {
        headers: parts.headers.clone(),
        peer: parts
            .extensions
            .get::<ConnectInfo<IpcConnectInfo>>()
            .map(|ConnectInfo(info)| info.peer.clone()),
        admitted_capability: parts
            .extensions
            .get::<AdmittedCapability>()
            .map(|cap| cap.0.clone()),
        owner_capability: parts
            .extensions
            .get::<OwnerCapability>()
            .map(|cap| cap.0.clone()),
        iroh_promotion: parts
            .extensions
            .get::<super::promotion::IrohPromotion>()
            .cloned(),
    }
}

/// Audit an idempotent replay. It stays out of the Lead call log: nothing ran,
/// and the original call already has its row there.
pub(super) fn audit_replayed(ctx: &AuthCtx, verb: Verb, target: &str) {
    emit_audit(
        &ctx.pairing_id,
        &ctx.label,
        verb,
        target,
        AuditOutcome::Replayed,
    );
}

/// Audit a keyed call the idempotency layer refused before its handler ran.
/// `target` may be only the request path, so the Lead call log gets the
/// reply's text and no resource. Returns `response` intact.
pub(super) async fn audit_keyed_refusal(
    state: &ControlState,
    ctx: &AuthCtx,
    verb: Verb,
    target: &str,
    outcome: AuditOutcome,
    body: &[u8],
    response: Response,
) -> Response {
    emit_audit(&ctx.pairing_id, &ctx.label, verb, target, outcome);
    if !ctx.lead_confined {
        return response;
    }
    // As in the log's middleware, arguments are kept on the Lead listener only.
    let body = state.lead_listener.then_some(body);
    super::lead_audit::refused_early(&ctx.pairing_id, &ctx.label, verb, outcome, body, response)
        .await
}

/// Emit an audit record for a rejected request with no resolvable caller (no
/// or invalid credential) — the pairing id/label are empty; no secret is ever
/// logged.
fn audit_anon(verb: Verb, target: &str, outcome: AuditOutcome) {
    emit_audit("", "", verb, target, outcome);
}

fn emit_audit(pairing_id: &str, label: &str, verb: Verb, target: &str, outcome: AuditOutcome) {
    #[cfg(test)]
    let _setup = AUDIT_CAPTURE_SETUP.lock().unwrap();
    let rec = AuditRecord::for_verb(pairing_id, label, verb, target, outcome);
    tracing::info!(
        target: "thegn::control::audit",
        pairing_id = rec.pairing_id,
        label = rec.label,
        capability = rec.capability,
        scope = rec.scope.as_str(),
        resource = rec.target,
        outcome = rec.outcome.as_str(),
    );
}

pub(super) async fn health() -> Response {
    axum::Json(json!({ "ok": true })).into_response()
}

/// A static, fully self-contained pairing-redeem page (the URL
/// `PairingUrl::web_form()` advertises: `…/pair#t=tgp1_…`). Unauthenticated
/// like `/health`: the single-use code IS the credential, and it rides in the
/// URL **fragment**, so it never reaches the server's request log. The page
/// reads the code from `location.hash`, POSTs it to `/v1/pair`, and shows the
/// minted `tgc1_` token exactly once (nothing is persisted). No external assets
/// — a restrictive CSP forbids them.
pub(super) async fn pair_page() -> Response {
    // CSP: no external anything; inline script/style only; fetch same-origin.
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; \
                 connect-src 'self'; base-uri 'none'; form-action 'none'",
            ),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        PAIR_PAGE_HTML,
    )
        .into_response()
}

/// The redeem page body. Self-contained (inline CSS/JS, no assets); the code is
/// read from the fragment and never placed anywhere it could be logged or sent
/// except the `/v1/pair` POST body.
const PAIR_PAGE_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="referrer" content="no-referrer">
<title>Pair with thegn</title>
<style>
  :root { color-scheme: light dark; }
  body { font: 16px/1.5 system-ui, sans-serif; max-width: 34rem; margin: 3rem auto; padding: 0 1rem; }
  h1 { font-size: 1.3rem; }
  label { display: block; margin: 1rem 0 .25rem; font-weight: 600; }
  input { width: 100%; box-sizing: border-box; padding: .5rem; font: inherit; }
  button { margin-top: 1rem; padding: .55rem 1rem; font: inherit; cursor: pointer; }
  .token { margin-top: 1rem; padding: .75rem; border: 1px solid currentColor; border-radius: .3rem; word-break: break-all; font-family: ui-monospace, monospace; }
  .muted { opacity: .7; font-size: .9rem; }
  .err { color: #b00020; }
  [hidden] { display: none; }
</style>
</head>
<body>
<h1>Pair a client with thegn</h1>
<p class="muted">This device redeems a single-use pairing code for a scoped access token.
The code is read from this page's URL and is never sent anywhere but the pairing endpoint.</p>
<div id="form">
  <label for="label">Device label</label>
  <input id="label" value="browser" autocomplete="off">
  <button id="go">Redeem code</button>
  <p id="nocode" class="err" hidden>No pairing code in the URL. Open the exact link the server printed.</p>
  <p id="failed" class="err" hidden></p>
</div>
<div id="done" hidden>
  <p>Paired. Your access token (shown once — copy it now):</p>
  <div class="token" id="token"></div>
  <p class="muted" id="scopes"></p>
</div>
<script>
(function () {
  function frag(name) {
    var h = (location.hash || "").replace(/^#/, "");
    var parts = h.split("&");
    for (var i = 0; i < parts.length; i++) {
      var kv = parts[i].split("=");
      if (decodeURIComponent(kv[0]) === name) return decodeURIComponent(kv[1] || "");
    }
    return "";
  }
  var code = frag("t");
  var go = document.getElementById("go");
  if (!code) { document.getElementById("nocode").hidden = false; go.disabled = true; return; }
  // When this server also serves the browser client, hand the unspent code to
  // it (same origin, fragment only) instead of redeeming here. No bundle (or
  // `&manual=1`) leaves the manual token page below.
  if (!frag("manual")) {
    fetch("/", { method: "HEAD", cache: "no-store" }).then(function (r) {
      var type = r.headers.get("content-type") || "";
      if (r.ok && type.indexOf("text/html") === 0) {
        location.replace("/#pair=" + encodeURIComponent(code));
      }
    }).catch(function () {});
  }
  go.addEventListener("click", function () {
    go.disabled = true;
    document.getElementById("failed").hidden = true;
    fetch("/v1/pair", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ code: code, label: document.getElementById("label").value || "browser" })
    }).then(function (r) { return r.json().then(function (b) { return { ok: r.ok, body: b }; }); })
      .then(function (res) {
        if (!res.ok || !res.body.token) {
          var e = document.getElementById("failed");
          e.textContent = (res.body && res.body.error) || "Pairing failed.";
          e.hidden = false; go.disabled = false; return;
        }
        document.getElementById("form").hidden = true;
        document.getElementById("done").hidden = false;
        document.getElementById("token").textContent = res.body.token;
        var s = res.body.scopes ? ("Scopes: " + res.body.scopes) : "";
        if (res.body.approved === false) s += " — pending operator approval.";
        document.getElementById("scopes").textContent = s;
      })
      .catch(function () {
        var e = document.getElementById("failed");
        e.textContent = "Could not reach the server.";
        e.hidden = false; go.disabled = false;
      });
  });
})();
</script>
</body>
</html>
"#;

// ── pairing ─────────────────────────────────────────────────────────────────

#[derive(Deserialize, schemars::JsonSchema)]
pub struct PairBody {
    code: String,
    #[serde(default)]
    label: String,
}

/// Reply returned when a pairing code is redeemed.
#[derive(Serialize, schemars::JsonSchema)]
pub struct PairReply {
    pub token: String,
    pub pairing_id: String,
    pub scopes: String,
    pub approved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_policy: Option<DevicePolicySummary>,
}

/// The inherited device policy details safe for a pairing response.
#[derive(Serialize, schemars::JsonSchema)]
pub struct DevicePolicySummary {
    pub capability_ids: Vec<String>,
    pub worktree_count: usize,
}

/// Longest device label a redeemer may choose, in bytes.
const MAX_PAIR_LABEL_BYTES: usize = 128;

/// Refuse a redeemer-chosen label the host reserves for credentials it mints
/// itself. A pairing row's label is trusted authorization state: a Lead label
/// (`lead`, `lead:…`) confines the token *and* unlocks the Lead's
/// `[lead] mcp_profile` secrets through `mcp_proxy.profile_env`, and a
/// `route-to-host:` label binds a provider credential to a worktree. Neither
/// may be self-assigned by whoever holds a pairing code. The label also lands
/// verbatim in audit lines, so control characters and unbounded length are
/// refused too.
fn validate_pair_label(label: &str) -> Result<(), &'static str> {
    if auth::is_host_reserved_label(label) {
        return Err("pairing label is reserved for host-minted credentials");
    }
    if label.len() > MAX_PAIR_LABEL_BYTES || label.chars().any(char::is_control) {
        return Err("pairing label must be at most 128 bytes with no control characters");
    }
    Ok(())
}

/// Unauthenticated by design: possession of the single-use pairing code is the
/// credential. A wrong code neither reveals nor consumes anything.
/// Admission-limited per listener by `PairLimiter`.
pub(super) async fn pair(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<PairBody>,
) -> Response {
    // Checked before the redeem so a refused label burns nothing.
    if let Err(message) = validate_pair_label(&body.label) {
        return bad_request(message);
    }
    // Unauthenticated and store-bound: admit before the blocking pool or the
    // store mutex so a flood cannot starve bearer auth (THE-4122).
    let Some(permit) = state.event_streams.admit_pair_redeem() else {
        return rate_limited_response("too many pairing attempts; retry shortly");
    };
    // Store I/O (lookup, consume, mint) runs on the blocking pool: this route
    // is unauthenticated and must not tie up an async worker on SQLite.
    let store = Arc::clone(&state.store);
    let api = Arc::clone(&state.api);
    let require_approval = state.require_approval;
    let device_token_idle_secs = state.device_token_idle_secs;
    let peer = headers.peer;
    let axum::Json(PairBody { code, label }) = body;
    let minted = match tokio::task::spawn_blocking(move || {
        let store = store.lock().expect("control store lock");
        let minted = auth::redeem(
            &*store,
            &code,
            &label,
            require_approval,
            device_token_idle_secs,
            peer.as_ref(),
            now_ms(),
        );
        drop(store);
        drop(permit);
        if let Ok(Some(m)) = &minted {
            api.publish_pairing(
                &m.row.pairing_id,
                &m.row.label,
                &m.row.scope,
                if m.row.approved_at.is_some() {
                    PairingState::Approved
                } else {
                    PairingState::Requested
                },
            );
        }
        minted
    })
    .await
    {
        Ok(minted) => minted,
        Err(join) => Err(anyhow::anyhow!("pairing redeem task failed: {join}")),
    };
    match minted {
        Ok(Some(m)) => {
            let approved = m.row.approved_at.is_some();
            let device_policy = m.device_policy.map(|policy| DevicePolicySummary {
                capability_ids: policy.capabilities.into_iter().collect(),
                worktree_count: policy.worktrees.len(),
            });
            let device_kind = m.row.device_kind;
            axum::Json(PairReply {
                token: m.token,
                pairing_id: m.row.pairing_id,
                scopes: m.row.scope,
                approved,
                device_kind,
                device_policy,
            })
            .into_response()
        }
        Ok(None) => error_json(
            StatusCode::UNAUTHORIZED,
            ControlErrorCode::Unauthorized,
            "invalid, expired, or already-redeemed pairing code",
        ),
        Err(e) if e.is::<auth::IrohRedeemRequired>() => error_json(
            StatusCode::UNAUTHORIZED,
            ControlErrorCode::Unauthorized,
            &e.to_string(),
        ),
        Err(e) => ControlError::Internal(e).into_response(),
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct IssueBody {
    #[serde(default = "default_scope")]
    scope: String,
    #[serde(default)]
    label: String,
    /// Code lifetime; `None` ⇒ 15 minutes.
    ttl_secs: Option<i64>,
}

fn default_scope() -> String {
    "read".into()
}

/// Resolve a caller-controlled `ttl_secs` into an absolute expiry (ms since
/// epoch). ttl is clamped to `[1s, 1 year]` before scaling to ms, and the add
/// saturates — an adversarial or buggy value can never overflow the multiply
/// (a debug panic) or wrap `now + ttl` into a negative, already-expired stamp.
fn expiry_ms(now: i64, ttl_secs: Option<i64>) -> i64 {
    let ttl_ms = ttl_secs.unwrap_or(15 * 60).clamp(1, 60 * 60 * 24 * 365) * 1000;
    now.saturating_add(ttl_ms)
}

/// Run one control-store operation on the blocking pool. Pairing handlers
/// share the std mutex and SQLite store with bearer auth; the lock and query
/// must not stall an async worker.
async fn with_store<T, F>(
    store: &Arc<Mutex<dyn ControlStore + Send>>,
    f: F,
) -> Result<T, tokio::task::JoinError>
where
    T: Send + 'static,
    F: FnOnce(&dyn ControlStore) -> T + Send + 'static,
{
    let store = Arc::clone(store);
    tokio::task::spawn_blocking(move || {
        let store = store.lock().expect("control store lock");
        f(&*store)
    })
    .await
}

pub(super) async fn issue_pairing(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<IssueBody>,
) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::IssuePairing).await {
        return r;
    }
    let now = now_ms();
    let minted = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse(&body.scope),
        &body.label,
        None,
        Some(expiry_ms(now, body.ttl_secs)),
        now,
    );
    let row = minted.row.clone();
    let put = match with_store(&state.store, move |store| store.put_pairing(&row)).await {
        Ok(put) => put,
        Err(join) => {
            return ControlError::Internal(anyhow::anyhow!("pairing issue task failed: {join}"))
                .into_response();
        }
    };
    match put {
        Ok(()) => axum::Json(json!({
            "pairing_id": minted.row.pairing_id,
            "code": minted.token,
            "scopes": minted.row.scope,
            "expires_at": minted.row.expires_at,
        }))
        .into_response(),
        Err(e) => ControlError::Internal(e).into_response(),
    }
}

pub(super) async fn list_pairings(
    State(state): State<ControlState>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::ListPairings).await {
        return r;
    }
    let rows = match with_store(&state.store, |store| store.pairings()).await {
        Ok(rows) => rows,
        Err(join) => {
            return ControlError::Internal(anyhow::anyhow!("pairing list task failed: {join}"))
                .into_response();
        }
    };
    match rows {
        Ok(rows) => {
            let out: Vec<_> = rows
                .into_iter()
                .map(|p| {
                    json!({
                        "pairing_id": p.pairing_id,
                        "kind": p.kind,
                        "scopes": p.scope,
                        "label": p.label,
                        "created_at": p.created_at,
                        "expires_at": p.expires_at,
                        "redeemed_at": p.redeemed_at,
                        "approved_at": p.approved_at,
                        "revoked_at": p.revoked_at,
                    })
                })
                .collect();
            axum::Json(json!({ "pairings": out })).into_response()
        }
        Err(e) => ControlError::Internal(e).into_response(),
    }
}

/// Broadcast a pairing lifecycle frame for `pairing_id`, best-effort filling
/// label/scope from the store (the approve/revoke handlers only carry the id).
async fn publish_pairing_state(state: &ControlState, pairing_id: &str, ps: PairingState) {
    let pid = pairing_id.to_string();
    let row = with_store(&state.store, move |store| store.pairing_by_id(&pid))
        .await
        .ok()
        .and_then(|result| result.ok())
        .flatten();
    let (label, scope) = row.map(|r| (r.label, r.scope)).unwrap_or_default();
    state.api.publish_pairing(pairing_id, &label, &scope, ps);
}

/// Admission-time check that a pairing still resolves as a live approved
/// token. Local-admin peers have no pairing row to recheck. It waits up to
/// 250 ms for the store and fails closed after that. Periodic re-verification
/// of an open stream uses `ReauthCache`, which tolerates a busy store.
pub(super) async fn pairing_is_live(state: &ControlState, ctx: &AuthCtx) -> bool {
    if ctx.pairing_id == "local" {
        return true;
    }
    let store = state.store.clone();
    let pairing_id = ctx.pairing_id.clone();
    let device_max_secs = state.device_token_max_secs;
    let is_device = ctx.device.is_some();
    tokio::time::timeout(
        std::time::Duration::from_millis(250),
        tokio::task::spawn_blocking(move || {
            let now = now_ms();
            store
                .lock()
                .ok()
                .and_then(|store| store.pairing_for_auth(&pairing_id, now).ok())
                .flatten()
                .is_some_and(|row| {
                    auth::within_device_hard_cap(is_device, row.created_at, now, device_max_secs)
                })
        }),
    )
    .await
    .is_ok_and(|result| result.is_ok_and(|live| live))
}

async fn close_revoked_socket(socket: &mut WebSocket) {
    // best-effort: the peer may have disconnected before revocation was observed.
    let _ = tokio::time::timeout(
        std::time::Duration::from_millis(250),
        socket.send(Message::Close(Some(axum::extract::ws::CloseFrame {
            code: axum::extract::ws::close_code::POLICY,
            reason: "pairing revoked or expired".into(),
        }))),
    )
    .await;
}

async fn send_stream_frame(socket: &mut WebSocket, frame: Message) -> bool {
    tokio::time::timeout(std::time::Duration::from_millis(250), socket.send(frame))
        .await
        .is_ok_and(|result| result.is_ok())
}

fn is_pairing_revocation(frame: &EventFrame, ctx: &AuthCtx) -> bool {
    ctx.pairing_id != "local"
        && matches!(
            frame,
            EventFrame::Pairing {
                pairing_id,
                state: PairingState::Revoked,
                ..
            } if pairing_id == &ctx.pairing_id
        )
}

/// Error for an approve/revoke whose UPDATE matched no row: 404 when the id
/// does not exist at all, 409 when it exists but is not in a state the verb
/// can move (`why` says which). No lifecycle frame is published either way.
async fn unchanged_pairing_error(
    state: &ControlState,
    pairing_id: &str,
    why: &str,
) -> ControlError {
    let pid = pairing_id.to_string();
    let exists = match with_store(&state.store, move |store| {
        store.pairing_by_id(&pid).map(|row| row.is_some())
    })
    .await
    {
        Ok(Ok(exists)) => exists,
        Ok(Err(e)) => return ControlError::Internal(e),
        Err(join) => {
            return ControlError::Internal(anyhow::anyhow!("pairing lookup task failed: {join}"));
        }
    };
    if exists {
        ControlError::Conflict(format!("pairing {pairing_id} {why}"))
    } else {
        ControlError::NotFound(format!("no pairing with id {pairing_id}"))
    }
}

pub(super) async fn revoke_pairing(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::RevokePairing, &id).await {
        return r;
    }
    let pid = id.clone();
    let res = match with_store(
        &state.store,
        move |store| -> anyhow::Result<Option<Vec<String>>> {
            let rows = store.pairings()?;
            let mut revoked = vec![pid.clone()];
            if rows
                .iter()
                .any(|row| row.pairing_id == pid && row.kind == "code")
            {
                revoked.extend(
                    rows.iter()
                        .filter(|row| row.parent_id.as_deref() == Some(pid.as_str()))
                        .map(|row| row.pairing_id.clone()),
                );
            }
            // `Some(cascade)` when the row changed: the pairing and, for a code,
            // the tokens redeemed from it, each announced on the feed.
            store
                .revoke_pairing(&pid, now_ms())
                .map(|changed| changed.then_some(revoked))
        },
    )
    .await
    {
        Ok(res) => res,
        Err(join) => {
            return ControlError::Internal(anyhow::anyhow!("pairing revoke task failed: {join}"))
                .into_response();
        }
    };
    match res {
        Ok(Some(revoked)) => {
            for pairing_id in revoked {
                publish_pairing_state(&state, &pairing_id, PairingState::Revoked).await;
            }
            axum::Json(json!({ "revoked": id })).into_response()
        }
        Ok(None) => unchanged_pairing_error(&state, &id, "is already revoked")
            .await
            .into_response(),
        Err(e) => ControlError::Internal(e).into_response(),
    }
}

async fn revoke_pairing_local(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if bearer(&headers).is_some()
        || !auth::implicit_local_admin(true, state.daemon_euid, headers.peer.as_ref())
    {
        return error_json(
            StatusCode::UNAUTHORIZED,
            ControlErrorCode::Unauthorized,
            "local daemon management requires a matching Unix peer",
        );
    }
    let pid = id.clone();
    let res = match with_store(&state.store, move |store| {
        store.revoke_pairing(&pid, now_ms())
    })
    .await
    {
        Ok(res) => res,
        Err(join) => {
            return ControlError::Internal(anyhow::anyhow!("pairing revoke task failed: {join}"))
                .into_response();
        }
    };
    match res {
        Ok(true) => {
            publish_pairing_state(&state, &id, PairingState::Revoked).await;
            axum::Json(json!({ "revoked": id })).into_response()
        }
        Ok(false) => unchanged_pairing_error(&state, &id, "is already revoked")
            .await
            .into_response(),
        Err(error) => ControlError::Internal(error).into_response(),
    }
}

pub(super) async fn approve_pairing(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::ApprovePairing, &id).await {
        return r;
    }
    let pid = id.clone();
    let res = match with_store(&state.store, move |store| {
        store.approve_pairing(&pid, now_ms())
    })
    .await
    {
        Ok(res) => res,
        Err(join) => {
            return ControlError::Internal(anyhow::anyhow!("pairing approve task failed: {join}"))
                .into_response();
        }
    };
    match res {
        Ok(true) => {
            publish_pairing_state(&state, &id, PairingState::Approved).await;
            axum::Json(json!({ "approved": id })).into_response()
        }
        Ok(false) => unchanged_pairing_error(
            &state,
            &id,
            "is not an approvable pending token (already approved, revoked, expired, or a pairing code)",
        )
        .await
        .into_response(),
        Err(e) => ControlError::Internal(e).into_response(),
    }
}

// ── browser websocket tickets ───────────────────────────────────────────────

/// `POST /v1/auth/ws-ticket` (`auth.ws_ticket`): exchange the presented bearer
/// credential for a single-use WebSocket ticket carrying the caller's own
/// identity and scopes. A ticket is never accepted here (`authed`, not
/// `authed_ws`), so tickets cannot mint tickets. The ticket appears only in
/// this response body — never in an audit record or log line.
pub(super) async fn mint_ws_ticket(
    State(state): State<ControlState>,
    headers: HeaderMap,
) -> Response {
    let ctx = match authed(&state, &headers, Verb::WsTicket).await {
        Ok(ctx) => ctx,
        Err(r) => return r,
    };
    if ctx.device.is_some() {
        return device_refusal(
            &ctx,
            Verb::WsTicket,
            "",
            &thegn_core::device_policy::DeviceRefusal::Capability {
                verb: Verb::WsTicket,
            },
        );
    }
    if !super::ws_ticket::may_mint_ticket(&ctx) {
        return error_json(
            StatusCode::FORBIDDEN,
            ControlErrorCode::NoScope,
            "websocket tickets require a pairing token",
        );
    }
    // A ticket minted from an admitted in-process dispatch would launder an
    // inbox grant into a WebSocket credential.
    if ctx.admitted.is_some() {
        return error_json(
            StatusCode::FORBIDDEN,
            ControlErrorCode::NoScope,
            "websocket tickets cannot be minted through in-process dispatch",
        );
    }
    let Some(tickets) = state.api.ws_tickets() else {
        return ControlError::Unimplemented("websocket tickets").into_response();
    };
    let token_backed = bearer(&headers).is_some()
        && !auth::implicit_local_admin(state.local_admin, state.daemon_euid, headers.peer.as_ref());
    let minted = tickets.mint(
        super::ws_ticket::TicketGrant { ctx, token_backed },
        now_ms(),
    );
    (
        [(header::CACHE_CONTROL, "no-store")],
        axum::Json(json!({
            "protocols": super::ws_ticket::subprotocols_for(&minted.ticket),
            "ticket": minted.ticket,
            "expires_at": minted.expires_at_ms,
        })),
    )
        .into_response()
}

// ── identity & listing ──────────────────────────────────────────────────────

/// `GET /v1/me` (`me`): the caller's pairing id, label and scopes. A device
/// token also gets its expiry timestamps and `device` policy summary
/// `{kind, capabilities, worktrees, max_input_bytes, input_agent_panes_only}`.
/// Read scope.
pub(super) async fn me(State(state): State<ControlState>, headers: HeaderMap) -> Response {
    match authed(&state, &headers, Verb::Me).await {
        Ok(ctx) => match ctx.device.as_ref() {
            Some(device) => {
                let store = Arc::clone(&state.store);
                let pairing_id = ctx.pairing_id.clone();
                let row = tokio::task::spawn_blocking(move || {
                    let store = store.lock().map_err(|_| ())?;
                    store.pairing_by_id(&pairing_id).map_err(|_| ())
                })
                .await;
                let row = match row {
                    Ok(Ok(Some(row))) => row,
                    Ok(Ok(None)) | Ok(Err(())) => {
                        return correlated_internal_response(
                            anyhow::anyhow!("device pairing row unavailable after authentication"),
                            "control store is unavailable",
                        );
                    }
                    Err(join) => {
                        return correlated_internal_response(
                            anyhow::Error::new(join).context("device pairing lookup task failed"),
                            "control store is unavailable",
                        );
                    }
                };
                let hard_expires_at = if state.device_token_max_secs == 0 {
                    None
                } else {
                    i64::try_from(state.device_token_max_secs)
                        .ok()
                        .and_then(|secs| secs.checked_mul(1000))
                        .map(|max_ms| row.created_at.saturating_add(max_ms))
                };
                axum::Json(json!({
                    "pairing_id": ctx.pairing_id,
                    "label": ctx.label,
                    "scopes": ctx.scopes.to_csv(),
                    "expires_at": row.expires_at,
                    "hard_expires_at": hard_expires_at,
                    "device": {
                        "kind": row.device_kind,
                        "capabilities": &device.policy.capabilities,
                        "worktrees": &device.policy.worktrees,
                        "workspaces": &device.policy.workspaces,
                        "max_input_bytes": device.policy.max_input_bytes,
                        "input_agent_panes_only": device.policy.input_agent_panes_only,
                    },
                }))
                .into_response()
            }
            None => axum::Json(json!({
                "pairing_id": ctx.pairing_id,
                "label": ctx.label,
                "scopes": ctx.scopes.to_csv(),
            }))
            .into_response(),
        },
        Err(r) => r,
    }
}

/// `GET /v1/hello` (`hello`): the same greeting a stream sends first, as a
/// plain JSON reply — `{proto, server, features, scopes}` with `scopes` the
/// caller's own, listed as `Hello.scopes` is. Read scope.
pub(super) async fn hello(State(state): State<ControlState>, headers: HeaderMap) -> Response {
    let ctx = match authed(&state, &headers, Verb::Hello).await {
        Ok(ctx) => ctx,
        Err(r) => return r,
    };
    axum::Json(hello_body(&state, &ctx)).into_response()
}

/// `GET /v1/actions`: palette metadata joined with the action-route audit.
pub(super) async fn actions_list(
    State(state): State<ControlState>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authed(&state, &headers, Verb::ActionsList).await {
        return response;
    }
    match state.api.list_actions().await {
        Ok(actions) => axum::Json(actions).into_response(),
        Err(error) => error.into_response(),
    }
}

/// `POST /v1/actions/invoke`: invoke an action only after the one shared
/// authorise-and-audit step ([`super::action_authz::authorize_invoke`]) — the
/// same call the in-process handle makes — has checked `write` plus the scope
/// of the capability the action routes to and recorded who invoked what
/// against which worktree.
pub(super) async fn actions_invoke(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let mut req: super::ActionInvokeReq = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(error) => return bad_request(&format!("invalid ActionInvokeReq: {error}")),
    };
    let ctx = match authenticate(&state, &headers, Verb::ActionsInvoke, &req.id, false).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    // The inbox admits `actions.invoke` at Write scope only: letting that
    // through would judge the target action (Git, Admin) on behalf of a remote
    // sender and defeat the inbox's unconditional admin deny. The admitted
    // in-process path never invokes actions.
    if ctx.admitted.is_some() {
        audit(&ctx, Verb::ActionsInvoke, &req.id, AuditOutcome::NoScope);
        return error_json(
            StatusCode::FORBIDDEN,
            ControlErrorCode::NoScope,
            "actions cannot be invoked through in-process dispatch",
        );
    }
    if let Err(response) = device_actions_invoke_gate(&ctx, &req.id) {
        return response;
    }
    // Authenticate -> Lead confinement -> the action's effective scope. The
    // verb is Refuse for a Lead, so a Lead never reaches the target action.
    if let Err(response) = lead_gate(&ctx, Verb::ActionsInvoke, &req.id, &RequestShape::Opaque) {
        return response;
    }
    if let Err(error) =
        super::action_authz::authorize_invoke(&ctx, &req, &mut |verb, target, outcome| {
            audit(&ctx, verb, target, outcome);
        })
    {
        return error.into_response();
    }
    if let Err(error) = super::peer_open::guard_action(&ctx, &mut req) {
        return error.into_response();
    }
    // `new-terminal` carries an `OpenSpec` in its args.
    if req.id == "new-terminal"
        && !headers.is_local_peer()
        && let Err(error) = super::restrict_remote_open_args(&mut req.args)
    {
        return error.into_response();
    }
    match state.api.invoke_action(req).await {
        Ok(result) => axum::Json(result).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn list_sessions(
    State(state): State<ControlState>,
    headers: HeaderMap,
) -> Response {
    let ctx = match authed(&state, &headers, Verb::ListSessions).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    match state.api.list_sessions().await {
        Ok(mut sessions) => {
            if let Some(device) = &ctx.device {
                sessions = device_visible_sessions(sessions, &device.policy);
            }
            axum::Json(json!({ "sessions": sessions })).into_response()
        }
        Err(e) => e.into_response(),
    }
}

fn device_visible_sessions(
    sessions: Vec<super::SessionInfo>,
    policy: &thegn_core::device_policy::DevicePolicy,
) -> Vec<super::SessionInfo> {
    sessions
        .into_iter()
        .filter_map(|mut session| {
            let worktree = session.worktree.as_deref()?;
            if !thegn_core::device_policy::allows_worktree(policy, worktree) {
                return None;
            }
            session.pid = None;
            session.cwd = None;
            session.recording = None;
            session.forked_from = None;
            Some(session)
        })
        .collect()
}

pub use thegn_core::control_dto::SessionSearchQuery;

pub(super) async fn search_sessions(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Query(query): Query<SessionSearchQuery>,
) -> Response {
    let ctx = match authed(&state, &headers, Verb::SearchSessions).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    let worktree = match query.scope.as_str() {
        "workspace" if query.worktree.is_none() => None,
        "worktree"
            if query
                .worktree
                .as_deref()
                .is_some_and(|path| !path.is_empty()) =>
        {
            query.worktree.as_deref()
        }
        "workspace" => {
            return ControlError::InvalidArgument("workspace scope does not take worktree".into())
                .into_response();
        }
        "worktree" => {
            return ControlError::InvalidArgument("worktree scope requires worktree".into())
                .into_response();
        }
        _ => {
            return ControlError::InvalidArgument("scope must be worktree or workspace".into())
                .into_response();
        }
    };
    if query.query.trim().is_empty() {
        return ControlError::InvalidArgument("query must not be empty".into()).into_response();
    }
    match state
        .api
        .search_sessions(&query.query, worktree, query.regex)
        .await
    {
        Ok(reply) => axum::Json(redact_search_for(&ctx, reply)).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn list_worktrees(
    State(state): State<ControlState>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::ListWorktrees).await {
        return r;
    }
    match state.api.list_worktrees().await {
        Ok(worktrees) => axum::Json(json!({ "worktrees": worktrees })).into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn fleet_list(State(state): State<ControlState>, headers: HeaderMap) -> Response {
    if let Err(response) = authed(&state, &headers, Verb::FleetList).await {
        return response;
    }
    match state.api.fleet_list().await {
        Ok(report) => axum::Json(report).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn env_status(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Query(q): Query<WorktreeQuery>,
) -> Response {
    if let Err(response) = authed(&state, &headers, Verb::EnvStatus).await {
        return response;
    }
    match state.api.env_status(&q.worktree).await {
        Ok(report) => axum::Json(report).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn list_skills(State(state): State<ControlState>, headers: HeaderMap) -> Response {
    if let Err(response) = authed(&state, &headers, Verb::SkillsList).await {
        return response;
    }
    match state.api.list_skills().await {
        Ok(skills) => axum::Json(skills).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn launch_catalog(
    State(state): State<ControlState>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authed(&state, &headers, Verb::LaunchCatalog).await {
        return response;
    }
    match state.api.launch_catalog().await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn launch_open(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<LaunchOpenReq>,
) -> Response {
    if let Err(response) = authed_target(&state, &headers, Verb::LaunchOpen, &body.worktree).await {
        return response;
    }
    match state.api.launch_open(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn leases(State(state): State<ControlState>, headers: HeaderMap) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::LeaseStatus).await {
        return r;
    }
    match state.api.lease_status().await {
        Ok(rows) => {
            let out: Vec<_> = rows
                .into_iter()
                .map(|l| {
                    json!({
                        "lease_id": l.lease_id,
                        "session": l.session_id,
                        "kind": l.kind,
                        "client": l.client_id,
                        "expires_at": l.expires_at,
                    })
                })
                .collect();
            axum::Json(json!({ "leases": out })).into_response()
        }
        Err(e) => e.into_response(),
    }
}

// ── session lifecycle & I/O ─────────────────────────────────────────────────

pub(super) async fn open_session(
    State(state): State<ControlState>,
    headers: HeaderMap,
    mut body: axum::Json<OpenSpec>,
) -> Response {
    let ctx = match authed_shaped(
        &state,
        &headers,
        Verb::OpenSession,
        body.worktree.as_deref().unwrap_or_default(),
        &RequestShape::Open(super::lead_open_shape(&body)),
    )
    .await
    {
        Ok(ctx) => ctx,
        Err(r) => return r,
    };
    if let Err(error) = super::peer_open::guard_spec(&ctx, &mut body.0) {
        return error.into_response();
    }
    if !headers.is_local_peer()
        && let Err(error) = super::restrict_remote_open(&mut body.0)
    {
        return error.into_response();
    }
    let opened = if ctx.lead_confined {
        // `lead_open_shape` predates the daemon-resolved `program` and the
        // `parent_session` lineage hint, so the transport refuses both for a
        // Lead here, on top of the shape check above: the Lead opens a
        // configured agent by name and nothing else.
        for (field, set) in [
            ("program", body.program.is_some()),
            ("parent_session", body.parent_session.is_some()),
        ] {
            if set {
                let refusal = thegn_core::lead_confine::ConfineRefusal::Field(field);
                audit(
                    &ctx,
                    Verb::OpenSession,
                    body.worktree.as_deref().unwrap_or_default(),
                    AuditOutcome::LeadConfined,
                );
                return error_json(
                    StatusCode::FORBIDDEN,
                    ControlErrorCode::NoScope,
                    &refusal.to_string(),
                );
            }
        }
        // The shape passed; the daemon still proves the worktree is
        // registered and the launch sandboxed (and audits a refusal).
        let caller = super::LeadCaller {
            pairing_id: ctx.pairing_id,
            label: ctx.label,
        };
        state.api.open_confined(body.0, caller).await
    } else {
        state.api.open(body.0).await
    };
    match opened {
        Ok(info) => axum::Json(info).into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn fork_session(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<ForkSpec>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::ForkSession, &body.session).await {
        return r;
    }
    match state.api.fork(body.0).await {
        Ok(info) => axum::Json(info).into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn snapshot(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(s): Path<String>,
) -> Response {
    let ctx = match authed_target(&state, &headers, Verb::Snapshot, &s).await {
        Ok(ctx) => ctx,
        Err(r) => return r,
    };
    if let Err(response) = device_target_gate(&state, &ctx, Verb::Snapshot, &s, false).await {
        return response;
    }
    match state.api.snapshot(&s).await {
        Ok(EventFrame::PaneSnapshot {
            session,
            seq,
            cols,
            rows,
            bytes,
        }) => axum::Json(json!({
            "session": session,
            "seq": seq,
            "cols": cols,
            "rows": rows,
            "ansi_b64": base64::engine::general_purpose::STANDARD
                .encode(redact_for(&ctx, bytes)),
        }))
        .into_response(),
        Ok(_) => ControlError::Internal(anyhow::anyhow!("snapshot returned a non-snapshot frame"))
            .into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn shared_layout(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(session): Path<String>,
) -> Response {
    let ctx = match authed_target(&state, &headers, Verb::LayoutRead, &session).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    match state.api.shared_layout(&ctx, &session).await {
        Ok(layout) => axum::Json(layout).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn apply_shared_layout(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(session): Path<String>,
    body: axum::Json<LayoutUpdate>,
) -> Response {
    let ctx = match authed_target(&state, &headers, Verb::LayoutWrite, &session).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    if body.session_id != session {
        return ControlError::InvalidArgument(
            "layout session_id must match the session path".into(),
        )
        .into_response();
    }
    match state.api.apply_shared_layout(&ctx, body.0).await {
        Ok(layout) => axum::Json(layout).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn session_model(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(session): Path<String>,
) -> Response {
    let ctx = match authed_target(&state, &headers, Verb::SessionModel, &session).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    match state.api.session_model(&ctx, &session).await {
        Ok(model) => axum::Json(model).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn apply_layout(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(session): Path<String>,
    body: axum::Json<ApplyLayoutRequest>,
) -> Response {
    let ctx = match authed_target(&state, &headers, Verb::ApplyLayout, &session).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    if body.session_id != session {
        return ControlError::InvalidArgument(
            "layout session_id must match the session path".into(),
        )
        .into_response();
    }
    match state.api.apply_layout(&ctx, body.0).await {
        Ok(delta) => axum::Json(delta).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn subscribe_layout(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(session): Path<String>,
    ws: WebSocketUpgrade,
) -> Response {
    let ctx = match authed_target(&state, &headers, Verb::SubscribeLayout, &session).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    // Register before fetching the snapshot so the stream cannot miss a change
    // between bootstrap and subscription. The pump drops queued revisions
    // already represented by the snapshot.
    let rx = state.api.subscribe();
    let model = match state.api.session_model(&ctx, &session).await {
        Ok(model) => model,
        Err(error) => return error.into_response(),
    };
    if !layout_model_matches_session(&model, &session) {
        return ControlError::InvalidArgument(
            "session model identity does not match the session path".into(),
        )
        .into_response();
    }
    ws.on_upgrade(move |socket| pump_layout(socket, state, ctx, session, model, rx))
}

async fn pump_layout(
    mut socket: WebSocket,
    state: ControlState,
    ctx: AuthCtx,
    session: String,
    model: SessionModel,
    mut rx: tokio::sync::broadcast::Receiver<Arc<EventFrame>>,
) {
    let Some(_connection) = state.event_streams.try_admit(&ctx) else {
        let _ = socket
            .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                code: axum::extract::ws::close_code::POLICY,
                reason: "event stream connection limit reached".into(),
            })))
            .await;
        return;
    };
    let greeting = hello_frame(&state, &ctx);
    let Some(hello) = wire_message(&greeting) else {
        return;
    };
    if !send_stream_frame(&mut socket, hello).await {
        return;
    }
    let snapshot = EventFrame::SessionModel(model.clone());
    let snapshot = match snapshot.try_encode() {
        Ok(bytes) => Message::Binary(bytes.into()),
        Err(error) => {
            tracing::warn!(target: "thegn::control::events", %error, "semantic model exceeds wire cap");
            close_layout_stream(&mut socket, "snapshot exceeds wire cap").await;
            return;
        }
    };
    if !send_stream_frame(&mut socket, snapshot).await {
        return;
    }
    let mut current_revision = model.revision;
    let mut watch = PairingWatch::new(&*state.api, &ctx);
    let mut reauth = ReauthCache::default();
    reauth.record_success();
    loop {
        tokio::select! {
            () = watch.changed() => {
                if !reauth.still_authorised(&state.store, &ctx, now_ms(), state.device_token_max_secs) {
                    close_revoked_socket(&mut socket).await;
                    return;
                }
            }
            incoming = socket.next() => match incoming {
                Some(Ok(Message::Close(_))) => { let _ = socket.close().await; return; }
                None | Some(Err(_)) => return,
                Some(Ok(Message::Ping(payload))) => {
                    if !send_stream_frame(&mut socket, Message::Pong(payload)).await { return; }
                }
                Some(Ok(Message::Text(_) | Message::Binary(_) | Message::Pong(_))) => {}
            },
            received = rx.recv() => match received {
                Ok(frame) => {
                    if let Some(delta) = matching_layout_delta(&frame, &session, current_revision) {
                        if delta.base_revision != current_revision {
                            close_layout_stream(
                                &mut socket,
                                "layout revision gap; fetch a fresh snapshot",
                            )
                            .await;
                            return;
                        }
                        let revision = delta.revision;
                        let message = match frame.try_encode() {
                            Ok(bytes) => Message::Binary(bytes.into()),
                            Err(error) => {
                                tracing::warn!(target: "thegn::control::events", %error, "layout delta exceeds wire cap");
                                close_layout_stream(
                                    &mut socket,
                                    "layout delta exceeds wire cap; fetch a fresh snapshot",
                                )
                                .await;
                                return;
                            }
                        };
                        if !send_stream_frame(&mut socket, message).await {
                            return;
                        }
                        current_revision = revision;
                    }
                    // FocusChanged is client-local. The global event bus has no
                    // origin-client routing key, so forwarding it would disclose
                    // one subscriber's focus to every other subscriber.
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => return,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    }
}

pub(super) fn layout_model_matches_session(model: &SessionModel, session: &str) -> bool {
    model.session_id == session
}

pub(super) fn matching_layout_delta<'a>(
    frame: &'a EventFrame,
    session: &str,
    current_revision: u64,
) -> Option<&'a LayoutDelta> {
    match frame {
        EventFrame::LayoutDelta(delta)
            if delta.session_id == session && delta.revision > current_revision =>
        {
            Some(delta)
        }
        // Focus is client-local and is not routed over the shared event bus.
        _ => None,
    }
}

async fn close_layout_stream(socket: &mut WebSocket, reason: &'static str) {
    let _ = socket
        .send(Message::Close(Some(axum::extract::ws::CloseFrame {
            code: axum::extract::ws::close_code::POLICY,
            reason: reason.into(),
        })))
        .await;
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct InputBody {
    /// Raw bytes, base64. Exactly one of `b64`/`text` must be present.
    b64: Option<String>,
    text: Option<String>,
    /// Append a carriage return (send-and-run).
    #[serde(default)]
    enter: bool,
}

enum InputIdempotencyGate {
    Disabled,
    Fresh(super::idempotency::Reservation),
    Replay(super::idempotency::ReplayResponse),
    Wait(tokio::sync::watch::Receiver<Option<super::idempotency::ReplayResponse>>),
}

fn idempotency_gate(
    state: &ControlState,
    headers: &HeaderMap,
    pairing_id: &str,
    session: &str,
    request_body: &[u8],
) -> Result<InputIdempotencyGate, Response> {
    let Some(value) = headers.headers.get("idempotency-key") else {
        return Ok(InputIdempotencyGate::Disabled);
    };
    let key = match value.to_str() {
        Ok(key) if super::idempotency::valid_key(key) => key,
        _ => {
            return Err(error_json(
                StatusCode::BAD_REQUEST,
                ControlErrorCode::BadRequest,
                "Idempotency-Key must be 16-64 URL-safe characters",
            ));
        }
    };
    match state.input_idempotency.begin(
        pairing_id,
        session,
        key,
        super::idempotency::body_hash(request_body),
    ) {
        super::idempotency::Begin::Fresh(reservation) => {
            Ok(InputIdempotencyGate::Fresh(reservation))
        }
        super::idempotency::Begin::Replay(response) => Ok(InputIdempotencyGate::Replay(response)),
        super::idempotency::Begin::Wait(receiver) => Ok(InputIdempotencyGate::Wait(receiver)),
        super::idempotency::Begin::Mismatch => Err(ControlError::Conflict(
            "Idempotency-Key reused with a different body".into(),
        )
        .into_response()),
        super::idempotency::Begin::Full => Err(ControlError::Unavailable(
            "the idempotency cache is full of pending requests".into(),
        )
        .into_response()),
    }
}

async fn lead_input_precheck(
    state: &ControlState,
    ctx: &AuthCtx,
    session: &str,
) -> Result<(), Response> {
    let caller = super::LeadCaller {
        pairing_id: ctx.pairing_id.clone(),
        label: ctx.label.clone(),
    };
    state
        .api
        .lead_input_precheck(session, caller)
        .await
        .map_err(|error| error.into_response())
}

pub(super) async fn send_input(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(s): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let request_body = body;
    let body: InputBody = match serde_json::from_slice(&request_body) {
        Ok(body) => body,
        Err(_) => return bad_request("invalid input body"),
    };
    // Decode before the auth check so a Lead-confined caller's exact PTY
    // bytes (Enter included) are the shape `lead_confine::check` judges; a
    // malformed body still answers only after authentication and the device
    // target fence.
    let decoded: Result<Vec<u8>, &'static str> = match (&body.b64, &body.text) {
        (Some(b64), None) => base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|_| "invalid base64"),
        (None, Some(text)) => Ok(text.clone().into_bytes()),
        _ => Err("exactly one of `b64` or `text` is required"),
    };
    let decoded = decoded.map(|mut bytes| {
        if body.enter {
            bytes.push(b'\r');
        }
        bytes
    });
    let shape = match &decoded {
        Ok(bytes) => RequestShape::Input {
            bytes: bytes.as_slice(),
        },
        Err(_) => RequestShape::Opaque,
    };
    let ctx = match authed_shaped(&state, &headers, Verb::SendInput, &s, &shape).await {
        Ok(ctx) => ctx,
        Err(r) => return r,
    };
    if let Err(response) = device_target_gate(&state, &ctx, Verb::SendInput, &s, false).await {
        return response;
    }
    let bytes = match decoded {
        Ok(bytes) => bytes,
        Err(message) => {
            return error_json(
                StatusCode::BAD_REQUEST,
                ControlErrorCode::BadRequest,
                message,
            );
        }
    };
    let pairing_id = ctx.pairing_id.clone();
    if ctx.lead_confined
        && headers.headers.contains_key("idempotency-key")
        && let Err(response) = lead_input_precheck(&state, &ctx, &s).await
    {
        return response;
    }
    let idempotency_key = match idempotency_gate(&state, &headers, &pairing_id, &s, &request_body) {
        Ok(InputIdempotencyGate::Disabled) => None,
        Ok(InputIdempotencyGate::Fresh(reservation)) => Some(reservation),
        Ok(InputIdempotencyGate::Replay(response)) => return replay_response(response),
        Ok(InputIdempotencyGate::Wait(mut receiver)) => {
            let response = receiver
                .changed()
                .await
                .ok()
                .and_then(|_| receiver.borrow().clone());
            if let Some(response) = response {
                if ctx.lead_confined
                    && let Err(response) = lead_input_precheck(&state, &ctx, &s).await
                {
                    return response;
                }
                return replay_response(response);
            }
            return ControlError::Unavailable("the original input request was cancelled".into())
                .into_response();
        }
        Err(response) => return response,
    };
    let sent = if ctx.lead_confined {
        // The bytes passed; the daemon still proves the session is a live
        // worker a Lead opened (and audits either way) before writing.
        let caller = super::LeadCaller {
            pairing_id: ctx.pairing_id,
            label: ctx.label,
        };
        state.api.send_input_confined(&s, bytes, caller).await
    } else {
        state.api.send_input(&s, bytes).await
    };
    let (response, replay) = match sent {
        Ok(()) => {
            let body = json!({ "sent": true });
            (
                axum::Json(body.clone()).into_response(),
                super::idempotency::ReplayResponse {
                    status: StatusCode::OK.as_u16(),
                    body,
                },
            )
        }
        Err(error) => {
            let status = control_error_status(&error);
            let code = error.code();
            let message = error.to_string();
            let (response, body) = if code == ControlErrorCode::Internal {
                let (response, replay) =
                    correlated_internal_input_failure(anyhow::Error::new(error), &message);
                return if let Some(reservation) = idempotency_key {
                    reservation.finish(replay.clone());
                    replay_response(replay)
                } else {
                    response
                };
            } else {
                (
                    error_json(status, code, &message),
                    json!({ "error": message, "code": code }),
                )
            };
            (
                response,
                super::idempotency::ReplayResponse {
                    status: status.as_u16(),
                    body,
                },
            )
        }
    };
    if let Some(reservation) = idempotency_key {
        reservation.finish(replay.clone());
        replay_response(replay)
    } else {
        response
    }
}

fn control_error_status(error: &ControlError) -> StatusCode {
    match error {
        ControlError::NotFound(_) => StatusCode::NOT_FOUND,
        ControlError::InvalidArgument(_) => StatusCode::BAD_REQUEST,
        ControlError::NoScope { .. } => StatusCode::FORBIDDEN,
        ControlError::Conflict(_) => StatusCode::CONFLICT,
        ControlError::FailedPrecondition(_) => StatusCode::PRECONDITION_FAILED,
        ControlError::ResourceExhausted(_) => StatusCode::PAYLOAD_TOO_LARGE,
        ControlError::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
        ControlError::Unimplemented(_) => StatusCode::NOT_IMPLEMENTED,
        ControlError::ActionRouteRefused { .. } => StatusCode::NOT_IMPLEMENTED,
        ControlError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn replay_response(response: super::idempotency::ReplayResponse) -> Response {
    let status = StatusCode::from_u16(response.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, axum::Json(response.body)).into_response()
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct ResizeBody {
    rows: u16,
    cols: u16,
}

pub(super) async fn resize(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(s): Path<String>,
    body: axum::Json<ResizeBody>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::Resize, &s).await {
        return r;
    }
    match state.api.resize(&s, body.rows, body.cols).await {
        Ok(()) => axum::Json(json!({ "resized": true })).into_response(),
        Err(e) => e.into_response(),
    }
}

/// Start/stop/query a daemon-side asciicast recording. Body: `{"op":"start"}`,
/// `{"op":"stop"}` or `{"op":"status"}`. Returns [`super::RecordStatus`] —
/// status and file path only, never the recorded bytes.
pub(super) async fn record(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(s): Path<String>,
    body: axum::Json<RecordSpec>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::RecordSession, &s).await {
        return r;
    }
    match state.api.record_session(&s, body.0).await {
        Ok(status) => axum::Json(status).into_response(),
        Err(e) => e.into_response(),
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct WaitBody {
    condition: WaitCondition,
    /// Milliseconds before giving up (`matched=false`). Omit to wait forever.
    #[serde(default)]
    timeout_ms: Option<i64>,
}

pub(super) async fn wait(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(s): Path<String>,
    body: axum::Json<WaitBody>,
) -> Response {
    let ctx = match authed_target(&state, &headers, Verb::Wait, &s).await {
        Ok(ctx) => ctx,
        Err(r) => return r,
    };
    let WaitBody {
        condition,
        timeout_ms,
    } = body.0;
    let uses_regex = matches!(&condition, WaitCondition::OutputMatches { .. });
    if let Err(response) = device_target_gate(&state, &ctx, Verb::Wait, &s, uses_regex).await {
        return response;
    }
    let timeout_ms = if ctx.device.is_some() {
        match timeout_ms {
            Some(timeout) => Some(timeout.clamp(0, thegn_core::device_policy::DEVICE_MAX_WAIT_MS)),
            None => {
                return device_refusal(
                    &ctx,
                    Verb::Wait,
                    &s,
                    &thegn_core::device_policy::DeviceRefusal::WaitNeedsTimeout {
                        verb: Verb::Wait,
                    },
                );
            }
        }
    } else {
        timeout_ms
    };
    match state.api.wait(&s, condition, timeout_ms).await {
        Ok(outcome) => axum::Json(outcome).into_response(),
        Err(e) => e.into_response(),
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct SplitBody {
    #[serde(default)]
    dir: SplitDir,
    /// Program for the new pane; a login shell when empty.
    #[serde(default)]
    argv: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    env: Vec<(String, String)>,
    #[serde(default)]
    rows: u16,
    #[serde(default)]
    cols: u16,
}

pub(super) async fn split(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(s): Path<String>,
    body: axum::Json<SplitBody>,
) -> Response {
    let ctx = match authed_target(&state, &headers, Verb::Split, &s).await {
        Ok(ctx) => ctx,
        Err(r) => return r,
    };
    let b = body.0;
    let spec = OpenSpec {
        argv: b.argv,
        cwd: b.cwd,
        env: b.env,
        rows: b.rows,
        cols: b.cols,
        remote_composed: !ctx.composes_launches_here(),
        ..Default::default()
    };
    match state.api.split(&s, b.dir, spec).await {
        Ok(info) => axum::Json(info).into_response(),
        Err(e) => e.into_response(),
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct DetachBody {
    client_id: String,
}

pub(super) async fn detach(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(s): Path<String>,
    body: axum::Json<DetachBody>,
) -> Response {
    let ctx = match authed_target(&state, &headers, Verb::Detach, &s).await {
        Ok(ctx) => ctx,
        Err(r) => return r,
    };
    // Only this caller's own subscription: a client id is not a capability.
    match state
        .api
        .detach_as(&ctx.principal(), &body.client_id, &s)
        .await
    {
        Ok(()) => axum::Json(json!({ "detached": true })).into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn kill(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(s): Path<String>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::KillSession, &s).await {
        return r;
    }
    match state.api.kill(&s).await {
        Ok(()) => axum::Json(json!({ "killed": true })).into_response(),
        Err(e) => e.into_response(),
    }
}

// ── worktrees / browser / git ───────────────────────────────────────────────

#[derive(Deserialize, schemars::JsonSchema)]
pub struct OpenWorktreeBody {
    repo: String,
    branch: Option<String>,
}

pub(super) async fn open_worktree(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<OpenWorktreeBody>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::OpenWorktree, &body.repo).await {
        return r;
    }
    match state
        .api
        .open_worktree(&body.repo, body.branch.as_deref())
        .await
    {
        Ok(()) => axum::Json(json!({ "opened": body.repo })).into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn open_editor(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<EditorOpenRequest>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::OpenEditor, &body.worktree).await {
        return r;
    }
    let target = match body.target() {
        Ok(target) => target,
        Err(e) => {
            return error_json(
                StatusCode::BAD_REQUEST,
                ControlErrorCode::BadRequest,
                &e.to_string(),
            );
        }
    };
    match state.api.open_editor(target).await {
        Ok(()) => axum::Json(json!({ "queued": true })).into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn preview_fetch(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::PreviewFetch).await {
        return r;
    }
    const REQUEST_LIMIT: usize = 32 * 1024;
    if body.len() > REQUEST_LIMIT {
        return ControlError::ResourceExhausted(format!(
            "preview fetch request exceeds {REQUEST_LIMIT} bytes"
        ))
        .into_response();
    }
    let request: PreviewFetchRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => {
            return ControlError::InvalidArgument(format!(
                "invalid preview fetch request: {error}"
            ))
            .into_response();
        }
    };
    match state.api.preview_fetch(request).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `worktrees.create` (git scope): the POST arm of `/v1/worktrees`.
pub(super) async fn create_worktree(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::WorktreeCreateReq>,
) -> Response {
    let repo = body.0.repo.as_deref().unwrap_or_default();
    if let Err(r) = authed_target(&state, &headers, Verb::WorktreeCreate, repo).await {
        return r;
    }
    match state.api.worktree_create(body.0).await {
        Ok(info) => axum::Json(info).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `folders.assign` (git scope): assign or clear a worktree's repo-local
/// sidebar folder.
pub(super) async fn assign_worktree_folder(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::FolderAssignReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::FolderAssign, &body.0.worktree).await {
        return r;
    }
    if let Err(e) = super::FolderAction::of(&body.0) {
        return e.into_response();
    }
    match state.api.folder_assign(body.0).await {
        Ok(()) => axum::Json(json!({"ok": true})).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `worktrees.sandbox_profile` (read scope): a worktree's pinned sandbox
/// profile, null when nothing is pinned.
pub(super) async fn worktree_sandbox_profile(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Query(q): Query<super::SandboxProfileQuery>,
) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::WorktreeSandboxProfile).await {
        return r;
    }
    match state.api.worktree_sandbox_profile(q).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `worktrees.sandbox_profile_set` (admin scope): pin or clear a worktree's
/// sandbox profile.
pub(super) async fn set_worktree_sandbox_profile(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::SandboxProfileSetReq>,
) -> Response {
    if let Err(r) = authed_target(
        &state,
        &headers,
        Verb::WorktreeSandboxProfileSet,
        &body.0.worktree,
    )
    .await
    {
        return r;
    }
    if let Err(e) = body.0.action() {
        return e.into_response();
    }
    match state.api.set_worktree_sandbox_profile(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `zones.list` (read scope): available zones and the selected repo assignment.
pub(super) async fn zone_list(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Query(query): Query<super::ZoneListReq>,
) -> Response {
    if let Err(response) = authed(&state, &headers, Verb::ZonesList).await {
        return response;
    }
    match state.api.zone_list(query).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}

/// `zones.assign` (git scope): assign or clear a repository zone. Widening
/// confirmation is checked again by the daemon in the assignment transaction.
pub(super) async fn zone_assign(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::ZoneAssignReq>,
) -> Response {
    if let Err(response) = authed_target(&state, &headers, Verb::ZoneAssign, &body.0.repo).await {
        return response;
    }
    if let Err(error) = body.0.action() {
        return error.into_response();
    }
    match state.api.zone_assign(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}

// ── rows behind the TUI's own actions (native-client lane K) ─────────────────
//
// Each handler authorises through `authed_target` (so a mutating call is
// audited with its worktree, repo or notification as the target) and then calls
// the one `ControlApi` method; bodies are bounded by axum's default JSON limit.

/// `git.sync` (git scope): push, pull or fetch a worktree's current branch.
pub(super) async fn git_sync(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::GitSyncReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::GitSync, &body.0.worktree).await {
        return r;
    }
    match state.api.git_sync(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `git.diff` (read scope): a worktree's changed files, or one file's hunks.
pub(super) async fn git_diff(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Query(q): Query<super::GitDiffQuery>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::GitDiff, &q.worktree).await {
        return r;
    }
    match state.api.git_diff(q).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `git.unstage` (Git scope): remove selected paths or the whole index.
pub(super) async fn git_unstage(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::GitUnstageReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::GitUnstage, &body.worktree).await {
        return r;
    }
    match state.api.git_unstage(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `git.discard` (Git scope): recheck every reviewed file before discarding.
pub(super) async fn git_discard(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::GitDiscardReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::GitDiscard, &body.worktree).await {
        return r;
    }
    match state.api.git_discard(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `search.query` (read scope): bounded worktree text search.
pub(super) async fn search_query(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::SearchQueryReq>,
) -> Response {
    if body.all_worktrees && body.worktree.is_some() {
        return ControlError::InvalidArgument(
            "worktree and all_worktrees are mutually exclusive".into(),
        )
        .into_response();
    }
    let auth = if let Some(worktree) = body.worktree.as_deref() {
        authed_target(&state, &headers, Verb::SearchQuery, worktree).await
    } else {
        authed(&state, &headers, Verb::SearchQuery).await
    };
    if let Err(r) = auth {
        return r;
    }
    match state.api.search_query(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `search.replace` (git scope): preview without `plan_id`, guarded apply with it.
pub(super) async fn search_replace(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::SearchReplaceReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::SearchReplace, &body.worktree).await {
        return r;
    }
    match state.api.search_replace(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `git.stage_lines` (Git scope): apply selected reviewed lines to the index.
pub(super) async fn git_stage_lines(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::GitStageLinesReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::GitStageLines, &body.worktree).await {
        return r;
    }
    match state.api.git_stage_lines(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `bindings.list` (read scope).
pub(super) async fn bindings_list(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Query(q): Query<super::BindingsQuery>,
) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::BindingsList).await {
        return r;
    }
    match state.api.bindings_list(q).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `bindings.set` (write scope).
pub(super) async fn bindings_set(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::BindingSetReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::BindingsSet, &body.0.worktree).await {
        return r;
    }
    match state.api.bindings_set(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `connections.act` (admin scope).
pub(super) async fn connections_act(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::ConnectionActionReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::ConnectionsAct, &body.0.worktree).await {
        return r;
    }
    match state.api.connections_act(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `workspaces.list` (read scope).
pub(super) async fn workspaces_list(
    State(state): State<ControlState>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::WorkspacesList).await {
        return r;
    }
    match state.api.workspaces_list().await {
        Ok(workspaces) => axum::Json(json!({ "workspaces": workspaces })).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `workspaces.add` (write scope).
pub(super) async fn workspace_add(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::WorkspaceAddReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::WorkspacesAdd, &body.0.path).await {
        return r;
    }
    match state.api.workspace_add(body.0).await {
        Ok(info) => axum::Json(info).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `workspaces.remove` (write scope).
pub(super) async fn workspace_remove(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::WorkspaceRemoveReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::WorkspacesRemove, &body.0.repo).await {
        return r;
    }
    match state.api.workspace_remove(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `worktrees.remove` (git scope).
pub(super) async fn worktree_remove(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::WorktreeRemoveReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::WorktreeRemove, &body.0.worktree).await {
        return r;
    }
    match state.api.worktree_remove(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `worktrees.rename` (git scope).
pub(super) async fn worktree_rename(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::WorktreeRenameReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::WorktreeRename, &body.0.worktree).await {
        return r;
    }
    match state.api.worktree_rename(body.0).await {
        Ok(info) => axum::Json(info).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `sidebar.reorder` (write scope).
pub(super) async fn sidebar_reorder(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::SidebarReorderReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::SidebarReorder, body.0.target()).await {
        return r;
    }
    match state.api.sidebar_reorder(body.0).await {
        Ok(()) => axum::Json(json!({"ok": true})).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `pool.target_adjust` (write scope).
pub(super) async fn pool_target_adjust(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::PoolTargetReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::PoolTargetAdjust, &body.0.worktree).await
    {
        return r;
    }
    match state.api.pool_target_adjust(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `notify.mark_read` (write scope). A device may mark only a row from its own
/// worktrees; a foreign id and an unknown one get the same refusal.
pub(super) async fn notify_mark_read(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::NotifyMarkReadReq>,
) -> Response {
    let verb = Verb::NotifyMarkRead;
    let target = body.0.id.to_string();
    let ctx = match authed_target(&state, &headers, verb, &target).await {
        Ok(ctx) => ctx,
        Err(r) => return r,
    };
    if let Some(device) = &ctx.device {
        let allowed =
            match super::http_lead::device_may_mark(&state, &device.policy, body.0.id).await {
                Ok(allowed) => allowed,
                Err(e) => {
                    audit(&ctx, verb, audit_resource(&target), AuditOutcome::Error);
                    return e.into_response();
                }
            };
        if !allowed {
            return device_refusal(
                &ctx,
                verb,
                &target,
                &thegn_core::device_policy::DeviceRefusal::WorktreeNotAllowed { verb },
            );
        }
        audit(&ctx, verb, audit_resource(&target), AuditOutcome::Ok);
    }
    match state.api.notify_mark_read(body.0).await {
        Ok(()) => axum::Json(json!({"ok": true})).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `notify.mark_all_read` (write scope). For a device it marks each unread row
/// of its own worktrees: the daemon's repository-wide clear also covers
/// untagged rows and sibling worktrees, which are outside the device's fence.
pub(super) async fn notify_mark_all_read(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::NotifyMarkAllReadReq>,
) -> Response {
    let target = body.0.worktree.clone().unwrap_or_default();
    let verb = Verb::NotifyMarkAllRead;
    let ctx = match authed_target(&state, &headers, verb, &target).await {
        Ok(ctx) => ctx,
        Err(r) => return r,
    };
    if let Some(device) = &ctx.device {
        let mut fence = device.policy.clone();
        if let Some(worktree) = &body.0.worktree {
            if !thegn_core::device_policy::allows_worktree(&fence, worktree) {
                return device_refusal(
                    &ctx,
                    verb,
                    &target,
                    &thegn_core::device_policy::DeviceRefusal::WorktreeNotAllowed { verb },
                );
            }
            fence.worktrees = vec![worktree.clone()];
        }
        audit(&ctx, verb, audit_resource(&target), AuditOutcome::Ok);
        let ids = match super::http_lead::device_unread_ids(&state, &fence).await {
            Ok(ids) => ids,
            Err(e) => return e.into_response(),
        };
        for id in ids {
            if let Err(e) = state
                .api
                .notify_mark_read(super::NotifyMarkReadReq { id })
                .await
            {
                return e.into_response();
            }
        }
        return axum::Json(json!({"ok": true})).into_response();
    }
    match state.api.notify_mark_all_read(body.0).await {
        Ok(()) => axum::Json(json!({"ok": true})).into_response(),
        Err(e) => e.into_response(),
    }
}

// ── agent orchestration: issues (THE-57) ─────────────────────────────────────

/// Repo and account context, for `issues.get` / `update` / `comment` — they take no
/// status/limit/project/query/cursor filters, so those must not even parse.
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IssueRepoQuery {
    /// Configured tracker account that owns the issue (`[[issues.issue_accounts]]` `name`);
    /// routes the call to exactly that account.
    #[serde(default)]
    account: Option<String>,
    /// Filesystem path on the daemon host used to apply a repo's `[issues]` overlay.
    #[serde(default)]
    repo: Option<String>,
}

/// Parse a comma-separated status list into `IssueStatus`es. `open` is the
/// convenient active-work alias; unknown and empty components are rejected.
pub(crate) fn parse_issue_statuses(s: &str) -> Result<Vec<thegn_core::issue::IssueStatus>, String> {
    use thegn_core::issue::IssueStatus::{Backlog, Cancelled, Done, InProgress, Todo};
    let mut statuses = Vec::new();
    for part in s.split(',').map(str::trim) {
        match part {
            "open" => statuses.extend([Backlog, Todo, InProgress]),
            "backlog" => statuses.push(Backlog),
            "todo" => statuses.push(Todo),
            "in_progress" => statuses.push(InProgress),
            "done" => statuses.push(Done),
            "cancelled" => statuses.push(Cancelled),
            other => return Err(format!("unknown issue status `{other}`")),
        }
    }
    statuses.sort_by_key(|status| match status {
        Backlog => 0,
        Todo => 1,
        InProgress => 2,
        Done => 3,
        Cancelled => 4,
    });
    statuses.dedup();
    Ok(statuses)
}

pub(super) async fn issues_list(
    State(state): State<ControlState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::IssuesList).await {
        return r;
    }
    let q = match Query::<IssuesQuery>::try_from_uri(&uri) {
        Ok(Query(query)) => query,
        Err(error) => {
            return ControlError::InvalidArgument(format!("invalid issues.list query: {error}"))
                .into_response();
        }
    };
    if q.cursor.as_deref() == Some("") {
        return ControlError::InvalidArgument("cursor must not be empty".into()).into_response();
    }
    if q.status.is_some() && q.state.is_some() {
        return ControlError::InvalidArgument(
            "issues.list accepts either `status` or `state`, not both".into(),
        )
        .into_response();
    }
    let statuses = match q
        .state
        .as_deref()
        .or(q.status.as_deref())
        .map(parse_issue_statuses)
        .transpose()
    {
        Ok(statuses) => statuses.unwrap_or_default(),
        Err(error) => return ControlError::InvalidArgument(error).into_response(),
    };
    let labels = match q.label {
        Some(labels) => {
            let labels = labels
                .split(',')
                .map(str::trim)
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if labels.iter().any(String::is_empty) {
                return ControlError::InvalidArgument(
                    "issues.list label names must not be empty".into(),
                )
                .into_response();
            }
            labels
        }
        None => Vec::new(),
    };
    let filter = thegn_core::issue::IssueFilter {
        statuses,
        project_id: q.project,
        team: q.team,
        labels,
        query: q.query,
        limit: q.limit.unwrap_or(0),
        cursor: q.cursor,
        ..Default::default()
    };
    match state.api.issues_list(&filter, q.repo.as_deref()).await {
        Ok(listing) => axum::Json(listing).into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn issue_create(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Query(q): Query<IssueRepoQuery>,
    body: axum::Json<thegn_core::issue::IssueDraft>,
) -> Response {
    let ctx = match authed_shaped(
        &state,
        &headers,
        Verb::IssuesCreate,
        "tracker",
        &issue_shape(),
    )
    .await
    {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    let created = if ctx.lead_confined {
        let caller = super::LeadCaller {
            pairing_id: ctx.pairing_id,
            label: ctx.label,
        };
        state
            .api
            .issues_create_confined(&body.0, q.repo.as_deref(), q.account.as_deref(), caller)
            .await
    } else {
        state
            .api
            .issues_create(&body.0, q.repo.as_deref(), q.account.as_deref())
            .await
    };
    match created {
        Ok(issue) => axum::Json(issue).into_response(),
        Err(error) => error.into_response(),
    }
}

#[cfg(test)]
mod issue_status_filter_tests {
    use super::parse_issue_statuses;
    use thegn_core::issue::IssueStatus::{Backlog, InProgress, Todo};

    #[test]
    fn open_status_means_only_active_work() {
        assert_eq!(
            parse_issue_statuses("open").unwrap(),
            [Backlog, Todo, InProgress]
        );
    }

    #[test]
    fn unknown_status_is_an_error() {
        assert_eq!(
            parse_issue_statuses("backlog,unknown"),
            Err("unknown issue status `unknown`".into())
        );
        assert!(parse_issue_statuses("").is_err());
    }

    #[test]
    fn unsupported_issue_list_parameters_are_rejected() {
        assert!(
            serde_json::from_value::<super::IssuesQuery>(serde_json::json!({
                "unexpected": "value"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<super::IssuesQuery>(serde_json::json!({
                "team": "THE"
            }))
            .is_ok()
        );
    }
}

pub(super) async fn issue_get(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<IssueRepoQuery>,
) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::IssuesGet).await {
        return r;
    }
    if let Err(error) = crate::issue::validate_control_issue_id(&id) {
        return ControlError::InvalidArgument(error.to_string()).into_response();
    }
    match state
        .api
        .issues_get(&id, q.repo.as_deref(), q.account.as_deref())
        .await
    {
        Ok(detail) => axum::Json(detail).into_response(),
        Err(e) => e.into_response(),
    }
}

/// A Lead-confined snapshot has every control-token and pairing-code shape
/// replaced (defense in depth; the pairing-code approval park is the real
/// fix). Bytes are only rewritten when something matched.
fn redact_for(ctx: &AuthCtx, bytes: Vec<u8>) -> Vec<u8> {
    if !ctx.lead_confined {
        return bytes;
    }
    let redacted =
        match thegn_core::lead_confine::redact_credentials(&String::from_utf8_lossy(&bytes)) {
            std::borrow::Cow::Owned(redacted) => Some(redacted),
            std::borrow::Cow::Borrowed(_) => None,
        };
    redacted.map_or(bytes, String::into_bytes)
}

/// A Lead-confined `sessions.search` reply has complete credential shapes
/// replaced in every hit line, as a Lead-confined snapshot does: the hits are
/// lines of the same pane history, so an unredacted hit line could read back
/// a credential the snapshot hides. A credential split across retained
/// history entries is not covered here.
pub(super) fn redact_search_for(
    ctx: &AuthCtx,
    mut reply: super::SessionSearchReply,
) -> super::SessionSearchReply {
    if ctx.lead_confined {
        for hit in &mut reply.hits {
            if let std::borrow::Cow::Owned(redacted) =
                thegn_core::lead_confine::redact_credentials(&hit.line)
            {
                hit.line = redacted;
            }
        }
    }
    reply
}

/// The issues verbs' Lead shape: the daemon's `issues_*_confined` path
/// applies the outward-approval gate itself (6d).
fn issue_shape() -> RequestShape<'static> {
    RequestShape::DaemonGated
}

pub(super) async fn issue_update(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<IssueRepoQuery>,
    body: axum::Json<thegn_core::issue::IssuePatch>,
) -> Response {
    let ctx = match authed_shaped(&state, &headers, Verb::IssuesUpdate, &id, &issue_shape()).await {
        Ok(ctx) => ctx,
        Err(r) => return r,
    };
    if let Err(error) = crate::issue::validate_control_issue_id(&id) {
        return ControlError::InvalidArgument(error.to_string()).into_response();
    }
    let (repo, account) = (q.repo.as_deref(), q.account.as_deref());
    let updated = if ctx.lead_confined {
        let caller = super::LeadCaller {
            pairing_id: ctx.pairing_id,
            label: ctx.label,
        };
        state
            .api
            .issues_update_confined(&id, &body.0, repo, account, caller)
            .await
    } else {
        state.api.issues_update(&id, &body.0, repo, account).await
    };
    match updated {
        Ok(issue) => axum::Json(issue).into_response(),
        Err(e) => e.into_response(),
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct CommentBody {
    body: String,
}

pub(super) async fn issue_comment(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<IssueRepoQuery>,
    body: axum::Json<CommentBody>,
) -> Response {
    let ctx = match authed_shaped(&state, &headers, Verb::IssuesComment, &id, &issue_shape()).await
    {
        Ok(ctx) => ctx,
        Err(r) => return r,
    };
    if let Err(error) = crate::issue::validate_control_issue_id(&id) {
        return ControlError::InvalidArgument(error.to_string()).into_response();
    }
    let (repo, account) = (q.repo.as_deref(), q.account.as_deref());
    let commented = if ctx.lead_confined {
        let caller = super::LeadCaller {
            pairing_id: ctx.pairing_id,
            label: ctx.label,
        };
        state
            .api
            .issues_comment_confined(&id, &body.0.body, repo, account, caller)
            .await
    } else {
        state
            .api
            .issues_comment(&id, &body.0.body, repo, account)
            .await
    };
    match commented {
        Ok(()) => axum::Json(json!({ "commented": id })).into_response(),
        Err(e) => e.into_response(),
    }
}

// ── agent orchestration: dispatch roster (THE-57) ────────────────────────────

/// Query params for `dispatches.list`: `limit` rows per page (default 2048,
/// 1..=4096) and `before`, the last row id of the previous page.
#[derive(Deserialize, schemars::JsonSchema)]
pub struct DispatchesQuery {
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    before: Option<i64>,
}

pub(super) async fn dispatches_list(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Query(q): Query<DispatchesQuery>,
) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::DispatchesList).await {
        return r;
    }
    let limit = q.limit.unwrap_or(thegn_core::db::Db::ROSTER_HISTORY_LIMIT);
    if limit == 0 || limit > thegn_core::db::Db::ROSTER_ACTIVE_LIMIT {
        return ControlError::InvalidArgument(format!(
            "limit must be between 1 and {}",
            thegn_core::db::Db::ROSTER_ACTIVE_LIMIT
        ))
        .into_response();
    }
    match state.api.dispatches_list(q.before, limit).await {
        Ok(page) => axum::Json(json!({
            "dispatches": page.dispatches,
            "truncated": page.truncated,
            "next_before": page.next_before
        }))
        .into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn dispatch_put(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::DispatchPutReq>,
) -> Response {
    let shape = RequestShape::DispatchPut {
        session_id: body.session_id.is_some(),
    };
    let ctx = match authed_shaped(&state, &headers, Verb::DispatchesPut, "", &shape).await {
        Ok(ctx) => ctx,
        Err(r) => return r,
    };
    let put = if ctx.lead_confined {
        let caller = super::LeadCaller {
            pairing_id: ctx.pairing_id,
            label: ctx.label,
        };
        state.api.dispatch_put_confined(body.0, caller).await
    } else {
        state.api.dispatch_put(body.0).await
    };
    match put {
        Ok(row) => axum::Json(row).into_response(),
        Err(e) => e.into_response(),
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct DispatchStatusBody {
    /// A member of the closed dispatch-status set (snake_case).
    status: String,
    #[serde(default)]
    lead: Option<super::DispatchLeadReq>,
}

pub(super) async fn dispatch_set_status(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: axum::Json<DispatchStatusBody>,
) -> Response {
    if let Err(r) =
        authed_target(&state, &headers, Verb::DispatchesSetStatus, &id.to_string()).await
    {
        return r;
    }
    let status = thegn_core::issue::AgentDispatchStatus::parse(&body.0.status);
    let result = match body.0.lead {
        Some(lead) => state.api.dispatch_set_status_led(id, status, lead).await,
        None => state.api.dispatch_set_status(id, status).await,
    };
    match result {
        Ok(()) => axum::Json(json!({ "id": id, "status": status.as_str() })).into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn dispatch_report(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: axum::Json<super::DispatchWorkerWriteReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::DispatchesReport, &id.to_string()).await {
        return r;
    }
    match state.api.dispatch_report(id, body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn dispatch_note(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    body: axum::Json<super::DispatchWorkerWriteReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::DispatchesNote, &id.to_string()).await {
        return r;
    }
    match state.api.dispatch_note(id, body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(error) => error.into_response(),
    }
}

pub(super) async fn git_status(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Query(q): Query<WorktreeQuery>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::GitStatus, &q.worktree).await {
        return r;
    }
    match state.api.git_status(&q.worktree).await {
        Ok(files) => axum::Json(json!({ "files": files })).into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn git_stage(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<StageBody>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::GitStage, &body.worktree).await {
        return r;
    }
    match state.api.git_stage(&body.worktree, &body.paths).await {
        Ok(()) => axum::Json(json!({ "staged": body.paths.len() })).into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn git_commit(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<CommitBody>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::GitCommit, &body.worktree).await {
        return r;
    }
    match state
        .api
        .git_commit_guarded(
            &body.worktree,
            &body.message,
            body.expected_index_tree.as_deref(),
        )
        .await
    {
        Ok(commit) => axum::Json(json!({ "commit": commit })).into_response(),
        Err(e) => e.into_response(),
    }
}

// ── merge queue ───────────────────────────────────────────────────────────────

pub(super) async fn merge_list(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Query(q): Query<WorktreeQuery>,
) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::MergeList).await {
        return r;
    }
    match state.api.merge_list(&q.worktree).await {
        Ok(queue) => axum::Json(json!({ "queue": queue })).into_response(),
        Err(e) => e.into_response(),
    }
}

// ── calendar ──────────────────────────────────────────────────────────────────

/// `?from=2026-08-01&to=2026-08-31` — inclusive ISO dates.
#[derive(Deserialize, schemars::JsonSchema)]
pub struct CalendarQuery {
    from: String,
    to: String,
}

pub(super) async fn calendar_events(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Query(q): Query<CalendarQuery>,
) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::CalendarEvents).await {
        return r;
    }
    match state.api.calendar_events(&q.from, &q.to).await {
        Ok(reply) => axum::Json(json!({
            "events": reply.events,
            "skipped_rows": reply.skipped_rows,
            "incomplete": reply.incomplete,
        }))
        .into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn calendar_clocks(
    State(state): State<ControlState>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::CalendarClocks).await {
        return r;
    }
    match state.api.calendar_clocks().await {
        Ok(clocks) => axum::Json(json!({ "clocks": clocks })).into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn merge_add(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<MergeBody>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::MergeAdd, &body.worktree).await {
        return r;
    }
    match state.api.merge_add(&body.worktree).await {
        Ok(message) => axum::Json(json!({ "queued": true, "message": message })).into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn merge_clear(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<MergeBody>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::MergeClear, &body.worktree).await {
        return r;
    }
    match state.api.merge_clear(&body.worktree).await {
        Ok(cleared) => axum::Json(json!({ "cleared": cleared })).into_response(),
        Err(e) => e.into_response(),
    }
}

// ── PR status / notifications ───────────────────────────────────────────────

pub(super) async fn pr_status(State(state): State<ControlState>, headers: HeaderMap) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::PrStatus).await {
        return r;
    }
    match state.api.pr_status().await {
        Ok(reply) => {
            // Logged here, not in the service: the views re-read the same
            // cache on every rebuild and would repeat the warning.
            if let Some(skipped) = reply.skipped {
                tracing::warn!(
                    target: "thegn::control",
                    skipped,
                    "pr.status left out cached rows that could not be parsed"
                );
            }
            axum::Json(reply).into_response()
        }
        Err(e) => e.into_response(),
    }
}

pub(super) async fn pr_queue_list(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Query(query): Query<PrQueueQuery>,
) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::PrQueueList).await {
        return r;
    }
    match state.api.pr_queue_list(&query.repo).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `pr_queue.add` (git scope): queue a pull request on a registered worktree's
/// repository. The audit record names the worktree.
pub(super) async fn pr_queue_add(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::PrQueueAddReq>,
) -> Response {
    // The audit record names the pull request as well as the worktree, so the
    // trail says WHICH PR a remote token queued.
    let target = match body.0.pr {
        Some(number) => format!("{}#{number}", body.0.worktree),
        None => body.0.worktree.clone(),
    };
    if let Err(r) = authed_target(&state, &headers, Verb::PrQueueAdd, &target).await {
        return r;
    }
    match state.api.pr_queue_add(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `pr_queue.refresh` (git scope): start one refresh pass over a repository's
/// queue. The audit record names the repository.
pub(super) async fn pr_queue_refresh(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::PrQueueRefreshReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::PrQueueRefresh, &body.0.repo).await {
        return r;
    }
    match state.api.pr_queue_refresh(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `shares.start` (admin scope): start an ingress share the service supervises.
/// The audit record names the worktree.
pub(super) async fn shares_start(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::ShareStartReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::SharesStart, &body.0.worktree).await {
        return r;
    }
    match state.api.shares_start(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `shares.stop` (write scope): stop service-supervised shares on a worktree.
pub(super) async fn shares_stop(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::ShareStopReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::SharesStop, &body.0.worktree).await {
        return r;
    }
    match state.api.shares_stop(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `forwards.add` (admin scope): forward a sandbox port from the service.
pub(super) async fn forwards_add(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::ForwardAddReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::ForwardsAdd, &body.0.worktree).await {
        return r;
    }
    match state.api.forwards_add(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `forwards.remove` (write scope): remove a service-supervised forward.
pub(super) async fn forwards_remove(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::ForwardRemoveReq>,
) -> Response {
    if let Err(r) = authed_target(&state, &headers, Verb::ForwardsRemove, &body.0.worktree).await {
        return r;
    }
    match state.api.forwards_remove(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `info.get` (read scope): the Info report for a registered workspace or
/// worktree. The full report goes to the local admin and to a pairing holding
/// `admin`; every other caller gets the redacted subset, and the reply names
/// what was withheld.
pub(super) async fn info_get(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Query(query): Query<super::InfoQuery>,
) -> Response {
    let target = query
        .worktree
        .clone()
        .or_else(|| query.workspace.clone())
        .unwrap_or_default();
    let ctx = match authed_target(&state, &headers, Verb::InfoGet, &target).await {
        Ok(ctx) => ctx,
        Err(r) => return r,
    };
    // An envelope the push inbox admitted is on behalf of a remote sender, so
    // it is neither the local owner nor holds admin: never "full".
    let full = ctx.is_local_owner() || ctx.scopes.allows(thegn_core::control::Scope::Admin);
    match state.api.info_get(query, full).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

/// `placement.inspect` is a read-only worktree-scoped dry-run plus trace lookup.
pub(super) async fn placement_inspect(
    State(state): State<ControlState>,
    headers: HeaderMap,
    axum::Json(query): axum::Json<PlacementInspectQuery>,
) -> Response {
    let _ctx = match authed_target(&state, &headers, Verb::PlacementInspect, &query.worktree).await
    {
        Ok(ctx) => ctx,
        Err(r) => return r,
    };
    match state.api.placement_inspect(query).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct AgentSessionsQuery {
    #[serde(default)]
    worktree: Option<String>,
    #[serde(default)]
    harness: Option<String>,
}

pub(super) async fn agent_sessions(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Query(q): Query<AgentSessionsQuery>,
) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::AgentSessions).await {
        return r;
    }
    match state
        .api
        .agent_sessions(q.worktree.as_deref(), q.harness.as_deref())
        .await
    {
        Ok(sessions) => axum::Json(json!({ "sessions": sessions })).into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn notify_push(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::PushedNote>,
) -> Response {
    let source = body.0.source.as_deref().unwrap_or_default();
    let worktree = body
        .0
        .worktree
        .as_deref()
        .or_else(|| super::agent_hook_worktree(source))
        .unwrap_or_default();
    if let Err(r) = authed_target(&state, &headers, Verb::NotifyPush, worktree).await {
        return r;
    }
    match state.api.notify_push(body.0).await {
        Ok(id) => axum::Json(json!({ "id": id })).into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn automations_list(
    State(state): State<ControlState>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::AutomationsList).await {
        return r;
    }
    match state.api.automations_list().await {
        Ok(rules) => axum::Json(json!({ "rules": rules })).into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn automations_test(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::AutomationTestRequest>,
) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::AutomationsTest).await {
        return r;
    }
    match state.api.automations_test(body.0).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn tools_run(
    State(state): State<ControlState>,
    headers: HeaderMap,
    body: axum::Json<super::ToolRunRequest>,
) -> Response {
    let worktree = body.0.worktree.as_deref().unwrap_or_default();
    if let Err(r) = authed_target(&state, &headers, Verb::ToolsRun, worktree).await {
        return r;
    }
    match state.api.tools_run(body.0).await {
        Ok(session) => axum::Json(session).into_response(),
        Err(e) => e.into_response(),
    }
}

// ── mcp proxy hub ────────────────────────────────────────────────────────────

pub(super) async fn mcp_proxy_status(
    State(state): State<ControlState>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::McpProxyStatus).await {
        return r;
    }
    match state.api.mcp_proxy_status().await {
        Ok(s) => axum::Json(s).into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn mcp_proxy_reload(
    State(state): State<ControlState>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::McpProxyReload).await {
        return r;
    }
    match state.api.mcp_proxy_reload().await {
        Ok(r) => axum::Json(r).into_response(),
        Err(e) => e.into_response(),
    }
}

pub(super) async fn plugins_status(
    State(state): State<ControlState>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::PluginsStatus).await {
        return r;
    }
    match state.api.plugins_status().await {
        Ok(status) => axum::Json(status).into_response(),
        Err(error) => error.into_response(),
    }
}

// ── daemon lifecycle ─────────────────────────────────────────────────────────

/// `POST /v1/daemon/shutdown` — gracefully stop the daemon (admin scope). Local
/// unix-socket peers reach it through implicit admin; TCP callers need an
/// admin-scoped token. The response is sent after the sessions have drained and
/// the daemon has been told to exit. The drain runs in its own task: a caller
/// that disconnects drops this handler, and an abandoned drain would leave a
/// daemon that still answers `/health` but refuses every open.
pub(super) async fn shutdown(State(state): State<ControlState>, headers: HeaderMap) -> Response {
    if let Err(r) = authed(&state, &headers, Verb::Shutdown).await {
        return r;
    }
    let api = Arc::clone(&state.api);
    match tokio::spawn(async move { api.shutdown().await }).await {
        Ok(()) => axum::Json(json!({ "shutdown": true })).into_response(),
        Err(join) => ControlError::Internal(anyhow::anyhow!("daemon shutdown task failed: {join}"))
            .into_response(),
    }
}

// ── streams ─────────────────────────────────────────────────────────────────

fn hello_frame(state: &ControlState, ctx: &AuthCtx) -> EventFrame {
    EventFrame::Hello(hello_body(state, ctx))
}

/// The greeting every stream opens with and `GET /v1/hello` returns.
fn hello_body(state: &ControlState, ctx: &AuthCtx) -> Hello {
    let mut scopes = Vec::new();
    for s in [
        thegn_core::control::Scope::Read,
        thegn_core::control::Scope::Write,
        thegn_core::control::Scope::Git,
        thegn_core::control::Scope::MergeAdd,
        thegn_core::control::Scope::Exec,
        thegn_core::control::Scope::Admin,
    ] {
        if ctx.scopes.contains(s) {
            scopes.push(s);
        }
    }
    let mut features = control_features(&*state.api);
    features.retain(|feature| feature != thegn_core::control_wire::FEATURE_INPUT_ACK_V1);
    Hello {
        proto: PROTO_VERSION,
        proto_min: PROTO_VERSION,
        proto_max: PROTO_VERSION,
        server: state.server_label.clone(),
        features,
        scopes,
        limits: Box::new(shipped_limits()),
    }
}

/// The caps this daemon enforces, as every greeting advertises them.
pub fn shipped_limits() -> HelloLimits {
    use super::{idempotency, idempotency_http, stream_guard, ws_ticket};
    use thegn_core::idempotency::{IDEMPOTENCY_ROWS_PER_PRINCIPAL, IDEMPOTENCY_TTL_MS};

    let count = |n: usize| Some(u32::try_from(n).unwrap_or(u32::MAX));
    let bytes = |n: usize| Some(n as u64);
    HelloLimits {
        attach_streams_per_pairing: count(stream_guard::MAX_ATTACH_STREAMS_PER_PAIRING),
        attach_streams_total: count(stream_guard::MAX_REMOTE_ATTACH_STREAMS),
        feed_streams_per_pairing: count(stream_guard::MAX_FEED_STREAMS_PER_PAIRING),
        feed_streams_total: count(stream_guard::MAX_REMOTE_FEED_STREAMS),
        event_stream_connections: count(EVENT_STREAM_CONNECTION_CAP),
        request_body_bytes: bytes(idempotency_http::REQUEST_BODY_LIMIT),
        attach_input_bytes: bytes(MAX_ATTACH_INPUT_BYTES),
        paste_bytes: bytes(super::MAX_PASTE_BYTES),
        ws_tickets_per_pairing: count(ws_ticket::MAX_TICKETS_PER_PAIRING),
        ws_tickets_total: count(ws_ticket::MAX_LIVE_TICKETS),
        ws_ticket_ttl_secs: Some((ws_ticket::DEFAULT_TICKET_TTL_MS as u64) / 1_000),
        idempotency_ttl_secs: Some(IDEMPOTENCY_TTL_MS.unsigned_abs() / 1_000),
        idempotency_keys: count(IDEMPOTENCY_ROWS_PER_PRINCIPAL),
        idempotency_key_min_bytes: count(thegn_core::idempotency::KEY_MIN_LEN),
        idempotency_key_max_bytes: count(thegn_core::idempotency::KEY_MAX_LEN),
        idempotency_replay_body_bytes: bytes(thegn_core::idempotency::IDEMPOTENCY_BODY_MAX_BYTES),
        input_idempotency_ttl_secs: Some(idempotency::INPUT_IDEMPOTENCY_TTL.as_secs()),
        input_idempotency_keys: count(idempotency::INPUT_IDEMPOTENCY_CAP),
    }
}

pub(super) fn control_features(api: &dyn ControlApi) -> Vec<String> {
    use thegn_core::features::FEATURE_IDEMPOTENCY_V1;

    let mut features = api.features();
    if !features
        .iter()
        .any(|feature| feature == FEATURE_IDEMPOTENCY_V1)
    {
        features.push(FEATURE_IDEMPOTENCY_V1.to_owned());
    }
    features
}

// ── view stream ─────────────────────────────────────────────────────────────

/// Close a view socket with a policy-violation reason.
async fn close_views(socket: &mut WebSocket, reason: impl Into<axum::extract::ws::Utf8Bytes>) {
    // best-effort: the peer may already be gone, and the pump returns immediately afterward
    super::http_liveness::send(
        socket,
        Message::Close(Some(axum::extract::ws::CloseFrame {
            code: axum::extract::ws::close_code::POLICY,
            reason: reason.into(),
        })),
    )
    .await;
}

/// Largest text message a view socket accepts. A subscribe of the topic cap
/// at the longest topic length fits with room to spare; anything bigger is a
/// peer trying to make the server parse megabytes of topic names.
const MAX_VIEW_COMMAND_BYTES: usize = 256 * 1024;

/// Most topics one view command may name. Well above what a client holds
/// ([`thegn_core::view::MAX_TOPICS_PER_CONNECTION`]) so a full resubscribe
/// always fits, and far below what a hostile message could carry.
const MAX_TOPICS_PER_VIEW_COMMAND: usize = 256;

/// How often a view socket is pinged. A peer that has not answered the
/// previous ping by the next tick is half-open and is closed, so a dead
/// connection cannot hold its topic tasks until the kernel's keepalive.
/// `GET /v1/views` — the view stream over WebSocket. The server greets with
/// `Hello`; the client then sends JSON text messages
/// (`{"type":"subscribe","topics":[…]}`, `{"type":"unsubscribe",…}`,
/// `{"type":"refresh",…}`) and receives one binary [`EventFrame`] per
/// snapshot, delta or gone. Read scope.
pub(super) async fn views_ws(
    State(state): State<ControlState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(r) = check_ws_origin(&state, &headers, Verb::ViewsSubscribe, "") {
        return r;
    }
    let ctx = match authed_ws(&state, &headers, Verb::ViewsSubscribe, "").await {
        Ok(c) => c,
        Err(r) => return r,
    };
    ws.max_message_size(MAX_VIEW_COMMAND_BYTES)
        .protocols([super::ws_ticket::WS_SUBPROTOCOL])
        .on_upgrade(move |socket| pump_views(socket, state, ctx))
}

/// The one place a view stream is admitted. Today it shares the event-stream
/// connection cap; the guard it returns is held for the stream's life, so
/// per-pairing admission (`AttachAdmission`) for every long-lived remote
/// stream replaces the body of this function and nothing else.
fn admit_view_stream(state: &ControlState, ctx: &AuthCtx) -> Option<EventStreamGuard> {
    state.event_streams.try_admit(ctx)
}

async fn pump_views(mut socket: WebSocket, state: ControlState, ctx: AuthCtx) {
    let _stream_slot = match state
        .api
        .feed_admission()
        .map(|admission| admission.admit(&ctx))
        .transpose()
    {
        Ok(slot) => slot,
        Err(_) => {
            refuse_ws_rate_limited(&mut socket, "view stream connection limit reached").await;
            return;
        }
    };
    let Some(_connection) = admit_view_stream(&state, &ctx) else {
        tracing::warn!(
            target: "thegn::control::views",
            pairing_id = %ctx.pairing_id,
            "view stream rejected at connection cap"
        );
        refuse_ws_rate_limited(&mut socket, "view stream connection limit reached").await;
        return;
    };
    let mut subscription = match state.api.subscribe_views().await {
        Ok(subscription) => subscription,
        Err(error) => {
            tracing::warn!(target: "thegn::control::views", %error, "view stream refused");
            close_views(&mut socket, "view stream unavailable").await;
            return;
        }
    };
    // Subscribe to the revocation signal before the first frame, then check
    // once: a token revoked between the upgrade and now must not get a stream.
    let mut watch = PairingWatch::new(&*state.api, &ctx);
    if !still_authorised(&state.store, &ctx, now_ms(), state.device_token_max_secs) {
        close_revoked(&mut socket).await;
        return;
    }
    let hello = hello_frame(&state, &ctx);
    if !super::http_liveness::send(&mut socket, Message::Binary(hello.encode().into())).await {
        return;
    }
    // The ping clock exists only while this stream is open.
    let mut liveness = super::http_liveness::LivenessClock::new();
    let heard = liveness.heard_flag();
    loop {
        tokio::select! {
            () = watch.changed() => {
                if !still_authorised(&state.store, &ctx, now_ms(), state.device_token_max_secs) {
                    close_revoked(&mut socket).await;
                    return;
                }
            }
            alive = super::http_liveness::liveness_tick(&mut liveness) => {
                if !alive {
                    // Drop the half-open socket now; a close-frame write could itself block.
                    return;
                }
                // The authorisation is re-checked on the same clock: the
                // revocation signal is the fast path, this is the backstop
                // for a pairing that lapses by expiry without an event.
                if !still_authorised(&state.store, &ctx, now_ms(), state.device_token_max_secs) {
                    close_revoked(&mut socket).await;
                    return;
                }
                if !super::http_liveness::send(&mut socket, Message::Ping(Default::default())).await {
                    return;
                }
            }
            incoming = socket.next() => {
                if incoming.is_some() {
                    heard.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                match incoming {
                Some(Ok(Message::Close(_))) => {
                    // best-effort: complete the handshake the peer started
                    super::http_liveness::close(&mut socket).await;
                    return;
                }
                None | Some(Err(_)) => return,
                Some(Ok(Message::Ping(payload))) => {
                    if !super::http_liveness::send(&mut socket, Message::Pong(payload)).await {
                        return;
                    }
                }
                Some(Ok(Message::Text(text))) => {
                    let command = serde_json::from_str::<thegn_core::view::ViewCommand>(&text);
                    let Ok(command) = command else {
                        close_views(&mut socket, "malformed view command").await;
                        return;
                    };
                    let topics = match &command {
                        thegn_core::view::ViewCommand::Subscribe { topics }
                        | thegn_core::view::ViewCommand::Unsubscribe { topics }
                        | thegn_core::view::ViewCommand::Refresh { topics } => topics,
                    };
                    if topics.len() > MAX_TOPICS_PER_VIEW_COMMAND {
                        close_views(&mut socket, "too many topics in one view command").await;
                        return;
                    }
                    match command {
                        thegn_core::view::ViewCommand::Subscribe { topics } => {
                            if let Some(topic) = topics.iter().find(|topic| !view_topic_allowed(&state, &ctx, topic)) {
                                close_views(&mut socket, &format!("forbidden_topic:{}", topic.wire())).await;
                                return;
                            }
                            subscription.control.subscribe(&topics);
                        }
                        thegn_core::view::ViewCommand::Unsubscribe { topics } => {
                            subscription.control.unsubscribe(&topics);
                        }
                        thegn_core::view::ViewCommand::Refresh { topics } => {
                            // A refresh makes the daemon rebuild the topic, so it is held
                            // to the same grant as reading it.
                            if let Some(topic) = topics.iter().find(|topic| !view_topic_allowed(&state, &ctx, topic)) {
                                close_views(&mut socket, &format!("forbidden_topic:{}", topic.wire())).await;
                                return;
                            }
                            subscription.control.refresh(&topics);
                        }
                    }
                }
                Some(Ok(Message::Binary(_))) => {
                    close_views(&mut socket, "the view stream takes JSON text commands").await;
                    return;
                }
                Some(Ok(Message::Pong(_))) => {}
                }
            },
            frame = subscription.frames.recv() => match frame {
                Some(frame) => {
                    if !super::http_liveness::send(&mut socket, Message::Binary(frame.encode().into())).await {
                        return;
                    }
                }
                None => return,
            }
        }
    }
}

/// The `403 forbidden_topic` envelope for a pairing that may not read a
/// user-level topic. Shared by `views.get` and the verbs that read the same
/// data through another route (`notifications.list`, `overview.get`).
pub(super) fn forbidden_topic_response(topic: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        axum::Json(serde_json::json!({
            "code": ControlErrorCode::ForbiddenTopic,
            "error": format!("pairing is not allowed to read topic {topic}"),
            "topic": topic
        })),
    )
        .into_response()
}

/// Keep a Lead's token alive while its event stream is open. The token slides
/// only when it is used ([`auth::slide_lead_expiry`]), and a Lead that only
/// waits on `/v1/events` makes no other call, so without this the stream's own
/// re-check would close it at the TTL ("credential revoked") and the
/// reconnect would fail on the expired token. Call after the credential is
/// confirmed live; a no-op for anyone but a confined caller with a TTL. The
/// store lock and SQLite write run on the blocking pool.
pub(super) async fn slide_lead_on_recheck(
    store: &Arc<Mutex<dyn ControlStore + Send>>,
    ctx: &AuthCtx,
    ttl_secs: u64,
) {
    if !ctx.lead_confined || ttl_secs == 0 {
        return;
    }
    let store = Arc::clone(store);
    let ctx = ctx.clone();
    // best-effort: a failed slide only shortens the token; the next tick retries.
    let _ = tokio::task::spawn_blocking(move || {
        let store = store.lock().unwrap_or_else(|p| p.into_inner());
        auth::slide_lead_expiry(&*store, &ctx, now_ms(), ttl_secs);
    })
    .await;
}

/// `GET /v1/views/{topic}` — one topic's current body as JSON. Read scope.
pub(super) async fn view_get(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(topic): Path<String>,
) -> Response {
    let ctx = match authed(&state, &headers, Verb::ViewsGet).await {
        Ok(ctx) => ctx,
        Err(r) => return r,
    };
    let topic = thegn_core::view::TopicId::parse(&topic);
    if !view_topic_allowed(&state, &ctx, &topic) {
        return forbidden_topic_response(&topic.wire());
    }
    match state.api.view_get(&topic).await {
        Ok(reply) => axum::Json(reply).into_response(),
        Err(e) => e.into_response(),
    }
}

fn view_topic_allowed(
    state: &ControlState,
    ctx: &AuthCtx,
    topic: &thegn_core::view::TopicId,
) -> bool {
    !state.api.view_topic_user_level(topic) || ctx.allows_user_topic(&topic.wire())
}

/// The broadcast event feed over WebSocket: one binary message per encoded
/// [`EventFrame`]. Read scope.
#[derive(Debug, Deserialize, Default, schemars::JsonSchema)]
pub struct EventsQuery {
    /// Comma-separated [`thegn_core::control_wire::OBSERVER_KINDS`].
    kinds: Option<String>,
    session: Option<String>,
    /// `1`, `true`, `0`, or `false`; omitted means false.
    signal_lag: Option<String>,
}

impl EventsQuery {
    fn into_filter(self) -> Result<FeedFilter, String> {
        let signal_lag = match self.signal_lag.as_deref() {
            None | Some("0") | Some("false") => false,
            Some("1") | Some("true") => true,
            Some(value) => {
                return Err(format!(
                    "invalid signal_lag {value:?}; expected 0, 1, true, or false"
                ));
            }
        };
        FeedFilter::parse(self.kinds.as_deref(), self.session.as_deref(), signal_lag)
            .map_err(|e| e.to_string())
    }
}

pub(super) async fn events_ws(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Query(q): Query<EventsQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(r) = check_ws_origin(&state, &headers, Verb::Events, "") {
        return r;
    }
    let ctx = match authed_ws(&state, &headers, Verb::Events, "").await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let filter = match q.into_filter() {
        Ok(filter) => filter,
        Err(message) => {
            return error_json(
                StatusCode::BAD_REQUEST,
                ControlErrorCode::BadRequest,
                &message,
            );
        }
    };
    ws.max_message_size(super::MAX_PASTE_BYTES * 4 / 3 + 1024)
        .protocols([super::ws_ticket::WS_SUBPROTOCOL])
        .on_upgrade(move |socket| pump_events(socket, state, ctx, filter))
}

async fn pump_events(mut socket: WebSocket, state: ControlState, ctx: AuthCtx, filter: FeedFilter) {
    let _stream_slot = match state
        .api
        .feed_admission()
        .map(|admission| admission.admit(&ctx))
        .transpose()
    {
        Ok(slot) => slot,
        Err(_) => {
            refuse_ws_rate_limited(&mut socket, "event stream connection limit reached").await;
            return;
        }
    };
    let Some(_connection) = state.event_streams.try_admit(&ctx) else {
        tracing::warn!(
            target: "thegn::control::events",
            pairing_id = %ctx.pairing_id,
            active = state.event_streams.active(),
            rejected = state.event_streams.rejected(),
            "event stream rejected at connection cap"
        );
        refuse_ws_rate_limited(&mut socket, "event stream connection limit reached").await;
        return;
    };
    tracing::info!(
        target: "thegn::control::events",
        pairing_id = %ctx.pairing_id,
        active = state.event_streams.active(),
        "event stream admitted"
    );
    // Register before the awaited hello write. Otherwise a slow/buffering
    // client can observe its hello yet lose an arbitrary interval of events
    // before the receiver exists. Hello still goes out first; any intervening
    // broadcast frames remain queued behind it.
    let mut rx = state.api.subscribe();
    let mut watch = PairingWatch::timer_only(&ctx);
    let mut reauth = ReauthCache::default();
    // A token revoked between the upgrade and now must not get a stream.
    if !pairing_is_live(&state, &ctx).await {
        close_revoked_socket(&mut socket).await;
        return;
    }
    reauth.record_success();
    let hello = hello_frame(&state, &ctx);
    let Some(hello) = wire_message(&hello) else {
        return;
    };
    if !send_stream_frame(&mut socket, hello).await {
        return;
    }
    let mut liveness = (!ctx.is_local()).then(super::http_liveness::LivenessClock::new);
    let heard = liveness
        .as_ref()
        .map(super::http_liveness::LivenessClock::heard_flag);
    loop {
        tokio::select! {
            () = watch.changed() => {
                if !reauth.still_authorised(&state.store, &ctx, now_ms(), state.device_token_max_secs) {
                    close_revoked_socket(&mut socket).await;
                    return;
                }
            }
            alive = super::http_liveness::next_remote_tick(&mut liveness) => {
                if alive == Some(false) {
                    // Drop the half-open socket now; a close-frame write could itself block.
                    return;
                }
                if alive != Some(true) {
                    continue;
                }
                slide_lead_on_recheck(&state.store, &ctx, state.lead_token_ttl_secs).await;
                if !send_stream_frame(&mut socket, Message::Ping(Default::default())).await {
                    return;
                }
            }
            incoming = socket.next() => {
                if incoming.is_some()
                    && let Some(heard) = &heard
                {
                    heard.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                match incoming {
                Some(Ok(Message::Close(_))) => {
                    // COMPLETE the handshake before dropping the socket.
                    // tungstenite does not write the Close echo when it reads
                    // the peer's Close — it only QUEUES it, and the queue is
                    // flushed by the next read/write/flush. Returning here drops
                    // the socket with the echo unsent, so a peer sitting in
                    // `ClosedByUs` sees EOF and reports
                    // `ResetWithoutClosingHandshake` rather than a clean close.
                    super::http_liveness::close(&mut socket).await;
                    return;
                }
                None | Some(Err(_)) => return,
                Some(Ok(Message::Ping(payload))) => {
                    if !send_stream_frame(&mut socket, Message::Pong(payload)).await {
                        return;
                    }
                }
                // This endpoint is strictly read-only. Data frames are
                // consumed only to keep the peer's receive side drained.
                Some(Ok(Message::Text(_) | Message::Binary(_) | Message::Pong(_))) => {}
                }
            },
            received = rx.recv() => match received {
                Ok(frame) => {
                    if is_pairing_revocation(&frame, &ctx) {
                        close_revoked_socket(&mut socket).await;
                        return;
                    }
                    if filter.matches(&frame)
                        && let Some(message) = wire_message(&frame)
                        && !send_stream_frame(&mut socket, message).await
                    {
                        return;
                    }
                }
                // The bounded broadcast drops lagging receivers without
                // blocking publication to other listeners or consumers.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                    // The frame that revoked this credential may be among the
                    // missed ones.
                    if !reauth.still_authorised(
                        &state.store,
                        &ctx,
                        now_ms(),
                        state.device_token_max_secs,
                    ) {
                        close_revoked_socket(&mut socket).await;
                        return;
                    }
                    if filter.signal_lag {
                        let frame = EventFrame::Lagged { missed };
                        if !send_stream_frame(
                            &mut socket,
                            Message::Binary(frame.encode().into()),
                        )
                        .await
                        {
                            return;
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    }
}

/// Encode a frame as one websocket message, or drop it (logged) when the wire
/// cap refuses it: the client decoder treats an oversized frame as fatal, so a
/// single over-cap frame must cost only itself, never the whole subscription.
fn wire_message(frame: &EventFrame) -> Option<Message> {
    match frame.try_encode() {
        Ok(bytes) => Some(Message::Binary(bytes.into())),
        Err(error) => {
            tracing::warn!(
                target: "thegn::control::events",
                kind = frame.kind(),
                %error,
                "dropping control frame that exceeds the wire cap"
            );
            None
        }
    }
}

/// The same feed as JSON server-sent events (curl-friendly; pane bytes as
/// base64). WS is the primary transport — this is a convenience surface.
pub(super) async fn events_sse(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Query(q): Query<EventsQuery>,
) -> Response {
    let ctx = match authed(&state, &headers, Verb::Events).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let slot = match state
        .api
        .feed_admission()
        .map(|admission| admission.admit(&ctx))
        .transpose()
    {
        Ok(slot) => slot,
        Err(error) => return rate_limited_response(&error.to_string()),
    };
    let filter = match q.into_filter() {
        Ok(filter) => filter,
        Err(message) => {
            return error_json(
                StatusCode::BAD_REQUEST,
                ControlErrorCode::BadRequest,
                &message,
            );
        }
    };
    let hello = hello_frame(&state, &ctx);
    let initial = futures_util::stream::once(async move {
        Ok::<_, std::convert::Infallible>(
            sse::Event::default()
                .event(hello.kind())
                .data(frame_json(&hello).to_string()),
        )
    });
    let rx = state.api.subscribe();
    let watch = PairingWatch::timer_only(&ctx);
    let mut reauth = ReauthCache::default();
    reauth.record_success();
    let shutdown = state.shutdown.clone();
    let local_peer = ctx.is_local();
    // The feed slot travels with the stream state, so it is released exactly
    // when the stream ends.
    let events = futures_util::stream::unfold(
        (rx, filter, state, ctx, watch, reauth, shutdown, slot),
        |(mut rx, filter, state, ctx, mut watch, mut reauth, shutdown, slot)| async move {
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => return None,
                    () = watch.changed() => {
                        if !reauth.still_authorised(&state.store, &ctx, now_ms(), state.device_token_max_secs) {
                            return None;
                        }
                    }
                    received = rx.recv() => match received {
                        Ok(frame) => {
                            if is_pairing_revocation(&frame, &ctx) {
                                return None;
                            }
                            if !filter.matches(&frame) {
                                continue;
                            }
                            let ev = sse::Event::default()
                                .event(frame.kind())
                                .data(frame_json(&frame).to_string());
                            return Some((
                                Ok::<_, std::convert::Infallible>(ev),
                                (rx, filter, state, ctx, watch, reauth, shutdown, slot),
                            ));
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                            // The frame that revoked this credential may be
                            // among the missed ones.
                            if !reauth.still_authorised(
                                &state.store,
                                &ctx,
                                now_ms(),
                                state.device_token_max_secs,
                            ) {
                                return None;
                            }
                            if filter.signal_lag {
                                let frame = EventFrame::Lagged { missed };
                                let ev = sse::Event::default()
                                    .event(frame.kind())
                                    .data(frame_json(&frame).to_string());
                                return Some((
                                    Ok::<_, std::convert::Infallible>(ev),
                                    (rx, filter, state, ctx, watch, reauth, shutdown, slot),
                                ));
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                    }
                }
            }
        },
    );
    let stream = sse::Sse::new(initial.chain(events));
    if local_peer {
        stream.into_response()
    } else {
        stream
            .keep_alive(super::http_liveness::sse_keep_alive())
            .into_response()
    }
}

/// The JSON envelope of an [`EventFrame`] for SSE / `--json` consumers.
pub use super::client::frame_json;

fn default_history() -> bool {
    true
}

#[cfg(test)]
mod error_tests {
    use super::*;

    #[tokio::test]
    async fn control_error_http_envelope_preserves_status_message_and_code() {
        let cases = [
            (
                ControlError::NotFound("session s1".into()),
                StatusCode::NOT_FOUND,
                ControlErrorCode::NotFound,
                "not found: session s1",
            ),
            (
                ControlError::InvalidArgument("bad shape".into()),
                StatusCode::BAD_REQUEST,
                ControlErrorCode::BadRequest,
                "invalid argument: bad shape",
            ),
            (
                ControlError::NoScope {
                    need: thegn_core::control::Scope::Read,
                },
                StatusCode::FORBIDDEN,
                ControlErrorCode::NoScope,
                "missing required scope: read",
            ),
            (
                ControlError::Conflict("session s1".into()),
                StatusCode::CONFLICT,
                ControlErrorCode::Conflict,
                "conflict: session s1",
            ),
            (
                ControlError::FailedPrecondition("daemon is stopping".into()),
                StatusCode::PRECONDITION_FAILED,
                ControlErrorCode::FailedPrecondition,
                "failed precondition: daemon is stopping",
            ),
            (
                ControlError::ResourceExhausted("queue is full".into()),
                StatusCode::PAYLOAD_TOO_LARGE,
                ControlErrorCode::ResourceExhausted,
                "resource exhausted: queue is full",
            ),
            (
                ControlError::Unavailable("provider is offline".into()),
                StatusCode::SERVICE_UNAVAILABLE,
                ControlErrorCode::Unavailable,
                "unavailable: provider is offline",
            ),
            (
                ControlError::ResourceExhausted("request exceeds limit".into()),
                StatusCode::PAYLOAD_TOO_LARGE,
                ControlErrorCode::ResourceExhausted,
                "resource exhausted: request exceeds limit",
            ),
            (
                ControlError::Unimplemented("wait"),
                StatusCode::NOT_IMPLEMENTED,
                ControlErrorCode::Unimplemented,
                "not implemented: wait",
            ),
            (
                ControlError::Internal(anyhow::anyhow!("database failed")),
                StatusCode::INTERNAL_SERVER_ERROR,
                ControlErrorCode::Internal,
                "the daemon could not complete the request; check daemon health with `thegn doctor` and retry",
            ),
            (
                ControlError::Internal(anyhow::anyhow!(
                    "git: nothing to commit, working tree clean"
                )),
                StatusCode::PRECONDITION_FAILED,
                ControlErrorCode::FailedPrecondition,
                "failed precondition: git: nothing to commit, working tree clean",
            ),
        ];

        for (error, status, code, message) in cases {
            let response = error.into_response();
            assert_eq!(response.status(), status);
            let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            let body: super::super::ErrorBody = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body.error, message);
            assert_eq!(body.code, code);
            if code == ControlErrorCode::Internal {
                assert!(body.request_id.is_some());
            } else {
                assert_eq!(body.request_id, None);
            }
            assert!(!body.retryable);
            assert_eq!(body.retry_after_ms, None);
        }
    }

    #[tokio::test]
    async fn http_internal_reply_hides_sensitive_error_chain() {
        let error = ControlError::Internal(anyhow::anyhow!(
            "SQL failure for /home/foreign-user/state.db: rusqlite::Error {{ token: SENTINEL_TOKEN }}"
        ));
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body: super::super::ErrorBody = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body.code, ControlErrorCode::Internal);
        assert!(body.request_id.is_some());
        assert_eq!(
            body.error,
            "the daemon could not complete the request; check daemon health with `thegn doctor` and retry"
        );
        let emitted = serde_json::to_string(&body).unwrap();
        for forbidden in [
            "Error {",
            "rusqlite",
            "SQL failure",
            "foreign-user",
            "SENTINEL_TOKEN",
        ] {
            assert!(!emitted.contains(forbidden));
        }
        assert!(emitted.contains("request_id"));
    }

    #[tokio::test]
    async fn correlated_internal_input_failure_keeps_id_in_response_and_replay() {
        let error = anyhow::anyhow!("database failed TOKEN=live-secret");
        let mut captured = String::new();
        let (response, replay) = correlated_internal_input_failure_with_logger(
            error,
            "the daemon could not complete the request; check daemon health and retry",
            |error| log_internal_error_with_sink(error, |line| captured = line.to_string()),
        );
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body: super::super::ErrorBody = serde_json::from_slice(&bytes).unwrap();
        let request_id = body
            .request_id
            .expect("internal response has correlation id");
        assert_eq!(replay.status, StatusCode::INTERNAL_SERVER_ERROR.as_u16());
        assert_eq!(replay.body["request_id"], request_id);
        assert_eq!(replay.body["code"], "internal");
        let replayed = replay_response(replay);
        let bytes = axum::body::to_bytes(replayed.into_body(), 64 * 1024)
            .await
            .unwrap();
        let replayed: super::super::ErrorBody = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(replayed.request_id.as_deref(), Some(request_id.as_str()));
        assert!(captured.contains(&format!("request_id={request_id}")));
        assert!(captured.contains("database failed"));
        assert!(captured.contains("TOKEN=***redacted***"));
        assert!(!captured.contains("live-secret"));
    }

    #[tokio::test]
    async fn rate_limit_envelope_is_retryable_and_sets_retry_after() {
        let response = rate_limited_response("too many searches are running");
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[header::RETRY_AFTER], "1");
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body: super::super::ErrorBody = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body.code, ControlErrorCode::RateLimited);
        assert!(body.retryable);
        assert_eq!(body.retry_after_ms, Some(1_000));
    }

    #[tokio::test]
    async fn search_permit_exhaustion_uses_rate_limit_envelope() {
        let response =
            ControlError::Unavailable(super::super::SEARCH_BUSY_MESSAGE.into()).into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[header::RETRY_AFTER], "1");
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body: super::super::ErrorBody = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body.code, ControlErrorCode::RateLimited);
        assert!(body.retryable);
    }

    #[test]
    fn error_body_accepts_legacy_envelopes_without_retry_fields() {
        let body: super::super::ErrorBody =
            serde_json::from_str(r#"{"error":"missing","code":"not_found"}"#).unwrap();
        assert!(!body.retryable);
        assert_eq!(body.retry_after_ms, None);
    }

    #[tokio::test]
    async fn adapter_error_codes_are_structured() {
        for (status, code, message) in [
            (
                StatusCode::UNAUTHORIZED,
                ControlErrorCode::Unauthorized,
                "missing bearer token",
            ),
            (
                StatusCode::BAD_REQUEST,
                ControlErrorCode::BadRequest,
                "invalid base64",
            ),
        ] {
            let response = error_json(status, code, message);
            assert_eq!(response.status(), status);
            let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            let body: super::super::ErrorBody = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body.error, message);
            assert_eq!(body.code, code);
        }
    }

    #[test]
    fn internal_error_reply_hides_chain_details() {
        let error = ControlError::Internal(anyhow::anyhow!(
            "SQL failure for /home/foreign-user/state.db: rusqlite::Error {{ token: SENTINEL_TOKEN }}"
        ));

        let message = error.to_string();

        assert_eq!(
            message,
            "the daemon could not complete the request; check daemon health with `thegn doctor` and retry"
        );
        assert!(!message.contains("Error {"));
        assert!(!message.contains("rusqlite"));
        assert!(!message.contains("SENTINEL_TOKEN"));
        assert!(!message.contains("/home/foreign-user"));
    }
}

#[cfg(test)]
mod control_events {
    use super::*;

    #[test]
    fn event_query_uses_the_bounded_core_filter() {
        let filter = EventsQuery {
            kinds: Some("activity, exit".into()),
            session: Some("s1".into()),
            signal_lag: Some("1".into()),
        }
        .into_filter()
        .unwrap();
        assert_eq!(filter.kinds, Some(vec!["activity".into(), "exit".into()]));
        assert_eq!(filter.session.as_deref(), Some("s1"));
        assert!(filter.signal_lag);
    }

    #[test]
    fn event_query_rejects_typos_and_bad_lag_values() {
        let typo = EventsQuery {
            kinds: Some("activty".into()),
            ..Default::default()
        }
        .into_filter()
        .unwrap_err();
        assert!(typo.contains("unknown observer event kind"));
        assert!(typo.contains("supported observer kinds:"));

        for attach_only in ["snapshot", "delta"] {
            let error = EventsQuery {
                kinds: Some(attach_only.into()),
                ..Default::default()
            }
            .into_filter()
            .unwrap_err();
            assert!(error.contains("unknown observer event kind"));
            assert!(error.contains("supported observer kinds:"));
        }

        let bad_lag = EventsQuery {
            signal_lag: Some("sometimes".into()),
            ..Default::default()
        }
        .into_filter()
        .unwrap_err();
        assert!(bad_lag.contains("invalid signal_lag"));
    }

    #[test]
    fn websocket_and_sse_share_the_complete_observer_vocabulary() {
        for kind in thegn_core::control_wire::OBSERVER_KINDS {
            let filter = EventsQuery {
                kinds: Some((*kind).into()),
                ..Default::default()
            }
            .into_filter()
            .unwrap();
            assert_eq!(filter.kinds, Some(vec![(*kind).to_string()]));
        }
    }

    #[test]
    fn json_formatter_uses_frame_kind_and_lag_count() {
        let json = frame_json(&EventFrame::Lagged { missed: 12 });
        assert_eq!(json["kind"], "lagged");
        assert_eq!(json["missed"], 12);
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct AttachQuery {
    client_id: String,
    /// Optional wire capabilities understood by this client.
    #[serde(default)]
    caps: Option<String>,
    /// Attach as a read-only observer: needs only read scope (an interactive
    /// attach needs write), never resizes the PTY, and every input or resize
    /// message on the connection is refused with a `no_scope` error frame.
    #[serde(default)]
    observer: bool,
    rows: Option<u16>,
    cols: Option<u16>,
    /// `keep`: a reconnect that must not resize the shared PTY (feature
    /// `attach-keep-size`). Overrides `rows`/`cols`; any other value is ignored.
    #[serde(default)]
    resize: Option<String>,
    /// Include the scrollback history tail in the warm-attach snapshot.
    /// Defaults to true (a fresh client emulator wants the context); reconnect
    /// paths pass `false` so the tail isn't duplicated into scrollback the
    /// client already holds.
    #[serde(default = "default_history")]
    history: bool,
}

/// The size an attach asks for. `resize=keep` is `0x0`, which the session
/// actor reads as "leave the shared PTY as it is".
fn attach_rows(q: &AttachQuery) -> u16 {
    if q.resize.as_deref() == Some("keep") {
        0
    } else {
        q.rows.unwrap_or(24)
    }
}

fn attach_cols(q: &AttachQuery) -> u16 {
    if q.resize.as_deref() == Some("keep") {
        0
    } else {
        q.cols.unwrap_or(80)
    }
}

/// Client → daemon messages on an attach WebSocket (JSON text frames; the
/// daemon → client direction is binary [`EventFrame`]s).
///
/// `input` and raw binary frames are **raw keystrokes** by design: whatever the
/// bytes are, the program reads them as typed. A client forwarding clipboard
/// text must send it as `paste` instead, which the daemon brackets and
/// sanitises for the session's current mode.
#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum AttachClientMsg {
    Input {
        b64: String,
        #[serde(default)]
        seq: Option<u64>,
    },
    Resize {
        rows: u16,
        cols: u16,
    },
    Paste {
        text: String,
    },
}

/// Warm-attach over WebSocket: the snapshot frame arrives first, then live
/// deltas; input/resize/paste ride back as JSON text frames (or raw binary
/// stdin).
///
/// The required scope follows the attach mode ([`required_attach_scope`]): an
/// interactive attach holds the session, types into it and resizes it, so it
/// needs write; an observer attach is a read-only view and needs read. The
/// observer boundary is enforced in the pump too — its input, resize and paste
/// messages are refused there and never reach the PTY. **Read scope therefore
/// includes the live contents of every terminal** (snapshot, scrollback and
/// output), which can include secrets typed or echoed in a session.
pub(super) async fn attach_ws(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Path(s): Path<String>,
    Query(q): Query<AttachQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(r) = check_ws_origin(&state, &headers, Verb::Attach, &s) {
        return r;
    }
    let need = required_attach_scope(q.observer);
    let ctx = match authed_ws_needing(&state, &headers, Verb::Attach, need, &s).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    ws.max_message_size(super::MAX_PASTE_BYTES * 4 / 3 + 1024)
        .protocols([super::ws_ticket::WS_SUBPROTOCOL])
        .on_upgrade(move |socket| pump_attach(socket, state, ctx, s, q))
}

/// One upstream request decoded from an attach connection's client message.
#[derive(Debug, PartialEq, Eq)]
enum AttachUpstream {
    Input { bytes: Vec<u8>, seq: Option<u64> },
    Resize { rows: u16, cols: u16 },
    Paste(String),
}

/// Decode a client text message. Malformed frames (and undecodable base64)
/// are ignored, exactly as before the observer boundary existed.
fn attach_upstream_from_text(text: &str) -> Option<AttachUpstream> {
    match serde_json::from_str::<AttachClientMsg>(text).ok()? {
        AttachClientMsg::Input { b64, seq } => base64::engine::general_purpose::STANDARD
            .decode(&b64)
            .ok()
            .map(|bytes| AttachUpstream::Input { bytes, seq }),
        AttachClientMsg::Resize { rows, cols } => Some(AttachUpstream::Resize { rows, cols }),
        AttachClientMsg::Paste { text } => Some(AttachUpstream::Paste(text)),
    }
}

/// A typed error as a JSON text frame: the same `{error, code}` envelope the
/// HTTP routes return, so a socket client and an in-process one see the same
/// refusal.
fn error_frame(error: &str, code: ControlErrorCode) -> String {
    serde_json::to_string(&super::ErrorBody {
        error: error.to_owned(),
        code,
        retryable: false,
        retry_after_ms: None,
        request_id: None,
    })
    .expect("ErrorBody serialization is infallible")
}

async fn refuse_ws_rate_limited(socket: &mut WebSocket, message: &str) {
    let body = serde_json::to_string(&super::ErrorBody {
        error: message.to_owned(),
        code: ControlErrorCode::RateLimited,
        retryable: true,
        retry_after_ms: Some(1_000),
        request_id: None,
    })
    .expect("ErrorBody serialization is infallible");
    // best-effort: admission failed, so report it before closing the socket.
    if !super::http_liveness::send(socket, Message::Text(body.into())).await {
        return;
    }
    super::http_liveness::send(
        socket,
        Message::Close(Some(axum::extract::ws::CloseFrame {
            code: axum::extract::ws::close_code::POLICY,
            reason: "rate_limited".into(),
        })),
    )
    .await;
}

/// The error envelope an observer attach receives, as a JSON text frame, for
/// each input, resize or paste message it sends. The stream stays open: the
/// message is refused, the view continues.
fn observer_upstream_refusal() -> String {
    error_frame(
        "observer attach is read-only: input, resize and paste are refused",
        ControlErrorCode::NoScope,
    )
}

/// What the pump does after one upstream message.
#[derive(Debug, PartialEq, Eq)]
enum UpstreamOutcome {
    Continue,
    /// The socket is gone or the credential was revoked: stop.
    Stop,
}

/// Per-connection state `apply_attach_upstream` threads between messages.
#[derive(Default)]
struct UpstreamGate {
    /// An observer's first refused message is audited; later ones are not.
    refused_once: bool,
    /// Highest applied input waiting for the coalesced acknowledgement frame.
    input_ack: Option<u64>,
    input_ack_deadline: Option<tokio::time::Instant>,
}

fn queue_input_ack(gate: &mut UpstreamGate, seq: u64, now: tokio::time::Instant) {
    gate.input_ack = Some(gate.input_ack.unwrap_or(0).max(seq));
    gate.input_ack_deadline
        .get_or_insert(now + std::time::Duration::from_millis(50));
}

/// Who an attach connection is and what it negotiated: everything
/// `apply_attach_upstream` needs besides the socket and the message.
struct AttachPeer<'a> {
    principal: &'a str,
    client_id: &'a str,
    session: &'a str,
    observer: bool,
    /// The client advertised `input-ack.v1` and the daemon supports it.
    acknowledge_input: bool,
}

/// Apply (interactive) or refuse (observer) one upstream message.
///
/// The credential is re-checked first: a revoked, expired or un-approved
/// token must not keep typing into a PTY through a stream it opened earlier.
async fn apply_attach_upstream(
    socket: &mut WebSocket,
    state: &ControlState,
    ctx: &AuthCtx,
    gate: &mut UpstreamGate,
    peer: &AttachPeer<'_>,
    upstream: AttachUpstream,
) -> UpstreamOutcome {
    let AttachPeer {
        principal,
        client_id,
        session,
        observer,
        acknowledge_input,
    } = *peer;
    if !pairing_is_live(state, ctx).await {
        close_revoked_socket(socket).await;
        return UpstreamOutcome::Stop;
    }
    let sent = |ok: bool| {
        if ok {
            UpstreamOutcome::Continue
        } else {
            UpstreamOutcome::Stop
        }
    };
    if observer {
        // Audit the first refusal only: one record proves the attempt without
        // letting a chatty client flood the audit target.
        if !gate.refused_once {
            gate.refused_once = true;
            let verb = match upstream {
                AttachUpstream::Input { .. } | AttachUpstream::Paste(_) => Verb::SendInput,
                AttachUpstream::Resize { .. } => Verb::Resize,
            };
            audit(ctx, verb, audit_resource(session), AuditOutcome::NoScope);
        }
        return sent(
            super::http_liveness::send(socket, Message::Text(observer_upstream_refusal().into()))
                .await,
        );
    }
    match upstream {
        AttachUpstream::Input { bytes, seq } => {
            if !attach_input_allowed(bytes.len()) {
                let refusal = error_frame(
                    "input frame exceeds 64 KiB",
                    ControlErrorCode::ResourceExhausted,
                );
                return sent(
                    super::http_liveness::send(socket, Message::Text(refusal.into())).await,
                );
            }
            if let Some(seq) = seq {
                if let Ok(last_applied) = state
                    .api
                    .send_input_sequenced(principal, client_id, session, seq, bytes)
                    .await
                    && last_applied >= seq
                    && acknowledge_input
                {
                    queue_input_ack(gate, last_applied, tokio::time::Instant::now());
                }
            } else {
                // The user's own keystrokes: the daemon records them as the
                // pane's unfinished draft (`send_typed_input`).
                if let Err(error) = state.api.send_typed_input(session, bytes).await {
                    tracing::debug!(%error, session, "attach keystroke send failed");
                }
            }
        }
        AttachUpstream::Resize { rows, cols } => {
            let _ = state.api.resize(session, rows, cols).await; // best-effort: session may be gone; loop exits on next frame
        }
        AttachUpstream::Paste(text) => {
            let refusal = if text.len() > super::MAX_PASTE_BYTES {
                Some(error_frame(
                    "paste exceeds the maximum paste size",
                    ControlErrorCode::ResourceExhausted,
                ))
            } else {
                state
                    .api
                    .paste(session, text)
                    .await
                    .err()
                    .map(|e| error_frame(&e.to_string(), e.code()))
            };
            if let Some(frame) = refusal {
                return sent(super::http_liveness::send(socket, Message::Text(frame.into())).await);
            }
        }
    }
    UpstreamOutcome::Continue
}

/// Tell an attach client why it was refused, as the typed JSON envelope.
async fn refuse_attach(socket: &mut WebSocket, error: &ControlError) {
    // best-effort: best we can do is try to report; client may be gone
    let text = if matches!(error, ControlError::ResourceExhausted(_)) {
        serde_json::to_string(&super::ErrorBody {
            error: error.to_string(),
            code: ControlErrorCode::RateLimited,
            retryable: true,
            retry_after_ms: Some(1_000),
            request_id: None,
        })
        .expect("ErrorBody serialization is infallible")
    } else {
        error_frame(&error.to_string(), error.code())
    };
    let _ = super::http_liveness::send(socket, Message::Text(text.into())).await;
}

async fn pump_attach(
    mut socket: WebSocket,
    state: ControlState,
    ctx: AuthCtx,
    session: String,
    q: AttachQuery,
) {
    if !pairing_is_live(&state, &ctx).await {
        close_revoked_socket(&mut socket).await;
        return;
    }
    let kind = if q.observer {
        AttachKind::Observer
    } else {
        AttachKind::Interactive
    };
    let client_id = if q.observer {
        super::observer_subscription_id(&q.client_id)
    } else {
        q.client_id.clone()
    };
    // Bound what one pairing (and all remote pairings together) can hold open;
    // the slot is released when this function returns, whatever the path.
    let _slot = match state
        .api
        .attach_admission()
        .map(|admission| admission.admit(&ctx))
        .transpose()
    {
        Ok(slot) => slot,
        Err(e) => {
            refuse_attach(&mut socket, &e).await;
            return;
        }
    };
    // THE-3213: an observer never holds the shared layout, so it skips the
    // write-side layout admission.
    let admission_id = if q.observer {
        None
    } else {
        match state.api.admit_layout(&ctx, &client_id, &session).await {
            Ok(id) => Some(id),
            Err(error) => {
                refuse_attach(&mut socket, &error).await;
                return;
            }
        }
    };
    let principal = ctx.principal();
    let reply = match state
        .api
        .attach_as(
            &principal,
            &client_id,
            &session,
            kind,
            attach_rows(&q),
            attach_cols(&q),
            q.history,
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            release_attach_layout(&state, &ctx, &client_id, &session, admission_id).await;
            refuse_attach(&mut socket, &e).await;
            return;
        }
    };
    // Every close path below detaches THIS attachment as THIS principal: the
    // client id is the client's choice, so an unscoped detach could remove
    // another principal's subscription that reuses it (and leak this one).
    let attachment_id = reply.attachment_id;
    let client_advertised_input_ack = q.caps.as_deref().is_some_and(|caps| {
        caps.split(',')
            .any(|cap| cap == thegn_core::control_wire::FEATURE_INPUT_ACK_V1)
    });
    let acknowledge_input = client_advertised_input_ack
        && state
            .api
            .features()
            .iter()
            .any(|feature| feature == thegn_core::control_wire::FEATURE_INPUT_ACK_V1);
    let mut hello = hello_body(&state, &ctx);
    if acknowledge_input {
        hello
            .features
            .push(thegn_core::control_wire::FEATURE_INPUT_ACK_V1.to_owned());
    }
    let hello = EventFrame::Hello(hello);
    let Some(hello) = wire_message(&hello) else {
        let _ = socket.close().await;
        let _ = state
            .api
            .detach_attachment_as(&principal, &client_id, &session, attachment_id)
            .await;
        release_attach_layout(&state, &ctx, &client_id, &session, admission_id).await;
        return;
    };
    let snapshot_sent = send_stream_frame(&mut socket, hello).await
        && match wire_message(&reply.snapshot) {
            Some(snapshot) => send_stream_frame(&mut socket, snapshot).await,
            None => false,
        };
    if !snapshot_sent {
        let _ = state // best-effort: socket already broken
            .api
            .detach_attachment_as(&principal, &client_id, &session, attachment_id)
            .await;
        release_attach_layout(&state, &ctx, &client_id, &session, admission_id).await;
        return;
    }
    let mut gate = UpstreamGate::default();
    let mut liveness = (!ctx.is_local()).then(super::http_liveness::LivenessClock::new);
    let heard = liveness
        .as_ref()
        .map(super::http_liveness::LivenessClock::heard_flag);
    let mut frames = reply.frames;
    let mut watch = PairingWatch::new(&*state.api, &ctx);
    let mut reauth = ReauthCache::default();
    reauth.record_success();
    loop {
        let input_ack_deadline = gate.input_ack_deadline;
        tokio::select! {
            () = watch.changed() => {
                if !reauth.still_authorised(&state.store, &ctx, now_ms(), state.device_token_max_secs) {
                    close_revoked_socket(&mut socket).await;
                    break;
                }
            }
            alive = super::http_liveness::next_remote_tick(&mut liveness) => {
                if alive == Some(false) {
                    // A revoked credential is told why (policy close) even when
                    // the liveness check fires first; the write is bounded.
                    if !pairing_is_live(&state, &ctx).await {
                        close_revoked_socket(&mut socket).await;
                    }
                    // Drop the half-open socket now; a close-frame write could itself block.
                    break;
                }
                if alive != Some(true) {
                    continue;
                }
                if !send_stream_frame(&mut socket, Message::Ping(Default::default())).await {
                    break;
                }
            }
            () = async {
                if let Some(deadline) = input_ack_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if gate.input_ack.is_some() => {
                gate.input_ack_deadline = None;
                if let Some(seq) = gate.input_ack.take()
                    && !send_stream_frame(
                        &mut socket,
                        Message::Binary(EventFrame::InputAck { seq }.encode().into()),
                    ).await
                {
                    break;
                }
            }
            frame = frames.recv() => match frame {
                Some(f) => {
                    if let Some(message) = wire_message(&f)
                        && !send_stream_frame(&mut socket, message).await
                    {
                        break;
                    }
                }
                None => break, // session ended / daemon dropped the subscriber
            },
            msg = socket.next() => {
                if msg.is_some()
                    && let Some(heard) = &heard
                {
                    heard.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                let upstream = match msg {
                    Some(Ok(Message::Text(text))) => attach_upstream_from_text(&text),
                    // Raw binary from the client = stdin bytes (the CLI's path).
                    Some(Ok(Message::Binary(bytes))) => Some(AttachUpstream::Input { bytes: bytes.to_vec(), seq: None }),
                    Some(Ok(_)) => None, // ping/pong handled by axum
                    Some(Err(_)) | None => break, // client gone
                };
                if let Some(upstream) = upstream
                    && apply_attach_upstream(
                        &mut socket,
                        &state,
                        &ctx,
                        &mut gate,
                        &AttachPeer {
                            principal: &principal,
                            client_id: &client_id,
                            session: &session,
                            observer: q.observer,
                            acknowledge_input,
                        },
                        upstream,
                    )
                    .await
                        == UpstreamOutcome::Stop
                {
                    break;
                }
            }
        }
    }
    let _ = state // best-effort: detach on the way out; nothing to surface to a closing socket
        .api
        .detach_attachment_as(&principal, &client_id, &session, attachment_id)
        .await;
    release_attach_layout(&state, &ctx, &client_id, &session, admission_id).await;
}

/// Release an interactive attach's layout admission; an observer holds none.
async fn release_attach_layout(
    state: &ControlState,
    ctx: &AuthCtx,
    client_id: &str,
    session: &str,
    admission_id: Option<u64>,
) {
    if let Some(admission_id) = admission_id {
        let _ = state
            .api
            .release_layout(ctx, client_id, session, admission_id)
            .await; // best-effort: the attach is already ending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt as _;

    /// The event-stream connection cap exempts the local OWNER only: an
    /// in-process dispatch admitted for a remote sender counts against it.
    #[test]
    fn the_event_stream_cap_exempts_the_owner_but_not_an_admitted_caller() {
        let metrics = EventStreamMetrics::default();
        let admitted = AuthCtx::admitted("sessions.list");
        let held: Vec<_> = (0..EVENT_STREAM_CONNECTION_CAP)
            .map(|_| metrics.try_admit(&admitted).expect("under the cap"))
            .collect();
        assert!(metrics.try_admit(&admitted).is_none(), "at the cap");
        assert!(
            metrics.try_admit(&AuthCtx::local_admin()).is_some(),
            "the owner is exempt"
        );
        assert_eq!(metrics.rejected(), 1);
        drop(held);
        assert!(metrics.try_admit(&admitted).is_some());
    }

    /// THE-4630: the Iroh listener's copy of the TCP state gains one Host name
    /// and nothing else.
    #[test]
    fn a_sibling_listener_host_keeps_pairing_admission_and_origin_checks() {
        const NATIVE: &str = "thegn-iroh";
        let tcp = EventStreamMetrics::with_host_policy(HostPolicy::default());
        let sibling = tcp.admitting_host(NATIVE);

        // One credential store, one limiter: TCP redeems use up the sibling's.
        let held: Vec<_> = (0..PAIR_REDEEM_CONCURRENCY)
            .map(|_| tcp.admit_pair_redeem().expect("under the cap"))
            .collect();
        assert!(sibling.admit_pair_redeem().is_none(), "a second limiter");
        drop(held);
        assert!(sibling.admit_pair_redeem().is_some());

        let policy = sibling.host_policy().expect("the policy is kept");
        assert!(policy.allows(Some(NATIVE)));
        assert!(!policy.allows(Some("evil.example")));
        // A rebound page agrees with its own Host, so only the policy stops it.
        let page = Some("http://evil.example");
        for host in ["evil.example", NATIVE] {
            assert!(
                !origin_allowed(page, Some(host), &[], Some(policy)),
                "{host}"
            );
        }

        let original = tcp.host_policy().expect("the TCP policy");
        assert!(!original.allows(Some(NATIVE)), "TCP does not gain the name");
        let open = EventStreamMetrics::default().admitting_host(NATIVE);
        assert!(open.host_policy().is_none(), "no policy stays no policy");
    }

    #[test]
    fn pair_limiter_allows_burst_then_refuses() {
        let l = PairLimiter::default();
        let t0 = l.bucket.lock().unwrap().last;
        for _ in 0..20 {
            assert!(l.take_token_at(t0));
        }
        assert!(!l.take_token_at(t0));
    }

    #[test]
    fn pair_limiter_refills_at_rate() {
        let l = PairLimiter::default();
        let t0 = l.bucket.lock().unwrap().last;
        for _ in 0..20 {
            assert!(l.take_token_at(t0));
        }
        let t1 = t0 + std::time::Duration::from_millis(150);
        assert!(l.take_token_at(t1));
        assert!(!l.take_token_at(t1));
        let t2 = t1 + std::time::Duration::from_secs(10);
        let granted = (0..40).filter(|_| l.take_token_at(t2)).count();
        assert_eq!(granted, 20, "refill is capped at the burst");
    }

    #[test]
    fn pair_limiter_caps_concurrency() {
        let l = PairLimiter::default();
        let a = l.try_admit().expect("first permit");
        let _b = l.try_admit().expect("second permit");
        assert!(l.try_admit().is_none(), "third concurrent redeem refused");
        assert!(
            (l.bucket.lock().unwrap().tokens - 18.0).abs() < 0.5,
            "a concurrency refusal must not spend a token"
        );
        drop(a);
        assert!(l.try_admit().is_some());
    }

    #[test]
    fn resize_keep_overrides_the_attach_geometry() {
        let q = |rows, cols, resize: Option<&str>| AttachQuery {
            client_id: "c".into(),
            caps: None,
            observer: false,
            rows,
            cols,
            resize: resize.map(str::to_owned),
            history: true,
        };
        let plain = q(Some(40), Some(120), None);
        assert_eq!((attach_rows(&plain), attach_cols(&plain)), (40, 120));
        let keep = q(Some(40), Some(120), Some("keep"));
        assert_eq!((attach_rows(&keep), attach_cols(&keep)), (0, 0));
        let other = q(Some(40), Some(120), Some("later"));
        assert_eq!((attach_rows(&other), attach_cols(&other)), (40, 120));
        let bare = q(None, None, None);
        assert_eq!((attach_rows(&bare), attach_cols(&bare)), (24, 80));
    }

    #[test]
    fn attach_input_sequence_is_additive() {
        assert_eq!(
            attach_upstream_from_text(r#"{"type":"input","b64":"eQ==","seq":7}"#),
            Some(AttachUpstream::Input {
                bytes: b"y".to_vec(),
                seq: Some(7),
            })
        );
        assert_eq!(
            attach_upstream_from_text(r#"{"type":"input","b64":"eQ=="}"#),
            Some(AttachUpstream::Input {
                bytes: b"y".to_vec(),
                seq: None,
            })
        );
    }

    #[test]
    fn attach_input_ack_coalesces_to_highest_sequence_per_50ms_window() {
        let start = tokio::time::Instant::now();
        let mut gate = UpstreamGate::default();
        queue_input_ack(&mut gate, 3, start);
        queue_input_ack(&mut gate, 8, start + std::time::Duration::from_millis(20));
        assert_eq!(gate.input_ack, Some(8));
        assert_eq!(
            gate.input_ack_deadline,
            Some(start + std::time::Duration::from_millis(50))
        );
    }

    #[test]
    fn attach_input_frames_are_capped_at_64_kib() {
        assert!(attach_input_allowed(MAX_ATTACH_INPUT_BYTES));
        assert!(!attach_input_allowed(MAX_ATTACH_INPUT_BYTES + 1));
    }

    #[tokio::test]
    async fn outer_host_policy_covers_routes_merged_after_the_control_router() {
        let app = apply_host_policy(
            Router::new().route("/grpc", axum::routing::get(|| async { "ok" })),
            HostPolicy::new(["daemon.example".to_string()]),
        );
        let refused = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("http://evil.example/grpc")
                    .header(header::HOST, "evil.example")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::MISDIRECTED_REQUEST);
        let allowed = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("http://daemon.example/grpc")
                    .header(header::HOST, "daemon.example")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(allowed.status(), StatusCode::OK);
    }

    #[test]
    fn wire_message_drops_an_oversized_frame_instead_of_sending_it() {
        // THE-3357: an over-cap frame on the wire makes every receiving decoder
        // fail `PayloadTooLarge` and disconnect; the sender must drop it.
        let oversized = EventFrame::Activity {
            json: "x".repeat(thegn_core::control_wire::MAX_WIRE_PAYLOAD + 1),
        };
        assert!(wire_message(&oversized).is_none());
        let ok = EventFrame::Activity { json: "{}".into() };
        match wire_message(&ok) {
            Some(Message::Binary(bytes)) => assert_eq!(&bytes[..], &ok.encode()[..]),
            other => panic!("expected a binary frame, got {other:?}"),
        }
    }

    #[test]
    fn expiry_defaults_to_15_minutes() {
        assert_eq!(expiry_ms(1_000, None), 1_000 + 15 * 60 * 1000);
    }

    #[test]
    fn expiry_honours_a_sane_ttl() {
        assert_eq!(expiry_ms(0, Some(30)), 30 * 1000);
    }

    #[test]
    fn expiry_clamps_nonpositive_ttl_up_to_one_second() {
        assert_eq!(expiry_ms(0, Some(0)), 1000);
        assert_eq!(expiry_ms(0, Some(-5)), 1000);
    }

    #[test]
    fn expiry_does_not_overflow_on_adversarial_ttl() {
        // ttl_secs above i64::MAX/1000 would overflow the *1000 multiply
        // (panic in debug, wrap to a negative already-expired stamp in
        // release) without the clamp. Clamped to one year, the result stays a
        // sane future stamp and the saturating add never wraps.
        let one_year_ms = 60 * 60 * 24 * 365 * 1000;
        assert_eq!(expiry_ms(0, Some(i64::MAX)), one_year_ms);
        assert_eq!(expiry_ms(0, Some(10i64.pow(18))), one_year_ms);
        // Even at the max `now`, the add saturates instead of overflowing.
        assert_eq!(expiry_ms(i64::MAX, Some(i64::MAX)), i64::MAX);
        // The stamp is always strictly in the future (never already-expired).
        assert!(expiry_ms(1_000_000, Some(i64::MAX)) > 1_000_000);
    }
}

#[cfg(test)]
mod stream_revocation_tests {
    use super::*;

    #[test]
    fn synthetic_local_admin_does_not_match_pairing_revocation_frames() {
        let frame = EventFrame::Pairing {
            pairing_id: "local".into(),
            label: String::new(),
            scope: String::new(),
            state: PairingState::Revoked,
        };
        assert!(!is_pairing_revocation(&frame, &AuthCtx::local_admin()));
    }
}
