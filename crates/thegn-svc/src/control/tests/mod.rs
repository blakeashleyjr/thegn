//! Contract tests for the control API's scope enforcement — the mobile
//! companion's guarantees, proven against the real router with a recording
//! fake behind it (no sockets; `tower::ServiceExt::oneshot`).
//!
//! The load-bearing assertion shape: an under-scoped request is rejected
//! **and the API recorded zero calls** (the spec's "rejected without
//! performing the action"), not merely rejected.

mod attach;
mod audit;
mod device;
mod dispatch;
mod events;
mod fakes;
mod idempotency;
#[cfg(feature = "iroh")]
mod iroh_client;
mod issues;
mod lead;
mod pairing;
mod peer_open;
mod scopes;
mod tickets;
mod wire;
mod workers;

use fakes::{FakeApi, FixtureLinearApi, PluginsStatusApi, SplitApi};

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures_util::future::BoxFuture;
use http_body_util::BodyExt as _;
use tower::ServiceExt;

use thegn_core::control::{RouteToHostTokenBinding, ScopeSet, TokenKind};
use thegn_core::control_wire::EventFrame;
use thegn_core::db::Db;
use thegn_core::store::LeaseRow;

use super::auth;
use super::auth::tests::NoScanStore;
use super::http::{
    ControlState, dispatch_local, dispatch_owner, layout_model_matches_session,
    matching_layout_delta, router,
};
use super::{
    AttachKind, AttachReply, ControlApi, ControlResult, GitFileStatus, OpenSpec, PreviewFetchReply,
    PreviewFetchRequest, SessionInfo,
};

pub(super) struct Rig {
    pub(super) api: Arc<FakeApi>,
    pub(super) state: ControlState,
    pub(super) db: Arc<Mutex<Db>>,
}

pub(super) fn rig(local_admin: bool) -> Rig {
    rig_with(FakeApi::default(), local_admin)
}

fn state_with(
    api: Arc<FakeApi>,
    store: Arc<Mutex<dyn thegn_core::store::ControlStore + Send>>,
    local_admin: bool,
) -> ControlState {
    ControlState {
        api,
        store,
        shutdown: tokio_util::sync::CancellationToken::new(),
        local_admin,
        daemon_euid: Some(1000),
        require_approval: false,
        server_label: "test thegn".into(),
        cors_origins: Vec::new(),
        event_streams: Default::default(),
        input_idempotency: Default::default(),
        lead_listener: false,
        lead_token_ttl_secs: 0,
        device_token_idle_secs: 0,
        device_token_max_secs: 0,
    }
}

fn rig_with(api: FakeApi, local_admin: bool) -> Rig {
    let api = Arc::new(api);
    let db = Arc::new(Mutex::new(Db::open_memory().unwrap()));
    let state = state_with(api.clone(), db.clone(), local_admin);
    Rig { api, state, db }
}

/// A rig whose control store counts `pairing_for_auth` reads. The store uses
/// a peer connection to the rig's database so tests can still seed and inspect
/// rows through `r.db`.
fn counting_rig(local_admin: bool) -> (Rig, Arc<Mutex<NoScanStore>>) {
    let api = Arc::new(FakeApi::default());
    let db = Arc::new(Mutex::new(Db::open_memory().unwrap()));
    let peer = db.lock().unwrap().open_peer().unwrap();
    let store = Arc::new(Mutex::new(NoScanStore::from_db(peer)));
    let state = state_with(
        api.clone(),
        store.clone() as Arc<Mutex<dyn thegn_core::store::ControlStore + Send>>,
        local_admin,
    );
    (Rig { api, state, db }, store)
}

async fn event_server(r: &Rig) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(r.state.clone());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("ws://{addr}/v1/events"), server)
}

async fn layout_server(r: &Rig) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(r.state.clone());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (
        format!("ws://{addr}/v1/sessions/s1/layout/subscribe"),
        server,
    )
}

async fn connect_event_stream(
    url: &str,
    token: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    tokio_tungstenite::connect_async(request).await.unwrap().0
}

