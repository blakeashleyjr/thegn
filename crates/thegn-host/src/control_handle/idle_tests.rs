//! The 0%-idle contract for the in-process host: with no subscriber and no
//! call, the service runs no task, no timer, no watcher and makes no forge call.
//!
//! Every producer the service has is either a tokio task (the view hub's topic
//! tasks, the pump of a stream), a blocking-pool job (every database read and
//! write goes through `spawn_blocking`) or a thread a task starts. So "idle" is
//! checked on a runtime that nothing else uses: no live task, no blocking-pool
//! thread, nobody subscribed to the event feed, no strong reference that a
//! hidden producer could be holding on the service, no bound socket.

use std::time::Duration;

use thegn_core::view::TopicId;

use super::fixture::hosted;
use super::{Next, StreamCommand};
use crate::testenv::IsolatedState;

const PROBE: &str = "thegn-idleprob";

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name(PROBE)
        .enable_all()
        .build()
        .expect("probe runtime")
}

/// How many of this process's threads belong to the probe runtime (its one
/// worker plus any blocking-pool thread it has started). `None` where the
/// process has no `/proc/self/task`.
fn probe_threads() -> Option<usize> {
    let tasks = std::fs::read_dir("/proc/self/task").ok()?;
    Some(
        tasks
            .filter_map(Result::ok)
            .filter(|task| {
                std::fs::read_to_string(task.path().join("comm"))
                    .is_ok_and(|comm| comm.trim() == PROBE)
            })
            .count(),
    )
}

/// The thread count once the runtime's own worker has started. A worker takes
/// its name inside the new thread, so reading `/proc` straight after `build()`
/// can still miss it on a loaded machine and read 0 where the settled answer
/// is 1; the baseline must not depend on that race.
fn settled_probe_threads() -> Option<usize> {
    let mut seen = probe_threads()?;
    for _ in 0..400 {
        if seen > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
        seen = probe_threads()?;
    }
    Some(seen)
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(150)).await;
}

#[test]
fn an_idle_in_process_service_spawns_no_task_thread_timer_or_socket() {
    let state = IsolatedState::new();
    let rt = runtime();
    let metrics = rt.metrics();
    assert_eq!(metrics.num_alive_tasks(), 0, "a fresh runtime is empty");
    let threads_before = settled_probe_threads();

    rt.block_on(async {
        let (handle, wakes) = hosted(&state, "idle");
        settle().await;

        let svc = handle.hosted_service();
        assert_eq!(
            svc.events.receiver_count(),
            0,
            "nothing listens to the event feed: no producer, no observer"
        );
        assert_eq!(
            std::sync::Arc::strong_count(svc),
            1,
            "the view hub holds the service weakly; no hidden task holds it"
        );
        assert!(svc.sessions.lock().await.is_empty());
        assert!(
            !handle.hosted_control_socket_bound().await,
            "the control socket is bound on the first session open, not before"
        );
        let socket = handle.hosted_control_socket().expect("hosted socket path");
        assert!(!socket.exists(), "no socket file at {}", socket.display());
        assert_eq!(wakes.count(), 0, "an idle service never wakes the frontend");
    });

    assert_eq!(
        metrics.num_alive_tasks(),
        0,
        "constructing and holding an idle service must leave no live task"
    );
    assert_eq!(
        probe_threads(),
        threads_before,
        "…and no blocking-pool thread (every database job would start one)"
    );
}

#[test]
fn reading_leaves_no_task_behind_and_work_exists_only_while_something_is_subscribed() {
    let state = IsolatedState::new();
    let rt = runtime();
    let metrics = rt.metrics();

    rt.block_on(async {
        let (handle, wakes) = hosted(&state, "reads");

        // A call is work; when it returns the service is idle again.
        assert!(handle.sessions().await.expect("sessions").is_empty());
        assert!(handle.worktrees().await.expect("worktrees").is_empty());
        assert_eq!(
            metrics.num_alive_tasks(),
            0,
            "a finished call leaves no task"
        );

        // A subscription is the only thing that starts producers…
        let mut views = handle
            .views(&[TopicId::Sessions])
            .await
            .expect("view stream");
        loop {
            match views.next().await {
                Next::Frame(thegn_core::control_wire::EventFrame::ViewSnapshot { .. }) => break,
                Next::Frame(_) => {}
                other => panic!("the stream ended early: {other:?}"),
            }
        }
        assert!(
            metrics.num_alive_tasks() > 0,
            "a held topic runs a task, and so does the stream's pump"
        );
        // The pump queues the frame under the gate and pulses the waker just
        // after releasing it (never across the waker call), so a consumer that
        // is already awake can read the frame a moment before the pulse lands.
        for _ in 0..500 {
            if wakes.count() > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(wakes.count() > 0, "the snapshot woke the frontend");

        // …and dropping it takes them away again.
        drop(views);
        let mut idle = false;
        for _ in 0..500 {
            if metrics.num_alive_tasks() == 0 {
                idle = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(idle, "tasks must end with the last subscriber");
        assert_eq!(handle.hosted_service().events.receiver_count(), 0);
    });
}

#[test]
fn a_quiet_stream_costs_no_wake_and_no_timer() {
    let state = IsolatedState::new();
    let rt = runtime();
    rt.block_on(async {
        let (handle, wakes) = hosted(&state, "quiet");
        let mut events = handle
            .events(Default::default())
            .await
            .expect("event stream");
        assert!(
            matches!(events.next().await, Next::Frame(_)),
            "the greeting"
        );
        assert_eq!(events.try_next(), Next::Empty);
        let before = wakes.count();
        settle().await;
        settle().await;
        assert_eq!(
            wakes.count(),
            before,
            "with nothing happening, nothing wakes the frontend"
        );
        assert_eq!(events.try_next(), Next::Empty);
        // Closing is a command, not a timeout.
        events
            .control()
            .send(StreamCommand::Close)
            .await
            .expect("close");
        assert!(matches!(events.next().await, Next::Ended(_)));
    });
}
