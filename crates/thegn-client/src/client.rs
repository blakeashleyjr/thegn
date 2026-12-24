//! The request/response half of the client, and stream construction.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use thegn_proto::control_dto::{CiRunsReply, GitStatusReply, PrStatusReply};
use thegn_proto::control_dto::OpenSpec;
use thegn_proto::control_wire::FeedFilter;
use thegn_proto::open_fields::{OpenField, OpenSpecSecurity, check_honoured};
use thegn_proto::view::{TopicId, ViewReply};

use crate::api::{self, ApiRequest};
use crate::backoff::ReconnectPolicy;
use crate::dto::{
    AttachKind, DetachBody, InputBody, ResizeBody, SessionInfo, SessionRoster, WorktreeList,
};
use crate::error::ClientError;
use crate::http::{error_for, escape};
use crate::stream::{LiveStream, StreamTarget};
use crate::transport::{HttpRequest, Transport};
use crate::views::ViewStream;

/// Per-request controls for [`Client::call_json_with`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallOptions {
    /// Override the platform transport's request timeout.
    pub timeout: Option<std::time::Duration>,
    /// Send an `Idempotency-Key` header. Server-side deduplication depends on
    /// the daemon route supporting idempotency keys.
    pub idempotency_key: Option<String>,
}

/// POST routes whose capability needs only the `read` scope: they carry a body
/// but change nothing that matters (a minted WebSocket ticket is single-use and
/// a retry just mints another), so a timeout on one is a plain timeout. Pinned
/// against the daemon's route table and scope policy by
/// `tests/mutating_classification.rs`.
const READ_ONLY_POSTS: &[&str] = &[
    "/v1/search/query",
    "/v1/automations/test",
    // `preview.fetch` is audited and needs write on main: a timeout on it is
    // an unknown outcome, so it is not listed here.
    "/v1/auth/ws-ticket",
    // The Lead tool surface's read-scoped POSTs (overview, notification and
    // approval listings, run history, producer status, a profile's env).
    "/v1/overview",
    "/v1/producers/status",
    "/v1/notifications/list",
    "/v1/automations/runs",
    "/v1/approvals/list",
    "/v1/mcp_proxy/profile_env",
    // Main's read-scoped cloud worker reads.
    "/v1/workers/list",
    "/v1/workers/status",
    "/v1/workers/transcript",
    // `placement.inspect` is a read-scoped dry run of the placement planner.
    "/v1/placement/inspect",
];

/// Whether `method` + `path` is a request that may change daemon state, so a
/// timeout leaves its outcome unknown ([`ClientError::OutcomeUnknown`]).
pub fn is_mutating_request(method: &str, path: &str) -> bool {
    if !matches!(method, "POST" | "PUT" | "PATCH" | "DELETE") {
        return false;
    }
    let route = path.split('?').next().unwrap_or(path);
    if READ_ONLY_POSTS.contains(&route) {
        return false;
    }
    let segments: Vec<_> = route.split('/').collect();
    !(segments.len() == 5
        && segments[1] == "v1"
        && segments[2] == "sessions"
        && segments[4] == "wait")
}

/// Where the daemon listens and how to authenticate to it.
#[derive(Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// The local daemon's unix socket; the daemon authenticates the peer's
    /// uid, so no token is sent.
    Unix(PathBuf),
    /// The local daemon's Windows named pipe. Like [`Self::Unix`], the host
    /// authenticates the local peer and no token is sent.
    Pipe(String),
    /// A `thegn serve` listener (`host:port`); every request carries the
    /// bearer token.
    Tcp { addr: String, token: String },
    /// A `thegn serve` listener named by a web origin (`http://host:port` or
    /// `https://host[:port]`, normalised by [`Endpoint::web`]) — the browser
    /// transport's endpoint. HTTP requests carry the bearer token; WebSockets
    /// authenticate with a fresh single-use ticket minted per connect (a
    /// browser cannot set headers on a WebSocket). An empty `token` sends no
    /// credential (only `POST /v1/pair` and `/health` accept that). Native
    /// builds accept an `http://` origin as plain TCP.
    Web { origin: String, token: String },
}

/// The local named-pipe namespace. Only this exact spelling (host `.`, the
/// `pipe` device) names a pipe on this machine.
pub const PIPE_PREFIX: &str = r"\\.\pipe\";

/// The longest pipe name Windows accepts after the namespace prefix.
const PIPE_NAME_MAX: usize = 256;