async fn redeem_test_code(r: &Rig, code: &str) -> (String, String) {
    let pair_request = Request::builder()
        .method("POST")
        .uri("/v1/pair")
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"code":"{code}","label":"test client"}}"#
        )))
        .unwrap();
    let response = router(r.state.clone()).oneshot(pair_request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let paired: serde_json::Value = serde_json::from_slice(&body).unwrap();
    (
        paired["token"].as_str().unwrap().to_owned(),
        paired["pairing_id"].as_str().unwrap().to_owned(),
    )
}

async fn receive_hello(
    stream: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) {
    use futures_util::StreamExt as _;
    let message = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("hello deadline")
        .expect("hello frame")
        .unwrap();
    let tokio_tungstenite::tungstenite::Message::Binary(bytes) = message else {
        panic!("expected a binary Hello frame, got {message:?}");
    };
    assert!(matches!(
        thegn_core::control_wire::EventDecoder::decode_message(&bytes),
        Ok(EventFrame::Hello(_))
    ));
}

async fn attach_server(r: &Rig) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(r.state.clone());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (
        format!("ws://{addr}/v1/sessions/s1/attach?client_id=test-client"),
        server,
    )
}

/// A served router and its bare `ws://addr` base, for tests that open more
/// than one route on it.
async fn base_server(r: &Rig) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(r.state.clone());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("ws://{addr}"), server)
}

async fn connect_attach_stream(
    url: &str,
    token: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    tokio_tungstenite::connect_async(request).await.unwrap().0
}

async fn wait_for_active(metrics: &super::http::EventStreamMetrics, expected: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while metrics.active() != expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("event stream active counter did not settle");
}

/// Mint + persist a token with `scopes`, returning the bearer string.
pub(super) fn token(rig: &Rig, scopes: &str) -> String {
    let m = auth::mint(
        TokenKind::Control,
        ScopeSet::parse(scopes),
        "test",
        None,
        None,
        1_000,
    );
    use thegn_core::store::ControlStore;
    rig.db.lock().unwrap().put_pairing(&m.row).unwrap();
    m.token
}

/// Run `request` while another thread holds the control-store mutex and a
/// timer on this executor releases it. If the request blocks the executor on
/// the mutex, the release timer can never run and the holder times out.
async fn with_store_held_by_other_thread(
    db: Arc<Mutex<Db>>,
    request: impl std::future::Future<Output = ()>,
) {
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _guard = db.lock().unwrap();
        held_tx.send(()).unwrap();
        release_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .is_ok()
    });
    held_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    let release = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let _ = release_tx.send(());
    });
    request.await;
    release.await.unwrap();
    assert!(
        holder.join().unwrap(),
        "current-thread executor could not release the deliberately held store"
    );
}

fn token_with_label(rig: &Rig, scopes: &str, label: String) -> String {
    let m = auth::mint(
        TokenKind::Control,
        ScopeSet::parse(scopes),
        &label,
        None,
        None,
        1_000,
    );
    use thegn_core::store::ControlStore;
    rig.db.lock().unwrap().put_pairing(&m.row).unwrap();
    m.token
}

async fn merge_add_for(rig: &Rig, bearer: &str, worktree: &str) -> StatusCode {
    let request = Request::builder()
        .method("POST")
        .uri("/v1/merge/add")
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({ "worktree": worktree }).to_string(),
        ))
        .unwrap();
    router(rig.state.clone())
        .oneshot(request)
        .await
        .unwrap()
        .status()
}

async fn call(rig: &Rig, method: &str, path: &str, bearer: Option<&str>) -> StatusCode {
    call_as(
        rig,
        method,
        path,
        bearer,
        Some(crate::ipc::PeerIdentity::UnixEuid(1000)),
    )
    .await
}

async fn call_as(
    rig: &Rig,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    peer: Option<crate::ipc::PeerIdentity>,
) -> StatusCode {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(t) = bearer {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let mut req = if method == "POST" {
        req.header("content-type", "application/json")
            .body(Body::from(default_body(path)))
            .unwrap()
    } else {
        req.body(Body::empty()).unwrap()
    };
    if let Some(peer) = peer {
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(crate::ipc::IpcConnectInfo {
                endpoint: "test".into(),
                peer,
            }));
    }
    router(rig.state.clone())
        .oneshot(req)
        .await
        .unwrap()
        .status()
}

