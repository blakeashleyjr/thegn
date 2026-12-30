//! The frontend's one handle on the control API.
//!
//! **The rule: frontend code reaches the service only through
//! [`ControlHandle`].** The compositor, the graphical client's host and the CLI
//! verbs hold a handle and call typed methods on it; they do not import
//! `crate::daemon::` (a ratchet, `test/daemon-import-ratchet.txt`, pins the
//! files that still do and only shrinks), open the database, run git or call a
//! forge on their own behalf. See `docs/ARCHITECTURE.md` ("ControlHandle") and
//! `openspec/changes/add-native-client/api-bypass-inventory.md` §7.
//!
//! Two transports sit behind the same methods:
//!
//! - **Socket** — a daemon, over its unix socket or (remote) TCP/HTTP origin
//!   with a token, through the existing [`ControlClient`].
//! - **In-process** — `[daemon] enabled = false`: the same
//!   [`DaemonService`](crate::daemon::service::DaemonService) hosted in this
//!   process and called directly as the local admin, audited like a socket
//!   local-admin call (see [`in_process`]).
//!
//! Nothing above this module branches on which one it holds. The parity suite
//! (`parity_tests`) runs one script of calls against both and requires equal
//! results and equal frames.
//!
//! **Streams** (an attach, the event feed, the view stream) are one type,
//! [`ControlStream`], on either transport: frames plus a wake. They share one
//! state machine ([`thegn_proto::attach_stream`]) and wake the frontend's loop
//! ([`thegn_ui_core::Waker`]) only when a frame is actually queued.
//!
//! **Idle.** An in-process service with no subscriber and no call runs no task,
//! no timer and no watcher, and makes no forge call: constructing a handle
//! spawns nothing (`idle_tests`). The control socket is bound lazily, on the
//! first session open.
//!
//! **Callers.** The terminal UI is the one process that hosts a service or starts
//! the daemon ([`open_for_tui`]); a command-line verb uses only a service that is
//! already running and otherwise fails naming the fix ([`open_for_cli`]), so a
//! CLI invocation can never report on a private, empty service (`select`).
//!
//! **Calling from the loop.** The event loop never awaits: it issues calls
//! through [`loop_adapter::Driver`] and drains completions on its waker.
//! **Version skew** is [`ControlHandle::skew`].
//!
//! Adding a verb means one method here with an arm per transport, a row in the
//! parity script, and — in-process — the [`Verb`] it is authorised and audited
//! as. The method set below is the slice-1 core; later migration slices extend
//! it as their zone moves.
// Nothing outside this module's tests consumes the handle yet; each migration
// slice (api-bypass-inventory §8) starts using it and the allowance goes.
#![allow(dead_code, unused_imports)]

mod in_process;
pub(crate) mod loop_adapter;
mod select;
mod skew;
mod startup;
mod stream;

#[cfg(test)]
mod fixture;
#[cfg(test)]
mod host_tests;
#[cfg(test)]
mod idle_tests;
#[cfg(test)]
mod parity_tests;

use std::future::Future;
use std::sync::Arc;

use thegn_core::control::{Verb, required_attach_scope};
use thegn_core::control_wire::{EventFrame, FeedFilter};
use thegn_core::view::{TopicId, ViewReply};
use thegn_proto::attach_stream::StreamState;
use thegn_svc::control::client::{ControlAddr, ControlClient, ControlRequestError};
use thegn_svc::control::{
    AttachKind, BindingSetReq, BindingsQuery, BindingsReply, CiCancelReply, CiCancelReq,
    CiRerunReply, CiRerunReq, CiTriggerReply, CiTriggerReq, ControlError, ControlErrorCode,
    GitDiffQuery, GitDiffReply, GitDiscardReply, GitDiscardReq, GitStageLinesReply,
    GitStageLinesReq, GitSyncReply, GitSyncReq, GitUnstageReply, GitUnstageReq, InfoQuery,
    InfoReply, LaunchCatalogReply, LaunchOpenReply, LaunchOpenReq, NotifyMarkAllReadReq,
    NotifyMarkReadReq, OpenSpec, PlacementInspectQuery, PlacementInspectReply, PoolTargetReply,
    PoolTargetReq, PrQueueAddReply, PrQueueAddReq, PrQueueListReply, PrQueueRefreshReply,
    PrQueueRefreshReq, SessionInfo, SidebarReorderReq, WaitCondition, WaitOutcome, WorkspaceAddReq,
    WorkspaceInfo, WorkspaceRemoveReply, WorkspaceRemoveReq, WorktreeInfo, WorktreeRemoveReply,
    WorktreeRemoveReq, WorktreeRenameReq,
};
use thegn_ui_core::Waker;

use in_process::InProcessHost;
pub(crate) use in_process::Producer;
pub(crate) use select::{
    Caller, ConnectInputs, SelectError, SelectInputs, TransportChoice, connect_target,
    resolve_connect, select_transport,
};
pub(crate) use skew::{
    RESTART_FEATURES, Skew, VIEW_FEATURE_SERVER_VERSION, remote_feature_refusal, skew_policy,
};
pub(crate) use startup::{
    ambient_connect_inputs, install_connect_selection, installed_connect_selection, open_for_cli,
    open_for_cli_local, open_for_tui, open_for_tui_with_inputs, resolve_ambient_connect,
};
#[cfg(test)]
pub(crate) use stream::ended_socket_views;
pub(crate) use stream::{
    ControlStream, Next, Refused, Role, StreamCommand, StreamControl, StreamEnded,
};

pub(crate) use crate::daemon::in_process::InProcessSeed;