/// Check that `endpoint` is a local pipe name the daemon could have derived.
///
/// A pipe endpoint is trusted like a unix socket: no token is sent and the
/// client types into whatever answers. So the name must stay inside the local
/// pipe namespace, and a string that merely begins with `\\.\pipe\` is not
/// enough: Win32 normalises `..` and `/` in `\\.\` device paths, so
/// `\\.\pipe\..\UNC\host\pipe\x` would reach a *remote* SMB pipe (and start
/// NTLM authentication to that host). Accepted:
///
/// * the literal local prefix `\\.\pipe\` (a remote host, or another device,
///   is refused);
/// * a name of at most 256 characters, made only of ASCII letters, digits,
///   `-`, `_` and `.`, so no `\`, `/`, `:`, NUL or space;
/// * no `..`, and no trailing `.` (Win32 strips trailing dots);
/// * the `thegn-` prefix every name the daemon derives carries
///   (`thegn-v2-<hex>`, see `thegn_svc::ipc::pipe_name_for_path`).
///
/// The reasons are for a human; they never include the token (there is none).
pub fn validate_pipe_name(endpoint: &str) -> Result<(), &'static str> {
    let Some(name) = endpoint.strip_prefix(PIPE_PREFIX) else {
        return Err("a named pipe must be \\\\.\\pipe\\<name> (local host `.` only)");
    };
    if name.is_empty() || name.len() > PIPE_NAME_MAX {
        return Err("the pipe name is empty or longer than 256 characters");
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err("the pipe name may hold only letters, digits, '-', '_' and '.'");
    }
    if name.contains("..") || name.ends_with('.') {
        return Err("the pipe name may not contain '..' or end in '.'");
    }
    if !name.starts_with("thegn-") {
        return Err("the pipe name must start with `thegn-`, as the daemon's does");
    }
    Ok(())
}

impl Endpoint {
    /// A local named-pipe endpoint, refused unless [`validate_pipe_name`]
    /// accepts it.
    pub fn pipe(name: &str) -> Result<Self, ClientError> {
        validate_pipe_name(name)
            .map(|()| Self::Pipe(name.to_owned()))
            .map_err(|why| ClientError::Connect(format!("refusing pipe endpoint {name:?}: {why}")))
    }
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unix(path) => f.debug_tuple("Unix").field(path).finish(),
            Self::Pipe(name) => f.debug_tuple("Pipe").field(name).finish(),
            Self::Tcp { addr, .. } => f
                .debug_struct("Tcp")
                .field("addr", addr)
                .field("token", &"[REDACTED]")
                .finish(),
            Self::Web { origin, .. } => f
                .debug_struct("Web")
                .field("origin", origin)
                .field("token", &"[REDACTED]")
                .finish(),
        }
    }
}

/// A control-plane client. Cheap to clone; clones share the transport.
#[derive(Clone)]
pub struct Client {
    transport: Arc<dyn Transport>,
    policy: ReconnectPolicy,
    client_prefix: String,
    next_client: Arc<AtomicU64>,
}