async fn call_response(
    rig: &Rig,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&str>,
) -> axum::response::Response {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(t) = bearer {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let body = body.unwrap_or_else(|| default_body(path));
    let req = req
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    router(rig.state.clone()).oneshot(req).await.unwrap()
}

const DEVICE_PEER: &str = "device-peer";

async fn device_call(rig: &Rig, method: &str, path: &str, bearer: Option<&str>) -> StatusCode {
    call_as(
        rig,
        method,
        path,
        bearer,
        Some(crate::ipc::PeerIdentity::IrohEndpointId(DEVICE_PEER.into())),
    )
    .await
}

async fn device_call_response(
    rig: &Rig,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&str>,
) -> axum::response::Response {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(t) = bearer {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let body = body.unwrap_or_else(|| default_body(path));
    let mut req = req
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(crate::ipc::IpcConnectInfo {
            endpoint: "test-iroh".into(),
            peer: crate::ipc::PeerIdentity::IrohEndpointId(DEVICE_PEER.into()),
        }));
    router(rig.state.clone()).oneshot(req).await.unwrap()
}

async fn device_post_json(
    rig: &Rig,
    path: &str,
    bearer: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let response =
        device_call_response(rig, "POST", path, Some(bearer), Some(&body.to_string())).await;
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

fn device_token(rig: &Rig, label: &str, policy: Option<&str>) -> String {
    device_token_with_scopes(rig, label, "read,admin", policy)
}

fn place(rig: &Rig, id: &str, worktree: Option<&str>, agent: bool) {
    rig.api.facts.lock().unwrap().insert(
        id.to_owned(),
        super::SessionFacts {
            worktree: worktree.map(str::to_owned),
            is_agent_pane: agent,
            live: true,
        },
    );
}

fn phone_token(rig: &Rig) -> String {
    let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/wt-a"])
        .to_json()
        .unwrap();
    device_token(rig, "phone", Some(&policy))
}

fn device_token_with_scopes(rig: &Rig, label: &str, scopes: &str, policy: Option<&str>) -> String {
    use thegn_core::store::ControlStore;

    let mut minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse(scopes),
        label,
        None,
        None,
        1_000,
    );
    minted.row.device_kind = Some("phone".into());
    minted.row.device_policy = policy.map(str::to_string);
    minted.row.bound_peer = Some(DEVICE_PEER.into());
    rig.db.lock().unwrap().put_pairing(&minted.row).unwrap();
    minted.token
}

fn empty_bindings(worktree: String) -> super::BindingsReply {
    super::BindingsReply {
        worktree,
        accounts: Vec::new(),
        bundles: super::NamedBindings::default(),
        identities: super::NamedBindings::default(),
        verification: None,
        connections: Vec::new(),
    }
}

fn workspace_fixture(path: &str) -> super::WorkspaceInfo {
    super::WorkspaceInfo {
        repo_path: path.into(),
        name: "r".into(),
        kind: "repo".into(),
        created_at: 1,
        last_active: 2,
    }
}

/// A syntactically valid body per POST route (contents don't matter — the
/// scope check runs first and must reject before any parsing side effect).
fn default_body(path: &str) -> &'static str {
    if path.ends_with("/approvals/redeem") {
        r#"{"nonce":"n","decision":"approve"}"#
    } else if path.contains("/git/sync") {
        r#"{"worktree":"/w","op":"fetch"}"#
    } else if path.contains("/connections/act") {
        r#"{"worktree":"/w","provider":"linear","account":"work","client":"linear","owner_kind":"provider","owner":"issue-tracker","scope":"issue tracker","action":"reconnect"}"#
    } else if path.contains("/bindings") {
        r#"{"worktree":"/w","kind":"bundle","name":"b"}"#
    } else if path.ends_with("/v1/workspaces") {
        r#"{"path":"/r"}"#
    } else if path.contains("/workspaces/remove") {
        r#"{"repo":"/r"}"#
    } else if path.contains("/worktrees/remove") {
        r#"{"worktree":"/w"}"#
    } else if path.contains("/worktrees/rename") {
        r#"{"worktree":"/w","to":"b"}"#
    } else if path.contains("/sidebar/reorder") {
        r#"{"kind":"worktree","worktree":"/w"}"#
    } else if path.contains("/pool/target") {
        r#"{"worktree":"/w","delta":1}"#
    } else if path.ends_with("/notify/read") {
        r#"{"id":1}"#
    } else if path.ends_with("/notify/read-all") {
        "{}"
    } else if path.contains("/input") {
        r#"{"text":"x"}"#
    } else if path.contains("/resize") {
        r#"{"rows":24,"cols":80}"#
    } else if path.contains("/layout") {
        r#"{"session_id":"s1","expected_epoch":"epoch","expected_sequence":0,"panes":["s1"]}"#
    } else if path.contains("/detach") {
        r#"{"client_id":"c"}"#
    } else if path.contains("/record") {
        r#"{"op":"start"}"#
    } else if path.contains("/worktrees/open") {
        r#"{"repo":"r"}"#
    } else if path.contains("/worktrees/sandbox-profile/set") {
        r#"{"worktree":"/w","profile":"sealed"}"#
    } else if path.contains("/worktrees/folder") {
        r#"{"worktree":"/w","folder":"Agents"}"#
    } else if path.contains("/preview/fetch") {
        r#"{"url":"http://localhost:3000/"}"#
    } else if path.contains("/git/stage") {
        r#"{"worktree":"/w","paths":["a"]}"#
    } else if path.contains("/git/commit") {
        r#"{"worktree":"/w","message":"m"}"#
    } else if path.contains("/pr_queue/add") {
        r#"{"worktree":"/w"}"#
    } else if path.contains("/pr_queue/refresh") {
        r#"{"repo":"/r"}"#
    } else if path.contains("/shares/start") {
        r#"{"worktree":"/w","port":3000}"#
    } else if path.contains("/shares/stop") {
        r#"{"worktree":"/w"}"#
    } else if path.contains("/forwards/") {
        r#"{"worktree":"/w","container_port":8080}"#
    } else if path.contains("/merge/add") || path.contains("/merge/clear") {
        r#"{"worktree":"/w"}"#
    } else if path.ends_with("/v1/notify") {
        r#"{"title":"t","body":"b"}"#
    } else if path.ends_with("/v1/sessions") {
        r#"{"argv":["/bin/sh"],"rows":24,"cols":80}"#
    } else if path.contains("/pairings") {
        r#"{"scope":"read"}"#
    } else {
        "{}"
    }
}

