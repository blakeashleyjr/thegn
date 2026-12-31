//! `thegn-client` against the real control router (`thegn_svc::control::http`)
//! served over a temporary unix socket, with a scripted `ControlApi` behind it
//! — the same shape as the daemon, minus PTYs.
//!
//! Asserts the client half of the stream contract end to end: `Hello` first,
//! snapshot then deltas, reconnect with a history-free resnapshot and stale
//! delta discard, and a typed transport error (never a session exit) when the
//! daemon drops the socket.
//!
//! Every test but the two unix-socket specific ones runs over the unix socket
//! and, with `--features iroh`, over a direct Iroh endpoint as well
//! (`via/mod.rs`).

#![cfg(unix)]

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use thegn_client::{
    AttachKind, Client, ClientError, Endpoint, EventFrame, ReconnectPolicy, StreamItem,
};
#[path = "chaos/mod.rs"]
mod chaos;
#[macro_use]
#[path = "via/mod.rs"]
mod via;
#[path = "conformance/mod.rs"]
mod conformance;
use chaos::{ChaosLink, Fault};
use thegn_core::control_wire::EventFrame as CoreFrame;
use thegn_core::db::Db;
use thegn_core::store::LeaseRow;
use thegn_svc::control::http::ControlState;
use thegn_svc::control::{
    AttachKind as SvcKind, AttachReply, ControlApi, ControlError, ControlResult, GitFileStatus,
    OpenSpec, SessionInfo,
};
use via::{Served, Via, serve};

/// One scripted attach: the snapshot sequence, the frames queued behind it,
/// and whether the daemon then drops the connection.
struct Script {
    snapshot_seq: u64,
    frames: Vec<CoreFrame>,
    drop_after: bool,
}

#[derive(Default)]
struct MockApi {
    scripts: Mutex<VecDeque<Script>>,
    /// `(client_id, history)` per attach.
    attaches: Mutex<Vec<(String, bool)>>,
    detaches: Mutex<Vec<String>>,
    inputs: Mutex<Vec<Vec<u8>>>,
    input_sequences: Mutex<HashMap<(String, String, String), u64>>,
    input_attempts: AtomicUsize,
    /// Titles of every `notify.push` the daemon executed.
    pushes: Mutex<Vec<String>>,
    /// Senders the script keeps open (so the socket stays up).
    held: Mutex<Vec<tokio::sync::mpsc::Sender<CoreFrame>>>,
}

fn snapshot(session: &str, seq: u64) -> CoreFrame {
    CoreFrame::PaneSnapshot {
        session: session.into(),
        seq,
        cols: 80,
        rows: 24,
        bytes: format!("screen@{seq}").into_bytes(),
    }
}

fn delta(session: &str, seq: u64) -> CoreFrame {
    CoreFrame::PaneDelta {
        session: session.into(),
        seq,
        bytes: format!("out{seq}").into_bytes(),
    }
}

fn unimplemented<T: Send + 'static>() -> BoxFuture<'static, ControlResult<T>> {
    Box::pin(async { Err(ControlError::Unimplemented("not in this mock")) })
}