impl Client {
    /// A client over `transport`.
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        Self {
            transport,
            policy: ReconnectPolicy::default(),
            client_prefix: crate::platform::client_id_prefix(),
            next_client: Arc::new(AtomicU64::new(1)),
        }
    }

    /// A client over the platform's default transport for `endpoint`.
    pub fn connect(endpoint: Endpoint) -> Result<Self, ClientError> {
        Ok(Self::new(crate::platform::default_transport(endpoint)?))
    }

    /// [`Self::connect`] with the caller's [`crate::TransportOptions`].
    pub fn connect_with(
        endpoint: Endpoint,
        options: crate::TransportOptions,
    ) -> Result<Self, ClientError> {
        Ok(Self::new(crate::platform::default_transport_with(
            endpoint, options,
        )?))
    }

    /// Replace the reconnect policy for streams opened from now on.
    #[must_use]
    pub fn with_reconnect(mut self, policy: ReconnectPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn reconnect_policy(&self) -> ReconnectPolicy {
        self.policy
    }

    /// A fresh attach client id, unique within this process.
    fn client_id(&self) -> String {
        let n = self.next_client.fetch_add(1, Ordering::Relaxed);
        format!("{}-{n}", self.client_prefix)
    }

    /// Create a key for one logical mutation. Keep the key with the request
    /// if the same operation is replayed.
    pub fn new_idempotency_key() -> Result<String, ClientError> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|_| {
            ClientError::InvalidRequestOption("could not generate an idempotency key")
        })?;
        Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
    }

    async fn call<B: Serialize>(
        &self,
        method: &'static str,
        path: String,
        body: Option<&B>,
    ) -> Result<Vec<u8>, ClientError> {
        self.call_with(method, path, body, CallOptions::default())
            .await
    }

    async fn call_typed<T: DeserializeOwned>(
        &self,
        method: &'static str,
        path: String,
    ) -> Result<T, ClientError> {
        let bytes = self.call::<()>(method, path, None).await?;
        serde_json::from_slice(&bytes)
            .map_err(|error| ClientError::InvalidResponse(format!("response body: {error}")))
    }

    async fn call_with<B: Serialize>(
        &self,
        method: &'static str,
        path: String,
        body: Option<&B>,
        options: CallOptions,
    ) -> Result<Vec<u8>, ClientError> {
        let body = body
            .map(serde_json::to_vec)
            .transpose()
            .map_err(|e| ClientError::InvalidResponse(format!("request body: {e}")))?;
        let capability = path.clone();
        let mutating = is_mutating_request(method, &path);
        let resp = self
            .transport
            .request(HttpRequest {
                method,
                path,
                body,
                timeout: options.timeout,
                idempotency_key: options.idempotency_key,
            })
            .await
            .map_err(|error| match error {
                ClientError::RequestTimeout { .. } if mutating => {
                    ClientError::OutcomeUnknown { capability }
                }
                other => other,
            })?;
        if (200..300).contains(&resp.status) {
            Ok(resp.body)
        } else {
            Err(error_for(&resp))
        }
    }

    /// `GET /v1/sessions`.
    pub async fn list_sessions(&self) -> Result<Vec<SessionInfo>, ClientError> {
        let body = self.call::<()>("GET", "/v1/sessions".into(), None).await?;
        let roster: SessionRoster = serde_json::from_slice(&body)
            .map_err(|e| ClientError::InvalidResponse(format!("session roster: {e}")))?;
        Ok(roster.sessions)
    }

    /// `POST /v1/sessions/{session}/input` — raw bytes, outside any attach.
    pub async fn send_input(&self, session: &str, bytes: &[u8]) -> Result<(), ClientError> {
        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        self.call(
            "POST",
            format!("/v1/sessions/{}/input", escape(session)),
            Some(&InputBody { b64: &b64 }),
        )
        .await
        .map(drop)
    }

    /// `POST /v1/sessions/{session}/resize`.
    pub async fn resize(&self, session: &str, rows: u16, cols: u16) -> Result<(), ClientError> {
        self.call(
            "POST",
            format!("/v1/sessions/{}/resize", escape(session)),
            Some(&ResizeBody { rows, cols }),
        )
        .await
        .map(drop)
    }

    /// `POST /v1/sessions/{session}/detach` for `client_id`. A
    /// [`LiveStream`] detaches itself on [`LiveStream::detach`]; this is for
    /// clearing a subscription whose connection is gone.
    pub async fn detach(&self, session: &str, client_id: &str) -> Result<(), ClientError> {
        self.call(
            "POST",
            format!("/v1/sessions/{}/detach", escape(session)),
            Some(&DetachBody { client_id }),
        )
        .await
        .map(drop)
    }

    /// Attach to `session`. Resolves once the daemon has greeted, so a refusal
    /// or a version mismatch surfaces here; the returned stream yields that
    /// `Hello` first, then the snapshot and deltas.
    pub async fn attach(
        &self,
        session: &str,
        kind: AttachKind,
        rows: u16,
        cols: u16,
    ) -> Result<LiveStream, ClientError> {
        let target = StreamTarget::Attach {
            session: session.to_owned(),
            client_id: self.client_id(),
            kind,
            rows,
            cols,
        };
        LiveStream::open(self.transport.clone(), target, self.policy).await
    }

    /// One control API call answering JSON: `method` + `path` (with any query
    /// string already escaped) and an optional JSON body. For routes without a
    /// typed helper; non-2xx statuses come back as [`ClientError::Http`].
    pub async fn call_json(
        &self,
        method: &'static str,
        path: String,
        body: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value, ClientError> {
        self.call_json_with(method, path, body, CallOptions::default())
            .await
    }

    /// Like [`Self::call_json`], with a per-call timeout and optional
    /// idempotency key. A timed-out mutating request returns
    /// [`ClientError::OutcomeUnknown`]: the daemon may have completed it.
    pub async fn call_json_with(
        &self,
        method: &'static str,
        path: String,
        body: Option<&serde_json::Value>,
        options: CallOptions,
    ) -> Result<serde_json::Value, ClientError> {
        if options
            .idempotency_key
            .as_ref()
            .is_some_and(|key| key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()))
        {
            return Err(ClientError::InvalidRequestOption(
                "idempotency key must contain printable ASCII",
            ));
        }
        // The daemon-skew rule: a `sessions.open` carrying a security field
        // the daemon does not acknowledge is refused, whichever door sent it.
        // A body that is not an `OpenSpec` is one the daemon rejects too.
        let sent = match body {
            Some(body) if method == "POST" && path == "/v1/sessions" => OpenSpec::deserialize(body)
                .map(|spec| spec.security_fields())
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        let bytes = self.call_with(method, path, body, options).await?;
        let reply = if bytes.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .map_err(|e| ClientError::InvalidResponse(format!("response body: {e}")))?
        };
        if !sent.is_empty() {
            self.refuse_on_skew(&sent, &reply).await?;
        }
        Ok(reply)
    }

    /// Accept an open reply that acknowledges every field in `sent`; otherwise
    /// kill the session it opened and refuse.
    async fn refuse_on_skew(
        &self,
        sent: &[OpenField],
        reply: &serde_json::Value,
    ) -> Result<(), ClientError> {
        let honoured: Vec<String> = reply
            .get("honoured")
            .and_then(|value| Vec::<String>::deserialize(value).ok())
            .unwrap_or_default();
        let Err(skew) = check_honoured(sent, &honoured) else {
            return Ok(());
        };
        if let Some(id) = reply.get("id").and_then(serde_json::Value::as_str) {
            // best-effort: the refusal stands whether or not the kill lands.
            let _killed = self.kill_session(id).await;
        }
        Err(ClientError::DaemonSkew(skew))
    }

    /// Send a request built by [`crate::api`] and decode its answer.
    pub async fn send<R: DeserializeOwned>(
        &self,
        req: &ApiRequest<R>,
        options: CallOptions,
    ) -> Result<R, ClientError> {
        let reply = self
            .call_json_with(req.method, req.path.clone(), req.body.as_ref(), options)
            .await?;
        req.decode(reply)
    }

    /// Call any routed capability by id, untyped, under the daemon's generic
    /// routing rules: path parameters are taken from `req` by name, and the
    /// rest is the query or the JSON body as the route declares. An unknown id,
    /// a stream, or a missing or unsafe path parameter is refused before
    /// anything is sent.
    pub async fn call_cap(
        &self,
        cap: &str,
        req: &impl Serialize,
        options: CallOptions,
    ) -> Result<serde_json::Value, ClientError> {
        self.send(&api::build(cap, req)?, options).await
    }

    /// `GET /v1/worktrees` — every registered worktree.
    pub async fn list_worktrees(
        &self,
    ) -> Result<Vec<thegn_proto::control_dto::WorktreeInfo>, ClientError> {
        let body = self.call::<()>("GET", "/v1/worktrees".into(), None).await?;
        let list: WorktreeList = serde_json::from_slice(&body)
            .map_err(|e| ClientError::InvalidResponse(format!("worktree list: {e}")))?;
        Ok(list.worktrees)
    }

    /// `POST /v1/sessions` — open a fresh session; answers its roster row.
    /// Refused ([`ClientError::DaemonSkew`]) when the daemon did not
    /// acknowledge a security field of `spec`.
    pub async fn open_session(&self, spec: &OpenSpec) -> Result<SessionInfo, ClientError> {
        let body = serde_json::to_value(spec)
            .map_err(|e| ClientError::InvalidRequest(format!("open spec: {e}")))?;
        let reply = self
            .call_json("POST", "/v1/sessions".into(), Some(&body))
            .await?;
        SessionInfo::deserialize(reply)
            .map_err(|e| ClientError::InvalidResponse(format!("opened session: {e}")))
    }

    /// `DELETE /v1/sessions/{session}` — kill the session's process.
    pub async fn kill_session(&self, session: &str) -> Result<(), ClientError> {
        let req = api::sessions_kill(session, &())?;
        self.call::<()>(req.method, req.path, None).await.map(drop)
    }

    /// `GET /v1/git/status?worktree=…` — `{"files":[{"code","path"}…]}`.
    pub async fn git_status(&self, worktree: &str) -> Result<GitStatusReply, ClientError> {
        self.call_typed::<GitStatusReply>(
            "GET",
            format!("/v1/git/status?worktree={}", escape(worktree)),
        )
        .await
    }

    /// `GET /v1/pr/status` — `{"prs":[…]}`, the cached PR row per worktree.
    pub async fn pr_status(&self) -> Result<PrStatusReply, ClientError> {
        self.call_typed::<PrStatusReply>("GET", "/v1/pr/status".into())
            .await
    }

    /// `GET /v1/ci/runs?worktree=…&limit=…` — the cached CI run history.
    pub async fn ci_runs(
        &self,
        worktree: &str,
        limit: usize,
    ) -> Result<CiRunsReply, ClientError> {
        self.call_typed::<CiRunsReply>(
            "GET",
            format!("/v1/ci/runs?worktree={}&limit={limit}", escape(worktree)),
        )
        .await
    }

    /// Follow the observer event feed (`GET /v1/events`). Resolves once
    /// greeted. After a reconnect the stream yields a fresh `Hello`; events
    /// in the gap are lost, so a consumer re-lists on every `Hello`.
    pub async fn subscribe_events(&self, filter: &FeedFilter) -> Result<LiveStream, ClientError> {
        let target = StreamTarget::Events {
            filter: filter.clone(),
        };
        LiveStream::open(self.transport.clone(), target, self.policy).await
    }

    /// Follow view topics (`GET /v1/views`). Resolves once greeted and
    /// subscribed; the stream yields the greeting, then every topic's snapshot
    /// and changes. An empty `topics` opens the stream with nothing subscribed
    /// ([`ViewStream::subscribe`] adds topics later). Needs a daemon that
    /// advertises `views.v1`; an older one refuses the connection.
    pub async fn subscribe_views(&self, topics: &[TopicId]) -> Result<ViewStream, ClientError> {
        let target = StreamTarget::Views {
            topics: topics.to_vec(),
        };
        let live = LiveStream::open(self.transport.clone(), target, self.policy).await?;
        Ok(ViewStream::new(live))
    }

    /// `GET /v1/views/{topic}` — one topic's current body, without subscribing.
    pub async fn view(&self, topic: &TopicId) -> Result<ViewReply, ClientError> {
        let path = format!("/v1/views/{}", escape(&topic.wire()));
        let body = self.call::<()>("GET", path, None).await?;
        serde_json::from_slice(&body)
            .map_err(|e| ClientError::InvalidResponse(format!("view reply: {e}")))
    }
}