async fn error_code(response: axum::response::Response) -> (StatusCode, super::ControlErrorCode) {
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let error: super::ErrorBody = serde_json::from_slice(&body).unwrap();
    (status, error.code)
}

async fn body_json(response: axum::response::Response) -> serde_json::Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
}

/// A minimal capturing subscriber for the `thegn::control::audit` target, so
/// the audit-record emission can be asserted without a tracing framework dep.
mod audit_capture {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use tracing::field::{Field, Visit};
    use tracing::span;
    use tracing::{Event, Metadata, Subscriber};

    #[derive(Default, Clone)]
    pub struct Captured(pub Arc<Mutex<Vec<BTreeMap<String, String>>>>);

    impl Captured {
        pub fn records(&self) -> Vec<BTreeMap<String, String>> {
            self.0.lock().unwrap().clone()
        }
    }

    struct FieldVisitor(BTreeMap<String, String>);
    impl Visit for FieldVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0
                .insert(field.name().to_string(), format!("{value:?}"));
        }
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().to_string(), value.to_string());
        }
    }

    /// Install an [`AuditSubscriber`] as this thread's default and return its
    /// guard.
    ///
    /// Keep at least two dispatchers registered before capture dispatchers are
    /// installed. With one dispatcher tracing-core 0.1.36 uses `JustOne`,
    /// which does not hold the registry lock while updating callsite interest;
    /// two persistent placeholders force registration and rebuilds to share
    /// the registry lock. The rebuild also repairs callsites registered before
    /// a capture subscriber existed.
    pub fn prepare_registry() {
        static PLACEHOLDERS: std::sync::OnceLock<[tracing::Dispatch; 2]> =
            std::sync::OnceLock::new();
        PLACEHOLDERS.get_or_init(|| {
            [
                tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()),
                tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()),
            ]
        });
    }

    /// Install a thread-local capture for this test's `thegn::control::audit`
    /// records, robustly against the parallel test harness.
    ///
    /// tracing-core caches each callsite's interest the first time any thread
    /// hits it. While only one dispatcher is live it takes a shortcut and asks
    /// just the *hitting thread's* default — so a parallel test with no capture
    /// that reaches the shared audit callsite first caches `never`, and every
    /// capture installed later sees no records (THE-3418). A second dispatcher
    /// kept alive for the whole process disables that shortcut: callsite
    /// registration then consults every live dispatcher, this capture
    /// included, and installing a capture rebuilds every cached interest.
    pub fn install(captured: &Captured) -> tracing::subscriber::DefaultGuard {
        install_with_setup(captured, || {})
    }

    pub fn install_with_setup(
        captured: &Captured,
        during_setup: impl FnOnce(),
    ) -> tracing::subscriber::DefaultGuard {
        let _setup = crate::control::http::AUDIT_CAPTURE_SETUP.lock().unwrap();
        during_setup();
        prepare_registry();
        let guard = tracing::subscriber::set_default(AuditSubscriber(captured.clone()));
        tracing::callsite::rebuild_interest_cache();
        guard
    }

    pub struct AuditSubscriber(pub Captured);
    impl Subscriber for AuditSubscriber {
        fn register_callsite(
            &self,
            metadata: &'static Metadata<'static>,
        ) -> tracing::subscriber::Interest {
            if metadata.target() == "thegn::control::audit" {
                tracing::subscriber::Interest::always()
            } else {
                tracing::subscriber::Interest::never()
            }
        }
        fn enabled(&self, meta: &Metadata<'_>) -> bool {
            meta.target() == "thegn::control::audit"
        }
        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }
        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
        fn event(&self, event: &Event<'_>) {
            if event.metadata().target() != "thegn::control::audit" {
                return;
            }
            let mut v = FieldVisitor(BTreeMap::new());
            event.record(&mut v);
            self.0.0.lock().unwrap().push(v.0);
        }
        fn enter(&self, _: &span::Id) {}
        fn exit(&self, _: &span::Id) {}
    }
}