impl ControlApi for MockApi {
    fn launch_catalog(
        &self,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::LaunchCatalogReply>> {
        unimplemented()
    }
    fn launch_open(
        &self,
        _req: thegn_svc::control::LaunchOpenReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::LaunchOpenReply>> {
        unimplemented()
    }
    fn list_sessions(&self) -> BoxFuture<'_, ControlResult<Vec<SessionInfo>>> {
        Box::pin(async {
            Ok(vec![SessionInfo {
                id: "s1".into(),
                program: "sh".into(),
                rows: 24,
                cols: 80,
                attached_clients: 0,
                ..Default::default()
            }])
        })
    }
    fn open(&self, _spec: OpenSpec) -> BoxFuture<'_, ControlResult<SessionInfo>> {
        unimplemented()
    }
    fn attach<'a>(
        &'a self,
        client_id: &'a str,
        session: &'a str,
        _kind: SvcKind,
        _rows: u16,
        _cols: u16,
        history: bool,
    ) -> BoxFuture<'a, ControlResult<AttachReply>> {
        Box::pin(async move {
            self.attaches
                .lock()
                .unwrap()
                .push((client_id.to_owned(), history));
            let Some(script) = self.scripts.lock().unwrap().pop_front() else {
                return Err(ControlError::NotFound(format!("no session {session}")));
            };
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            for frame in script.frames {
                tx.send(frame).await.expect("receiver alive");
            }
            if !script.drop_after {
                self.held.lock().unwrap().push(tx);
            }
            Ok(AttachReply {
                snapshot: snapshot(session, script.snapshot_seq),
                frames: rx,
                attachment_id: 1,
                subscription: None,
            })
        })
    }
    fn detach<'a>(&'a self, client_id: &'a str, _s: &'a str) -> BoxFuture<'a, ControlResult<()>> {
        self.detaches.lock().unwrap().push(client_id.to_owned());
        Box::pin(async { Ok(()) })
    }
    fn detach_attachment<'a>(
        &'a self,
        client_id: &'a str,
        _s: &'a str,
        _attachment_id: u64,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.detaches.lock().unwrap().push(client_id.to_owned());
        Box::pin(async { Ok(()) })
    }
    fn send_input<'a>(&'a self, _s: &'a str, bytes: Vec<u8>) -> BoxFuture<'a, ControlResult<()>> {
        self.inputs.lock().unwrap().push(bytes);
        Box::pin(async { Ok(()) })
    }
    fn send_input_sequenced<'a>(
        &'a self,
        principal: &'a str,
        client_id: &'a str,
        session: &'a str,
        seq: u64,
        bytes: Vec<u8>,
    ) -> BoxFuture<'a, ControlResult<u64>> {
        self.input_attempts.fetch_add(1, Ordering::Relaxed);
        let key = (
            principal.to_owned(),
            client_id.to_owned(),
            session.to_owned(),
        );
        let mut sequences = self.input_sequences.lock().unwrap();
        let last = sequences.get(&key).copied().unwrap_or(0);
        if seq > last {
            sequences.insert(key, seq);
            self.inputs.lock().unwrap().push(bytes);
        }
        let applied = seq.max(last);
        Box::pin(async move { Ok(applied) })
    }
    fn resize<'a>(&'a self, _s: &'a str, _r: u16, _c: u16) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn snapshot<'a>(&'a self, _s: &'a str) -> BoxFuture<'a, ControlResult<CoreFrame>> {
        unimplemented()
    }
    fn kill<'a>(&'a self, _s: &'a str) -> BoxFuture<'a, ControlResult<()>> {
        unimplemented()
    }
    fn open_worktree<'a>(
        &'a self,
        _repo: &'a str,
        _branch: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        unimplemented()
    }
    fn merge_add<'a>(&'a self, _w: &'a str) -> BoxFuture<'a, ControlResult<String>> {
        unimplemented()
    }
    fn merge_clear<'a>(&'a self, _w: &'a str) -> BoxFuture<'a, ControlResult<usize>> {
        unimplemented()
    }
    fn merge_list<'a>(
        &'a self,
        _w: &'a str,
    ) -> BoxFuture<'a, ControlResult<Vec<thegn_core::db::MergeQueueRow>>> {
        unimplemented()
    }
    fn git_status<'a>(&'a self, _w: &'a str) -> BoxFuture<'a, ControlResult<Vec<GitFileStatus>>> {
        unimplemented()
    }
    fn git_stage<'a>(
        &'a self,
        _w: &'a str,
        _paths: &'a [String],
    ) -> BoxFuture<'a, ControlResult<()>> {
        unimplemented()
    }
    fn git_commit<'a>(&'a self, _w: &'a str, _m: &'a str) -> BoxFuture<'a, ControlResult<String>> {
        unimplemented()
    }
    fn pr_status(&self) -> BoxFuture<'_, ControlResult<Vec<thegn_svc::control::PrStatusRow>>> {
        unimplemented()
    }
    fn notify_push(
        &self,
        note: thegn_svc::control::PushedNote,
    ) -> BoxFuture<'_, ControlResult<i64>> {
        let mut pushes = self.pushes.lock().unwrap();
        pushes.push(note.title);
        let id = i64::try_from(pushes.len()).unwrap_or(i64::MAX);
        Box::pin(async move { Ok(id) })
    }
    fn lease_status(&self) -> BoxFuture<'_, ControlResult<Vec<LeaseRow>>> {
        unimplemented()
    }
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Arc<CoreFrame>> {
        tokio::sync::broadcast::channel(4).1
    }
    fn features(&self) -> Vec<String> {
        vec![thegn_core::control_wire::FEATURE_INPUT_ACK_V1.into()]
    }
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

struct Daemon {
    api: Arc<MockApi>,
    served: Served,
}

async fn daemon(via: Via, scripts: Vec<Script>) -> Daemon {
    let api = Arc::new(MockApi {
        scripts: Mutex::new(scripts.into()),
        ..Default::default()
    });
    let state = control_state(
        api.clone(),
        Arc::new(Mutex::new(Db::open_memory().unwrap())),
    );
    Daemon {
        api,
        served: serve(via, state).await,
    }
}

fn control_state(api: Arc<MockApi>, store: Arc<Mutex<Db>>) -> ControlState {
    ControlState {
        api,
        store,
        local_admin: true,
        daemon_euid: thegn_svc::ipc::effective_uid(),
        require_approval: false,
        server_label: "mock daemon".into(),
        cors_origins: Vec::new(),
        event_streams: Default::default(),
        lead_listener: false,
        lead_token_ttl_secs: 0,
        device_token_idle_secs: 0,
        device_token_max_secs: 0,
        shutdown: Default::default(),
        input_idempotency: Default::default(),
    }
}

