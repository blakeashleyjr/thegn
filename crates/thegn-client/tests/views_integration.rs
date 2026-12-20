//! The view stream end to end: `thegn-client` against the real control router
//! over a temporary unix socket, with a scripted `ControlApi` that implements
//! the `subscribe_views` trait method the daemon's publisher implements.
//!
//! Proves the transport half of the contract: the greeting advertises
//! `views.v1`, subscribe commands reach the service, snapshots and deltas fold
//! into the client's cache, `views.get` answers over HTTP, a topic the service
//! refuses arrives as a gone frame, and closing the socket releases the
//! subscription.

#![cfg(unix)]

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use thegn_client::{
    Client, ClientError, Endpoint, ReconnectPolicy, TopicId, ViewEvent, ViewStream,
};
#[path = "chaos/mod.rs"]
mod chaos;
use chaos::{ChaosLink, Fault};
use thegn_core::control_wire::EventFrame;
use thegn_core::db::Db;
use thegn_core::store::LeaseRow;
use thegn_core::view::{FEATURE_VIEWS_V1, ViewReply};
use thegn_svc::control::http::{ControlState, router};
use thegn_svc::control::{
    AttachKind, AttachReply, ControlApi, ControlError, ControlResult, GitFileStatus, OpenSpec,
    SessionInfo, ViewControl, ViewSubscription,
};
use thegn_svc::ipc::{BindOutcome, IpcConnectInfo, IpcEndpoint, IpcListener};
use tokio::sync::mpsc;

/// Serves one topic, `status`, with a revision the test advances.
#[derive(Default)]
struct MockApi {
    state: Mutex<State>,
    /// Subscriptions opened and released (a release is the control handle
    /// being dropped, which the router does when the socket closes).
    opened: AtomicUsize,
    released: AtomicUsize,
    subscribe_calls: AtomicUsize,
    /// This mock's own handle: the router holds `Arc<dyn ControlApi>`, and the
    /// per-subscription control needs the concrete `Arc<MockApi>`.
    me: Mutex<Option<Arc<MockApi>>>,
    /// Deltas the bounded per-subscriber queue could not take.
    dropped: AtomicUsize,
}

#[derive(Default)]
struct State {
    rev: u64,
    count: u32,
    malformed: bool,
    subscribers: Vec<mpsc::Sender<EventFrame>>,
}