#[cfg(test)]
mod pipe_tests {
    use super::*;

    #[test]
    fn the_daemons_own_pipe_names_are_accepted() {
        for name in [
            r"\\.\pipe\thegn-v2-416b942e44eb25df62f1699da9543710",
            r"\\.\pipe\thegn-gui-fixture",
            r"\\.\pipe\thegn-0011223344556677",
            r"\\.\pipe\thegn-test-12345",
            r"\\.\pipe\thegn-a.b_c",
        ] {
            assert_eq!(validate_pipe_name(name), Ok(()), "{name}");
            assert_eq!(Endpoint::pipe(name), Ok(Endpoint::Pipe(name.to_owned())));
        }
    }

    #[test]
    fn names_that_leave_the_local_pipe_namespace_are_refused() {
        for name in [
            // Remote or other hosts, other devices, other namespaces.
            r"\\server\pipe\thegn-x",
            r"\\?\pipe\thegn-x",
            r"\\.\mailslot\thegn-x",
            r"\\.\PIPE\thegn-x",
            r"\\.\pipe",
            r"\\.\pipe\",
            r"pipe\thegn-x",
            "thegn-x",
            "/tmp/thegn.sock",
            "",
            // Traversal and separators (the SMB reach-through).
            r"\\.\pipe\..\UNC\host\pipe\thegn-x",
            r"\\.\pipe\thegn-..\x",
            r"\\.\pipe\thegn-a..b",
            r"\\.\pipe\thegn-x\y",
            r"\\.\pipe\thegn-x/y",
            r"\\.\pipe\../thegn-x",
            r"\\.\pipe\thegn-x.",
            // Other characters.
            r"\\.\pipe\thegn-x y",
            "\\\\.\\pipe\\thegn-x\0",
            r"\\.\pipe\thegn-x:stream",
            // Not the daemon's prefix.
            r"\\.\pipe\other-x",
            r"\\.\pipe\Thegn-x",
            r"\\.\pipe\thegn",
        ] {
            assert!(validate_pipe_name(name).is_err(), "accepted {name:?}");
            assert!(
                matches!(Endpoint::pipe(name), Err(ClientError::Connect(_))),
                "{name:?}"
            );
        }
        let long = format!(r"\\.\pipe\thegn-{}", "a".repeat(256));
        assert!(validate_pipe_name(&long).is_err());
    }
}
