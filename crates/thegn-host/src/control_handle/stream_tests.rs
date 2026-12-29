use std::sync::atomic::AtomicUsize;

use thegn_core::control_wire::{Hello, LeaseEventKind, PROTO_VERSION};

use super::*;

struct Counting(AtomicUsize);

impl Waker for Counting {
    fn wake(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn wake_count(counter: &Counting) -> usize {
    counter.0.load(Ordering::SeqCst)
}

fn hello() -> EventFrame {
    EventFrame::Hello(Hello {
        proto: PROTO_VERSION,
        proto_min: PROTO_VERSION,
        proto_max: PROTO_VERSION,
        server: "test".into(),
        scopes: Vec::new(),
        features: Vec::new(),
        limits: Box::default(),
    })
}

fn activity() -> EventFrame {
    EventFrame::Activity { json: "{}".into() }
}

fn lease() -> EventFrame {
    EventFrame::Lease {
        session: "s1".into(),
        kind: LeaseEventKind::Opened,
        expires_at: None,
    }
}

fn snapshot(seq: u64) -> EventFrame {
    EventFrame::PaneSnapshot {
        session: "s1".into(),
        seq,
        cols: 80,
        rows: 24,
        bytes: b"screen".to_vec(),
    }
}

fn delta(seq: u64) -> EventFrame {
    EventFrame::PaneDelta {
        session: "s1".into(),
        seq,
        bytes: vec![b'x'],
    }
}

/// A stream over a hand-fed source, greeted with `Hello`.
fn harness(
    state: StreamState,
    role: Role,
) -> (mpsc::Sender<EventFrame>, ControlStream, Arc<Counting>) {
    let (tx, rx) = mpsc::channel(512);
    let counter = Arc::new(Counting(AtomicUsize::new(0)));
    let stream = spawn(
        Feed {
            source: Source::Frames(rx),
            sink: Sink::Events,
            role,
        },
        state,
        vec![hello()],
        counter.clone(),
    );
    (tx, stream, counter)
}

async fn frames(stream: &mut ControlStream, count: usize) -> Vec<EventFrame> {
    let mut out = Vec::new();
    for _ in 0..count {
        match stream.next().await {
            Next::Frame(frame) => out.push(frame),
            other => panic!("expected a frame, got {other:?}"),
        }
    }
    out
}

#[test]
fn only_frames_that_change_what_is_drawn_wake_the_consumer() {
    assert!(!wakes(&hello()));
    assert!(!wakes(&lease()));
    for frame in [
        snapshot(1),
        delta(2),
        activity(),
        EventFrame::Sessions,
        EventFrame::SessionExit {
            session: "s1".into(),
            code: Some(0),
        },
        EventFrame::Lagged { missed: 3 },
        EventFrame::ViewSnapshot {
            topic: "sessions".into(),
            epoch: 1,
            incarnation: 1,
            rev: 1,
            schema: 1,
            stale: false,
            stale_since_ms: None,
            body: "{}".into(),
        },
        EventFrame::ViewGone {
            topic: "sessions".into(),
            epoch: 1,
            incarnation: 1,
        },
    ] {
        assert!(wakes(&frame), "{frame:?}");
    }
}

#[tokio::test]
async fn a_greeting_alone_delivers_a_frame_and_costs_no_wake() {
    let (_tx, mut stream, counter) = harness(StreamState::events(), Role::Events);
    assert_eq!(frames(&mut stream, 1).await, vec![hello()]);
    assert_eq!(wake_count(&counter), 0);
}

#[tokio::test]
async fn a_burst_wakes_once_and_the_next_burst_wakes_again_after_a_drain() {
    let (tx, mut stream, counter) = harness(StreamState::events(), Role::Events);
    for _ in 0..3 {
        tx.send(activity()).await.unwrap();
    }
    assert_eq!(frames(&mut stream, 4).await.len(), 4);
    assert_eq!(wake_count(&counter), 1, "three queued frames, one wake");

    // The consumer drains to empty, which re-arms the waker.
    assert_eq!(stream.try_next(), Next::Empty);
    tx.send(activity()).await.unwrap();
    assert_eq!(frames(&mut stream, 1).await, vec![activity()]);
    assert_eq!(wake_count(&counter), 2);
}

#[tokio::test]
async fn try_next_never_blocks_and_never_loses_a_frame_queued_after_the_empty_look() {
    let (tx, mut stream, counter) = harness(StreamState::events(), Role::Events);
    // Wait for the greeting to be queued, then drain it.
    loop {
        match stream.try_next() {
            Next::Frame(frame) => {
                assert_eq!(frame, hello());
                break;
            }
            Next::Empty => tokio::task::yield_now().await,
            Next::Ended(ended) => panic!("ended early: {ended:?}"),
        }
    }
    assert_eq!(stream.try_next(), Next::Empty);
    tx.send(activity()).await.unwrap();
    // The frame wakes us because the empty look above re-armed the waker.
    let mut woke = false;
    for _ in 0..1000 {
        if wake_count(&counter) == 1 {
            woke = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(woke, "a frame queued after an empty drain must wake");
    assert_eq!(stream.try_next(), Next::Frame(activity()));
}

#[tokio::test]
async fn a_full_queue_wakes_even_when_every_frame_in_it_is_non_waking() {
    let (tx, mut stream, counter) = harness(StreamState::events(), Role::Events);
    // Lease frames never wake. Fill the queue with them, with no consumer
    // reading: the pump must wake the consumer before it blocks.
    for _ in 0..(STREAM_QUEUE + 2) {
        tx.send(lease()).await.unwrap();
    }
    let mut woke = false;
    for _ in 0..1000 {
        if wake_count(&counter) > 0 {
            woke = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        woke,
        "a pump about to block on a full queue wakes the consumer"
    );
    // And nothing was lost: greeting plus every lease frame arrive in order.
    let all = frames(&mut stream, STREAM_QUEUE + 3).await;
    assert_eq!(all[0], hello());
    assert!(all[1..].iter().all(|frame| *frame == lease()));
}

#[tokio::test]
async fn an_attach_delivers_snapshot_then_deltas_and_ends_cleanly_on_exit() {
    let (tx, mut stream, counter) = harness(StreamState::attach("s1"), Role::Pane);
    tx.send(snapshot(5)).await.unwrap();
    tx.send(delta(6)).await.unwrap();
    tx.send(EventFrame::SessionExit {
        session: "s1".into(),
        code: Some(0),
    })
    .await
    .unwrap();
    let got = frames(&mut stream, 4).await;
    assert_eq!(got[0], hello());
    assert_eq!(got[1], snapshot(5));
    assert_eq!(got[2], delta(6));
    assert!(matches!(got[3], EventFrame::SessionExit { .. }));
    assert_eq!(stream.next().await, Next::Ended(StreamEnded::Clean));
    assert_eq!(
        stream.next().await,
        Next::Ended(StreamEnded::Clean),
        "repeats"
    );
    assert!(wake_count(&counter) >= 1);
}

#[tokio::test]
async fn a_stale_delta_is_dropped_without_a_wake_and_the_stream_stays_live() {
    let (tx, mut stream, counter) = harness(StreamState::attach("s1"), Role::Pane);
    tx.send(snapshot(5)).await.unwrap();
    assert_eq!(frames(&mut stream, 2).await.len(), 2);
    assert_eq!(stream.try_next(), Next::Empty);
    let before = wake_count(&counter);
    tx.send(delta(4)).await.unwrap();
    tx.send(delta(6)).await.unwrap();
    // Only the in-order delta arrives; the stale one was discarded silently.
    assert_eq!(frames(&mut stream, 1).await, vec![delta(6)]);
    assert_eq!(wake_count(&counter), before + 1);
}

#[tokio::test]
async fn a_sequence_gap_ends_the_stream_and_says_a_reconnect_helps() {
    let (tx, mut stream, _counter) = harness(StreamState::attach("s1"), Role::Pane);
    tx.send(snapshot(5)).await.unwrap();
    tx.send(delta(9)).await.unwrap();
    frames(&mut stream, 2).await;
    let Next::Ended(ended) = stream.next().await else {
        panic!("a gap ends the stream");
    };
    assert_eq!(
        ended,
        StreamEnded::SequenceGap {
            expected: 6,
            got: 9
        }
    );
    assert!(ended.reconnects());
}

#[tokio::test]
async fn lag_discards_deltas_until_the_resnapshot() {
    let (tx, mut stream, _counter) = harness(StreamState::attach("s1"), Role::Pane);
    tx.send(snapshot(5)).await.unwrap();
    tx.send(EventFrame::Lagged { missed: 40 }).await.unwrap();
    tx.send(delta(6)).await.unwrap();
    tx.send(snapshot(50)).await.unwrap();
    tx.send(delta(51)).await.unwrap();
    let got = frames(&mut stream, 5).await;
    assert_eq!(
        got,
        vec![
            hello(),
            snapshot(5),
            EventFrame::Lagged { missed: 40 },
            snapshot(50),
            delta(51)
        ]
    );
}

#[tokio::test]
async fn a_missing_greeting_is_a_protocol_end_that_reconnecting_will_not_fix() {
    let (tx, rx) = mpsc::channel(4);
    let mut stream = spawn(
        Feed {
            source: Source::Frames(rx),
            sink: Sink::Events,
            role: Role::Events,
        },
        StreamState::events(),
        Vec::new(),
        Arc::new(NoWake),
    );
    tx.send(activity()).await.unwrap();
    let Next::Ended(ended) = stream.next().await else {
        panic!("a first frame that is not Hello ends the stream");
    };
    assert!(matches!(ended, StreamEnded::Protocol(_)), "{ended:?}");
    assert!(!ended.reconnects());
}

struct NoWake;

impl Waker for NoWake {
    fn wake(&self) {}
}

#[tokio::test]
async fn the_source_closing_ends_the_stream_cleanly() {
    let (tx, mut stream, _counter) = harness(StreamState::events(), Role::Events);
    drop(tx);
    assert_eq!(frames(&mut stream, 1).await, vec![hello()]);
    assert_eq!(stream.next().await, Next::Ended(StreamEnded::Clean));
}

#[tokio::test]
async fn commands_a_stream_does_not_take_are_refused_before_they_are_queued() {
    for role in [Role::ObserverPane, Role::Events] {
        let (_tx, stream, _counter) = harness(StreamState::events(), role);
        let control = stream.control();
        assert_eq!(
            control.try_send(StreamCommand::Input(vec![b'a'])),
            Err(Refused::Unsupported),
            "{role:?}"
        );
        assert_eq!(
            control.try_send(StreamCommand::Resize { rows: 1, cols: 1 }),
            Err(Refused::Unsupported),
            "{role:?}"
        );
    }
    let (_tx, stream, _counter) = harness(StreamState::views(), Role::Views);
    assert_eq!(
        stream.control().try_send(StreamCommand::Input(vec![1])),
        Err(Refused::Unsupported)
    );
    assert_eq!(
        stream
            .control()
            .try_send(StreamCommand::Views(ViewCommand::Subscribe {
                topics: Vec::new()
            })),
        Ok(())
    );
}

#[tokio::test]
async fn closing_a_stream_ends_it_and_later_commands_report_closed() {
    let (_tx, mut stream, _counter) = harness(StreamState::attach("s1"), Role::Pane);
    let control = stream.control();
    control.send(StreamCommand::Close).await.unwrap();
    loop {
        if let Next::Ended(ended) = stream.next().await {
            assert_eq!(ended, StreamEnded::Clean);
            break;
        }
    }
    // The pump has finished and dropped its command receiver.
    let mut refused = None;
    for _ in 0..1000 {
        if let Err(error) = control.try_send(StreamCommand::Input(vec![b'a'])) {
            refused = Some(error);
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(refused, Some(Refused::Closed));
}

#[tokio::test]
async fn dropping_the_stream_releases_the_source() {
    let (tx, stream, _counter) = harness(StreamState::events(), Role::Events);
    drop(stream);
    // The pump notices the consumer is gone without another frame arriving, and
    // drops the source's receiver.
    tokio::time::timeout(std::time::Duration::from_secs(5), tx.closed())
        .await
        .expect("the pump ends when its consumer is dropped");
}

#[tokio::test]
async fn a_broadcast_source_applies_the_filter_and_signals_lag_only_when_asked() {
    let (feed, _) = broadcast::channel::<Arc<EventFrame>>(2);
    let filter = FeedFilter {
        kinds: Some(vec!["activity".to_owned()]),
        session: None,
        signal_lag: true,
    };
    let rx = feed.subscribe();
    let mut stream = spawn(
        Feed {
            source: Source::Broadcast { rx, filter },
            sink: Sink::Events,
            role: Role::Events,
        },
        StreamState::events(),
        vec![hello()],
        Arc::new(NoWake),
    );
    assert_eq!(frames(&mut stream, 1).await, vec![hello()]);
    feed.send(Arc::new(EventFrame::Sessions)).unwrap();
    feed.send(Arc::new(activity())).unwrap();
    // The `Sessions` frame is filtered out; the activity frame passes.
    assert_eq!(frames(&mut stream, 1).await, vec![activity()]);
    // Overrun the two-slot channel while the pump is not scheduled.
    for _ in 0..8 {
        feed.send(Arc::new(activity())).unwrap();
    }
    let mut saw_lag = false;
    for _ in 0..9 {
        if let Next::Frame(EventFrame::Lagged { missed }) = stream.next().await {
            assert!(missed > 0);
            saw_lag = true;
            break;
        }
    }
    assert!(saw_lag, "signal_lag surfaces the broadcast's loss");
}

#[tokio::test]
async fn a_session_exit_is_news_on_the_event_feed_and_does_not_end_it() {
    let (tx, mut stream, _counter) = harness(StreamState::events(), Role::Events);
    tx.send(EventFrame::SessionExit {
        session: "s1".into(),
        code: Some(0),
    })
    .await
    .unwrap();
    tx.send(activity()).await.unwrap();
    let got = frames(&mut stream, 3).await;
    assert!(matches!(got[1], EventFrame::SessionExit { .. }));
    assert_eq!(got[2], activity(), "the feed carries on after an exit");
}

// --- the wake protocol, across real threads -------------------------------------

/// A waker with the semantics a sleeping event loop has: a token that a wake
/// sets and a wait consumes, so a wake that lands while the "loop" is busy is
/// still seen on its next wait.
#[derive(Default)]
struct ParkWaker {
    token: Mutex<bool>,
    parked: std::sync::Condvar,
}

impl Waker for ParkWaker {
    fn wake(&self) {
        *self.token.lock().unwrap() = true;
        self.parked.notify_one();
    }
}

impl ParkWaker {
    /// Block until woken. `false` if nothing woke us within `bound`.
    fn wait(&self, bound: std::time::Duration) -> bool {
        let mut token = self.token.lock().unwrap();
        let deadline = std::time::Instant::now() + bound;
        while !*token {
            let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            token = self.parked.wait_timeout(token, left).unwrap().0;
        }
        *token = false;
        true
    }
}

/// The consumer parks until woken and drains until empty, exactly as the
/// frontend's loop does, while a multi-threaded runtime feeds it in bursts. A
/// frame that is queued without a wake leaves the consumer parked with frames
/// outstanding, which the watchdog turns into a failure instead of a hang.
///
/// The old protocol (clear a flag, then look; swap the flag after enqueueing)
/// could lose exactly one wake in a store-buffering window that a
/// current-thread runtime cannot reach. This test cannot prove its absence, but
/// it exercises the window at full rate on every run, and `WakeGate` explains
/// why the lock makes the window empty.
fn hammer(frames: usize, stall_every: usize) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let waker = Arc::new(ParkWaker::default());
    let (tx, rx) = mpsc::channel(1024);
    let mut stream = {
        let _enter = runtime.enter();
        spawn(
            Feed {
                source: Source::Frames(rx),
                sink: Sink::Events,
                role: Role::Events,
            },
            StreamState::events(),
            vec![hello()],
            waker.clone(),
        )
    };
    runtime.spawn(async move {
        for i in 0..frames {
            tx.send(activity()).await.unwrap();
            // Alternate tight bursts with gaps, so the consumer keeps reaching
            // an empty queue just as the next frame is being queued.
            if i % 5 == 0 {
                tokio::task::yield_now().await;
            }
            if i % 997 == 0 {
                tokio::time::sleep(std::time::Duration::from_micros(30)).await;
            }
        }
    });
    let want = frames + 1; // the greeting rides ahead of the frames
    let mut got = 0;
    let mut rounds = 0_usize;
    while got < want {
        loop {
            match stream.try_next() {
                Next::Frame(_) => got += 1,
                Next::Empty => break,
                // The producer is finished and dropped its sender, so the stream
                // ends cleanly right after the last frame; that is not early.
                Next::Ended(ended) => {
                    assert!(
                        got == want && ended == StreamEnded::Clean,
                        "ended early after {got} of {want} frames: {ended:?}"
                    );
                    break;
                }
            }
        }
        if got == want {
            break;
        }
        rounds += 1;
        if stall_every > 0 && rounds.is_multiple_of(stall_every) {
            // A slow consumer lets the bounded queue fill, which takes the
            // pump down its wait-for-room path.
            std::thread::sleep(std::time::Duration::from_micros(300));
        }
        assert!(
            waker.wait(std::time::Duration::from_secs(10)),
            "a queued frame was never announced: {got} of {want} consumed, then no wake for 10s"
        );
    }
}

#[test]
fn no_wake_is_lost_across_threads() {
    hammer(60_000, 0);
}

#[test]
fn no_wake_is_lost_when_the_consumer_is_slow_and_the_queue_fills() {
    hammer(60_000, 16);
}

// --- commands: what happens when the pump is behind ------------------------------

fn subscribe(topic: &str) -> StreamCommand {
    StreamCommand::Views(ViewCommand::Subscribe {
        topics: vec![thegn_core::view::TopicId::parse(topic)],
    })
}

#[test]
fn consecutive_input_coalesces_in_order_into_one_run() {
    let queue = CommandQueue::new();
    for piece in [&b"ab"[..], b"cd", b"e"] {
        queue.offer(StreamCommand::Input(piece.to_vec())).unwrap();
    }
    let batch = queue.take();
    assert_eq!(batch.input, b"abcde");
    assert_eq!(queue.take(), Batch::default(), "taking empties the queue");
}

#[test]
fn only_the_latest_resize_is_kept() {
    let queue = CommandQueue::new();
    for (rows, cols) in [(10, 10), (20, 30), (24, 80)] {
        queue.offer(StreamCommand::Resize { rows, cols }).unwrap();
    }
    assert_eq!(queue.take().resize, Some((24, 80)));
}

#[test]
fn view_commands_keep_their_order() {
    let queue = CommandQueue::new();
    queue.offer(subscribe("sessions")).unwrap();
    queue
        .offer(StreamCommand::Views(ViewCommand::Unsubscribe {
            topics: vec![thegn_core::view::TopicId::Sessions],
        }))
        .unwrap();
    let views = queue.take().views;
    assert!(matches!(views[0], ViewCommand::Subscribe { .. }));
    assert!(matches!(views[1], ViewCommand::Unsubscribe { .. }));
}

#[test]
fn input_past_the_high_water_mark_is_refused_not_dropped_and_taken_again_once_drained() {
    let queue = CommandQueue::with_limits(8, 4);
    queue.offer(StreamCommand::Input(vec![1; 6])).unwrap();
    assert_eq!(
        queue.offer(StreamCommand::Input(vec![2; 3])),
        Err(Refused::Full),
        "6 + 3 is past 8"
    );
    // What was refused left no trace in the queue.
    let batch = queue.take();
    assert_eq!(batch.input, vec![1; 6]);
    assert!(batch.refused, "the pump is told a consumer is waiting");
    assert_eq!(queue.offer(StreamCommand::Input(vec![2; 3])), Ok(()));
    assert!(!queue.take().refused);
}

#[test]
fn one_command_larger_than_the_mark_is_taken_when_nothing_is_waiting() {
    let queue = CommandQueue::with_limits(8, 4);
    queue.offer(StreamCommand::Input(vec![7; 100])).unwrap();
    assert_eq!(queue.take().input.len(), 100);
    // ...but not on top of bytes that are already waiting.
    queue.offer(StreamCommand::Input(vec![1])).unwrap();
    assert_eq!(
        queue.offer(StreamCommand::Input(vec![7; 100])),
        Err(Refused::Full)
    );
}

#[test]
fn view_commands_are_bounded_and_say_so() {
    let queue = CommandQueue::with_limits(8, 2);
    queue.offer(subscribe("sessions")).unwrap();
    queue.offer(subscribe("status")).unwrap();
    assert_eq!(queue.offer(subscribe("worktrees")), Err(Refused::Full));
    assert_eq!(queue.take().views.len(), 2);
    assert_eq!(queue.offer(subscribe("worktrees")), Ok(()));
}

#[test]
fn a_closed_queue_refuses_everything() {
    let queue = CommandQueue::new();
    queue.close();
    for command in [
        StreamCommand::Input(vec![1]),
        StreamCommand::Resize { rows: 1, cols: 1 },
        subscribe("sessions"),
        StreamCommand::Close,
    ] {
        assert_eq!(queue.offer(command), Err(Refused::Closed));
    }
}

#[tokio::test]
async fn a_refused_input_is_retryable_once_the_pump_has_made_room_and_woken_the_consumer() {
    let (_tx, mut stream, counter) = harness(StreamState::attach("s1"), Role::Pane);
    // The greeting is non-waking; take it and re-arm.
    assert_eq!(frames(&mut stream, 1).await, vec![hello()]);
    assert_eq!(stream.try_next(), Next::Empty);
    let control = stream.control();
    // Nothing here yields, so the pump has not run between these calls.
    control
        .try_send(StreamCommand::Input(vec![0; INPUT_HIGH_WATER]))
        .unwrap();
    assert_eq!(
        control.try_send(StreamCommand::Input(vec![1])),
        Err(Refused::Full)
    );
    // The pump drains the backlog and, because a command was refused, wakes
    // the consumer: no frame arrives, but the loop is told to retry.
    let mut woke = false;
    for _ in 0..1000 {
        if wake_count(&counter) == 1 {
            woke = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(woke, "the consumer is told when room is back");
    assert_eq!(stream.try_next(), Next::Empty);
    assert_eq!(control.try_send(StreamCommand::Input(vec![1])), Ok(()));
}

#[tokio::test]
async fn send_waits_for_room_instead_of_failing() {
    let (_tx, stream, _counter) = harness(StreamState::views(), Role::Views);
    let control = stream.control();
    for _ in 0..VIEW_COMMAND_CAP {
        control.try_send(subscribe("sessions")).unwrap();
    }
    assert_eq!(control.try_send(subscribe("status")), Err(Refused::Full));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        control.send(subscribe("status")),
    )
    .await
    .expect("room returns once the pump drains")
    .expect("accepted");
}

/// Regression: a view command that lost the race with the socket's own end
/// reported `Clean`, hiding why the socket ended.
#[tokio::test]
async fn a_view_command_racing_the_close_keeps_the_sockets_end_reason() {
    for (end, want) in [
        (
            StreamEnd::Protocol("policy".into()),
            StreamEnded::Protocol("policy".into()),
        ),
        (
            StreamEnd::TransportLost("reset".into()),
            StreamEnded::TransportLost("reset".into()),
        ),
    ] {
        let (_frames, mut stream) = ended_socket_views(end, Arc::new(NoWake));
        stream.control().try_send(subscribe("sessions")).unwrap();
        assert_eq!(stream.next().await, Next::Ended(want));
    }
}

#[test]
fn only_a_credential_close_reads_as_revoked() {
    let end = |why: &str| StreamEnded::from(StreamEnd::Protocol(why.into()));
    for reason in ["pairing revoked or expired", "credential revoked"] {
        let ended = end(&format!(
            "daemon closed the stream (close code 1008): {reason}"
        ));
        assert!(ended.access_revoked(), "{ended:?}");
        assert!(!ended.reconnects(), "{ended:?}");
    }
    for ended in [
        end("daemon closed the stream (close code 1008): rate_limited"),
        // The reason is peer text: quoting a revocation does not make one.
        end("daemon closed the stream (close code 1011): (close code 1008): credential revoked"),
        end("duplicate Hello"),
        StreamEnded::TransportLost("credential revoked".into()),
        StreamEnded::from(StreamEnd::CleanClose),
    ] {
        assert!(!ended.access_revoked(), "{ended:?}");
    }
}