fn status_body(count: u32) -> String {
    format!(r#"{{"session_count":{count}}}"#)
}

impl MockApi {
    /// Change the status body and fan the delta out to every subscriber.
    fn publish(&self, count: u32) {
        let mut state = self.state.lock().unwrap();
        let base_rev = state.rev;
        state.rev += 1;
        state.count = count;
        let frame = EventFrame::ViewDelta {
            topic: "status".into(),
            epoch: 1,
            incarnation: 1,
            base_rev,
            rev: state.rev,
            body: status_body(count).into(),
        };
        // The per-subscriber queue is bounded: a delta it cannot take is lost,
        // exactly what the daemon's lagging-subscriber policy does. The client
        // must still converge (the next delta exposes the gap and it resubscribes).
        let lost = state
            .subscribers
            .iter()
            .filter(|tx| tx.try_send(frame.clone()).is_err())
            .count();
        self.dropped.fetch_add(lost, Ordering::SeqCst);
    }
}

struct MockControl {
    api: Arc<MockApi>,
    tx: mpsc::Sender<EventFrame>,
    held: Mutex<HashSet<TopicId>>,
}

impl ViewControl for MockControl {
    fn subscribe(&self, topics: &[TopicId]) {
        for topic in topics {
            if *topic != TopicId::Status {
                let gone = EventFrame::ViewGone {
                    topic: topic.wire(),
                    epoch: 1,
                    incarnation: 0,
                };
                assert!(self.tx.try_send(gone).is_ok());
                continue;
            }
            self.api.subscribe_calls.fetch_add(1, Ordering::SeqCst);
            let mut state = self.api.state.lock().unwrap();
            if state.rev == 0 {
                state.rev = 1;
            }
            let snapshot = EventFrame::ViewSnapshot {
                topic: "status".into(),
                epoch: 1,
                incarnation: 1,
                rev: state.rev,
                schema: 1,
                stale: false,
                stale_since_ms: None,
                body: if state.malformed {
                    "not json".into()
                } else {
                    status_body(state.count).into()
                },
            };
            assert!(self.tx.try_send(snapshot).is_ok());
            if self.held.lock().unwrap().insert(topic.clone()) {
                state.subscribers.push(self.tx.clone());
            }
        }
    }

    fn unsubscribe(&self, topics: &[TopicId]) {
        let mut held = self.held.lock().unwrap();
        for topic in topics {
            held.remove(topic);
        }
    }

    fn refresh(&self, _topics: &[TopicId]) {}
}

impl Drop for MockControl {
    fn drop(&mut self) {
        self.api.released.fetch_add(1, Ordering::SeqCst);
        let mut state = self.api.state.lock().unwrap();
        state.subscribers.retain(|tx| !tx.same_channel(&self.tx));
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
        Box::pin(async { Ok(Vec::new()) })
    }
    fn open(&self, _spec: OpenSpec) -> BoxFuture<'_, ControlResult<SessionInfo>> {
        unimplemented()
    }
    fn attach<'a>(
        &'a self,
        _client_id: &'a str,
        _session: &'a str,
        _kind: AttachKind,
        _rows: u16,
        _cols: u16,
        _history: bool,
    ) -> BoxFuture<'a, ControlResult<AttachReply>> {
        unimplemented()
    }
    fn detach<'a>(&'a self, _c: &'a str, _s: &'a str) -> BoxFuture<'a, ControlResult<()>> {
        unimplemented()
    }
    fn detach_attachment<'a>(
        &'a self,
        _c: &'a str,
        _s: &'a str,
        _attachment_id: u64,
    ) -> BoxFuture<'a, ControlResult<()>> {
        unimplemented()
    }
    fn send_input<'a>(&'a self, _s: &'a str, _b: Vec<u8>) -> BoxFuture<'a, ControlResult<()>> {
        unimplemented()
    }
    fn resize<'a>(&'a self, _s: &'a str, _r: u16, _c: u16) -> BoxFuture<'a, ControlResult<()>> {
        unimplemented()
    }
    fn snapshot<'a>(&'a self, _s: &'a str) -> BoxFuture<'a, ControlResult<EventFrame>> {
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
        _note: thegn_svc::control::PushedNote,
    ) -> BoxFuture<'_, ControlResult<i64>> {
        unimplemented()
    }
    fn lease_status(&self) -> BoxFuture<'_, ControlResult<Vec<LeaseRow>>> {
        unimplemented()
    }
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Arc<EventFrame>> {
        tokio::sync::broadcast::channel(4).1
    }
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn subscribe_views(&self) -> BoxFuture<'_, ControlResult<ViewSubscription>> {
        Box::pin(async move {
            let api = self.me.lock().unwrap().clone().expect("mock registered");
            self.opened.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = mpsc::channel(64);
            Ok(ViewSubscription {
                frames: rx,
                control: Box::new(MockControl {
                    api,
                    tx,
                    held: Mutex::new(HashSet::new()),
                }),
            })
        })
    }

    fn view_get<'a>(&'a self, topic: &'a TopicId) -> BoxFuture<'a, ControlResult<ViewReply>> {
        Box::pin(async move {
            if *topic != TopicId::Status {
                return Err(ControlError::NotFound(format!("view topic {topic}")));
            }
            let state = self.state.lock().unwrap();
            Ok(ViewReply {
                topic: topic.clone(),
                epoch: 1,
                incarnation: 1,
                rev: state.rev,
                schema: 1,
                stale: false,
                stale_since_ms: None,
                body: serde_json::json!({ "session_count": state.count }),
            })
        })
    }

    fn features(&self) -> Vec<String> {
        vec![FEATURE_VIEWS_V1.to_owned()]
    }
}