// --- Lead confinement (`thegn_core::lead_confine`) ------------------------------

const LEAD_LABEL: &str = "lead:g/0";

/// A pairing-code-shaped string the fake's pane snapshot shows (b155).
const SNAPSHOT_SECRET: &str =
    "tgp1_0123abcd_ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";

async fn get_json(rig: &Rig, path: &str, bearer: &str) -> (StatusCode, serde_json::Value) {
    get_json_as(rig, path, bearer, None).await
}

async fn get_json_as(
    rig: &Rig,
    path: &str,
    bearer: &str,
    peer: Option<crate::ipc::PeerIdentity>,
) -> (StatusCode, serde_json::Value) {
    let mut request = Request::builder()
        .method("GET")
        .uri(path)
        .header("authorization", format!("Bearer {bearer}"))
        .body(Body::empty())
        .unwrap();
    if let Some(peer) = peer {
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(crate::ipc::IpcConnectInfo {
                endpoint: "test-iroh".into(),
                peer,
            }));
    }
    let response = router(rig.state.clone()).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, value)
}

fn snapshot_text(body: &serde_json::Value) -> String {
    use base64::Engine as _;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(body["ansi_b64"].as_str().unwrap())
        .unwrap();
    String::from_utf8(raw).unwrap()
}

async fn post_json(
    rig: &Rig,
    path: &str,
    bearer: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .header("x-thegn-caller", "user")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = router(rig.state.clone()).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, value)
}

fn refusal_text(body: &serde_json::Value) -> String {
    body["error"].as_str().unwrap_or_default().to_string()
}

fn agent_open_body() -> serde_json::Value {
    serde_json::json!({
        "argv": [],
        "rows": 24,
        "cols": 80,
        "worktree": "/w/feature",
        "agent": { "agent": "coder", "prompt": "review the diff" },
    })
}

/// The capability id an audit record carries for `verb`.
fn audit_capability(verb: thegn_core::control::Verb) -> &'static str {
    thegn_core::capability::for_verb(verb)
        .map(|c| c.id.as_str())
        .expect("audited verb has a capability")
}

