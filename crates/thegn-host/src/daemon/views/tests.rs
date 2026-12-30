//! The hub's behaviour: pacing, subscriber gating, latest-value delivery,
//! identity, and the limits a hostile or slow subscriber meets.

use std::collections::HashSet;
use std::sync::atomic::AtomicUsize;

use futures::FutureExt as _;
use thegn_core::view::{ViewCache, ViewOutcome};

use super::*;

fn pacing() -> Pacing {
    Pacing {
        debounce: Duration::from_millis(400),
        min_interval: Duration::from_secs(2),
        max_wait: Duration::from_secs(5),
    }
}

fn register_paths(hub: &ViewHub, paths: impl IntoIterator<Item = String>) {
    let registered = paths
        .into_iter()
        .map(|path| (worktree_id(&path), path))
        .collect();
    *hub.inner.registered.write().unwrap() = registered;
}

fn panel_section(path: &str, section: PanelSection) -> TopicId {
    TopicId::PanelSection {
        worktree: worktree_id(path),
        section,
    }
}

#[tokio::test(start_paused = true)]
async fn a_fresh_hub_resolves_a_panel_in_the_same_worktrees_subscribe_command() {
    let path = "/work/first";
    let id = worktree_id(path);
    let body = serde_json::json!({
        "worktrees": [{
            "id": id.clone(),
            "path": path,
            "branch": "main",
            "repo_root": path,
            "location": "",
            "created_at": 0
        }],
        "truncated": false
    })
    .to_string();
    let builder = Counting::new(&body);
    let (hub, _events) = hub_with(&builder);
    let mut conn = hub.connect();
    conn.control.subscribe(&[
        TopicId::Worktrees,
        TopicId::PanelSection {
            worktree: id.clone(),
            section: PanelSection::Git,
        },
    ]);
    let panel = TopicId::PanelSection {
        worktree: id,
        section: PanelSection::Git,
    };
    let mut found = false;
    for _ in 0..4 {
        match tokio::time::timeout(Duration::from_secs(3), recv(&mut conn)).await {
            Ok(EventFrame::ViewSnapshot { topic, .. }) if TopicId::parse(&topic) == panel => {
                found = true;
                break;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(
        found,
        "the panel subscription must survive roster resolution"
    );
}

#[tokio::test(start_paused = true)]
async fn review_build_task_exists_only_while_a_subscriber_holds_it() {
    let builder = Counting::new(r#"{}"#);
    let (hub, _events) = hub_with(&builder);
    register_paths(&hub, ["/review-wt".to_owned()]);
    let topic = panel_section("/review-wt", PanelSection::Review);
    let mut conn = hub.connect();
    conn.control.subscribe(std::slice::from_ref(&topic));
    let _first = recv(&mut conn).await;
    assert_eq!(hub.active_topics(), 1);
    conn.control.unsubscribe(std::slice::from_ref(&topic));
    settle().await;
    assert_eq!(hub.active_topics(), 0);
}

// --- Pacer ---

#[test]
fn nothing_pending_means_no_deadline() {
    let pacer = Pacer::default();
    assert_eq!(pacer.deadline(&pacing()), None);
}

#[test]
fn a_poke_waits_for_quiet() {
    let mut pacer = Pacer::default();
    pacer.poke(1000);
    assert_eq!(pacer.deadline(&pacing()), Some(1400));
    pacer.poke(1300);
    assert_eq!(
        pacer.deadline(&pacing()),
        Some(1700),
        "each poke restarts the quiet period"
    );
}

#[test]
fn a_steady_stream_is_cut_at_max_wait() {
    let mut pacer = Pacer::default();
    for t in (0..20).map(|i| i * 300) {
        pacer.poke(t);
    }
    assert_eq!(pacer.deadline(&pacing()), Some(5000));
}

#[test]
fn builds_are_spaced_by_the_minimum_interval() {
    let mut pacer = Pacer::default();
    pacer.build_started(1000);
    pacer.poke(1100);
    assert_eq!(pacer.deadline(&pacing()), Some(3000));
    pacer.build_started(3000);
    assert_eq!(
        pacer.deadline(&pacing()),
        None,
        "starting a build clears the pending poke"
    );
    pacer.poke(9000);
    assert_eq!(pacer.deadline(&pacing()), Some(9400));
}

// --- output gate ---

#[test]
fn output_notifies_only_watched_worktrees_and_costs_nothing_otherwise() {
    let gate = OutputGate {
        active: AtomicUsize::new(0),
        watched: RwLock::new(HashMap::new()),
    };
    // No watcher: nothing to take, nothing to wake.
    gate.output(Some("/w"), None);
    let notify = Arc::new(Notify::new());
    gate.watch("/w/", notify.clone());
    assert_eq!(gate.active.load(Ordering::Relaxed), 1);
    let woke = |n: &Arc<Notify>| n.notified().now_or_never().is_some();
    gate.output(Some("/elsewhere"), None);
    assert!(!woke(&notify));
    gate.output(Some("/w"), None);
    assert!(woke(&notify));
    // A session with no worktree hint matches by cwd ancestry.
    gate.output(None, Some("/w/crates/x"));
    assert!(woke(&notify));
    gate.output(None, Some("/other/dir"));
    assert!(!woke(&notify));
    gate.output(None, None);
    assert!(!woke(&notify));
    gate.unwatch("/w", &notify);
    assert_eq!(gate.active.load(Ordering::Relaxed), 0);
    gate.output(Some("/w"), None);
    assert!(!woke(&notify));
    // Unwatching something never watched is harmless.
    gate.unwatch("/w", &notify);
}

// --- the hub, with a counting builder ---

struct Counting {
    builds: AtomicUsize,
    body: Mutex<String>,
    next: Mutex<Option<Built>>,
    /// While set, a build waits for it before answering (a build in flight).
    hold: Mutex<Option<Arc<Notify>>>,
    /// Builds running now, and the most that ever ran at once.
    inflight: AtomicUsize,
    peak: AtomicUsize,
}

impl Counting {
    fn new(body: &str) -> Arc<Self> {
        Arc::new(Self {
            builds: AtomicUsize::new(0),
            body: Mutex::new(body.to_owned()),
            next: Mutex::new(None),
            hold: Mutex::new(None),
            inflight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        })
    }
    fn builds(&self) -> usize {
        self.builds.load(Ordering::SeqCst)
    }
    fn set(&self, body: &str) {
        *self.body.lock().unwrap() = body.to_owned();
    }
}

impl TopicBuilder for Counting {
    fn build<'a>(&'a self, _topic: &'a TopicId) -> BoxFuture<'a, Built> {
        Box::pin(async move {
            self.builds.fetch_add(1, Ordering::SeqCst);
            let running = self.inflight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(running, Ordering::SeqCst);
            let hold = self.hold.lock().unwrap().clone();
            if let Some(hold) = hold {
                hold.notified().await;
            }
            self.inflight.fetch_sub(1, Ordering::SeqCst);
            if let Some(built) = self.next.lock().unwrap().take() {
                return built;
            }
            Built::Body(self.body.lock().unwrap().clone())
        })
    }
}

fn hub_with(builder: &Arc<Counting>) -> (ViewHub, broadcast::Sender<Arc<EventFrame>>) {
    let (events, _) = broadcast::channel(64);
    let hub = ViewHub::new(events.clone());
    hub.bind(builder.clone());
    (hub, events)
}

async fn recv(sub: &mut ViewSubscription) -> EventFrame {
    tokio::time::timeout(Duration::from_secs(5), sub.frames.recv())
        .await
        .expect("a frame within 5s")
        .expect("open")
}

/// Let spawned topic tasks and pumps run to their next await.
async fn settle() {
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
}

/// Move the paused clock forward. Tasks settle first, so a poke sent just
/// before has armed its timer at the current time rather than the later one.
async fn advance_by(d: Duration) {
    settle().await;
    tokio::time::advance(d).await;
    settle().await;
}

/// Everything a subscription has delivered so far, without waiting.
fn drain(sub: &mut ViewSubscription) -> Vec<EventFrame> {
    let mut frames = Vec::new();
    while let Ok(frame) = sub.frames.try_recv() {
        frames.push(frame);
    }
    frames
}

/// Everything a subscription delivers, letting its pump run between reads (the
/// frame queue is small, so one `try_recv` pass sees only what fits in it).
async fn drain_all(sub: &mut ViewSubscription) -> Vec<EventFrame> {
    let mut frames = Vec::new();
    loop {
        settle().await;
        let more = drain(sub);
        if more.is_empty() {
            return frames;
        }
        frames.extend(more);
    }
}

fn body_of(frame: &EventFrame) -> &str {
    match frame {
        EventFrame::ViewSnapshot { body, .. } | EventFrame::ViewDelta { body, .. } => body,
        other => panic!("not a body frame: {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn with_no_subscriber_nothing_runs_at_all() {
    let builder = Counting::new("{}");
    let (hub, events) = hub_with(&builder);
    // Everything that could poke a topic happens; nobody is listening.
    assert!(
        events.send(Arc::new(EventFrame::Sessions)).is_err(),
        "no receiver"
    );
    hub.poke(&TopicId::Sessions);
    hub.poke(&TopicId::Containers);
    hub.poke(&TopicId::Panel("/w".into()));
    hub.poke(&TopicId::Config);
    hub.poke(&TopicId::Shares);
    hub.poke(&TopicId::Lead);
    hub.poke(&TopicId::Plugins);
    note_output(Some("/w"), None);
    advance_by(Duration::from_secs(60)).await;
    assert_eq!(builder.builds(), 0);
    assert_eq!(hub.active_topics(), 0);
    assert_eq!(OUTPUT_GATE.active.load(Ordering::Relaxed), 0);
    // Connecting without subscribing runs nothing either: no topic, no pump.
    let _idle = hub.connect();
    settle().await;
    assert_eq!(builder.builds(), 0);
    assert_eq!(hub.active_topics(), 0);
    assert_eq!(hub.active_pumps(), 0);
}

#[tokio::test(start_paused = true)]
async fn the_first_subscriber_builds_once_and_later_ones_get_the_snapshot_without_a_build() {
    let builder = Counting::new(r#"{"n":1}"#);
    let (hub, _events) = hub_with(&builder);
    let mut a = hub.connect();
    a.control.subscribe(&[TopicId::Status]);
    let EventFrame::ViewSnapshot {
        topic,
        epoch,
        incarnation,
        rev,
        schema,
        stale,
        body,
        ..
    } = recv(&mut a).await
    else {
        panic!("first frame is a snapshot");
    };
    assert_eq!(
        (topic.as_str(), rev, schema, &*body, stale),
        ("status", 1, VIEW_SCHEMA, r#"{"n":1}"#, false)
    );
    assert_eq!(epoch, hub.inner.epoch);
    assert_ne!(incarnation, 0);
    assert_eq!(builder.builds(), 1);

    // A second subscriber is answered from the published snapshot with no new
    // build, in the same incarnation.
    let mut b = hub.connect();
    b.control.subscribe(&[TopicId::Status]);
    let EventFrame::ViewSnapshot {
        incarnation: b_inc,
        rev: b_rev,
        ..
    } = recv(&mut b).await
    else {
        panic!("a snapshot");
    };
    assert_eq!((b_inc, b_rev), (incarnation, 1));
    settle().await;
    assert_eq!(builder.builds(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_persisted_body_is_the_immediate_stale_snapshot_before_the_live_publish() {
    let dir = tempfile::tempdir().unwrap();
    let snapshots = persistence::SnapshotStore::new(dir.path().to_path_buf());
    persistence::write_snapshot(&snapshots.path(&TopicId::Status), br#"{"n":0}"#).unwrap();
    let builder = Counting::new(r#"{"n":1}"#);
    // The live build is slow: the persisted copy is what the subscriber sees
    // first. (A live build that beats the disk read publishes alone; a stale
    // copy is never delivered after a live one.)
    let release = Arc::new(Notify::new());
    *builder.hold.lock().unwrap() = Some(release.clone());
    let (events, _) = broadcast::channel(64);
    let hub = ViewHub::with_identity_and_snapshots(
        events.clone(),
        FRAME_QUEUE,
        new_epoch(),
        persistence::SnapshotStore::new(dir.path().to_path_buf()),
    );
    hub.bind(builder.clone());
    let mut subscription = hub.connect();
    subscription.control.subscribe(&[TopicId::Status]);
    let EventFrame::ViewSnapshot {
        body,
        stale,
        stale_since_ms,
        ..
    } = recv(&mut subscription).await
    else {
        panic!("persisted first frame is a snapshot");
    };
    assert!(stale);
    assert!(
        stale_since_ms.is_some(),
        "the persisted copy says when it was written"
    );
    assert_eq!(&*body, r#"{"n":0}"#);
    release.notify_one();
    let EventFrame::ViewSnapshot {
        body,
        stale,
        stale_since_ms,
        ..
    } = recv(&mut subscription).await
    else {
        panic!("live build confirms the snapshot");
    };
    assert!(!stale);
    assert_eq!(stale_since_ms, None, "a live body has no stale time");
    assert_eq!(&*body, r#"{"n":1}"#);
    assert_eq!(builder.builds(), 1);
}

/// A hub whose snapshot directory already holds `persisted` for `topic`.
fn hub_with_persisted(
    builder: &Arc<Counting>,
    topic: &TopicId,
    persisted: &str,
) -> (ViewHub, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let snapshots = persistence::SnapshotStore::new(dir.path().to_path_buf());
    persistence::write_snapshot(&snapshots.path(topic), persisted.as_bytes()).unwrap();
    let (events, _) = broadcast::channel(64);
    let hub = ViewHub::with_identity_and_snapshots(
        events,
        FRAME_QUEUE,
        new_epoch(),
        persistence::SnapshotStore::new(dir.path().to_path_buf()),
    );
    hub.bind(builder.clone());
    (hub, dir)
}

/// H2: a persisted body is the fallback of last resort, never the answer to a
/// get that a build can serve. A cold topic with a persisted copy is built
/// (bounded) and answers fresh; after a mutation and the pacing floor, the
/// next get carries the new body, never the persisted or the earlier one.
#[tokio::test(start_paused = true)]
async fn views_get_replaces_a_persisted_body_with_a_fresh_build_after_a_mutation() {
    let builder = Counting::new(r#"{"n":1}"#);
    let (hub, _dir) = hub_with_persisted(&builder, &TopicId::Status, r#"{"n":0}"#);

    let first = hub.get(&TopicId::Status).await.unwrap();
    assert!(!first.stale, "a build that fits the bound is never stale");
    assert_eq!(first.body, serde_json::json!({"n": 1}));

    builder.set(r#"{"n":2}"#);
    advance_by(Duration::from_secs(3)).await;
    let second = hub.get(&TopicId::Status).await.unwrap();
    assert!(!second.stale);
    assert_eq!(second.body, serde_json::json!({"n": 2}));
    assert_eq!(builder.builds(), 2);
    // However often it is asked, the persisted body is not served again.
    for _ in 0..20 {
        let reply = hub.get(&TopicId::Status).await.unwrap();
        assert_eq!(reply.body, serde_json::json!({"n": 2}));
        assert!(!reply.stale);
    }
}

/// H2: only when the build cannot finish inside the bound does a get serve
/// the persisted body (marked stale, with the time it was written), and once
/// the slow build finishes the next get answers fresh.
#[tokio::test(start_paused = true)]
async fn a_slow_build_serves_the_persisted_body_stale_then_the_fresh_one() {
    let builder = Counting::new(r#"{"n":1}"#);
    let release = Arc::new(Notify::new());
    *builder.hold.lock().unwrap() = Some(release.clone());
    let (hub, _dir) = hub_with_persisted(&builder, &TopicId::Status, r#"{"n":0}"#);

    for _ in 0..5 {
        let asking = hub.clone();
        let get = tokio::spawn(async move { asking.get(&TopicId::Status).await });
        advance_by(Duration::from_secs(3)).await;
        let reply = get
            .await
            .unwrap()
            .expect("a persisted body answers the slow get");
        assert!(reply.stale);
        assert!(reply.stale_since_ms.is_some());
        assert_eq!(reply.body, serde_json::json!({"n": 0}));
    }

    *builder.hold.lock().unwrap() = None;
    release.notify_waiters();
    release.notify_one();
    advance_by(Duration::from_secs(3)).await;
    let reply = hub.get(&TopicId::Status).await.unwrap();
    assert!(!reply.stale, "the slow build finished, so the get is fresh");
    assert_eq!(reply.stale_since_ms, None);
    assert_eq!(reply.body, serde_json::json!({"n": 1}));
}

/// M3: however many stale answers ask for it, at most one detached warm-up
/// exists per topic: fifty requests start one build, and the next one waits for
/// the pacing floor rather than building at once.
#[tokio::test(start_paused = true)]
async fn warm_ups_are_one_per_topic_and_paced() {
    let builder = Counting::new(r#"{"n":1}"#);
    let (hub, _events) = hub_with(&builder);
    for _ in 0..50 {
        hub.inner.warm_once(TopicId::Status);
    }
    settle().await;
    assert_eq!(builder.builds(), 1, "fifty requests, one warm-up");
    for _ in 0..50 {
        hub.inner.warm_once(TopicId::Status);
    }
    settle().await;
    assert_eq!(builder.builds(), 1, "the next warm-up waits out the floor");
    advance_by(Duration::from_secs(3)).await;
    assert_eq!(builder.builds(), 2, "and builds once when it has passed");
}

#[tokio::test(start_paused = true)]
async fn an_unchanged_rebuild_publishes_nothing_and_a_change_sends_a_delta() {
    let builder = Counting::new(r#"{"n":1}"#);
    let (hub, events) = hub_with(&builder);
    let mut a = hub.connect();
    a.control.subscribe(&[TopicId::Sessions]);
    let EventFrame::ViewSnapshot { incarnation, .. } = recv(&mut a).await else {
        panic!("a snapshot first");
    };

    // A feed hint with the same body: rebuilt, but nothing is sent.
    events.send(Arc::new(EventFrame::Sessions)).unwrap();
    advance_by(Duration::from_secs(1)).await;
    assert_eq!(builder.builds(), 2);
    assert!(drain(&mut a).is_empty(), "unchanged body: no frame");

    builder.set(r#"{"n":2}"#);
    events
        .send(Arc::new(EventFrame::SessionExit {
            session: "s".into(),
            code: None,
        }))
        .unwrap();
    let frame = recv(&mut a).await;
    assert_eq!(
        frame,
        EventFrame::ViewDelta {
            topic: "sessions".into(),
            epoch: hub.inner.epoch,
            incarnation,
            base_rev: 1,
            rev: 2,
            body: r#"{"n":2}"#.into()
        }
    );
    // Frames the topic does not listen to never rebuild it.
    let before = builder.builds();
    events
        .send(Arc::new(EventFrame::Activity { json: "{}".into() }))
        .unwrap();
    advance_by(Duration::from_secs(10)).await;
    assert_eq!(builder.builds(), before);
}

#[tokio::test(start_paused = true)]
async fn bursts_of_hints_coalesce_into_one_build() {
    let builder = Counting::new("{}");
    let (hub, events) = hub_with(&builder);
    let mut a = hub.connect();
    a.control.subscribe(&[TopicId::Sessions]);
    recv(&mut a).await;
    for _ in 0..50 {
        events.send(Arc::new(EventFrame::Sessions)).unwrap();
    }
    advance_by(Duration::from_secs(1)).await;
    assert_eq!(
        builder.builds(),
        2,
        "one initial build and one for the whole burst"
    );
}

#[tokio::test(start_paused = true)]
async fn the_last_unsubscribe_stops_the_topic_and_its_listeners() {
    let builder = Counting::new("{}");
    let (hub, events) = hub_with(&builder);
    let mut a = hub.connect();
    let mut b = hub.connect();
    a.control.subscribe(&[TopicId::Sessions, TopicId::Status]);
    b.control.subscribe(&[TopicId::Sessions]);
    recv(&mut a).await;
    recv(&mut a).await;
    recv(&mut b).await;
    assert_eq!(hub.active_topics(), 2);
    assert_eq!(hub.active_pumps(), 2);

    a.control.unsubscribe(&[TopicId::Sessions]);
    assert_eq!(hub.active_topics(), 2, "b still holds sessions");
    drop(b);
    assert_eq!(
        hub.active_topics(),
        1,
        "dropping a connection releases its topics"
    );
    a.control.unsubscribe(&[TopicId::Status]);
    assert_eq!(hub.active_topics(), 0);

    let builds = builder.builds();
    events.send(Arc::new(EventFrame::Sessions)).unwrap_or(0);
    advance_by(Duration::from_secs(60)).await;
    assert_eq!(
        builder.builds(),
        builds,
        "no builds after the last subscriber left"
    );
    // b's pump ended with b; a's runs until a's control handle goes.
    assert_eq!(hub.active_pumps(), 1);
    drop(a);
    settle().await;
    assert_eq!(hub.active_pumps(), 0, "no subscription, no pump");
}

/// What a client holding nothing but frames would believe: replays the frames
/// into a cache and checks every delta's `base_rev` against the previous
/// revision it was handed.
fn replay(frames: &[EventFrame], cache: &mut ViewCache) -> Vec<ViewOutcome> {
    frames.iter().map(|frame| cache.apply(frame)).collect()
}

#[tokio::test(start_paused = true)]
async fn a_slow_subscriber_converges_on_the_newest_body_without_another_change() {
    let builder = Counting::new(r#"{"session_count":0}"#);
    let (events, _) = broadcast::channel(64);
    // A queue of one: the consumer is behind after a single frame.
    let hub = ViewHub::with_queue(events, 1);
    hub.bind(builder.clone());
    let mut a = hub.connect();
    a.control.subscribe(&[TopicId::Status]);
    settle().await;
    // Publish a dozen revisions while the consumer reads nothing.
    for n in 1..=12 {
        builder.set(&format!(r#"{{"session_count":{n}}}"#));
        hub.poke(&TopicId::Status);
        advance_by(Duration::from_secs(3)).await;
    }
    // No further poke, no further change: just read.
    let frames = drain_all(&mut a).await;
    let mut cache = ViewCache::new();
    let outcomes = replay(&frames, &mut cache);
    assert!(
        outcomes
            .iter()
            .all(|outcome| matches!(outcome, ViewOutcome::Updated(_))),
        "every frame applies in order, with no resubscribe: {outcomes:?}"
    );
    assert_eq!(
        cache.status().map(|status| status.session_count),
        Some(12),
        "the consumer holds the newest body"
    );
    assert!(
        frames.len() <= 3,
        "intermediate revisions were skipped, not queued: {} frames",
        frames.len()
    );
    assert_eq!(cache.rev(&TopicId::Status), Some(13));
}

#[tokio::test(start_paused = true)]
async fn a_slow_subscriber_never_holds_up_a_fast_one() {
    let builder = Counting::new(r#"{"n":0}"#);
    let (events, _) = broadcast::channel(64);
    let hub = ViewHub::with_queue(events, 1);
    hub.bind(builder.clone());
    let mut slow = hub.connect();
    let mut fast = hub.connect();
    slow.control.subscribe(&[TopicId::Worktrees]);
    fast.control.subscribe(&[TopicId::Worktrees]);
    assert!(matches!(
        recv(&mut fast).await,
        EventFrame::ViewSnapshot { rev: 1, .. }
    ));
    // `slow` never reads again.
    for n in 1..=6 {
        builder.set(&format!(r#"{{"n":{n}}}"#));
        hub.poke(&TopicId::Worktrees);
        advance_by(Duration::from_secs(3)).await;
        let frame = recv(&mut fast).await;
        assert_eq!(
            body_of(&frame),
            format!(r#"{{"n":{n}}}"#),
            "the fast subscriber sees every revision as it happens"
        );
    }
    // And the slow one still ends up current when it finally reads.
    let mut last = None;
    while let Ok(Some(frame)) =
        tokio::time::timeout(Duration::from_millis(50), slow.frames.recv()).await
    {
        last = Some(frame);
    }
    assert_eq!(body_of(&last.expect("frames")), r#"{"n":6}"#);
}

#[tokio::test(start_paused = true)]
async fn fan_out_shares_one_body_between_subscribers() {
    let builder = Counting::new(r#"{"sessions":[]}"#);
    let (hub, _events) = hub_with(&builder);
    let mut conns: Vec<ViewSubscription> = (0..4).map(|_| hub.connect()).collect();
    for conn in &conns {
        conn.control.subscribe(&[TopicId::Sessions]);
    }
    let mut bodies = Vec::new();
    for conn in &mut conns {
        let EventFrame::ViewSnapshot { body, .. } = recv(conn).await else {
            panic!("a snapshot");
        };
        bodies.push(body);
    }
    for body in &bodies[1..] {
        assert!(
            Arc::ptr_eq(&bodies[0], body),
            "every subscriber holds the one published body"
        );
    }
    // The same for a later delta.
    builder.set(r#"{"sessions":[{"id":"s"}]}"#);
    hub.poke(&TopicId::Sessions);
    advance_by(Duration::from_secs(1)).await;
    let mut deltas = Vec::new();
    for conn in &mut conns {
        let EventFrame::ViewDelta { body, .. } = recv(conn).await else {
            panic!("a delta");
        };
        deltas.push(body);
    }
    for body in &deltas[1..] {
        assert!(Arc::ptr_eq(&deltas[0], body));
    }
}

#[tokio::test(start_paused = true)]
async fn resubscribing_resends_a_snapshot() {
    let builder = Counting::new(r#"{"n":1}"#);
    let (hub, _events) = hub_with(&builder);
    let mut a = hub.connect();
    a.control.subscribe(&[TopicId::Status]);
    recv(&mut a).await;
    a.control.subscribe(&[TopicId::Status]);
    assert!(matches!(
        recv(&mut a).await,
        EventFrame::ViewSnapshot { rev: 1, .. }
    ));
    assert_eq!(builder.builds(), 1);
    assert_eq!(hub.active_topics(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_subscriber_that_arrives_while_the_first_build_runs_gets_the_snapshot_once() {
    let builder = Counting::new(r#"{"n":1}"#);
    let release = Arc::new(Notify::new());
    *builder.hold.lock().unwrap() = Some(release.clone());
    let (hub, _events) = hub_with(&builder);
    let mut a = hub.connect();
    a.control.subscribe(&[TopicId::Status]);
    settle().await;
    assert_eq!(builder.builds(), 1, "the build is in flight");
    assert!(drain(&mut a).is_empty(), "nothing to send yet");
    // Subscribers arrive and re-subscribe while it runs.
    let mut b = hub.connect();
    b.control.subscribe(&[TopicId::Status]);
    a.control.subscribe(&[TopicId::Status]);
    settle().await;
    assert_eq!(builder.builds(), 1, "still one build for everyone");
    *builder.hold.lock().unwrap() = None;
    release.notify_one();
    for sub in [&mut a, &mut b] {
        assert!(matches!(
            recv(sub).await,
            EventFrame::ViewSnapshot { rev: 1, .. }
        ));
        settle().await;
        assert!(drain(sub).is_empty(), "exactly one frame each");
    }
}

#[tokio::test(start_paused = true)]
async fn unsubscribing_while_a_build_runs_sends_nothing_and_leaves_nothing() {
    let builder = Counting::new(r#"{"n":1}"#);
    let release = Arc::new(Notify::new());
    *builder.hold.lock().unwrap() = Some(release.clone());
    let (hub, _events) = hub_with(&builder);
    let mut a = hub.connect();
    a.control.subscribe(&[TopicId::Status]);
    settle().await;
    a.control.unsubscribe(&[TopicId::Status]);
    release.notify_one();
    advance_by(Duration::from_secs(5)).await;
    assert!(drain(&mut a).is_empty());
    assert_eq!(hub.active_topics(), 0, "the aborted build left no task");
    // The same subscriber can take the topic up again and is served normally.
    *builder.hold.lock().unwrap() = None;
    a.control.subscribe(&[TopicId::Status]);
    assert!(matches!(
        recv(&mut a).await,
        EventFrame::ViewSnapshot { rev: 1, .. }
    ));
}

#[tokio::test(start_paused = true)]
async fn a_new_incarnation_and_a_new_epoch_are_visible_to_a_client() {
    let builder = Counting::new(r#"{"session_count":1}"#);
    let (events, _) = broadcast::channel(64);
    let first = ViewHub::with_identity(events.clone(), 16, 1000);
    first.bind(builder.clone());
    let mut a = first.connect();
    a.control.subscribe(&[TopicId::Status]);
    let EventFrame::ViewSnapshot {
        epoch,
        incarnation,
        rev,
        ..
    } = recv(&mut a).await
    else {
        panic!("a snapshot");
    };
    assert_eq!((epoch, rev), (1000, 1));

    // The topic ends (its only subscriber leaves) and is created again: the
    // revisions restart, and the incarnation says so.
    a.control.unsubscribe(&[TopicId::Status]);
    assert_eq!(first.active_topics(), 0);
    a.control.subscribe(&[TopicId::Status]);
    let EventFrame::ViewSnapshot {
        epoch: epoch2,
        incarnation: incarnation2,
        rev: rev2,
        ..
    } = recv(&mut a).await
    else {
        panic!("a snapshot");
    };
    assert_eq!((epoch2, rev2), (1000, 1), "revisions restarted");
    assert_ne!(
        incarnation2, incarnation,
        "so the topic is a new incarnation"
    );

    // A restarted daemon is another epoch whose revisions start over too. A
    // client holding the old instance's body must not take its deltas.
    let second = ViewHub::with_identity(events, 16, 2000);
    second.bind(builder.clone());
    let mut b = second.connect();
    b.control.subscribe(&[TopicId::Status]);
    builder.set(r#"{"session_count":2}"#);
    let EventFrame::ViewSnapshot { epoch: epoch3, .. } = recv(&mut b).await else {
        panic!("a snapshot");
    };
    assert_eq!(epoch3, 2000);
    builder.set(r#"{"session_count":3}"#);
    second.poke(&TopicId::Status);
    advance_by(Duration::from_secs(1)).await;
    let delta = recv(&mut b).await;

    let mut cache = ViewCache::new();
    cache.apply(&EventFrame::ViewSnapshot {
        topic: "status".into(),
        epoch: 1000,
        incarnation: incarnation2,
        rev: 1,
        schema: VIEW_SCHEMA,
        stale: false,
        stale_since_ms: None,
        body: r#"{"session_count":1}"#.into(),
    });
    assert_eq!(
        cache.apply(&delta),
        ViewOutcome::NeedsResubscribe(TopicId::Status),
        "a delta from another daemon instance is not applied to the old body"
    );
}

#[tokio::test(start_paused = true)]
async fn unknown_topics_and_excess_topics_are_answered_with_gone() {
    let builder = Counting::new("{}");
    let (hub, _events) = hub_with(&builder);
    let mut a = hub.connect();
    a.control.subscribe(&[TopicId::Unknown("pins".into())]);
    assert_eq!(
        recv(&mut a).await,
        EventFrame::ViewGone {
            topic: "pins".into(),
            epoch: hub.inner.epoch,
            incarnation: 0,
        }
    );
    assert_eq!(hub.active_topics(), 0);
    let paths: Vec<String> = (0..MAX_TOPICS_PER_CONNECTION + 1)
        .map(|i| format!("/w{i}"))
        .collect();
    register_paths(&hub, paths.clone());
    let many: Vec<TopicId> = paths
        .iter()
        .map(|path| panel_section(path, PanelSection::Ci))
        .collect();
    let mut gone = 0;
    let mut snapshots = 0;
    // In chunks, draining between them.
    for chunk in many.chunks(32) {
        a.control.subscribe(chunk);
        for frame in drain_all(&mut a).await {
            match frame {
                EventFrame::ViewGone { topic, .. } => {
                    assert_eq!(topic, many.last().unwrap().wire());
                    gone += 1;
                }
                EventFrame::ViewSnapshot { .. } => snapshots += 1,
                other => panic!("unexpected {other:?}"),
            }
        }
    }
    assert_eq!((gone, snapshots), (1, MAX_TOPICS_PER_CONNECTION));
    // Releasing the connection releases every watch.
    drop(a);
    assert_eq!(hub.active_topics(), 0);
    assert_eq!(OUTPUT_GATE.active.load(Ordering::Relaxed), 0);
}

#[tokio::test(start_paused = true)]
async fn a_topic_that_goes_away_sends_gone_stops_and_frees_its_place() {
    let builder = Counting::new("{}");
    let (hub, _events) = hub_with(&builder);
    let mut a = hub.connect();
    // Fill the subscription to its cap.
    let paths: Vec<String> = (0..MAX_TOPICS_PER_CONNECTION)
        .map(|i| format!("/gone{i}"))
        .collect();
    // The git section is event/poke-driven with a 2 s floor; the CI section's
    // 30 s floor and refresh timers would make this a different test.
    register_paths(&hub, paths.clone());
    let topics: Vec<TopicId> = paths
        .iter()
        .map(|path| panel_section(path, PanelSection::Git))
        .collect();
    a.control.subscribe(&topics);
    assert_eq!(drain_all(&mut a).await.len(), MAX_TOPICS_PER_CONNECTION);
    // One of them ends.
    *builder.next.lock().unwrap() = Some(Built::Gone);
    hub.poke(&topics[7]);
    advance_by(Duration::from_secs(3)).await;
    let frames = drain_all(&mut a).await;
    let [
        EventFrame::ViewGone {
            topic,
            epoch,
            incarnation,
        },
    ] = frames.as_slice()
    else {
        panic!("exactly one gone notice, got {frames:?}");
    };
    assert_eq!(
        (topic.as_str(), *epoch),
        (topics[7].wire().as_str(), hub.inner.epoch)
    );
    assert_ne!(*incarnation, 0, "it names the incarnation that ended");
    assert_eq!(hub.active_topics(), MAX_TOPICS_PER_CONNECTION - 1);
    // The gone topic no longer counts against the cap: a new one is accepted.
    register_paths(&hub, vec!["/fresh".into()]);
    let fresh = panel_section("/fresh", PanelSection::Git);
    a.control.subscribe(std::slice::from_ref(&fresh));
    assert!(matches!(
        recv(&mut a).await,
        EventFrame::ViewSnapshot { .. }
    ));
    drop(a);
    assert_eq!(hub.active_topics(), 0);
    assert_eq!(OUTPUT_GATE.active.load(Ordering::Relaxed), 0);
}

#[tokio::test(start_paused = true)]
async fn hostile_topic_floods_and_churn_leave_nothing_running() {
    let builder = Counting::new("{}");
    let (hub, _events) = hub_with(&builder);
    let mut a = hub.connect();
    // A message naming thousands of topics no daemon serves: every one is
    // refused without a task, and the notices waiting are bounded.
    let junk: Vec<TopicId> = (0..5000)
        .map(|i| TopicId::Unknown(format!("junk{i}")))
        .collect();
    a.control.subscribe(&junk);
    let notices = drain_all(&mut a).await;
    assert!(
        notices.len() <= REFUSALS_WAITING + FRAME_QUEUE,
        "{} notices",
        notices.len()
    );
    assert!(
        notices
            .iter()
            .all(|frame| matches!(frame, EventFrame::ViewGone { .. }))
    );
    assert_eq!(hub.active_topics(), 0);
    assert_eq!(builder.builds(), 0);

    // Subscribe/unsubscribe churn of the same topics leaves no task behind.
    register_paths(&hub, vec!["/churn".into()]);
    let topic = panel_section("/churn", PanelSection::Ci);
    for _ in 0..500 {
        a.control.subscribe(std::slice::from_ref(&topic));
        a.control.unsubscribe(std::slice::from_ref(&topic));
    }
    advance_by(Duration::from_secs(10)).await;
    drain(&mut a);
    assert_eq!(hub.active_topics(), 0);
    assert_eq!(OUTPUT_GATE.active.load(Ordering::Relaxed), 0);
    // And the subscription still works.
    a.control.subscribe(&[TopicId::Status]);
    assert!(matches!(
        recv(&mut a).await,
        EventFrame::ViewSnapshot { .. }
    ));
}

#[tokio::test]
async fn an_unregistered_worktree_id_is_refused_after_one_roster_refresh() {
    let builder = Counting::new("{}");
    let (hub, _events) = hub_with(&builder);
    let mut sub = hub.connect();
    let topic = TopicId::PanelSection {
        worktree: "wt_0123456789abcdef".into(),
        section: PanelSection::Git,
    };
    sub.control.subscribe(std::slice::from_ref(&topic));
    assert!(
        matches!(recv(&mut sub).await, EventFrame::ViewGone { topic: wire, .. } if wire == topic.wire())
    );
    assert_eq!(
        builder.builds(),
        1,
        "one paced worktrees refresh is allowed"
    );
    assert_eq!(hub.active_topics(), 0);
}

#[tokio::test(start_paused = true)]
async fn containers_build_task_exists_only_while_a_subscriber_holds_it() {
    let builder = Counting::new(r#"{"items":[],"truncated":false}"#);
    let (hub, _events) = hub_with(&builder);
    let mut conn = hub.connect();
    conn.control.subscribe(&[TopicId::Containers]);
    let _first = recv(&mut conn).await;
    assert_eq!(hub.active_topics(), 1);
    conn.control.unsubscribe(&[TopicId::Containers]);
    settle().await;
    assert_eq!(hub.active_topics(), 0);
}

#[tokio::test]
async fn a_roster_rebuild_ends_panel_topics_for_removed_ids() {
    let builder = Counting::new("{}");
    let (hub, _events) = hub_with(&builder);
    let path = "/registered/worktree";
    let id = worktree_id(path);
    let panel = TopicId::PanelSection {
        worktree: id.clone(),
        section: PanelSection::Git,
    };
    let snapshot_path = hub.inner.snapshots.path(&panel);
    hub.inner
        .set_registered(&[thegn_svc::control::WorktreeInfo {
            id: id.clone(),
            path: path.into(),
            branch: "main".into(),
            repo_root: "/registered".into(),
            location: String::new(),
            created_at: 0,
        }]);

    let mut sub = hub.connect();
    let topic = TopicId::PanelSection {
        worktree: id,
        section: PanelSection::Git,
    };
    sub.control.subscribe(std::slice::from_ref(&topic));
    assert!(matches!(
        recv(&mut sub).await,
        EventFrame::ViewSnapshot { .. }
    ));
    // The live publish persists its body on a blocking thread; let that land
    // so the removal below is what the test observes, not a write racing it.
    for _ in 0..500 {
        if snapshot_path.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
        tokio::task::yield_now().await;
    }
    assert!(
        snapshot_path.exists(),
        "the live publish persisted its body"
    );

    hub.inner.set_registered(&[]);
    assert!(
        !snapshot_path.exists(),
        "removed worktree snapshots are deleted"
    );
    assert!(matches!(
        recv(&mut sub).await,
        EventFrame::ViewGone { topic: wire, .. } if wire == topic.wire()
    ));
    assert_eq!(hub.active_topics(), 0);
}

/// A builder whose cheap roster source is scripted: each read pops the next
/// `(delay, result)`, so a test can make an older read finish after a newer one.
struct Rostered {
    inner: Arc<Counting>,
    reads: Mutex<std::collections::VecDeque<RosterRead>>,
}

/// One scripted roster read: how long it takes, and what it yields.
type RosterRead = (Duration, Option<Roster>);

impl TopicBuilder for Rostered {
    fn build<'a>(&'a self, topic: &'a TopicId) -> BoxFuture<'a, Built> {
        self.inner.build(topic)
    }

    fn seed_roster(&self) -> Option<BoxFuture<'static, Option<Roster>>> {
        let (delay, roster) = self.reads.lock().unwrap().pop_front()?;
        Some(Box::pin(async move {
            tokio::time::sleep(delay).await;
            roster
        }))
    }
}

fn entry(path: &str) -> (String, String) {
    (worktree_id(path), path.to_owned())
}

fn rostered(reads: Vec<RosterRead>) -> (ViewHub, Arc<Counting>) {
    let inner = Counting::new("{}");
    let (events, _) = broadcast::channel(64);
    let hub = ViewHub::new(events);
    hub.bind(Arc::new(Rostered {
        inner: inner.clone(),
        reads: Mutex::new(reads.into()),
    }));
    (hub, inner)
}

fn registered_paths(hub: &ViewHub) -> Vec<String> {
    let mut paths: Vec<String> = hub
        .inner
        .registered
        .read()
        .unwrap()
        .values()
        .cloned()
        .collect();
    paths.sort();
    paths
}

/// H1(d): a mutating verb that changes the roster refreshes the panel-id
/// registry although nobody follows `worktrees`, so a panel subscribed right
/// afterwards resolves, and one for a removed worktree ends.
#[tokio::test(start_paused = true)]
async fn a_roster_change_registers_panels_with_no_worktrees_subscriber() {
    let first = "/repo/first";
    let (hub, builder) = rostered(vec![
        (Duration::ZERO, Some(vec![entry(first)])),
        (Duration::ZERO, Some(vec![])),
    ]);
    settle().await;
    assert!(
        registered_paths(&hub).is_empty(),
        "binding reads nothing: an idle host stays idle"
    );

    // `worktrees.create` finished: nobody subscribes to `worktrees`.
    hub.roster_changed();
    settle().await;
    assert_eq!(registered_paths(&hub), [first]);

    let mut sub = hub.connect();
    let panel = panel_section(first, PanelSection::Git);
    sub.control.subscribe(std::slice::from_ref(&panel));
    assert!(
        matches!(recv(&mut sub).await, EventFrame::ViewSnapshot { topic, .. } if topic == panel.wire()),
        "the panel resolves without a worktrees stream"
    );
    assert_eq!(builder.builds(), 1, "only the panel itself was built");

    // `worktrees.remove` finished: the panel's topic ends.
    hub.roster_changed();
    settle().await;
    assert!(matches!(
        recv(&mut sub).await,
        EventFrame::ViewGone { topic, .. } if topic == panel.wire()
    ));
}

/// Two roster reads in flight: the one that started later is the one applied,
/// however long the older one takes, and a failed read changes nothing.
#[tokio::test(start_paused = true)]
async fn the_newest_roster_read_wins_and_a_failed_read_changes_nothing() {
    let (hub, _builder) = rostered(vec![
        (Duration::from_secs(5), Some(vec![entry("/old")])),
        (Duration::from_secs(1), Some(vec![entry("/new")])),
        (Duration::ZERO, None),
    ]);
    // Two changes in quick succession: the first read is slow, the second fast.
    hub.roster_changed();
    hub.roster_changed();
    advance_by(Duration::from_secs(6)).await;
    assert_eq!(registered_paths(&hub), ["/new"], "the slow older read lost");

    hub.roster_changed();
    settle().await;
    assert_eq!(
        registered_paths(&hub),
        ["/new"],
        "a failed read is not an empty roster"
    );
}

/// Sidebar glyph facts stay cached across idle time and are dropped only by an
/// event or when the worktree leaves the roster.
#[tokio::test(start_paused = true)]
async fn sidebar_glyph_facts_are_event_invalidated_and_roster_scoped() {
    let (hub, _builder) = rostered(vec![(Duration::ZERO, Some(vec![entry("/a"), entry("/b")]))]);
    hub.roster_changed();
    settle().await;
    let roster = ["/a", "/b"];
    assert_eq!(hub.glyph_facts("/a"), None);
    hub.store_glyph_facts(
        [("/a".to_owned(), (1, 2, 3)), ("/b".to_owned(), (0, 0, 4))],
        roster,
    );
    assert_eq!(hub.glyph_facts("/a"), Some((1, 2, 3)));
    assert_eq!(hub.glyph_facts("/b"), Some((0, 0, 4)));

    // A poke of /a's git panel drops /a only.
    hub.poke(&panel_section("/a", PanelSection::Git));
    assert_eq!(hub.glyph_facts("/a"), None);
    assert_eq!(hub.glyph_facts("/b"), Some((0, 0, 4)));
    // A PR or CI poke says nothing about dirty/ahead/behind.
    hub.poke(&panel_section("/b", PanelSection::Pr));
    assert_eq!(hub.glyph_facts("/b"), Some((0, 0, 4)));

    // Passing the former cache TTL does not cause an idle git refresh.
    advance_by(Duration::from_secs(120)).await;
    assert_eq!(hub.glyph_facts("/b"), Some((0, 0, 4)));
    hub.poke(&panel_section("/b", PanelSection::Git));
    assert_eq!(hub.glyph_facts("/b"), None);

    // A worktree that left the roster is forgotten by the next store.
    hub.store_glyph_facts([("/a".to_owned(), (9, 9, 9))], ["/a"]);
    hub.store_glyph_facts([], ["/c"]);
    assert_eq!(hub.glyph_facts("/a"), None);
}

#[tokio::test(start_paused = true)]
async fn git_view_subscribers_do_not_rebuild_when_only_time_advances() {
    for topic in [
        TopicId::Sidebar,
        TopicId::Worktrees,
        panel_section("/idle-wt", PanelSection::Git),
    ] {
        let builder = Counting::new("{}");
        let (hub, _events) = hub_with(&builder);
        if let TopicId::PanelSection { .. } = &topic {
            register_paths(&hub, ["/idle-wt".to_owned()]);
        }
        let mut conn = hub.connect();
        conn.control.subscribe(std::slice::from_ref(&topic));
        let _initial = recv(&mut conn).await;
        assert_eq!(builder.builds(), 1, "initial build for {topic}");

        advance_by(Duration::from_secs(120)).await;
        assert_eq!(
            builder.builds(),
            1,
            "idle clock advance rebuilt {topic} without an event"
        );
    }
}

#[test]
fn worktree_topic_ids_are_stable_bounded_and_opaque() {
    let first = worktree_id("/registered/worktree");
    assert_eq!(first, worktree_id("/registered/worktree"));
    assert!(first.starts_with("wt_"));
    assert_eq!(first.len(), 19);
    assert!(!first.contains("registered"));
}

#[test]
fn legacy_panel_paths_resolve_to_all_three_id_keyed_sections() {
    let builder = Counting::new("{}");
    let (hub, _events) = hub_with(&builder);
    register_paths(&hub, vec!["/registered/worktree".into()]);

    let resolved = hub
        .inner
        .resolve_topics(&TopicId::Panel("/registered/./worktree/".into()))
        .expect("registered legacy path");
    assert_eq!(
        resolved,
        vec![
            panel_section("/registered/worktree", PanelSection::Git),
            panel_section("/registered/worktree", PanelSection::Pr),
            panel_section("/registered/worktree", PanelSection::Ci),
        ]
    );
    assert!(
        hub.inner
            .resolve_topics(&TopicId::Panel("/unregistered".into()))
            .is_none()
    );
}

#[test]
fn panel_provider_retries_back_off_and_success_resets_the_delay() {
    let pr = TopicId::PanelSection {
        worktree: "wt_0123456789abcdef".into(),
        section: PanelSection::Pr,
    };
    let ci = TopicId::PanelSection {
        worktree: "wt_0123456789abcdef".into(),
        section: PanelSection::Ci,
    };
    let base = Duration::from_secs(30);
    assert_eq!(panel_retry_delay(&pr, base, 0), base);
    assert_eq!(panel_retry_delay(&ci, base, 1), Duration::from_secs(60));
    assert_eq!(panel_retry_delay(&ci, base, 4), Duration::from_secs(300));
    assert_eq!(panel_retry_delay(&ci, base, 9), Duration::from_secs(300));
    assert_eq!(
        panel_retry_delay(&pr, base, 0),
        base,
        "success resets retries"
    );
    assert_eq!(
        panel_retry_delay(&TopicId::Worktrees, base, 4),
        base,
        "other topic timers are unchanged"
    );
    let review = panel_section("/review", PanelSection::Review);
    assert_eq!(
        spec_for(&review).unwrap().pacing.min_interval,
        Duration::from_secs(60)
    );
    assert!(spec_for(&review).unwrap().time_driven);
    assert_eq!(panel_retry_delay(&review, base, 1), base * 2);
}

#[tokio::test(start_paused = true)]
async fn a_failed_build_keeps_the_last_body_and_retries_on_the_next_poke() {
    let builder = Counting::new(r#"{"n":1}"#);
    let (hub, _events) = hub_with(&builder);
    let mut a = hub.connect();
    a.control.subscribe(&[TopicId::Worktrees]);
    recv(&mut a).await;
    *builder.next.lock().unwrap() = Some(Built::Failed);
    hub.poke(&TopicId::Worktrees);
    advance_by(Duration::from_secs(3)).await;
    assert!(drain(&mut a).is_empty());
    builder.set(r#"{"n":2}"#);
    hub.poke(&TopicId::Worktrees);
    advance_by(Duration::from_secs(3)).await;
    assert!(matches!(
        recv(&mut a).await,
        EventFrame::ViewDelta { rev: 2, .. }
    ));
}

#[tokio::test(start_paused = true)]
async fn panel_output_rebuilds_after_quiet_at_most_every_two_seconds() {
    let builder = Counting::new(r#"{"n":0}"#);
    let (hub, _events) = hub_with(&builder);
    register_paths(&hub, vec!["/work/panel-test".into()]);
    let topic = panel_section("/work/panel-test", PanelSection::Git);
    let mut a = hub.connect();
    a.control.subscribe(std::slice::from_ref(&topic));
    recv(&mut a).await;
    assert_eq!(builder.builds(), 1);

    // Output arrives; nothing rebuilds while it keeps coming...
    builder.set(r#"{"n":1}"#);
    for _ in 0..5 {
        note_output(Some("/work/panel-test"), None);
        advance_by(Duration::from_millis(100)).await;
    }
    assert_eq!(builder.builds(), 1, "still inside the quiet period");
    // ...and rebuilds once it goes quiet, but not before the 2s spacing.
    advance_by(Duration::from_millis(400)).await;
    assert_eq!(
        builder.builds(),
        1,
        "the 2s minimum interval has not elapsed"
    );
    advance_by(Duration::from_millis(1200)).await;
    assert_eq!(builder.builds(), 2);
    assert!(matches!(
        recv(&mut a).await,
        EventFrame::ViewDelta { rev: 2, .. }
    ));

    // Output under a session cwd inside the worktree counts too.
    note_output(None, Some("/work/panel-test/crates/x"));
    advance_by(Duration::from_secs(3)).await;
    assert_eq!(builder.builds(), 3);
    // No output, no timer: time passing alone rebuilds nothing.
    advance_by(Duration::from_secs(600)).await;
    assert_eq!(builder.builds(), 3);
    // Output elsewhere does not touch it.
    note_output(Some("/work/other"), None);
    advance_by(Duration::from_secs(10)).await;
    assert_eq!(builder.builds(), 3);
}

#[tokio::test(start_paused = true)]
async fn get_answers_from_the_stream_or_builds_once() {
    let builder = Counting::new(r#"{"n":1}"#);
    let (hub, _events) = hub_with(&builder);
    // Unsubscribed: one build, no stream identity, no task left behind.
    let reply = hub.get(&TopicId::Status).await.unwrap();
    assert_eq!(
        (reply.rev, reply.incarnation, reply.schema),
        (0, 0, VIEW_SCHEMA)
    );
    assert_eq!(reply.epoch, hub.inner.epoch, "the instance is always known");
    assert_eq!(reply.body, serde_json::json!({"n": 1}));
    assert_eq!(builder.builds(), 1);
    assert_eq!(hub.active_topics(), 0);
    // Streamed: answered from the published snapshot, no new build.
    let mut a = hub.connect();
    a.control.subscribe(&[TopicId::Status]);
    let EventFrame::ViewSnapshot { incarnation, .. } = recv(&mut a).await else {
        panic!("a snapshot");
    };
    let reply = hub.get(&TopicId::Status).await.unwrap();
    assert_eq!((reply.rev, reply.incarnation), (1, incarnation));
    assert_eq!(
        builder.builds(),
        1,
        "the subscribe was answered from the get's body, which is still fresh"
    );
    // Errors.
    assert!(matches!(
        hub.get(&TopicId::Unknown("nope".into())).await,
        Err(ControlError::NotFound(_))
    ));
    *builder.next.lock().unwrap() = Some(Built::Gone);
    assert!(matches!(
        hub.get(&TopicId::Worktrees).await,
        Err(ControlError::NotFound(_))
    ));
    advance_by(Duration::from_secs(3)).await;
    *builder.next.lock().unwrap() = Some(Built::Failed);
    advance_by(Duration::from_secs(3)).await;
    assert!(matches!(
        hub.get(&TopicId::Worktrees).await,
        Err(ControlError::Unavailable(_))
    ));
    advance_by(Duration::from_secs(3)).await;
    *builder.next.lock().unwrap() = Some(Built::Body("not json".into()));
    assert!(matches!(
        hub.get(&TopicId::Worktrees).await,
        Err(ControlError::Internal(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn get_rebuilds_after_the_source_changes_when_the_gate_floor_expires() {
    let builder = Counting::new(r#"{"n":1}"#);
    let (hub, _events) = hub_with(&builder);
    assert_eq!(hub.get(&TopicId::Status).await.unwrap().body["n"], 1);
    *builder.body.lock().unwrap() = r#"{"n":2}"#.into();
    advance_by(Duration::from_secs(3)).await;
    let updated = hub.get(&TopicId::Status).await.unwrap();
    assert_eq!(updated.body["n"], 2);
    assert!(!updated.stale);
}

// --- N1: pacing and single flight belong to the key, not the subscription ---

/// `metrics` is the registry row an attacker would pick: expensive builds, a
/// 1 s floor.
const FLOOR: Duration = Duration::from_secs(1);

#[tokio::test(start_paused = true)]
async fn subscribe_unsubscribe_churn_builds_at_most_once_per_floor() {
    let builder = Counting::new("{}");
    let (hub, _events) = hub_with(&builder);
    let mut a = hub.connect();
    for _ in 0..100 {
        a.control.subscribe(&[TopicId::Metrics]);
        settle().await;
        a.control.unsubscribe(&[TopicId::Metrics]);
        settle().await;
    }
    assert_eq!(
        builder.builds(),
        1,
        "a hundred cycles inside one floor cost one build"
    );
    assert_eq!(hub.active_topics(), 0);
    // The served body is the cached one, every time.
    a.control.subscribe(&[TopicId::Metrics]);
    assert!(matches!(
        recv(&mut a).await,
        EventFrame::ViewSnapshot { rev: 1, .. }
    ));
    // Once the floor has passed the next cycle may build, once.
    advance_by(FLOOR + Duration::from_millis(1)).await;
    a.control.unsubscribe(&[TopicId::Metrics]);
    for _ in 0..100 {
        a.control.subscribe(&[TopicId::Metrics]);
        settle().await;
        a.control.unsubscribe(&[TopicId::Metrics]);
        settle().await;
    }
    assert!(
        builder.builds() <= 2,
        "{} builds after two floors",
        builder.builds()
    );
}

#[tokio::test(start_paused = true)]
async fn a_hundred_parallel_gets_share_one_build_per_floor() {
    let builder = Counting::new(r#"{"targets":[]}"#);
    let release = Arc::new(Notify::new());
    *builder.hold.lock().unwrap() = Some(release.clone());
    let (hub, _events) = hub_with(&builder);
    let gets: Vec<_> = (0..100)
        .map(|_| {
            let hub = hub.clone();
            tokio::spawn(async move { hub.get(&TopicId::Metrics).await })
        })
        .collect();
    settle().await;
    assert_eq!(builder.builds(), 1, "one build in flight, the rest queue");
    *builder.hold.lock().unwrap() = None;
    release.notify_one();
    for get in gets {
        let reply = get.await.unwrap().expect("every get is answered");
        assert_eq!(reply.body, serde_json::json!({"targets": []}));
    }
    assert_eq!(builder.builds(), 1);
    // Sequential gets inside the floor are answered from the cache; after it,
    // one more build.
    for _ in 0..100 {
        hub.get(&TopicId::Metrics).await.unwrap();
    }
    assert_eq!(builder.builds(), 1);
    advance_by(FLOOR + Duration::from_millis(1)).await;
    for _ in 0..100 {
        hub.get(&TopicId::Metrics).await.unwrap();
    }
    assert_eq!(builder.builds(), 2);
}

#[tokio::test(start_paused = true)]
async fn refresh_obeys_the_same_floor_as_everything_else() {
    let builder = Counting::new("{}");
    let (hub, _events) = hub_with(&builder);
    let mut a = hub.connect();
    a.control.subscribe(&[TopicId::Metrics]);
    recv(&mut a).await;
    for i in 0..100 {
        builder.set(&format!(r#"{{"n":{i}}}"#));
        a.control.refresh(&[TopicId::Metrics]);
        settle().await;
    }
    advance_by(FLOOR / 2).await;
    assert_eq!(builder.builds(), 1, "inside the floor nothing rebuilds");
    advance_by(FLOOR).await;
    assert_eq!(
        builder.builds(),
        2,
        "a hundred refreshes coalesce into the one the floor allows"
    );
    // And churning the subscription does not get around it.
    for _ in 0..50 {
        a.control.unsubscribe(&[TopicId::Metrics]);
        a.control.subscribe(&[TopicId::Metrics]);
        a.control.refresh(&[TopicId::Metrics]);
    }
    settle().await;
    assert_eq!(builder.builds(), 2);
}

#[tokio::test(start_paused = true)]
async fn aliases_of_one_worktree_are_one_topic() {
    let builder = Counting::new("{}");
    let (hub, _events) = hub_with(&builder);
    register_paths(&hub, vec!["/work/wt".into()]);
    let a = hub.connect();
    let b = hub.connect();
    let aliases = [
        "panel:%2Fwork%2Fwt",
        "panel:%2Fwork%2Fwt%2F",
        "panel:%2Fwork%2F.%2Fwt",
        "panel:%2Fwork%2F%2Fwt",
    ];
    for raw in aliases {
        a.control.subscribe(&[TopicId::parse(raw)]);
    }
    b.control.subscribe(&[TopicId::parse(aliases[0])]);
    advance_by(Duration::from_secs(1)).await;
    assert_eq!(
        hub.active_topics(),
        3,
        "one task per section, shared across aliases"
    );
    assert_eq!(builder.builds(), 3);
    // `..` is no topic: it is answered gone, with nothing started.
    a.control
        .subscribe(&[TopicId::parse("panel:%2Fwork%2F..%2Fetc")]);
    settle().await;
    assert_eq!(hub.active_topics(), 3);
    // A hand-built alias pokes the same topic.
    hub.poke(&TopicId::Panel("/work/wt/".into()));
    advance_by(Duration::from_secs(3)).await;
    assert_eq!(
        builder.builds(),
        4,
        "the legacy path poke reached the git topic"
    );
    assert_eq!(hub.active_topics(), 3);
    drop(a);
    drop(b);
    assert_eq!(hub.active_topics(), 0);
}

#[tokio::test(start_paused = true)]
async fn concurrent_builds_are_capped_across_topics() {
    let builder = Counting::new("{}");
    let release = Arc::new(Notify::new());
    *builder.hold.lock().unwrap() = Some(release.clone());
    let (hub, _events) = hub_with(&builder);
    let mut a = hub.connect();
    let paths: Vec<String> = (0..20).map(|i| format!("/cap{i}")).collect();
    register_paths(&hub, paths.clone());
    let topics: Vec<TopicId> = paths
        .iter()
        .map(|path| panel_section(path, PanelSection::Ci))
        .collect();
    a.control.subscribe(&topics);
    settle().await;
    assert_eq!(
        builder.inflight.load(Ordering::SeqCst),
        MAX_CONCURRENT_BUILDS,
        "twenty topics, four builds at a time"
    );
    *builder.hold.lock().unwrap() = None;
    for _ in 0..20 {
        release.notify_one();
        settle().await;
    }
    drain_all(&mut a).await;
    assert_eq!(builder.builds(), 20);
    assert!(builder.peak.load(Ordering::SeqCst) <= MAX_CONCURRENT_BUILDS);
}

#[tokio::test]
async fn an_unbound_hub_ends_topics_and_refuses_reads() {
    let (events, _) = broadcast::channel(8);
    let hub = ViewHub::new(events);
    assert!(matches!(
        hub.get(&TopicId::Status).await,
        Err(ControlError::Unavailable(_))
    ));
    let mut a = hub.connect();
    a.control.subscribe(&[TopicId::Status]);
    let frame = tokio::time::timeout(Duration::from_secs(5), a.frames.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        frame,
        EventFrame::ViewGone { ref topic, .. } if topic == "status"
    ));
    // Binding twice keeps the first builder.
    let builder = Counting::new("{}");
    hub.bind(builder.clone());
    hub.bind(builder);
}

#[test]
fn the_registry_serves_every_known_topic_kind_once() {
    for topic in [
        TopicId::Sessions,
        TopicId::Worktrees,
        TopicId::Status,
        TopicId::Panel("/w".into()),
        TopicId::Notifications,
        TopicId::Calendar {
            year: 2026,
            month: 3,
        },
        TopicId::Pipeline,
        TopicId::Shares,
        TopicId::Containers,
        TopicId::Lead,
        panel_section("/w", PanelSection::Review),
    ] {
        assert!(spec_for(&topic).is_some(), "{topic}");
    }
    let config = spec_for(&TopicId::Config).unwrap();
    assert!(
        config.user_level && !config.time_driven,
        "the keybind layers are personal: a read-scoped pairing needs the grant"
    );
    let notifications = spec_for(&TopicId::Notifications).unwrap();
    assert!(notifications.user_level);
    assert!(!notifications.time_driven);
    let lead = spec_for(&TopicId::Lead).unwrap();
    assert!(lead.user_level && lead.time_driven);
    for topic in [
        TopicId::Sidebar,
        TopicId::Worktrees,
        panel_section("/w", PanelSection::Git),
    ] {
        assert!(
            !spec_for(&topic).unwrap().time_driven,
            "git facts are refreshed by events, never a topic timer: {topic}"
        );
    }
    let calendar = spec_for(&TopicId::Calendar {
        year: 2026,
        month: 3,
    })
    .unwrap();
    assert!(calendar.user_level && calendar.time_driven);
    assert_eq!(calendar.pacing.min_interval, Duration::from_secs(60));
    let pipeline = spec_for(&TopicId::Pipeline).unwrap();
    assert!(!pipeline.user_level && !pipeline.time_driven);
    let shares = spec_for(&TopicId::Shares).unwrap();
    assert!(shares.user_level && !shares.time_driven);
    // The service host's container estate is workspace data on a timer.
    let containers = spec_for(&TopicId::Containers).unwrap();
    assert!(!containers.user_level && containers.time_driven);
    let plugins = spec_for(&TopicId::Plugins).unwrap();
    assert!(
        plugins.user_level && plugins.time_driven,
        "segment text is personal; the liveness re-check is a timer"
    );
    let review = spec_for(&panel_section("/w", PanelSection::Review)).unwrap();
    assert!(review.time_driven);
    assert_eq!(review.pacing.min_interval, Duration::from_secs(60));
    assert!(spec_for(&TopicId::Unknown("pins".into())).is_none());
    let kinds: HashSet<_> = REGISTRY.iter().map(|s| s.kind).collect();
    assert_eq!(kinds.len(), REGISTRY.len());
    assert_eq!(
        features(),
        vec![
            "views.v1".to_owned(),
            "sidebar.v1".to_owned(),
            "review.v1".to_owned(),
            "notifications.v1".to_owned(),
            "calendar.v1".to_owned(),
            "pipeline.v1".to_owned(),
            "shares.v1".to_owned(),
            "containers.v1".to_owned(),
            "plugins.v1".to_owned(),
            "observer-readonly".to_owned(),
            // Added by the native-client work: attach input acknowledgements
            // and replayable mutations.
            "input-ack.v1".to_owned(),
            "idempotency.v1".to_owned()
        ]
    );
}

#[test]
fn ui_topic_input_writers_are_pinned_by_the_shrink_only_ratchet() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let ratchet = include_str!("../../../../../test/view-invalidation-ratchet.txt");
    let mut allowed = std::collections::BTreeSet::new();
    for line in ratchet
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        let (path, _) = line.split_once('|').expect("path|reason ratchet entry");
        assert!(
            allowed.insert(path.to_owned()),
            "duplicate ratchet path {path}"
        );
    }
    fn scan(
        dir: &std::path::Path,
        root: &std::path::Path,
        hits: &mut std::collections::BTreeSet<String>,
    ) {
        const WRITERS: &[&str] = &[
            "put_worktree(",
            "set_worktree_folder(",
            "set_worktree_order(",
            "set_workspace_order(",
            "put_workspace(",
            "delete_workspace(",
            "remove_workspace(",
            "rename_worktree(",
            "put_pr_cache(",
            "put_ci_cache(",
            "set_session_label",
            "label_session",
            "rename_session(",
            "set_worktree_title(",
            // Pipeline roster and share/forward rows (`view_db_watch`).
            "upsert_share(",
            "delete_share_generation(",
            "delete_share(",
            "upsert_forward(",
            "delete_forward(",
            "claim_dispatch",
            "put_dispatch_with_parent_check",
            "set_dispatch_status",
            "update_dispatch_status",
            "compare_and_set_dispatch_status",
            "set_dispatch_done_fenced",
            "bind_dispatch_session(",
        ];
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if path.file_name().is_some_and(|name| name == "daemon") {
                    continue;
                }
                scan(&path, root, hits);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                let name = path.file_name().unwrap().to_string_lossy();
                if name == "tests.rs" || name.ends_with("_tests.rs") {
                    continue;
                }
                // Inline test modules write fixtures, not production rows.
                // Whatever follows each module is still scanned.
                let source = std::fs::read_to_string(&path)
                    .unwrap()
                    .replace("\n#[cfg(all(test, unix))]\nmod ", "\n#[cfg(test)]\nmod ");
                let mut production = String::new();
                let mut rest = source.as_str();
                while let Some((before, module)) = rest.split_once("\n#[cfg(test)]\nmod ") {
                    production.push_str(before);
                    rest = module.split_once("\n}\n").map_or("", |(_, after)| after);
                }
                production.push_str(rest);
                if WRITERS.iter().any(|needle| production.contains(needle)) {
                    hits.insert(
                        path.strip_prefix(root)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
            }
        }
    }
    let mut hits = std::collections::BTreeSet::new();
    scan(&root.join("src"), root, &mut hits);
    assert_eq!(
        allowed, hits,
        "add new UI DB writers to the ratchet; remove entries only after routing them through a topic-poking verb"
    );
}