fn client(d: &Daemon, policy: ReconnectPolicy) -> Client {
    thegn_client::Client::new(d.served.transport()).with_reconnect(policy)
}

const DEADLINE: Duration = Duration::from_secs(10);

async fn next(stream: &mut thegn_client::LiveStream) -> Result<Option<StreamItem>, ClientError> {
    tokio::time::timeout(DEADLINE, stream.next())
        .await
        .expect("stream stalled")
}

async fn next_frame(stream: &mut thegn_client::LiveStream) -> EventFrame {
    match next(stream).await {
        Ok(Some(StreamItem::Frame(f))) => f,
        other => panic!("expected a frame, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lists_sessions_over_the_unix_socket() {
    let d = daemon(Via::Unix, vec![]).await;
    let sessions = client(&d, ReconnectPolicy::never())
        .list_sessions()
        .await
        .unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, "s1");
    assert_eq!((sessions[0].rows, sessions[0].cols), (24, 80));
}

async fn hello_first_then_snapshot_then_deltas_and_input(via: Via) {
    let d = daemon(
        via,
        vec![Script {
            snapshot_seq: 5,
            frames: vec![delta("s1", 6), delta("s1", 7)],
            drop_after: false,
        }],
    )
    .await;
    let c = client(&d, ReconnectPolicy::never());
    let mut s = c
        .attach("s1", AttachKind::Interactive, 24, 80)
        .await
        .unwrap();
    let EventFrame::Hello(hello) = next_frame(&mut s).await else {
        panic!("Hello must be first");
    };
    assert_eq!(hello.proto, thegn_client::PROTO_VERSION);
    assert_eq!(hello.server, "mock daemon");
    assert!(matches!(
        next_frame(&mut s).await,
        EventFrame::PaneSnapshot { seq: 5, .. }
    ));
    assert!(matches!(
        next_frame(&mut s).await,
        EventFrame::PaneDelta { seq: 6, .. }
    ));
    s.sender().send_input(b"ls\r".to_vec()).unwrap();
    assert!(matches!(
        next_frame(&mut s).await,
        EventFrame::PaneDelta { seq: 7, .. }
    ));
    let client_id = s.client_id().unwrap().to_owned();
    // Input was flushed by the `next()` above; let the daemon apply it.
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while d.api.inputs.lock().unwrap().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "input never arrived"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(d.api.inputs.lock().unwrap()[0], b"ls\r");
    s.detach().await.unwrap();
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while !d.api.detaches.lock().unwrap().contains(&client_id) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "detach never arrived"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(d.api.attaches.lock().unwrap()[0], (client_id, true));
}

async fn reconnect_resnapshots_and_discards_stale_deltas(via: Via) {
    let d = daemon(
        via,
        vec![
            Script {
                snapshot_seq: 5,
                frames: vec![delta("s1", 6)],
                drop_after: true,
            },
            Script {
                snapshot_seq: 20,
                frames: vec![
                    delta("s1", 19),
                    delta("s1", 20),
                    delta("s1", 21),
                    CoreFrame::SessionExit {
                        session: "s1".into(),
                        code: Some(0),
                    },
                ],
                drop_after: true,
            },
        ],
    )
    .await;
    let policy = ReconnectPolicy {
        base: Duration::from_millis(10),
        max: Duration::from_millis(50),
        max_attempts: Some(5),
    };
    let mut s = client(&d, policy)
        .attach("s1", AttachKind::Observer, 24, 80)
        .await
        .unwrap();
    assert!(matches!(next_frame(&mut s).await, EventFrame::Hello(_)));
    assert!(matches!(
        next_frame(&mut s).await,
        EventFrame::PaneSnapshot { seq: 5, .. }
    ));
    assert!(matches!(
        next_frame(&mut s).await,
        EventFrame::PaneDelta { seq: 6, .. }
    ));
    match next(&mut s).await {
        Ok(Some(StreamItem::Reconnecting {
            attempt: 1, cause, ..
        })) => {
            assert!(matches!(cause, ClientError::Transport(_)), "{cause:?}");
        }
        other => panic!("expected a reconnect after the drop, got {other:?}"),
    }
    assert!(matches!(next_frame(&mut s).await, EventFrame::Hello(_)));
    assert!(matches!(
        next_frame(&mut s).await,
        EventFrame::PaneSnapshot { seq: 20, .. }
    ));
    assert!(matches!(
        next_frame(&mut s).await,
        EventFrame::PaneDelta { seq: 21, .. }
    ));
    assert_eq!(
        s.discarded(),
        2,
        "deltas 19 and 20 are at or behind the snapshot"
    );
    assert!(matches!(
        next_frame(&mut s).await,
        EventFrame::SessionExit { code: Some(0), .. }
    ));
    // After the exit the daemon's close is the expected end, not an error.
    assert_eq!(next(&mut s).await, Ok(None));
    let attaches = d.api.attaches.lock().unwrap().clone();
    assert_eq!(attaches.len(), 2);
    assert!(attaches[0].1, "first attach asks for history");
    assert!(!attaches[1].1, "a reconnect must not duplicate scrollback");
    // The daemon gives every observer stream its own `:observer:<nonce>`
    // subscription id (main); the client's own id before it is what a
    // reconnect keeps.
    let caller_id = |id: &str| id.split(":observer:").next().unwrap_or(id).to_owned();
    assert_eq!(
        caller_id(&attaches[0].0),
        caller_id(&attaches[1].0),
        "a reconnect keeps its client id"
    );
}

async fn an_abrupt_close_is_a_transport_error_not_an_exit(via: Via) {
    let d = daemon(
        via,
        vec![Script {
            snapshot_seq: 1,
            frames: vec![delta("s1", 2)],
            drop_after: true,
        }],
    )
    .await;
    let mut s = client(&d, ReconnectPolicy::never())
        .attach("s1", AttachKind::Interactive, 24, 80)
        .await
        .unwrap();
    assert!(matches!(next_frame(&mut s).await, EventFrame::Hello(_)));
    assert!(matches!(
        next_frame(&mut s).await,
        EventFrame::PaneSnapshot { .. }
    ));
    assert!(matches!(
        next_frame(&mut s).await,
        EventFrame::PaneDelta { seq: 2, .. }
    ));
    let err = next(&mut s).await.unwrap_err();
    assert!(matches!(err, ClientError::Transport(_)), "{err:?}");
    assert!(err.reconnects());
    assert_eq!(next(&mut s).await, Ok(None));
}

async fn an_unknown_session_is_refused_before_the_greeting(via: Via) {
    let d = daemon(via, vec![]).await;
    let err = client(&d, ReconnectPolicy::never())
        .attach("missing", AttachKind::Observer, 24, 80)
        .await
        .err()
        .unwrap();
    assert!(
        matches!(err, ClientError::Refused(ref m) if m.contains("missing")),
        "{err:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_absent_daemon_is_a_connect_error() {
    let dir = tempfile::tempdir().unwrap();
    let c = Client::connect(Endpoint::Unix(dir.path().join("nobody.sock"))).unwrap();
    assert!(matches!(
        c.list_sessions().await,
        Err(ClientError::Connect(_))
    ));
    assert!(matches!(
        c.attach("s1", AttachKind::Observer, 1, 1).await.err(),
        Some(ClientError::Connect(_))
    ));
}

async fn chaos_half_open_holds_attach_frames_until_link_resumes(via: Via) {
    let d = daemon(
        via,
        vec![Script {
            snapshot_seq: 1,
            frames: vec![],
            drop_after: false,
        }],
    )
    .await;
    let transport = d.served.transport();
    let link = ChaosLink::new(transport, Fault::HalfOpen);
    let mut s = thegn_client::Client::new(link.clone())
        .with_reconnect(ReconnectPolicy::never())
        .attach("s1", AttachKind::Observer, 24, 80)
        .await
        .unwrap();
    assert!(matches!(next_frame(&mut s).await, EventFrame::Hello(_)));
    assert!(matches!(
        next_frame(&mut s).await,
        EventFrame::PaneSnapshot { seq: 1, .. }
    ));

    link.pause();
    let held = d.api.held.lock().unwrap()[0].clone();
    held.send(delta("s1", 2)).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), next_frame(&mut s))
            .await
            .is_err()
    );
    link.resume();
    assert!(matches!(
        next_frame(&mut s).await,
        EventFrame::PaneDelta { seq: 2, .. }
    ));
    s.detach().await.unwrap();
}