/// The `resource` of the first `outcome` record for `verb`, if any.
fn audit_resource(
    recs: &[std::collections::BTreeMap<String, String>],
    verb: thegn_core::control::Verb,
    outcome: &str,
) -> Option<String> {
    let capability = audit_capability(verb);
    recs.iter()
        .find(|m| {
            m.get("capability").map(String::as_str) == Some(capability)
                && m.get("outcome").map(String::as_str) == Some(outcome)
        })
        .and_then(|m| m.get("resource").cloned())
}

fn audit_resources(
    recs: &[std::collections::BTreeMap<String, String>],
    verb: thegn_core::control::Verb,
    outcome: &str,
) -> Vec<String> {
    let capability = audit_capability(verb);
    recs.iter()
        .filter(|m| {
            m.get("capability").map(String::as_str) == Some(capability)
                && m.get("outcome").map(String::as_str) == Some(outcome)
        })
        .filter_map(|m| m.get("resource").cloned())
        .collect()
}

// ── browser websocket tickets (auth.ws_ticket) ──────────────────────────────

type WsClient =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn serve(r: &Rig) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(r.state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("ws://{addr}"), server)
}

/// `POST /v1/auth/ws-ticket` as `bearer`; `(status, body)`.
async fn mint_ticket(r: &Rig, bearer: Option<&str>) -> (StatusCode, serde_json::Value) {
    let mut req = Request::builder().method("POST").uri("/v1/auth/ws-ticket");
    if let Some(t) = bearer {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let res = router(r.state.clone())
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null),
    )
}

async fn ticket_for(r: &Rig, scopes: &str) -> String {
    let bearer = token(r, scopes);
    let (status, body) = mint_ticket(r, Some(&bearer)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["ticket"].as_str().unwrap().to_string()
}

/// Open a browser-shaped WebSocket: no Authorization header, the ticket in the
/// subprotocol list. `Err(status)` when the upgrade is refused.
async fn ws_with_protocols(
    url: &str,
    protocols: &str,
) -> Result<(WsClient, Option<String>), StatusCode> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("sec-websocket-protocol", protocols.parse().unwrap());
    match tokio_tungstenite::connect_async(request).await {
        Ok((stream, response)) => {
            let echoed = response
                .headers()
                .get("sec-websocket-protocol")
                .map(|v| v.to_str().unwrap().to_string());
            Ok((stream, echoed))
        }
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            Err(StatusCode::from_u16(response.status().as_u16()).unwrap())
        }
        Err(other) => panic!("unexpected websocket error: {other}"),
    }
}

fn ticket_protocols(ticket: &str) -> String {
    format!("thegn.v1, thegn.ticket.{ticket}")
}

async fn hello_scopes(stream: &mut WsClient) -> Vec<thegn_core::control::Scope> {
    use futures_util::StreamExt as _;
    let message = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("hello deadline")
        .expect("hello frame")
        .unwrap();
    let tokio_tungstenite::tungstenite::Message::Binary(bytes) = message else {
        panic!("hello must be binary: {message:?}");
    };
    match thegn_core::control_wire::EventDecoder::decode_message(&bytes).unwrap() {
        EventFrame::Hello(hello) => hello.scopes,
        other => panic!("first frame must be Hello, got {other:?}"),
    }
}

// --- read-only observer attach (add-native-client 1.8) + connection-owned
// detach (1.7) --------------------------------------------------------------

type ClientWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Serve the real router on a loopback port and return its `ws://` base.
async fn attach_base_server(r: &Rig) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(r.state.clone());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await; // best-effort: test server; aborted at the end
    });
    (format!("ws://{addr}"), server)
}

/// Open the attach WebSocket; `Err` carries the refused upgrade's HTTP status.
async fn connect_attach(base: &str, token: &str, observer: bool) -> Result<ClientWs, StatusCode> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let url = format!("{base}/v1/sessions/s1/attach?client_id=c1&observer={observer}");
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    match tokio_tungstenite::connect_async(request).await {
        Ok((ws, _)) => Ok(ws),
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            Err(StatusCode::from_u16(response.status().as_u16()).unwrap())
        }
        Err(other) => panic!("attach connect failed unexpectedly: {other}"),
    }
}