struct Daemon {
    api: Arc<MockApi>,
    socket: std::path::PathBuf,
    _dir: tempfile::TempDir,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn daemon() -> Daemon {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("control.sock");
    let api = Arc::new(MockApi::default());
    *api.me.lock().unwrap() = Some(api.clone());
    let state = ControlState {
        api: api.clone(),
        store: Arc::new(Mutex::new(Db::open_memory().unwrap())),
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
    };
    let BindOutcome::Bound(listener) =
        IpcListener::bind_exclusive(&IpcEndpoint::for_socket_path(&socket))
            .await
            .unwrap()
    else {
        panic!("a fresh temp socket cannot already be served");
    };
    let app = router(state).into_make_service_with_connect_info::<IpcConnectInfo>();
    let server = tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            panic!("control server: {e}");
        }
    });
    Daemon {
        api,
        socket,
        _dir: dir,
        server,
    }
}

async fn next(stream: &mut ViewStream) -> ViewEvent {
    tokio::time::timeout(Duration::from_secs(10), stream.next())
        .await
        .expect("stream stalled")
        .expect("stream error")
        .expect("stream ended")
}

const DEADLINE: Duration = Duration::from_secs(10);

/// A reconnect policy fast enough for a test.
fn quick_reconnect() -> ReconnectPolicy {
    ReconnectPolicy {
        base: Duration::from_millis(10),
        max: Duration::from_millis(50),
        max_attempts: Some(8),
    }
}

/// Read events until the cache holds `count` for `status` at the daemon's
/// latest revision, failing if the stream stalls or ends first. This is the
/// convergence invariant: whatever the link did, the client ends on the
/// latest state.
async fn converge(stream: &mut ViewStream, d: &Daemon, count: u32) {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        if stream
            .cache()
            .status()
            .is_some_and(|s| s.session_count == count)
            && stream.cache().rev(&TopicId::Status) == Some(d.api.state.lock().unwrap().rev)
        {
            return;
        }
        let event = tokio::time::timeout_at(deadline, stream.next())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "no convergence to {count}: cache holds {:?} at rev {:?}, daemon rev {}",
                    stream.cache().status().map(|s| s.session_count),
                    stream.cache().rev(&TopicId::Status),
                    d.api.state.lock().unwrap().rev
                )
            })
            .expect("stream error")
            .expect("stream ended");
        assert!(
            !matches!(event, ViewEvent::Removed(_)),
            "status was removed: {event:?}"
        );
    }
}