fn quick_reconnect() -> ReconnectPolicy {
    ReconnectPolicy {
        base: Duration::from_millis(10),
        max: Duration::from_millis(50),
        max_attempts: Some(5),
    }
}

/// Attach through a chaos link and read the greeting and first snapshot.
async fn attach_via(
    d: &Daemon,
    fault: Fault,
    policy: ReconnectPolicy,
) -> (Arc<ChaosLink>, Client, thegn_client::LiveStream) {
    let transport = d.served.transport();
    let link = ChaosLink::new(transport, fault);
    let client = thegn_client::Client::new(link.clone()).with_reconnect(policy);
    let mut stream = client
        .attach("s1", AttachKind::Interactive, 24, 80)
        .await
        .unwrap();
    assert!(matches!(
        next_frame(&mut stream).await,
        EventFrame::Hello(_)
    ));
    assert!(matches!(
        next_frame(&mut stream).await,
        EventFrame::PaneSnapshot { .. }
    ));
    (link, client, stream)
}

/// After a broken chain the client must reconnect and resnapshot rather than
/// hand the consumer a delta out of order. Returns once the new snapshot at
/// `seq` is delivered; fails if a delta other than one that follows a snapshot
/// is delivered in between.
async fn expect_resnapshot(s: &mut thegn_client::LiveStream, seq: u64) {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        match tokio::time::timeout_at(deadline, s.next())
            .await
            .expect("stream stalled")
            .expect("stream error")
            .expect("stream ended")
        {
            StreamItem::Frame(EventFrame::PaneSnapshot { seq: got, .. }) if got == seq => return,
            StreamItem::Frame(EventFrame::PaneDelta { seq: got, .. }) => {
                panic!("a delta ({got}) was delivered across a broken chain")
            }
            _ => {}
        }
    }
}