/// Which transport a handle is on. For diagnostics and tests; frontend logic
/// must not branch on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransportKind {
    /// The service is hosted in this process.
    InProcess,
    /// The daemon on this machine's unix socket.
    LocalSocket,
    /// A remote service reached over TCP, an HTTP origin, or Iroh. Remote
    /// services must advertise every view feature the TUI requires.
    Remote,
}

/// Why a call failed.
#[derive(Debug)]
pub(crate) enum HandleError {
    /// The service answered with a typed refusal. The code is the stable,
    /// transport-independent identifier; the message is for people.
    Api {
        code: ControlErrorCode,
        message: String,
    },
    /// There was no answer to read: the connection failed, the reply was
    /// malformed, or the peer broke the protocol.
    Transport(anyhow::Error),
}

impl HandleError {
    /// The stable error code, when the service supplied one.
    pub(crate) fn code(&self) -> Option<ControlErrorCode> {
        match self {
            Self::Api { code, .. } => Some(*code),
            Self::Transport(_) => None,
        }
    }

    pub(super) fn from_control(error: ControlError) -> Self {
        Self::Api {
            code: error.code(),
            message: error.to_string(),
        }
    }

    /// Classify an error from [`ControlClient`]. A typed HTTP refusal keeps its
    /// code (falling back on the status for an older server that sends none);
    /// anything else is a transport failure.
    fn from_client(error: anyhow::Error) -> Self {
        let Some(refusal) = error.downcast_ref::<ControlRequestError>() else {
            return Self::Transport(error);
        };
        let status = refusal.status();
        let code = refusal.code().unwrap_or(match status {
            400 => ControlErrorCode::BadRequest,
            401 => ControlErrorCode::Unauthorized,
            403 => ControlErrorCode::NoScope,
            404 => ControlErrorCode::NotFound,
            409 => ControlErrorCode::Conflict,
            412 => ControlErrorCode::FailedPrecondition,
            413 => ControlErrorCode::ResourceExhausted,
            501 => ControlErrorCode::Unimplemented,
            503 => ControlErrorCode::Unavailable,
            _ => ControlErrorCode::Internal,
        });
        let shown = refusal.to_string();
        let message = shown
            .strip_suffix(&format!(" (http {status})"))
            .unwrap_or(&shown)
            .to_owned();
        Self::Api { code, message }
    }
}

impl std::fmt::Display for HandleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Api { message, .. } => f.write_str(message),
            Self::Transport(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for HandleError {}

pub(crate) type HandleResult<T> = Result<T, HandleError>;

/// One socket call of a catalog row: the route comes from the catalog's own
/// table, `null` options are dropped (they would read as the string `null` in a
/// query), and the reply is decoded into `T`.
async fn socket_call<R: serde::Serialize, T: serde::de::DeserializeOwned>(
    client: &ControlClient,
    cap: &str,
    request: &R,
) -> HandleResult<T> {
    let to_transport = |error: anyhow::Error| HandleError::Transport(error);
    let serde_json::Value::Object(mut params) =
        serde_json::to_value(request).map_err(|e| to_transport(e.into()))?
    else {
        return Err(to_transport(anyhow::anyhow!(
            "{cap}: the request is not a JSON object"
        )));
    };
    params.retain(|_, value| !value.is_null());
    let (method, path, body) = thegn_svc::control::routes::build_call(cap, params)
        .map_err(|error| to_transport(anyhow::anyhow!(error)))?;
    let value = client
        .call_raw(method, &path, body)
        .await
        .map_err(HandleError::from_client)?;
    serde_json::from_value(value).map_err(|e| to_transport(e.into()))
}

/// The refusal an in-process router dispatch answered with (`{error, code}`).
fn refusal_of(value: &serde_json::Value) -> HandleError {
    match serde_json::from_value::<thegn_svc::control::ErrorBody>(value.clone()) {
        Ok(body) => HandleError::Api {
            code: body.code,
            message: body.error,
        },
        Err(_) => HandleError::Transport(anyhow::anyhow!("the service refused the call: {value}")),
    }
}

/// One screen of a session, as a replay of ANSI bytes (see
/// [`thegn_core::term_snapshot`]). `seq` is the last output chunk folded in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PaneSnapshot {
    pub session: String,
    pub seq: u64,
    pub rows: u16,
    pub cols: u16,
    pub bytes: Vec<u8>,
}

/// What an attach asks for.
#[derive(Debug, Clone)]
pub(crate) struct AttachRequest {
    pub session: String,
    /// Names this client to the service: a reconnect under the same id
    /// replaces its earlier subscription.
    pub client_id: String,
    pub kind: AttachKind,
    pub rows: u16,
    pub cols: u16,
    /// Whether the snapshot carries the scrollback tail. A fresh emulator
    /// wants it; a reconnect re-feeding one that already holds it must not.
    pub history: bool,
}

/// The wake for a handle nobody is waiting on (a CLI verb, a test that awaits
/// frames instead).
pub(crate) struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

enum Transport {
    Socket(ControlClient),
    // Boxed: the hosted service handle is far larger than a socket client.
    InProcess(Box<InProcessHost>),
}

/// The frontend's handle on the control API. Cheap to clone; clones share one
/// connection or one hosted service.
#[derive(Clone)]
pub(crate) struct ControlHandle {
    transport: Arc<Transport>,
    waker: Arc<dyn Waker>,
    /// What the service offered in its greeting, read once per connection (see
    /// [`ControlHandle::features`]). Shared by clones, like the transport.
    features: Arc<tokio::sync::OnceCell<Vec<String>>>,
}