/// Wait until every subscription the daemon opened has been released.
async fn all_released(d: &Daemon) {
    for _ in 0..400 {
        let opened = d.api.opened.load(Ordering::SeqCst);
        if opened > 0 && d.api.released.load(Ordering::SeqCst) == opened {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!(
        "subscriptions leaked: opened {}, released {}",
        d.api.opened.load(Ordering::SeqCst),
        d.api.released.load(Ordering::SeqCst)
    );
}

async fn open_status(
    d: &Daemon,
    fault: Fault,
    policy: ReconnectPolicy,
) -> (Arc<ChaosLink>, Client, ViewStream) {
    let transport = thegn_client::default_transport(Endpoint::Unix(d.socket.clone())).unwrap();
    let link = ChaosLink::new(transport, fault);
    let client = thegn_client::Client::new(link.clone()).with_reconnect(policy);
    let mut stream = client.subscribe_views(&[TopicId::Status]).await.unwrap();
    assert!(matches!(next(&mut stream).await, ViewEvent::Hello(_)));
    assert_eq!(next(&mut stream).await, ViewEvent::Updated(TopicId::Status));
    (link, client, stream)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chaos_view_converges_after_lost_update_and_releases_slots() {
    let d = daemon().await;
    let transport = thegn_client::default_transport(Endpoint::Unix(d.socket.clone())).unwrap();
    let link = ChaosLink::new(transport, Fault::Latency(Duration::from_millis(1)));
    let c = thegn_client::Client::new(link.clone()).with_reconnect(ReconnectPolicy::never());

    // The greeting advertises the feature and the subscribe reaches the service.
    let mut s = c.subscribe_views(&[TopicId::Status]).await.unwrap();
    assert!(matches!(next(&mut s).await, ViewEvent::Hello(_)));
    assert!(s.hello().unwrap().supports(FEATURE_VIEWS_V1));

    // The snapshot arrives and folds into the cache.
    assert_eq!(next(&mut s).await, ViewEvent::Updated(TopicId::Status));
    assert_eq!(s.cache().rev(&TopicId::Status), Some(1));
    assert_eq!(s.cache().status().unwrap().session_count, 0);

    // Lose one complete update. The next delta exposes the revision gap and
    // makes the client resubscribe for a fresh snapshot.
    link.drop_next_frames(1);
    d.api.publish(7);
    d.api.publish(8);
    assert_eq!(next(&mut s).await, ViewEvent::Updated(TopicId::Status));
    assert_eq!(s.cache().rev(&TopicId::Status), Some(3));
    assert_eq!(s.cache().status().unwrap().session_count, 8);

    // A topic the service refuses (it serves a gone frame for `bars`) never
    // enters the cache, and the stream stays healthy.
    s.subscribe(&[TopicId::Unknown("bars".into())]).unwrap();
    d.api.publish(9);
    assert_eq!(next(&mut s).await, ViewEvent::Updated(TopicId::Status));
    assert!(s.cache().get(&TopicId::Unknown("bars".into())).is_none());

    // A one-shot read over HTTP, no subscription. The response can be lost
    // after the scripted router handled it; retrying the read succeeds.
    link.drop_next_response();
    assert!(matches!(
        c.view(&TopicId::Status).await,
        Err(ClientError::Transport(_))
    ));
    let reply = c.view(&TopicId::Status).await.unwrap();
    assert_eq!(reply.rev, 4);
    assert_eq!(reply.body["session_count"], 9);
    match c.view(&TopicId::Sessions).await {
        Err(ClientError::Http { status: 404, .. }) => {}
        other => panic!("expected a 404, got {other:?}"),
    }

    // A request lost before the daemon saw it is also just an error to retry.
    link.drop_next_request();
    assert!(matches!(
        c.view(&TopicId::Status).await,
        Err(ClientError::Transport(_))
    ));
    assert_eq!(c.view(&TopicId::Status).await.unwrap().rev, 4);

    // Closing the stream releases the subscription on the service.
    assert_eq!(d.api.opened.load(Ordering::SeqCst), 1);
    s.close().await.unwrap();
    all_released(&d).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_malformed_snapshot_does_not_resubscribe_in_a_loop() {
    let d = daemon().await;
    d.api.state.lock().unwrap().malformed = true;
    let transport = thegn_client::default_transport(Endpoint::Unix(d.socket.clone())).unwrap();
    let c = thegn_client::Client::new(transport).with_reconnect(ReconnectPolicy::never());
    let mut s = c.subscribe_views(&[TopicId::Status]).await.unwrap();
    assert!(matches!(next(&mut s).await, ViewEvent::Hello(_)));
    assert_eq!(next(&mut s).await, ViewEvent::Updated(TopicId::Status));
    assert!(matches!(
        s.cache().get(&TopicId::Status),
        Some(thegn_proto::view::ViewData::Malformed)
    ));
    assert!(matches!(
        next(&mut s).await,
        ViewEvent::Notice {
            code: Some(code),
            message
        } if code == "malformed_view" && message.contains("needs a newer app")
    ));

    // The retry is paced by the stream itself (1 s for the first), and happens
    // inside `next()`: drive it in short slices (cancelling it while idle is
    // safe) until the single allowed resubscribe has reached the daemon.
    assert!(
        tokio::time::timeout(Duration::from_secs(4), async {
            while d.api.subscribe_calls.load(Ordering::SeqCst) < 2 {
                if let Ok(Err(e)) = tokio::time::timeout(Duration::from_millis(50), s.next()).await
                {
                    panic!("the stream failed while waiting for the retry: {e}");
                }
            }
        })
        .await
        .is_ok()
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(8), s.next())
            .await
            .is_err()
    );
    assert!(
        d.api.subscribe_calls.load(Ordering::SeqCst) <= 2,
        "same malformed snapshot caused repeated subscribes"
    );
    s.close().await.unwrap();
    all_released(&d).await;
}

/// The malformed-topic backoff is paced INSIDE the idle wait: a good update
/// for the same stream is delivered at once, not after the retry delay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pending_malformed_retry_does_not_hold_up_a_good_update() {
    let d = daemon().await;
    d.api.state.lock().unwrap().malformed = true;
    let transport = thegn_client::default_transport(Endpoint::Unix(d.socket.clone())).unwrap();
    let c = thegn_client::Client::new(transport).with_reconnect(ReconnectPolicy::never());
    let mut s = c.subscribe_views(&[TopicId::Status]).await.unwrap();
    assert!(matches!(next(&mut s).await, ViewEvent::Hello(_)));
    assert_eq!(next(&mut s).await, ViewEvent::Updated(TopicId::Status));
    assert!(matches!(
        next(&mut s).await,
        ViewEvent::Notice { code: Some(code), .. } if code == "malformed_view"
    ));
    // The first retry is 1 s away. A valid delta that follows the held
    // (malformed) revision is applied well inside that.
    d.api.publish(7);
    let event = tokio::time::timeout(Duration::from_millis(500), s.next())
        .await
        .expect("an update was held up by the malformed topic's retry wait")
        .unwrap()
        .unwrap();
    assert_eq!(event, ViewEvent::Updated(TopicId::Status));
    assert!(matches!(
        s.cache().get(&TopicId::Status),
        Some(thegn_proto::view::ViewData::Status(_))
    ));
    s.close().await.unwrap();
    all_released(&d).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chaos_burst_under_latency_converges_to_the_latest_revision() {
    let d = daemon().await;
    let (_link, _c, mut s) = open_status(
        &d,
        Fault::Latency(Duration::from_millis(5)),
        ReconnectPolicy::never(),
    )
    .await;
    // A burst far larger than the per-subscriber queue, over a slow link.
    for n in 1..=300 {
        d.api.publish(n);
    }
    // The daemon's bounded queue dropped some of the burst. The next change
    // reveals the gap (its base revision is not the client's) and the client
    // resubscribes for a snapshot of the latest state.
    tokio::time::sleep(Duration::from_millis(200)).await;
    d.api.publish(300);
    converge(&mut s, &d, 300).await;
    // Whatever was lost on the way, one topic and one body are held.
    assert_eq!(s.cache().topics().count(), 1);
    s.close().await.unwrap();
    all_released(&d).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chaos_reordered_and_lost_updates_converge() {
    let d = daemon().await;
    let (link, _c, mut s) = open_status(&d, Fault::HalfOpen, ReconnectPolicy::never()).await;
    // Armed after the greeting: a reordered greeting would never be released.
    link.reorder_next_frames();
    // The first two updates arrive swapped: the chain is broken, the client
    // resubscribes, and the late one is ignored as stale.
    d.api.publish(1);
    d.api.publish(2);
    d.api.publish(3);
    converge(&mut s, &d, 3).await;

    // Several consecutive updates vanish.
    link.drop_next_frames(3);
    for n in 4..=7 {
        d.api.publish(n);
    }
    converge(&mut s, &d, 7).await;
    s.close().await.unwrap();
    all_released(&d).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chaos_truncated_frame_is_a_typed_error_and_frees_the_subscription() {
    let d = daemon().await;
    let transport = thegn_client::default_transport(Endpoint::Unix(d.socket.clone())).unwrap();
    let link = ChaosLink::new(transport, Fault::HalfOpen);
    let c = thegn_client::Client::new(link.clone()).with_reconnect(ReconnectPolicy::never());
    let mut s = c.subscribe_views(&[TopicId::Status]).await.unwrap();
    assert!(matches!(next(&mut s).await, ViewEvent::Hello(_)));

    // The next frame (the snapshot) is cut in half: the decoder reports it
    // rather than folding a partial body into the cache.
    link.truncate_next_frame();
    match tokio::time::timeout(DEADLINE, s.next()).await {
        Ok(Err(ClientError::Decode(_))) => {}
        other => panic!("expected a decode error for the truncated frame, got {other:?}"),
    }
    assert!(
        s.cache().status().is_none(),
        "a damaged frame must not reach the cache"
    );
    drop(s);
    all_released(&d).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chaos_half_open_view_catches_up_after_resume() {
    let d = daemon().await;
    let (link, _c, mut s) = open_status(&d, Fault::HalfOpen, ReconnectPolicy::never()).await;
    link.pause();
    for n in 1..=50 {
        d.api.publish(n);
    }
    // Nothing reaches a client behind a half-open link.
    assert!(
        tokio::time::timeout(Duration::from_millis(150), s.next())
            .await
            .is_err()
    );
    assert_ne!(s.cache().status().unwrap().session_count, 50);
    link.resume();
    converge(&mut s, &d, 50).await;
    s.close().await.unwrap();
    all_released(&d).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chaos_a_paused_client_cannot_make_the_daemon_queue_grow_without_bound() {
    let d = daemon().await;
    let (link, _c, mut s) = open_status(&d, Fault::HalfOpen, ReconnectPolicy::never()).await;
    link.pause();
    // Far more updates than any queue holds, while nobody reads.
    for n in 1..=5_000 {
        d.api.publish(n);
    }
    {
        let state = d.api.state.lock().unwrap();
        for tx in &state.subscribers {
            // The per-subscriber queue is bounded at 64: what does not fit is
            // dropped, not buffered.
            assert!(tx.max_capacity() - tx.capacity() <= 64);
        }
    }
    link.resume();
    // Whatever the queue dropped, the next change exposes the gap.
    tokio::time::sleep(Duration::from_millis(200)).await;
    d.api.publish(5_000);
    converge(&mut s, &d, 5_000).await;
    assert_eq!(s.cache().topics().count(), 1);
    s.close().await.unwrap();
    all_released(&d).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chaos_a_severed_link_reconnects_resubscribes_and_leaks_nothing() {
    let d = daemon().await;
    let (link, _c, mut s) = open_status(&d, Fault::HalfOpen, quick_reconnect()).await;
    link.sever();
    // The loss is announced, the cache is marked stale, and the new
    // connection greets and resnapshots.
    let mut saw_reconnecting = false;
    let mut saw_hello_again = false;
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while !(saw_reconnecting
        && saw_hello_again
        && s.cache().is_stale(&TopicId::Status) == Some(false))
    {
        match tokio::time::timeout_at(deadline, s.next())
            .await
            .expect("reconnect stalled")
            .expect("stream error")
            .expect("stream ended")
        {
            ViewEvent::Reconnecting { .. } => saw_reconnecting = true,
            ViewEvent::Hello(_) => saw_hello_again = true,
            _ => {}
        }
    }
    assert!(link.sockets_opened() >= 2);
    d.api.publish(42);
    converge(&mut s, &d, 42).await;
    s.close().await.unwrap();
    // The dead connection's subscription was released as well as the new one.
    all_released(&d).await;
    assert!(d.api.opened.load(Ordering::SeqCst) >= 2);
}