async fn chaos_reordered_deltas_are_never_applied_out_of_order(via: Via) {
    let d = daemon(
        via,
        vec![
            Script {
                snapshot_seq: 1,
                frames: vec![],
                drop_after: false,
            },
            Script {
                snapshot_seq: 10,
                frames: vec![],
                drop_after: false,
            },
        ],
    )
    .await;
    let (link, _c, mut s) = attach_via(&d, Fault::HalfOpen, quick_reconnect()).await;
    link.reorder_next_frames();
    let held = d.api.held.lock().unwrap()[0].clone();
    held.send(delta("s1", 2)).await.unwrap();
    held.send(delta("s1", 3)).await.unwrap();
    // Delta 3 arrives first: a gap. The stream resnapshots instead.
    expect_resnapshot(&mut s, 10).await;
    assert!(link.sockets_opened() >= 2);
    s.detach().await.unwrap();
}

async fn chaos_a_lost_delta_is_repaired_by_a_resnapshot(via: Via) {
    let d = daemon(
        via,
        vec![
            Script {
                snapshot_seq: 1,
                frames: vec![],
                drop_after: false,
            },
            Script {
                snapshot_seq: 10,
                frames: vec![],
                drop_after: false,
            },
        ],
    )
    .await;
    let (link, _c, mut s) = attach_via(&d, Fault::HalfOpen, quick_reconnect()).await;
    link.drop_next_frames(1);
    let held = d.api.held.lock().unwrap()[0].clone();
    held.send(delta("s1", 2)).await.unwrap();
    held.send(delta("s1", 3)).await.unwrap();
    expect_resnapshot(&mut s, 10).await;
    s.detach().await.unwrap();
}

async fn chaos_a_truncated_attach_frame_is_a_typed_error(via: Via) {
    let d = daemon(
        via,
        vec![Script {
            snapshot_seq: 1,
            frames: vec![],
            drop_after: false,
        }],
    )
    .await;
    let (link, _c, mut s) = attach_via(&d, Fault::HalfOpen, ReconnectPolicy::never()).await;
    link.truncate_next_frame();
    let held = d.api.held.lock().unwrap()[0].clone();
    held.send(delta("s1", 2)).await.unwrap();
    match tokio::time::timeout(DEADLINE, s.next()).await {
        Ok(Err(ClientError::Decode(_))) => {}
        other => panic!("expected a decode error, got {other:?}"),
    }
}

async fn chaos_latency_delays_but_never_loses_or_reorders_frames(via: Via) {
    let frames: Vec<CoreFrame> = (2..=40).map(|n| delta("s1", n)).collect();
    let d = daemon(
        via,
        vec![Script {
            snapshot_seq: 1,
            frames,
            drop_after: false,
        }],
    )
    .await;
    let (_link, _c, mut s) = attach_via(
        &d,
        Fault::Latency(Duration::from_millis(3)),
        ReconnectPolicy::never(),
    )
    .await;
    for want in 2..=40 {
        match next_frame(&mut s).await {
            EventFrame::PaneDelta { seq, .. } => assert_eq!(seq, want),
            other => panic!("expected delta {want}, got {other:?}"),
        }
    }
    assert_eq!(s.discarded(), 0);
}

async fn chaos_a_severed_attach_reconnects_with_a_resnapshot(via: Via) {
    let d = daemon(
        via,
        vec![
            Script {
                snapshot_seq: 1,
                frames: vec![],
                drop_after: false,
            },
            Script {
                snapshot_seq: 7,
                frames: vec![],
                drop_after: false,
            },
        ],
    )
    .await;
    let (link, _c, mut s) = attach_via(&d, Fault::HalfOpen, quick_reconnect()).await;
    link.sever();
    let mut reconnecting = false;
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        match tokio::time::timeout_at(deadline, s.next())
            .await
            .expect("stream stalled")
            .expect("stream error")
            .expect("stream ended")
        {
            StreamItem::Reconnecting { .. } => reconnecting = true,
            StreamItem::Frame(EventFrame::PaneSnapshot { seq: 7, .. }) => break,
            _ => {}
        }
    }
    assert!(reconnecting);
    let attaches = d.api.attaches.lock().unwrap().clone();
    assert_eq!(attaches.len(), 2);
    assert!(!attaches[1].1, "a reconnect must not duplicate scrollback");
    s.detach().await.unwrap();
}