impl ControlHandle {
    // --- construction -------------------------------------------------------

    /// Host the service in this process. Spawns nothing; the control socket is
    /// bound on the first session open.
    pub(crate) fn in_process(seed: InProcessSeed, waker: Arc<dyn Waker>) -> Self {
        Self {
            transport: Arc::new(Transport::InProcess(Box::new(InProcessHost::new(seed)))),
            waker,
            features: Arc::default(),
        }
    }

    /// Talk to a daemon through an existing client: the local daemon found or
    /// started by `ensure_daemon`, or a remote one.
    pub(crate) fn socket(client: ControlClient, waker: Arc<dyn Waker>) -> Self {
        Self {
            transport: Arc::new(Transport::Socket(client)),
            waker,
            features: Arc::default(),
        }
    }

    /// Build the handle a [`TransportChoice`] names. The closures supply what
    /// only the caller can (the in-process seed, the local daemon's client) and
    /// run only for the choice that needs them, so nothing is opened for a
    /// transport that is not used.
    pub(crate) async fn from_choice<Seed, Local, LocalFut>(
        choice: TransportChoice,
        waker: Arc<dyn Waker>,
        seed: Seed,
        local_daemon: Local,
    ) -> HandleResult<Self>
    where
        Seed: FnOnce() -> InProcessSeed,
        Local: FnOnce() -> LocalFut,
        LocalFut: Future<Output = anyhow::Result<ControlClient>>,
    {
        match choice {
            TransportChoice::InProcess => Ok(Self::in_process(seed(), waker)),
            TransportChoice::LocalDaemon => local_daemon()
                .await
                .map(|client| Self::socket(client, waker))
                .map_err(HandleError::Transport),
            TransportChoice::Remote(addr) | TransportChoice::Existing(addr) => {
                Ok(Self::socket(ControlClient::new(addr), waker))
            }
        }
    }

    /// The same connection with a different wake for the streams it opens next.
    pub(crate) fn with_waker(&self, waker: Arc<dyn Waker>) -> Self {
        Self {
            transport: self.transport.clone(),
            waker,
            features: self.features.clone(),
        }
    }

    pub(crate) fn transport_kind(&self) -> TransportKind {
        match &*self.transport {
            Transport::InProcess(_) => TransportKind::InProcess,
            Transport::Socket(client) => match client.addr() {
                ControlAddr::Unix(_) => TransportKind::LocalSocket,
                ControlAddr::Tcp { .. } | ControlAddr::HttpOrigin { .. } => TransportKind::Remote,
                #[cfg(feature = "iroh")]
                ControlAddr::Iroh { .. } => TransportKind::Remote,
            },
        }
    }

    /// The path this handle's hosted service binds its control socket at, when
    /// the service is hosted here. It names a socket only once bound, and it is
    /// a private per-process path, never the daemon's: to decide what to export
    /// to panes use [`Self::pane_control_socket`].
    pub(crate) fn hosted_control_socket(&self) -> Option<&std::path::Path> {
        match &*self.transport {
            Transport::InProcess(host) => Some(host.socket()),
            Transport::Socket(_) => None,
        }
    }

    /// Whether the hosted control socket is bound right now. `false` for a
    /// socket transport (the daemon owns its own).
    pub(crate) async fn hosted_control_socket_bound(&self) -> bool {
        match &*self.transport {
            Transport::InProcess(host) => host.listening().await,
            Transport::Socket(_) => false,
        }
    }

    /// The path to export to panes as `THEGN_CONTROL_SOCKET`: the socket this
    /// handle's hosted service actually bound, or `None` — export nothing — when
    /// it is not bound (nothing opened yet, or the bind failed and was logged).
    /// Never a path some other service owns. `None` too over a socket transport,
    /// where the daemon exports its own.
    pub(crate) async fn pane_control_socket(&self) -> Option<std::path::PathBuf> {
        match &*self.transport {
            Transport::InProcess(host) => host.bound_socket().await,
            Transport::Socket(_) => None,
        }
    }

    /// Start the daemon's background producers named in `which` on a hosted
    /// service, each at most once, and say which started now. The single hook
    /// migration slices use so a producer has one owner per process; nothing
    /// starts a producer otherwise. A socket transport starts nothing (the
    /// daemon already runs them) and returns an empty list. Call inside the
    /// runtime.
    pub(crate) fn start_producers(&self, which: &[Producer]) -> Vec<Producer> {
        match &*self.transport {
            Transport::InProcess(host) => host.start_producers(which),
            Transport::Socket(_) => Vec::new(),
        }
    }

    /// What the service offers (`Hello.features`), for version-skew decisions.
    /// Read from the service's greeting once per connection and kept: an
    /// in-process service answers directly; over a socket the answer is
    /// `GET /v1/hello` (or, from a daemon that predates the route, the `Hello`
    /// of a short-lived event stream), so an old daemon that predates feature
    /// lists reports none. A failure is not kept, so a later call tries
    /// again.
    pub(crate) async fn features(&self) -> HandleResult<Vec<String>> {
        self.features
            .get_or_try_init(|| async {
                match &*self.transport {
                    Transport::InProcess(host) => Ok(host.features()),
                    Transport::Socket(client) => match client.hello().await {
                        Ok(hello) => Ok(hello.features),
                        // A daemon that predates `GET /v1/hello` has no such
                        // route; ask a short-lived event stream for the same
                        // greeting, as before. Any other failure is real.
                        Err(error)
                            if error
                                .downcast_ref::<ControlRequestError>()
                                .is_some_and(|refusal| refusal.status() == 404) =>
                        {
                            let mut stream = client
                                .subscribe_events_opts(&FeedFilter::default())
                                .await
                                .map_err(HandleError::from_client)?;
                            match stream.frames.recv().await {
                                Some(EventFrame::Hello(hello)) => Ok(hello.features),
                                Some(_) | None => Err(HandleError::Transport(anyhow::anyhow!(
                                    "the service did not greet with its features"
                                ))),
                            }
                        }
                        Err(error) => Err(HandleError::from_client(error)),
                    },
                }
            })
            .await
            .cloned()
    }