async fn next_message(ws: &mut ClientWs) -> tokio_tungstenite::tungstenite::Message {
    use futures_util::StreamExt as _;
    tokio::time::timeout(std::time::Duration::from_secs(2), ws.next())
        .await
        .expect("attach message deadline")
        .expect("attach stream open")
        .unwrap()
}

/// Read the mandatory `Hello` and the warm snapshot.
async fn receive_hello_and_snapshot(ws: &mut ClientWs) {
    use thegn_core::control_wire::EventDecoder;
    use tokio_tungstenite::tungstenite::Message;
    for expect_hello in [true, false] {
        let Message::Binary(bytes) = next_message(ws).await else {
            panic!("attach frames are binary");
        };
        let frame = EventDecoder::decode_message(&bytes).unwrap();
        if expect_hello {
            assert!(matches!(frame, EventFrame::Hello(_)), "{frame:?}");
        } else {
            assert!(
                matches!(frame, EventFrame::PaneSnapshot { .. }),
                "{frame:?}"
            );
        }
    }
}

/// [`wait_for_call`] for a call whose tail (an attachment id, a hashed
/// observer suffix) the test cannot predict.
async fn wait_for_call_prefix(api: &FakeApi, prefix: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !api.calls().iter().any(|c| c.starts_with(prefix)) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {prefix}* call recorded; calls: {:?}", api.calls()));
}

async fn wait_for_call(api: &FakeApi, call: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !api.calls().iter().any(|c| c == call) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{call} never recorded; calls: {:?}", api.calls()));
}

// ── lane C: revocation, principals, caps, origin/host, paste ────────────────

/// Read until the server closes the socket (a Close frame or the end of the
/// stream), ignoring any data frames before it.
async fn expect_closed(ws: &mut ClientWs) {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                Some(Ok(_)) => continue,
            }
        }
    })
    .await
    .expect("the server did not close the stream");
}

/// The pairing id of a bearer token (`tgc1_<id>_<secret>`).
fn pairing_id_of(bearer: &str) -> String {
    bearer.split('_').nth(1).unwrap().to_string()
}

/// `DELETE /v1/pairings/{id}` as `admin`.
async fn revoke_through_the_route(r: &Rig, admin: &str, id: &str) {
    let res = router(r.state.clone())
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/v1/pairings/{id}"))
                .header("authorization", format!("Bearer {admin}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

/// Revoke in the store only, without publishing the lifecycle frame (as a
/// direct database edit or a lagged feed would leave it).
fn revoke_silently(r: &Rig, id: &str) {
    use thegn_core::store::ControlStore;
    r.db.lock()
        .unwrap()
        .revoke_pairing(id, super::http::now_ms())
        .unwrap();
}

/// Open a WebSocket with arbitrary extra headers; `Err` is the refused status.
async fn ws_with_headers(
    url: &str,
    headers: &[(&'static str, String)],
) -> Result<ClientWs, StatusCode> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = url.into_client_request().unwrap();
    for (name, value) in headers {
        request.headers_mut().insert(*name, value.parse().unwrap());
    }
    match tokio_tungstenite::connect_async(request).await {
        Ok((ws, _)) => Ok(ws),
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            Err(StatusCode::from_u16(response.status().as_u16()).unwrap())
        }
        Err(other) => panic!("websocket connect failed unexpectedly: {other}"),
    }
}

fn bearer_header(token: &str) -> (&'static str, String) {
    ("authorization", format!("Bearer {token}"))
}

/// An attach socket for `client_id`, with the bearer header.
async fn attach_as_client(
    base: &str,
    token: &str,
    observer: bool,
    client_id: &str,
) -> Result<ClientWs, StatusCode> {
    ws_with_headers(
        &format!("{base}/v1/sessions/s1/attach?client_id={client_id}&observer={observer}"),
        &[bearer_header(token)],
    )
    .await
}

/// A read token that holds `--allow-topic notifications` (when `topic`).
fn read_token_with_topic(r: &Rig, topic: bool) -> String {
    let mut minted = auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read"),
        "phone",
        None,
        None,
        1_000,
    );
    if topic {
        minted.row.allow_topics = vec!["notifications".into()];
    }
    use thegn_core::store::ControlStore;
    r.db.lock().unwrap().put_pairing(&minted.row).unwrap();
    minted.token
}