// ---------------------------------------------------------------------------
// Exactly-once invariants. Both preconditions are implemented, so these run in
// the default suite: HTTP `Idempotency-Key` (`idempotency.v1`) makes a keyed
// mutation replayable after a lost response, and the input `seq` + `InputAck`
// (`input-ack.v1`) make attach input replayable without a duplicate or a gap.
// The unkeyed corollary is below: with no key a lost response is never
// retried behind the caller's back.
// ---------------------------------------------------------------------------

async fn chaos_a_mutation_retried_after_a_lost_response_runs_once(via: Via) {
    let d = daemon(via, vec![]).await;
    let transport = d.served.transport();
    let link = ChaosLink::new(transport, Fault::DropResponse);
    let c = thegn_client::Client::new(link.clone());
    let body = serde_json::json!({ "title": "deploy finished" });
    let options = thegn_client::CallOptions {
        idempotency_key: Some(Client::new_idempotency_key().unwrap()),
        ..Default::default()
    };
    let first = c
        .call_json_with("POST", "/v1/notify".into(), Some(&body), options.clone())
        .await;
    assert!(matches!(first, Err(ClientError::Transport(_))));
    assert_eq!(
        d.api.pushes.lock().unwrap().len(),
        1,
        "the daemon applied the first call before the response was lost"
    );
    // A replay of the same operation uses its original key.
    c.call_json_with("POST", "/v1/notify".into(), Some(&body), options)
        .await
        .unwrap();
    assert_eq!(
        d.api.pushes.lock().unwrap().len(),
        1,
        "the daemon executed the retried mutation twice"
    );
}