    /// Judge the service against what the frontend needs: [`Skew::Ok`], a list
    /// of features to do without ([`Skew::Degraded`]), or
    /// [`Skew::RestartDaemon`] when an essential one is missing, which the TUI
    /// answers with a "restart the daemon" prompt rather than empty chrome. See
    /// [`skew_policy`].
    pub(crate) async fn skew(&self, required: &[&str]) -> HandleResult<Skew> {
        Ok(skew_policy(required, &self.features().await?))
    }

    // --- reads --------------------------------------------------------------

    /// Action palette metadata and audited route classifications (`actions.list`).
    pub(crate) async fn actions(&self) -> HandleResult<thegn_svc::control::ActionsListReply> {
        match &*self.transport {
            Transport::Socket(client) => {
                socket_call::<_, thegn_svc::control::ActionsListReply>(
                    client,
                    "actions.list",
                    &serde_json::json!({}),
                )
                .await
            }
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::ActionsList, "")?;
                host.api()
                    .list_actions()
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Configured TUI launch-menu entries (`launch.catalog`).
    pub(crate) async fn launch_catalog(&self) -> HandleResult<LaunchCatalogReply> {
        match &*self.transport {
            Transport::Socket(client) => {
                socket_call(client, "launch.catalog", &serde_json::json!({})).await
            }
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::LaunchCatalog, "")?;
                host.api()
                    .launch_catalog()
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Launch a server-configured TUI picker entry by its opaque catalog id.
    pub(crate) async fn launch_open(&self, req: LaunchOpenReq) -> HandleResult<LaunchOpenReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "launch.open", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::LaunchOpen, &req.worktree)?;
                host.api()
                    .launch_open(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Invoke a palette action through the daemon's audited action router.
    pub(crate) async fn invoke_action(
        &self,
        req: thegn_svc::control::ActionInvokeReq,
    ) -> HandleResult<thegn_svc::control::ActionInvokeReply> {
        match &*self.transport {
            Transport::Socket(client) => {
                socket_call::<_, thegn_svc::control::ActionInvokeReply>(
                    client,
                    "actions.invoke",
                    &req,
                )
                .await
            }
            Transport::InProcess(host) => {
                host.authorize_action(&req)?;
                host.api()
                    .invoke_action(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Every session, live and recently finished (`sessions.list`).
    pub(crate) async fn sessions(&self) -> HandleResult<Vec<SessionInfo>> {
        match &*self.transport {
            Transport::Socket(client) => client.sessions().await.map_err(HandleError::from_client),
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::ListSessions, "")?;
                host.api()
                    .list_sessions()
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Worktrees registered with thegn (`worktrees.list`).
    pub(crate) async fn worktrees(&self) -> HandleResult<Vec<WorktreeInfo>> {
        match &*self.transport {
            Transport::Socket(client) => client.worktrees().await.map_err(HandleError::from_client),
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::ListWorktrees, "")?;
                host.api()
                    .list_worktrees()
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// A session's current screen without attaching (`sessions.snapshot`).
    pub(crate) async fn snapshot(&self, session: &str) -> HandleResult<PaneSnapshot> {
        match &*self.transport {
            Transport::Socket(client) => {
                let (seq, rows, cols, bytes) = client
                    .snapshot(session)
                    .await
                    .map_err(HandleError::from_client)?;
                Ok(PaneSnapshot {
                    session: session.to_owned(),
                    seq,
                    rows,
                    cols,
                    bytes,
                })
            }
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::Snapshot, "")?;
                match host
                    .api()
                    .snapshot(session)
                    .await
                    .map_err(HandleError::from_control)?
                {
                    EventFrame::PaneSnapshot {
                        session,
                        seq,
                        cols,
                        rows,
                        bytes,
                    } => Ok(PaneSnapshot {
                        session,
                        seq,
                        rows,
                        cols,
                        bytes,
                    }),
                    _ => Err(HandleError::from_control(ControlError::Internal(
                        anyhow::anyhow!("snapshot returned a non-snapshot frame"),
                    ))),
                }
            }
        }
    }

    /// One view topic's current body (`views.get`).
    pub(crate) async fn view_get(&self, topic: &TopicId) -> HandleResult<ViewReply> {
        match &*self.transport {
            Transport::Socket(client) => client
                .view_get(topic)
                .await
                .map_err(HandleError::from_client),
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::ViewsGet, "")?;
                host.api()
                    .view_get(topic)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Block until `session` reaches `condition`, or `timeout_ms` passes
    /// (`sessions.wait`). `None` waits forever.
    pub(crate) async fn wait(
        &self,
        session: &str,
        condition: WaitCondition,
        timeout_ms: Option<i64>,
    ) -> HandleResult<WaitOutcome> {
        match &*self.transport {
            Transport::Socket(client) => {
                let condition = serde_json::to_value(&condition)
                    .map_err(|error| HandleError::Transport(error.into()))?;
                let reply = client
                    .wait(session, condition, timeout_ms)
                    .await
                    .map_err(HandleError::from_client)?;
                serde_json::from_value(reply).map_err(|error| HandleError::Transport(error.into()))
            }
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::Wait, "")?;
                host.api()
                    .wait(session, condition, timeout_ms)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    // --- writes -------------------------------------------------------------

    /// Open a session (`sessions.open`). In-process, this is also where the
    /// control socket that `THEGN_CONTROL_SOCKET` names gets bound.
    pub(crate) async fn open(&self, spec: OpenSpec) -> HandleResult<SessionInfo> {
        match &*self.transport {
            Transport::Socket(client) => client.open(&spec).await.map_err(HandleError::from_client),
            Transport::InProcess(host) => {
                host.authorize_verb(
                    Verb::OpenSession,
                    spec.worktree.as_deref().unwrap_or_default(),
                )?;
                host.ensure_listener().await;
                host.api()
                    .open(spec)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Type into a session (`sessions.input`).
    pub(crate) async fn send_input(&self, session: &str, bytes: Vec<u8>) -> HandleResult<()> {
        match &*self.transport {
            Transport::Socket(client) => client
                .send_input(session, &bytes, false)
                .await
                .map_err(HandleError::from_client),
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::SendInput, session)?;
                host.api()
                    .send_input(session, bytes)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Resize a session's PTY (`sessions.resize`).
    pub(crate) async fn resize(&self, session: &str, rows: u16, cols: u16) -> HandleResult<()> {
        match &*self.transport {
            Transport::Socket(client) => client
                .resize(session, rows, cols)
                .await
                .map_err(HandleError::from_client),
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::Resize, session)?;
                host.api()
                    .resize(session, rows, cols)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Kill a session (`sessions.kill`). Killing one that already finished is
    /// not an error.
    pub(crate) async fn kill(&self, session: &str) -> HandleResult<()> {
        match &*self.transport {
            Transport::Socket(client) => {
                client.kill(session).await.map_err(HandleError::from_client)
            }
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::KillSession, session)?;
                host.api()
                    .kill(session)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    // --- catalog rows behind the TUI's own actions --------------------------
    //
    // One method per row, an arm per transport: a socket call resolves its route
    // from the catalog's own table (`routes::build_call`), so a handle method
    // cannot name a path the router does not serve; the in-process arm checks the
    // verb's scope and calls the same `ControlApi` method the router would.

    /// Push, pull or fetch a worktree's branch (`git.sync`).
    pub(crate) async fn git_sync(&self, req: GitSyncReq) -> HandleResult<GitSyncReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "git.sync", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::GitSync, &req.worktree)?;
                host.api()
                    .git_sync(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// A worktree's changed files, or one file's hunks (`git.diff`).
    pub(crate) async fn git_diff(&self, query: GitDiffQuery) -> HandleResult<GitDiffReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "git.diff", &query).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::GitDiff, &query.worktree)?;
                host.api()
                    .git_diff(query)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Unstage selected paths or the whole index (`git.unstage`).
    pub(crate) async fn git_unstage(&self, req: GitUnstageReq) -> HandleResult<GitUnstageReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "git.unstage", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::GitUnstage, &req.worktree)?;
                host.api()
                    .git_unstage(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Discard reviewed paths after the daemon rechecks each content hash.
    pub(crate) async fn git_discard(&self, req: GitDiscardReq) -> HandleResult<GitDiscardReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "git.discard", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::GitDiscard, &req.worktree)?;
                host.api()
                    .git_discard(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Stage or unstage selected lines after checking the reviewed diff id.
    pub(crate) async fn git_stage_lines(
        &self,
        req: GitStageLinesReq,
    ) -> HandleResult<GitStageLinesReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "git.stage_lines", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::GitStageLines, &req.worktree)?;
                host.api()
                    .git_stage_lines(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Re-run a provider CI run (`ci.rerun`).
    pub(crate) async fn ci_rerun(&self, req: CiRerunReq) -> HandleResult<CiRerunReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "ci.rerun", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::CiRerun, &req.worktree)?;
                host.api()
                    .ci_rerun(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Cancel a provider CI run (`ci.cancel`).
    pub(crate) async fn ci_cancel(&self, req: CiCancelReq) -> HandleResult<CiCancelReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "ci.cancel", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::CiCancel, &req.worktree)?;
                host.api()
                    .ci_cancel(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    pub(crate) async fn ci_trigger(&self, req: CiTriggerReq) -> HandleResult<CiTriggerReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "ci.trigger", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::CiTrigger, &req.worktree)?;
                host.api()
                    .ci_trigger(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Read the repository's PR queue and cached display facts (`pr_queue.list`).
    pub(crate) async fn pr_queue_list(&self, repo: &str) -> HandleResult<PrQueueListReply> {
        let request = serde_json::json!({ "repo": repo });
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "pr_queue.list", &request).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::PrQueueList, repo)?;
                host.api()
                    .pr_queue_list(repo)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Queue a pull request on a registered worktree's repository
    /// (`pr_queue.add`).
    pub(crate) async fn pr_queue_add(&self, req: PrQueueAddReq) -> HandleResult<PrQueueAddReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "pr_queue.add", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::PrQueueAdd, &req.worktree)?;
                host.api()
                    .pr_queue_add(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Start one refresh pass over a repository's PR queue
    /// (`pr_queue.refresh`).
    pub(crate) async fn pr_queue_refresh(
        &self,
        req: PrQueueRefreshReq,
    ) -> HandleResult<PrQueueRefreshReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "pr_queue.refresh", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::PrQueueRefresh, &req.repo)?;
                host.api()
                    .pr_queue_refresh(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// The Info report for a workspace or worktree (`info.get`). The socket is
    /// the local admin, so the whole report; in-process it is whatever the
    /// hosted authority is entitled to.
    pub(crate) async fn info_get(&self, query: InfoQuery) -> HandleResult<InfoReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "info.get", &query).await,
            Transport::InProcess(host) => {
                host.authorize_verb(
                    Verb::InfoGet,
                    query
                        .worktree
                        .as_deref()
                        .or(query.workspace.as_deref())
                        .unwrap_or_default(),
                )?;
                host.api()
                    .info_get(query, host.info_full())
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Read the fresh placement plan and last trace for one worktree.
    pub(crate) async fn placement_inspect(
        &self,
        query: PlacementInspectQuery,
    ) -> HandleResult<PlacementInspectReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "placement.inspect", &query).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::PlacementInspect, &query.worktree)?;
                host.api()
                    .placement_inspect(query)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// The bindings in effect for a worktree and their choices (`bindings.list`).
    pub(crate) async fn bindings_list(&self, query: BindingsQuery) -> HandleResult<BindingsReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "bindings.list", &query).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::BindingsList, &query.worktree)?;
                host.api()
                    .bindings_list(query)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Pin or clear an account, bundle or identity (`bindings.set`).
    pub(crate) async fn bindings_set(&self, req: BindingSetReq) -> HandleResult<BindingsReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "bindings.set", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::BindingsSet, &req.worktree)?;
                host.api()
                    .bindings_set(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Apply one confirmed account or agent-access action (`connections.act`).
    pub(crate) async fn connections_act(
        &self,
        req: thegn_svc::control::ConnectionActionReq,
    ) -> HandleResult<BindingsReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "connections.act", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::ConnectionsAct, &req.worktree)?;
                host.api()
                    .connections_act(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// The registered workspaces, in display order (`workspaces.list`).
    pub(crate) async fn workspaces(&self) -> HandleResult<Vec<WorkspaceInfo>> {
        match &*self.transport {
            Transport::Socket(client) => {
                #[derive(serde::Deserialize)]
                struct Body {
                    workspaces: Vec<WorkspaceInfo>,
                }
                let body: Body =
                    socket_call(client, "workspaces.list", &serde_json::json!({})).await?;
                Ok(body.workspaces)
            }
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::WorkspacesList, "")?;
                host.api()
                    .workspaces_list()
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Register a repository (`workspaces.add`).
    pub(crate) async fn workspace_add(&self, req: WorkspaceAddReq) -> HandleResult<WorkspaceInfo> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "workspaces.add", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::WorkspacesAdd, &req.path)?;
                host.api()
                    .workspace_add(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Forget a workspace, keeping its files (`workspaces.remove`).
    pub(crate) async fn workspace_remove(
        &self,
        req: WorkspaceRemoveReq,
    ) -> HandleResult<WorkspaceRemoveReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "workspaces.remove", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::WorkspacesRemove, &req.repo)?;
                host.api()
                    .workspace_remove(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Close or delete a worktree (`worktrees.remove`).
    pub(crate) async fn worktree_remove(
        &self,
        req: WorktreeRemoveReq,
    ) -> HandleResult<WorktreeRemoveReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "worktrees.remove", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::WorktreeRemove, &req.worktree)?;
                host.api()
                    .worktree_remove(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Rename a worktree's branch and directory (`worktrees.rename`).
    pub(crate) async fn worktree_rename(
        &self,
        req: WorktreeRenameReq,
    ) -> HandleResult<WorktreeInfo> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "worktrees.rename", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::WorktreeRename, &req.worktree)?;
                host.api()
                    .worktree_rename(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Place a sidebar row in the manual order (`sidebar.reorder`).
    pub(crate) async fn sidebar_reorder(&self, req: SidebarReorderReq) -> HandleResult<()> {
        match &*self.transport {
            Transport::Socket(client) => {
                socket_call::<_, serde_json::Value>(client, "sidebar.reorder", &req)
                    .await
                    .map(drop)
            }
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::SidebarReorder, req.target())?;
                host.api()
                    .sidebar_reorder(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Adjust a provider workspace's warm-spare target (`pool.target_adjust`).
    pub(crate) async fn pool_target_adjust(
        &self,
        req: PoolTargetReq,
    ) -> HandleResult<PoolTargetReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "pool.target_adjust", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::PoolTargetAdjust, &req.worktree)?;
                host.api()
                    .pool_target_adjust(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Start a share the service supervises (`shares.start`).
    pub(crate) async fn shares_start(
        &self,
        req: thegn_svc::control::ShareStartReq,
    ) -> HandleResult<thegn_svc::control::ShareStartReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "shares.start", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::SharesStart, &req.worktree)?;
                host.api()
                    .shares_start(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Stop the service's shares on a worktree (`shares.stop`).
    pub(crate) async fn shares_stop(
        &self,
        req: thegn_svc::control::ShareStopReq,
    ) -> HandleResult<thegn_svc::control::ShareStopReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "shares.stop", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::SharesStop, &req.worktree)?;
                host.api()
                    .shares_stop(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Forward a sandbox port from the service (`forwards.add`).
    pub(crate) async fn forwards_add(
        &self,
        req: thegn_svc::control::ForwardAddReq,
    ) -> HandleResult<thegn_svc::control::ForwardAddReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "forwards.add", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::ForwardsAdd, &req.worktree)?;
                host.api()
                    .forwards_add(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Remove one of the service's forwards (`forwards.remove`).
    pub(crate) async fn forwards_remove(
        &self,
        req: thegn_svc::control::ForwardRemoveReq,
    ) -> HandleResult<thegn_svc::control::ForwardRemoveReply> {
        match &*self.transport {
            Transport::Socket(client) => socket_call(client, "forwards.remove", &req).await,
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::ForwardsRemove, &req.worktree)?;
                host.api()
                    .forwards_remove(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Mark one notification read (`notify.mark_read`).
    pub(crate) async fn notify_mark_read(&self, id: i64) -> HandleResult<()> {
        let req = NotifyMarkReadReq { id };
        match &*self.transport {
            Transport::Socket(client) => {
                socket_call::<_, serde_json::Value>(client, "notify.mark_read", &req)
                    .await
                    .map(drop)
            }
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::NotifyMarkRead, &id.to_string())?;
                host.api()
                    .notify_mark_read(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Clear the inbox, scoped to a worktree's repository or everywhere
    /// (`notify.mark_all_read`).
    pub(crate) async fn notify_mark_all_read(&self, worktree: Option<String>) -> HandleResult<()> {
        let req = NotifyMarkAllReadReq { worktree };
        match &*self.transport {
            Transport::Socket(client) => {
                socket_call::<_, serde_json::Value>(client, "notify.mark_all_read", &req)
                    .await
                    .map(drop)
            }
            Transport::InProcess(host) => {
                host.authorize_verb(
                    Verb::NotifyMarkAllRead,
                    req.worktree.as_deref().unwrap_or_default(),
                )?;
                host.api()
                    .notify_mark_all_read(req)
                    .await
                    .map_err(HandleError::from_control)
            }
        }
    }

    /// Approve a parked pairing, publishing the `Approved` frame the streams
    /// watch (`pairings.approve`).
    pub(crate) async fn pairing_approve(&self, id: &str) -> HandleResult<()> {
        self.pairing_change("pairings.approve", Verb::ApprovePairing, id)
            .await
    }

    /// Revoke a pairing, publishing the `Revoked` frame that drops its live
    /// streams (`pairings.revoke`).
    pub(crate) async fn pairing_revoke(&self, id: &str) -> HandleResult<()> {
        self.pairing_change("pairings.revoke", Verb::RevokePairing, id)
            .await
    }

    async fn pairing_change(&self, cap: &str, verb: Verb, id: &str) -> HandleResult<()> {
        match &*self.transport {
            Transport::Socket(client) => {
                socket_call::<_, serde_json::Value>(client, cap, &serde_json::json!({ "id": id }))
                    .await
                    .map(drop)
            }
            Transport::InProcess(host) => {
                // These two are handlers over the pairing store, not `ControlApi`
                // methods: run the router's own handler, which checks the scope,
                // audits and publishes the frame.
                debug_assert!(matches!(verb, Verb::ApprovePairing | Verb::RevokePairing));
                host.require_verb(verb, id)?;
                let params = match serde_json::json!({ "id": id }) {
                    serde_json::Value::Object(params) => params,
                    _ => serde_json::Map::new(),
                };
                let (method, path, body) = thegn_svc::control::routes::build_call(cap, params)
                    .map_err(|error| HandleError::Transport(anyhow::anyhow!(error)))?;
                let (status, value) = thegn_svc::control::http::dispatch_owner(
                    host.control_state(),
                    cap,
                    method,
                    &path,
                    body,
                )
                .await;
                if status.is_success() {
                    Ok(())
                } else {
                    Err(refusal_of(&value))
                }
            }
        }
    }

    // --- streams ------------------------------------------------------------

    /// Attach to a session: `Hello`, the warm snapshot, then live deltas. The
    /// attach holds the session until the stream is dropped or closed.
    pub(crate) async fn attach(&self, request: AttachRequest) -> HandleResult<ControlStream> {
        let observer = request.kind == AttachKind::Observer;
        let role = if observer {
            Role::ObserverPane
        } else {
            Role::Pane
        };
        let state = StreamState::attach(request.session.clone());
        match &*self.transport {
            Transport::Socket(client) => {
                let stream = client
                    .attach_opts(
                        &request.session,
                        &request.client_id,
                        request.rows,
                        request.cols,
                        observer,
                        request.history,
                    )
                    .await
                    .map_err(HandleError::from_client)?;
                Ok(stream::spawn(
                    stream::Feed {
                        source: stream::Source::Frames(stream.frames),
                        sink: stream::Sink::Socket {
                            control: stream.control,
                            end: stream.end,
                        },
                        role,
                    },
                    state,
                    Vec::new(),
                    self.waker.clone(),
                ))
            }
            Transport::InProcess(host) => {
                host.authorize(
                    Verb::Attach,
                    required_attach_scope(observer),
                    &request.session,
                )?;
                // The socket transport sends `resize=keep` for a reconnect
                // (`history == false`); `0x0` is the same request in process.
                let (rows, cols) = if request.history {
                    (request.rows, request.cols)
                } else {
                    (0, 0)
                };
                let reply = host
                    .api()
                    .attach(
                        &request.client_id,
                        &request.session,
                        request.kind,
                        rows,
                        cols,
                        request.history,
                    )
                    .await
                    .map_err(HandleError::from_control)?;
                Ok(stream::spawn(
                    stream::Feed {
                        source: stream::Source::Frames(reply.frames),
                        sink: stream::Sink::Attach {
                            api: host.shared_api(),
                            session: request.session,
                            client_id: request.client_id,
                            subscription: reply.subscription,
                        },
                        role,
                    },
                    state,
                    vec![host.hello(), reply.snapshot],
                    self.waker.clone(),
                ))
            }
        }
    }

    /// The observer event feed (`events.subscribe`): activity, lease, pairing
    /// and session-list frames, never pane bytes.
    pub(crate) async fn events(&self, filter: FeedFilter) -> HandleResult<ControlStream> {
        match &*self.transport {
            Transport::Socket(client) => {
                let stream = client
                    .subscribe_events_opts(&filter)
                    .await
                    .map_err(HandleError::from_client)?;
                Ok(stream::spawn(
                    stream::Feed {
                        source: stream::Source::Frames(stream.frames),
                        sink: stream::Sink::Socket {
                            control: stream.control,
                            end: stream.end,
                        },
                        role: Role::Events,
                    },
                    StreamState::events(),
                    Vec::new(),
                    self.waker.clone(),
                ))
            }
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::Events, "")?;
                // Register before anything is yielded, so no frame between the
                // greeting and the first read is lost.
                let rx = host.api().subscribe();
                Ok(stream::spawn(
                    stream::Feed {
                        source: stream::Source::Broadcast { rx, filter },
                        sink: stream::Sink::Events,
                        role: Role::Events,
                    },
                    StreamState::events(),
                    vec![host.hello()],
                    self.waker.clone(),
                ))
            }
        }
    }

    /// The view stream (`views.subscribe`): `Hello`, then a snapshot of each
    /// topic and deltas after it. More topics are chosen with
    /// [`StreamCommand::Views`] on the stream's control.
    pub(crate) async fn views(&self, topics: &[TopicId]) -> HandleResult<ControlStream> {
        match &*self.transport {
            Transport::Socket(client) => {
                let stream = client
                    .subscribe_views(topics)
                    .await
                    .map_err(HandleError::from_client)?;
                Ok(stream::spawn(
                    stream::Feed {
                        source: stream::Source::Frames(stream.frames),
                        sink: stream::Sink::Socket {
                            control: stream.control,
                            end: stream.end,
                        },
                        role: Role::Views,
                    },
                    StreamState::views(),
                    Vec::new(),
                    self.waker.clone(),
                ))
            }
            Transport::InProcess(host) => {
                host.authorize_verb(Verb::ViewsSubscribe, "")?;
                let subscription = host
                    .api()
                    .subscribe_views()
                    .await
                    .map_err(HandleError::from_control)?;
                if !topics.is_empty() {
                    subscription.control.subscribe(topics);
                }
                Ok(stream::spawn(
                    stream::Feed {
                        source: stream::Source::Frames(subscription.frames),
                        sink: stream::Sink::Views(subscription.control),
                        role: Role::Views,
                    },
                    StreamState::views(),
                    vec![host.hello()],
                    self.waker.clone(),
                ))
            }
        }
    }

    // --- lifecycle ----------------------------------------------------------

    /// Wind this handle's service down on the way out. In-process the sessions
    /// die with the process, so they are killed and reaped here and the control
    /// socket is unbound. Over a socket this does nothing: the daemon outlives
    /// the frontend, which is the point of it.
    pub(crate) async fn shutdown(&self) {
        match &*self.transport {
            Transport::InProcess(host) => host.shutdown().await,
            Transport::Socket(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::control::Scope;

    #[test]
    fn a_typed_refusal_keeps_its_code_and_drops_the_status_suffix() {
        let refused = anyhow::Error::new(ControlRequestError::new(404, "not found: session s1"));
        let HandleError::Api { code, message } = HandleError::from_client(refused) else {
            panic!("a 404 is an API refusal");
        };
        // `ControlRequestError::new` carries no code, so the status decides.
        assert_eq!(code, ControlErrorCode::NotFound);
        assert_eq!(message, "not found: session s1");
    }

    #[test]
    fn status_is_the_fallback_code_for_an_older_server() {
        for (status, expected) in [
            (400, ControlErrorCode::BadRequest),
            (401, ControlErrorCode::Unauthorized),
            (403, ControlErrorCode::NoScope),
            (404, ControlErrorCode::NotFound),
            (409, ControlErrorCode::Conflict),
            (412, ControlErrorCode::FailedPrecondition),
            (413, ControlErrorCode::ResourceExhausted),
            (501, ControlErrorCode::Unimplemented),
            (503, ControlErrorCode::Unavailable),
            (500, ControlErrorCode::Internal),
            (418, ControlErrorCode::Internal),
        ] {
            let error =
                HandleError::from_client(anyhow::Error::new(ControlRequestError::new(status, "x")));
            assert_eq!(error.code(), Some(expected), "http {status}");
        }
    }

    #[test]
    fn anything_that_is_not_a_refusal_is_a_transport_failure() {
        let error = HandleError::from_client(anyhow::anyhow!("connection refused"));
        assert!(matches!(error, HandleError::Transport(_)));
        assert_eq!(error.code(), None);
        assert_eq!(error.to_string(), "connection refused");
    }

    #[test]
    fn an_in_process_refusal_carries_the_same_code_a_socket_would() {
        for (error, code) in [
            (
                ControlError::NotFound("x".into()),
                ControlErrorCode::NotFound,
            ),
            (
                ControlError::InvalidArgument("x".into()),
                ControlErrorCode::BadRequest,
            ),
            (
                ControlError::NoScope { need: Scope::Write },
                ControlErrorCode::NoScope,
            ),
            (
                ControlError::Conflict("x".into()),
                ControlErrorCode::Conflict,
            ),
        ] {
            let expected_message = error.to_string();
            let HandleError::Api { code: got, message } = HandleError::from_control(error) else {
                panic!("a control error is an API refusal");
            };
            assert_eq!(got, code);
            assert_eq!(message, expected_message);
        }
    }
}