/// Without an idempotency key the daemon cannot recognise a replay, so the
/// client must not retry on its own: one call is one request, the lost
/// response is surfaced as an error, and only the caller's explicit second
/// call runs the mutation again (it is a new operation, not a duplicate).
async fn chaos_an_unkeyed_mutation_with_a_lost_response_is_surfaced_not_retried(via: Via) {
    let d = daemon(via, vec![]).await;
    let transport = d.served.transport();
    let link = ChaosLink::new(transport, Fault::DropResponse);
    let c = thegn_client::Client::new(link.clone());
    let body = serde_json::json!({ "title": "unkeyed" });
    let first = c
        .call_json_with(
            "POST",
            "/v1/notify".into(),
            Some(&body),
            thegn_client::CallOptions::default(),
        )
        .await;
    assert!(
        matches!(first, Err(ClientError::Transport(_))),
        "a lost response to a mutation must reach the caller as a transport error: {first:?}"
    );
    assert_eq!(
        d.api.pushes.lock().unwrap().len(),
        1,
        "the client retried an unkeyed mutation behind the caller's back"
    );
    // The caller's own second call is a new operation and runs.
    c.call_json_with(
        "POST",
        "/v1/notify".into(),
        Some(&body),
        thegn_client::CallOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(d.api.pushes.lock().unwrap().len(), 2);
}

async fn chaos_input_retried_after_a_lost_response_is_typed_once(via: Via) {
    let d = daemon(
        via,
        vec![
            Script {
                snapshot_seq: 1,
                frames: vec![],
                drop_after: false,
            },
            Script {
                snapshot_seq: 1,
                frames: vec![],
                drop_after: false,
            },
        ],
    )
    .await;
    let (link, _c, mut stream) = attach_via(&d, Fault::HalfOpen, ReconnectPolicy::default()).await;
    link.drop_next_frames(1); // lose the first InputAck after the daemon applies input
    stream
        .sender()
        .send_input(b"echo replay\n".to_vec())
        .unwrap();
    let sever_link = link.clone();
    let fault = tokio::spawn(async move {
        tokio::time::timeout(DEADLINE, async {
            while sever_link.frames_dropped() == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the first input acknowledgment was dropped");
        sever_link.sever();
    });
    expect_resnapshot(&mut stream, 1).await;
    fault.await.unwrap();
    tokio::time::timeout(DEADLINE, async {
        while d.api.input_attempts.load(Ordering::Relaxed) < 2 {
            tokio::select! {
                item = stream.next() => {
                    assert!(item.expect("attach reconnect failed").is_some(), "attach ended");
                }
                () = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
    })
    .await
    .expect("unacknowledged input was replayed");
    assert_eq!(
        d.api.inputs.lock().unwrap().len(),
        1,
        "the keystrokes reached the program twice"
    );
}

async fn chaos_input_sent_into_a_half_open_socket_is_not_lost_silently(via: Via) {
    let d = daemon(
        via,
        vec![Script {
            snapshot_seq: 1,
            frames: vec![],
            drop_after: false,
        }],
    )
    .await;
    let (link, _c, mut s) = attach_via(&d, Fault::HalfOpen, ReconnectPolicy::never()).await;
    assert!(s.supports("input-ack.v1"));
    link.lose_next_sends(1);
    s.sender().set_input_ttl(Duration::from_millis(100));
    s.sender().send_input(b"y".to_vec()).unwrap();
    // Either the daemon got the byte, or the stream told the user it did not.
    let mut notified = false;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
    while let Ok(Ok(Some(item))) = tokio::time::timeout_at(deadline, s.next()).await {
        if matches!(item, StreamItem::Notice { .. }) {
            notified = true;
        }
    }
    let delivered = !d.api.inputs.lock().unwrap().is_empty();
    assert!(
        delivered || notified,
        "a keystroke vanished with neither delivery nor a notice (lost sends: {})",
        link.sends_lost()
    );
}

async fn chaos_input_queued_during_a_blackout_is_not_replayed_stale(via: Via) {
    let d = daemon(
        via,
        vec![
            Script {
                snapshot_seq: 1,
                frames: vec![],
                drop_after: false,
            },
            Script {
                snapshot_seq: 5,
                frames: vec![],
                drop_after: false,
            },
        ],
    )
    .await;
    let (link, _c, mut s) = attach_via(&d, Fault::HalfOpen, quick_reconnect()).await;
    // The replay window is the sender's own setting; a short one keeps the
    // blackout short without changing what is proved (the default is 3 s).
    s.sender().set_input_ttl(Duration::from_millis(100));
    link.pause();
    s.sender().send_input(b"stale".to_vec()).unwrap();
    // The blackout outlasts the window.
    tokio::time::sleep(Duration::from_millis(400)).await;
    link.sever();
    link.resume();
    let deadline = tokio::time::Instant::now() + DEADLINE;
    let mut noticed_drop = false;
    loop {
        let item = tokio::time::timeout_at(deadline, s.next())
            .await
            .expect("stream stalled")
            .expect("stream error")
            .expect("stream ended");
        match item {
            StreamItem::Notice {
                code: Some(code), ..
            } if code == "input_dropped" => noticed_drop = true,
            StreamItem::Frame(EventFrame::PaneSnapshot { seq: 5, .. }) => break,
            _ => {}
        }
    }
    assert!(noticed_drop, "stale input must produce a visible notice");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        d.api.inputs.lock().unwrap().is_empty(),
        "keystrokes typed before the replay window closed were replayed into the program"
    );
}

async fn chaos_cancelling_next_mid_send_keeps_queued_input(via: Via) {
    let d = daemon(
        via,
        vec![Script {
            snapshot_seq: 1,
            frames: vec![],
            drop_after: false,
        }],
    )
    .await;
    let (link, _c, mut s) = attach_via(&d, Fault::HalfOpen, ReconnectPolicy::never()).await;
    link.pause();
    s.sender().send_input(b"keep me".to_vec()).unwrap();

    // Let next() consume the queue wakeup and block in the transport send.
    let result = tokio::time::timeout(Duration::from_millis(30), s.next()).await;
    assert!(result.is_err(), "the half-open send should remain pending");

    link.resume();
    // `next()` sends the queued input and then waits for frames the script never
    // produces, so it is polled in short slices (cancelling it while idle is
    // safe) until the daemon has the bytes.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while d.api.inputs.lock().unwrap().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "queued input never reached the daemon after the link resumed"
        );
        match tokio::time::timeout(Duration::from_millis(50), s.next()).await {
            Err(_) | Ok(Ok(Some(_))) => {}
            other => panic!("stream ended or failed before queued input was sent: {other:?}"),
        }
    }
    assert_eq!(
        d.api.inputs.lock().unwrap().as_slice(),
        &[b"keep me".to_vec()]
    );
}

async fn attach_input_queue_is_bounded_by_bytes(via: Via) {
    let d = daemon(
        via,
        vec![Script {
            snapshot_seq: 1,
            frames: vec![],
            drop_after: false,
        }],
    )
    .await;
    let (_link, _c, s) = attach_via(&d, Fault::HalfOpen, ReconnectPolicy::never()).await;
    let sender = s.sender();
    sender.send_input(vec![0; 256 * 1024]).unwrap();
    assert_eq!(
        sender.send_input(vec![1]),
        Err(ClientError::Unsupported("outgoing queue limit exceeded"))
    );
}

over_each_transport! {
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    hello_first_then_snapshot_then_deltas_and_input,
    reconnect_resnapshots_and_discards_stale_deltas,
    an_abrupt_close_is_a_transport_error_not_an_exit,
    an_unknown_session_is_refused_before_the_greeting,
    chaos_half_open_holds_attach_frames_until_link_resumes,
    chaos_reordered_deltas_are_never_applied_out_of_order,
    chaos_a_lost_delta_is_repaired_by_a_resnapshot,
    chaos_a_truncated_attach_frame_is_a_typed_error,
    chaos_latency_delays_but_never_loses_or_reorders_frames,
    chaos_a_severed_attach_reconnects_with_a_resnapshot,
    chaos_a_mutation_retried_after_a_lost_response_runs_once,
    chaos_an_unkeyed_mutation_with_a_lost_response_is_surfaced_not_retried,
    chaos_input_retried_after_a_lost_response_is_typed_once,
    chaos_input_sent_into_a_half_open_socket_is_not_lost_silently,
    chaos_input_queued_during_a_blackout_is_not_replayed_stale,
    chaos_cancelling_next_mid_send_keeps_queued_input,
    attach_input_queue_is_bounded_by_bytes,
}

/// The onboarding path of a phone: an invitation is redeemed with no token,
/// then the ordinary transport is rebuilt from the saved key and token.
#[cfg(feature = "iroh")]
#[tokio::test]
async fn a_phone_code_redeemed_over_iroh_authenticates_after_approval() {
    use thegn_client::platform::iroh_transport::pair;
    use thegn_client::platform::{IrohRelay, IrohTransport};
    use thegn_client::{HttpRequest, Transport as _};
    use thegn_core::control::{ScopeSet, TokenKind};
    use thegn_core::store::ControlStore as _;
    use thegn_svc::control::{auth, iroh as svc_iroh};

    let me = || HttpRequest {
        method: "GET",
        path: "/v1/me".into(),
        body: None,
        timeout: Some(Duration::from_secs(10)),
        idempotency_key: None,
    };

    let mut code = auth::mint(
        TokenKind::PairingCode,
        ScopeSet::parse("read"),
        "",
        None,
        None,
        1_000,
    );
    code.row.device_kind = Some("phone".into());
    code.row.device_policy = Some(
        thegn_core::device_policy::DevicePolicy::phone_default(["/work/a"])
            .to_json()
            .unwrap(),
    );
    let store = Arc::new(Mutex::new(Db::open_memory().unwrap()));
    store.lock().unwrap().put_pairing(&code.row).unwrap();
    let state = control_state(Arc::new(MockApi::default()), store.clone());

    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).unwrap();
    let endpoint = svc_iroh::bind_direct(secret).await.unwrap();
    let addr = svc_iroh::direct_address(&endpoint).unwrap();
    let server = tokio::spawn(svc_iroh::serve(endpoint, state));

    let addresses: Vec<String> = addr.ip_addrs().map(ToString::to_string).collect();
    let invitation = thegn_client::invitation::parse_invitation(
        &serde_json::json!({
            "v": 2,
            "endpoint_id": addr.id.to_string(),
            "addresses": addresses,
            "code": code.token,
        })
        .to_string(),
    )
    .unwrap();

    let saved_key = [31u8; 32];
    let key = || ::iroh::SecretKey::from_bytes(&saved_key);
    let paired = pair(&invitation, "my phone", key()).await.unwrap();
    assert!(!paired.approved, "phone pairings wait for approval");
    assert_eq!(paired.device_kind.as_deref(), Some("phone"));
    let policy = paired.device_policy.as_ref().unwrap();
    assert_eq!(policy.worktree_count, 1);
    assert!(!policy.capability_ids.is_empty());

    // The code is single use for any other device. (The same device may retry
    // until it is approved, which replaces its parked token.)
    let other_device = ::iroh::SecretKey::from_bytes(&[33; 32]);
    assert!(matches!(
        pair(&invitation, "my phone", other_device).await,
        Err(ClientError::Http { status: 401, .. })
    ));

    let transport = |key| {
        IrohTransport::new(addr.clone(), paired.token.clone(), IrohRelay::Disabled, key).unwrap()
    };
    let rebuilt = transport(key());
    let pending = rebuilt.request(me()).await.unwrap();
    assert_eq!(pending.status, 401, "not approved yet");

    let approved = store
        .lock()
        .unwrap()
        .approve_pairing(&paired.pairing_id, 2_000)
        .unwrap();
    assert!(approved);
    let reply = rebuilt.request(me()).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(reply.status, 200, "{body}");
    assert_eq!(body["pairing_id"], paired.pairing_id.as_str());
    assert_eq!(body["label"], "my phone");

    // The token is bound to the key it was paired with.
    let other = transport(::iroh::SecretKey::from_bytes(&[32; 32]));
    assert_ne!(other.request(me()).await.unwrap().status, 200);

    server.abort();
}
