use super::*;

#[tokio::test(start_paused = true)]
async fn shutdown_deadline_aborts_actor_when_kill_mailbox_is_full() {
    let (svc, _rx) = service(0);
    let (msg_tx, _msg_rx) = mpsc::channel(1);
    assert!(msg_tx.try_send(SessionMsg::Kill).is_ok());
    svc.sessions
        .lock()
        .await
        .insert("s1".into(), shutdown_test_entry(msg_tx));

    let (actor_dropped_tx, actor_dropped_rx) = oneshot::channel::<()>();
    svc.actor_tasks.lock().await.push(tokio::spawn(async move {
        let _actor_dropped_tx = actor_dropped_tx;
        std::future::pending::<()>().await;
    }));

    let result = tokio::time::timeout(
        SHUTDOWN_DRAIN_DEADLINE + std::time::Duration::from_secs(1),
        svc.shutdown_sessions(),
    )
    .await;
    assert!(result.is_ok(), "shutdown must return at its drain deadline");
    assert!(svc.sessions.lock().await.is_empty());
    assert!(
        actor_dropped_rx.await.is_err(),
        "the outstanding actor task must be aborted"
    );
}

#[tokio::test(start_paused = true)]
async fn shutdown_joins_aborted_actor_before_returning() {
    struct DropFlag(std::sync::Arc<std::sync::atomic::AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    let (svc, _rx) = service(0);
    let (msg_tx, _msg_rx) = mpsc::channel(1);
    assert!(msg_tx.try_send(SessionMsg::Kill).is_ok());
    svc.sessions
        .lock()
        .await
        .insert("s1".into(), shutdown_test_entry(msg_tx));

    let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (started_tx, started_rx) = oneshot::channel();
    let actor_dropped = std::sync::Arc::clone(&dropped);
    svc.actor_tasks.lock().await.push(tokio::spawn(async move {
        let _drop_flag = DropFlag(actor_dropped);
        started_tx.send(()).expect("test observes actor start");
        std::future::pending::<()>().await;
    }));
    started_rx.await.expect("actor started before shutdown");

    svc.shutdown_sessions().await;

    assert!(
        dropped.load(std::sync::atomic::Ordering::Acquire),
        "actor drop cleanup must finish before shutdown returns"
    );
    assert!(svc.sessions.lock().await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn shutdown_drops_completed_and_aborted_actor_handles_before_returning() {
    struct DropFlag(std::sync::Arc<std::sync::atomic::AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    let (svc, _rx) = service(0);
    let (msg_tx, mut msg_rx) = mpsc::channel(1);
    let completed_dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pending_dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (pending_started_tx, pending_started_rx) = oneshot::channel();

    svc.sessions
        .lock()
        .await
        .insert("s1".into(), shutdown_test_entry(msg_tx));

    let pending_actor_dropped = Arc::clone(&pending_dropped);
    svc.actor_tasks.lock().await.push(tokio::spawn(async move {
        let _drop_flag = DropFlag(pending_actor_dropped);
        pending_started_tx
            .send(())
            .expect("test observes pending actor start");
        std::future::pending::<()>().await;
    }));

    let sessions = Arc::clone(&svc.sessions);
    let completed_actor_dropped = Arc::clone(&completed_dropped);
    svc.actor_tasks.lock().await.push(tokio::spawn(async move {
        let _drop_flag = DropFlag(completed_actor_dropped);
        if matches!(msg_rx.recv().await, Some(SessionMsg::Kill)) {
            sessions.lock().await.remove("s1");
        }
    }));
    pending_started_rx.await.expect("pending actor started");

    svc.shutdown_sessions().await;

    assert!(
        completed_dropped.load(std::sync::atomic::Ordering::Acquire),
        "completed actor drop cleanup must finish before shutdown returns"
    );
    assert!(
        pending_dropped.load(std::sync::atomic::Ordering::Acquire),
        "aborted actor drop cleanup must finish before shutdown returns"
    );
    assert!(svc.sessions.lock().await.is_empty());
}

#[tokio::test]
async fn shutdown_bounds_abort_join_for_blocking_actor_task() {
    let (svc, _rx) = service(0);
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (finished_tx, finished_rx) = oneshot::channel();
    svc.actor_tasks
        .lock()
        .await
        .push(tokio::task::spawn_blocking(move || {
            started_tx
                .send(())
                .expect("test observes blocking actor start");
            release_rx.recv().expect("test releases blocking actor");
            finished_tx
                .send(())
                .expect("test observes blocking actor finish");
        }));
    started_rx.await.expect("blocking actor started");

    let drain_deadline = std::time::Duration::from_millis(50);
    let shutdown_budget = drain_deadline
        + SHUTDOWN_REAP_DEADLINE
        + SHUTDOWN_ABORT_JOIN_DEADLINE
        + std::time::Duration::from_secs(1);
    let shutdown_started = std::time::Instant::now();
    let result = tokio::time::timeout(
        shutdown_budget,
        svc.shutdown_sessions_within(drain_deadline),
    )
    .await;
    assert!(
        result.is_ok(),
        "shutdown must return within drain, reap, and abort-join deadlines"
    );
    assert!(
        shutdown_started.elapsed() >= SHUTDOWN_ABORT_JOIN_DEADLINE,
        "shutdown must wait through the abort-join deadline for the blocked task"
    );
    assert!(svc.sessions.lock().await.is_empty());

    release_tx
        .send(())
        .expect("blocking actor is still waiting");
    finished_rx
        .await
        .expect("blocking actor finished after release");
}

#[tokio::test(start_paused = true)]
async fn shutdown_drains_killed_actor_and_is_idempotent() {
    let (svc, _rx) = service(0);
    let (msg_tx, mut msg_rx) = mpsc::channel(1);
    svc.sessions
        .lock()
        .await
        .insert("s1".into(), shutdown_test_entry(msg_tx));

    let sessions = Arc::clone(&svc.sessions);
    svc.actor_tasks.lock().await.push(tokio::spawn(async move {
        if matches!(msg_rx.recv().await, Some(SessionMsg::Kill)) {
            sessions.lock().await.remove("s1");
        }
    }));

    let started = tokio::time::Instant::now();
    svc.shutdown_sessions().await;
    assert!(tokio::time::Instant::now() - started < SHUTDOWN_DRAIN_DEADLINE);
    assert!(svc.sessions.lock().await.is_empty());
    assert!(!svc.accepting.load(std::sync::atomic::Ordering::Acquire));

    svc.shutdown_sessions().await;
    assert!(svc.sessions.lock().await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn shutdown_waits_for_actor_registration_and_does_not_advance_the_clock() {
    let (svc, _rx) = service(0);
    let svc = Arc::new(svc);
    let (msg_tx, mut msg_rx) = mpsc::channel(1);
    let mut registration = svc.actor_tasks.lock().await;
    svc.sessions
        .lock()
        .await
        .insert("registering".into(), shutdown_test_entry(msg_tx));
    let shutdown_service = Arc::clone(&svc);
    let shutdown = tokio::spawn(async move { shutdown_service.shutdown_sessions().await });
    tokio::task::yield_now().await;
    assert!(
        !shutdown.is_finished(),
        "shutdown must wait for registration"
    );
    let sessions = Arc::clone(&svc.sessions);
    let actor = tokio::spawn(async move {
        if matches!(msg_rx.recv().await, Some(SessionMsg::Kill)) {
            sessions.lock().await.remove("registering");
        }
    });
    registration.push(actor);
    drop(registration);

    let started = tokio::time::Instant::now();
    shutdown.await.expect("shutdown task completes");

    assert_eq!(tokio::time::Instant::now(), started);
    assert!(svc.sessions.lock().await.is_empty());
}

/// THE-3423: a real PTY session that opens and exits between samples is
/// real use. Sampling only `sessions.len()` would miss that admission.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn idle_exit_counts_a_session_that_opened_and_closed_between_samples() {
    let (svc, _rx) = service(0);
    let svc = Arc::new(svc);
    svc.lifecycle.start(&svc.daemon_id, 7, "test", now_ms());
    let shutdown = tokio_util::sync::CancellationToken::new();
    let window = std::time::Duration::from_secs(30);
    let janitor = tokio::spawn(crate::daemon::idle_exit_loop(
        Arc::clone(&svc),
        shutdown.clone(),
        window,
    ));
    // Samples at 10s and 20s: idle since 10s.
    tokio::time::sleep(std::time::Duration::from_secs(25)).await;
    let sh = thegn_core::util::which_path("sh").unwrap_or_else(|| "/bin/sh".into());
    crate::daemon::fork::spawn_session(
        &svc,
        crate::daemon::fork::SpawnRequest {
            id: "brief-use".into(),
            argv: vec![sh, "-c".into(), "exit 0".into()],
            cwd: None,
            env: Vec::new(),
            rows: 24,
            cols: 80,
            worktree: None,
            program: "sh".into(),
            agent_launch: false,
            recipe: None,
            forked_from: None,
            parent_session: None,
            handoff: None,
            prompt_file: None,
            secret_env_file: None,
        },
    )
    .await
    .expect("short-lived session admitted");
    // The child's exit is real time even under the paused clock: bound
    // the wait by the wall clock, not a fixed number of yields.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if svc.sessions.lock().await.is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        svc.sessions.lock().await.is_empty(),
        "child exited between samples"
    );
    tokio::time::sleep(std::time::Duration::from_secs(20)).await;
    assert!(
        !shutdown.is_cancelled(),
        "a short-lived session must reset the idle window"
    );
    assert!(svc.accepting.load(std::sync::atomic::Ordering::Acquire));
    // Idle again from the 40s sample: the window ends at 70s.
    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    assert!(shutdown.is_cancelled(), "idle-exit still fires afterwards");
    assert!(!svc.accepting.load(std::sync::atomic::Ordering::Acquire));
    janitor.await.expect("idle-exit loop ends after cancelling");
    let exit = svc.lifecycle.exit(now_ms()).expect("exit record");
    assert_eq!(
        exit.reason,
        Some(crate::daemon::lifecycle_record::Reason::Idle)
    );
}

/// THE-3423: admission and the final idle check contend on the production
/// registration locks. The winner stays alive; a later open is refused.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn idle_exit_fence_serializes_real_admission_and_refuses_loser() {
    let (svc, _rx) = service(0);
    let svc = Arc::new(svc);
    let order = std::sync::atomic::Ordering::Acquire;
    let sampled = svc.session_opens.load(order);
    let registration = svc.actor_tasks.lock().await;
    let opening = {
        let svc = Arc::clone(&svc);
        tokio::spawn(async move {
            let sh = thegn_core::util::which_path("sh").unwrap_or_else(|| "/bin/sh".into());
            crate::daemon::fork::spawn_session(
                &svc,
                crate::daemon::fork::SpawnRequest {
                    id: "wins-fence".into(),
                    argv: vec![sh, "-c".into(), "sleep 30".into()],
                    cwd: None,
                    env: Vec::new(),
                    rows: 24,
                    cols: 80,
                    worktree: None,
                    program: "sh".into(),
                    agent_launch: false,
                    recipe: None,
                    forked_from: None,
                    parent_session: None,
                    handoff: None,
                    prompt_file: None,
                    secret_env_file: None,
                },
            )
            .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let fence = {
        let svc = Arc::clone(&svc);
        tokio::spawn(async move { crate::daemon::close_admission_if_idle(&svc, sampled).await })
    };
    tokio::task::yield_now().await;
    drop(registration);
    opening
        .await
        .expect("open task joins")
        .expect("open wins admission");
    assert!(!fence.await.expect("fence joins"));
    assert!(
        svc.accepting.load(order),
        "an admitted open keeps admission open"
    );
    svc.shutdown_sessions().await;
    let sampled = svc.session_opens.load(order);
    assert!(crate::daemon::close_admission_if_idle(&svc, sampled).await);
    assert!(
        !svc.accepting.load(order),
        "idle-exit closes the gate before it cancels"
    );
    let sh = thegn_core::util::which_path("sh").unwrap_or_else(|| "/bin/sh".into());
    let refused = crate::daemon::fork::spawn_session(
        &svc,
        crate::daemon::fork::SpawnRequest {
            id: "loses-fence".into(),
            argv: vec![sh, "-c".into(), "sleep 30".into()],
            cwd: None,
            env: Vec::new(),
            rows: 24,
            cols: 80,
            worktree: None,
            program: "sh".into(),
            agent_launch: false,
            recipe: None,
            forked_from: None,
            parent_session: None,
            handoff: None,
            prompt_file: None,
            secret_env_file: None,
        },
    )
    .await;
    assert!(matches!(
        refused,
        Err(thegn_svc::control::ControlError::Conflict(message))
            if message == "daemon is shutting down"
    ));
}

/// THE-3423: the lease pass waits for the DB mutex on the blocking pool.
/// On a single-worker runtime, a pass that locked it inline parked the
/// only worker until the holder let go, so nothing else could run.
#[test]
fn lease_pass_waits_for_the_db_off_the_async_worker() {
    let (svc, _rx) = service(0);
    let svc = Arc::new(svc);
    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (watchdog_tx, watchdog_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = {
        let db = Arc::clone(&svc.db);
        let released = Arc::clone(&released);
        std::thread::spawn(move || {
            let guard = db.lock().expect("db lock");
            held_tx.send(()).expect("signal held");
            if watchdog_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .is_ok()
            {
                let _ = release_rx.recv_timeout(std::time::Duration::from_millis(500));
            }
            released.store(true, std::sync::atomic::Ordering::Release);
            drop(guard);
        })
    };
    held_rx.recv().expect("holder took the db lock");

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("runtime");
    let worker_stayed_free = runtime.block_on(async {
        let (_idle_tx, idle_rx) = mpsc::unbounded_channel();
        let lease = tokio::spawn(crate::daemon::lease_loop(Arc::clone(&svc), idle_rx, true));
        let (progress_tx, progress_rx) = tokio::sync::oneshot::channel();
        let progress = tokio::spawn(async move {
            tokio::task::yield_now().await;
            let _ = progress_tx.send(());
        });
        watchdog_tx.send(()).expect("start bounded watchdog");
        let acknowledged = tokio::time::timeout(std::time::Duration::from_millis(250), progress_rx)
            .await
            .is_ok();
        lease.abort();
        progress.abort();
        acknowledged && !released.load(std::sync::atomic::Ordering::Acquire)
    });
    release_tx.send(()).expect("release db lock holder");
    holder.join().expect("holder thread");
    runtime.shutdown_timeout(std::time::Duration::from_secs(5));
    assert!(
        worker_stayed_free,
        "the lease pass blocked the async worker on the DB mutex"
    );
}

/// THE-3423: post-bind teardown retires the row and its leases and unlinks
/// only the bound Unix socket.
#[cfg(unix)]
#[tokio::test]
async fn daemon_teardown_runs_when_post_bind_startup_fails() {
    use thegn_core::store::ControlStore as _;

    let _state = crate::daemon::support::IsolatedState::new();
    let (svc, _rx) = service(0);
    let dir = tempfile::tempdir().expect("tempdir");
    let sock = dir.path().join("control.sock");
    let listener = std::os::unix::net::UnixListener::bind(&sock).expect("bound socket");
    let bound = crate::daemon::BoundSocketFile::capture(&sock);
    {
        let db = svc.db.lock().expect("db lock");
        db.put_daemon(&thegn_core::store::DaemonRow {
            daemon_id: svc.daemon_id.clone(),
            pid: i64::from(std::process::id()),
            scope: "v1-scope-a".into(),
            endpoint: sock.display().to_string(),
            tcp_addr: None,
            control_origin: None,
            hostname: "build-host-1".into(),
            version: "test".into(),
            started_at: now_ms(),
            heartbeat_at: now_ms(),
        })
        .expect("daemon row");
        db.put_lease("s1", &svc.daemon_id, None, "relay", None, now_ms())
            .expect("lease row");
    }

    let result = crate::daemon::with_daemon_teardown(
        async { Err(anyhow::anyhow!("bind 127.0.0.1:7777: address in use")) },
        &svc,
        bound,
    )
    .await;

    let error = result.expect_err("the startup error is returned");
    assert!(format!("{error:#}").contains("address in use"));
    let db = svc.db.lock().expect("db lock");
    assert!(
        db.daemons()
            .expect("daemons")
            .iter()
            .all(|row| row.daemon_id != svc.daemon_id),
        "registry row retired"
    );
    assert!(db.leases(&svc.daemon_id).expect("leases").is_empty());
    assert!(!sock.exists(), "socket file removed");
    assert!(!svc.accepting.load(std::sync::atomic::Ordering::Acquire));
    assert!(svc.shutdown.is_cancelled());
    drop(listener);
}

#[tokio::test]
async fn an_rpc_stop_leaves_an_exit_record_naming_rpc() {
    use crate::daemon::lifecycle_record::{self, Event, Reason};

    let _state = crate::daemon::support::IsolatedState::new();
    let (svc, _rx) = service(0);
    svc.lifecycle.start(&svc.daemon_id, 7, "test", now_ms());
    let dir = tempfile::tempdir().expect("tempdir");
    let bound = crate::daemon::BoundSocketFile::capture(&dir.path().join("control.sock"));

    svc.shutdown().await;
    crate::daemon::with_daemon_teardown(async { Ok(()) }, &svc, bound)
        .await
        .expect("teardown succeeds");

    let exit = lifecycle_record::last_exit(&lifecycle_record::read()).expect("exit record");
    assert_eq!(exit.event, Event::Exit);
    assert_eq!(exit.reason, Some(Reason::Rpc));
    assert_eq!(exit.daemon_id.as_deref(), Some(svc.daemon_id.as_str()));
}

#[cfg(unix)]
#[tokio::test]
async fn daemon_teardown_preserves_replacement_socket() {
    let _state = crate::daemon::support::IsolatedState::new();
    let (svc, _rx) = service(0);
    let dir = tempfile::tempdir().expect("tempdir");
    let sock = dir.path().join("control.sock");
    let original = std::os::unix::net::UnixListener::bind(&sock).expect("original socket");
    let bound = crate::daemon::BoundSocketFile::capture(&sock);
    std::fs::remove_file(&sock).expect("unlink old path");
    let replacement = std::os::unix::net::UnixListener::bind(&sock).expect("replacement socket");

    crate::daemon::with_daemon_teardown(async { Ok(()) }, &svc, bound)
        .await
        .expect("teardown succeeds");

    assert!(
        sock.exists(),
        "teardown must leave the replacement endpoint"
    );
    assert!(std::os::unix::net::UnixStream::connect(&sock).is_ok());
    drop(replacement);
    drop(original);
}

/// THE-4620: a caller that disconnects mid-drain must not leave a daemon
/// that still serves its socket but refuses every open.
#[cfg(unix)]
#[tokio::test]
async fn requested_shutdown_finishes_after_the_caller_disconnects() {
    use tokio::io::AsyncWriteExt as _;

    let _state = crate::daemon::support::IsolatedState::new();
    let (svc, _rx) = service(0);
    let svc = Arc::new(svc);
    let dir = tempfile::tempdir().expect("tempdir");
    let sock = dir.path().join("control.sock");
    let listener = thegn_svc::ipc::IpcListener::Unix(
        tokio::net::UnixListener::bind(&sock).expect("bound socket"),
    );
    let bound = crate::daemon::BoundSocketFile::capture(&sock);

    // A session that is slow to die: it exits only once released.
    let (msg_tx, mut msg_rx) = mpsc::channel(1);
    svc.sessions
        .lock()
        .await
        .insert("s1".into(), shutdown_test_entry(msg_tx));
    let (kill_seen_tx, kill_seen_rx) = oneshot::channel::<()>();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let sessions = Arc::clone(&svc.sessions);
    svc.actor_tasks.lock().await.push(tokio::spawn(async move {
        assert!(matches!(msg_rx.recv().await, Some(SessionMsg::Kill)));
        kill_seen_tx.send(()).expect("test observes the kill");
        release_rx.await.expect("test releases the session");
        sessions.lock().await.remove("s1");
    }));

    let app = thegn_svc::control::http::router(dispatch_put_http_state(svc.clone()));
    let stop = svc.shutdown.clone();
    let body = async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<thegn_svc::ipc::IpcConnectInfo>(),
        )
        .with_graceful_shutdown(stop.cancelled_owned())
        .await
        .map_err(anyhow::Error::from)
    };
    let daemon = crate::daemon::with_daemon_teardown(body, &svc, bound);
    let caller = async {
        let mut stream = tokio::net::UnixStream::connect(&sock)
            .await
            .expect("connect to the daemon");
        stream
            .write_all(b"POST /v1/daemon/shutdown HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .expect("send the shutdown request");
        kill_seen_rx.await.expect("the drain reached the session");
        drop(stream);
        // Let the server notice the disconnect while the drain is pending.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        release_tx.send(()).expect("the session is still draining");
    };

    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        tokio::join!(daemon, caller)
    })
    .await
    .expect("the daemon exits although the caller left");

    result.expect("the daemon exits cleanly");
    assert!(svc.shutdown.is_cancelled());
    assert!(svc.sessions.lock().await.is_empty());
    assert!(!sock.exists(), "socket file removed");
}

#[tokio::test(start_paused = true)]
async fn shutdown_clears_a_live_entry_left_by_an_exited_actor() {
    let (svc, _rx) = service(0);
    let (msg_tx, mut msg_rx) = mpsc::channel(1);
    svc.sessions
        .lock()
        .await
        .insert("orphaned".into(), shutdown_test_entry(msg_tx));
    svc.actor_tasks.lock().await.push(tokio::spawn(async move {
        drop(msg_rx.recv().await);
    }));

    let started = tokio::time::Instant::now();
    svc.shutdown_sessions().await;

    assert_eq!(tokio::time::Instant::now(), started);
    assert!(svc.sessions.lock().await.is_empty());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_sessions_leaves_no_session_process_or_pty_fd() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::Builder::new()
        .prefix("thegn-daemon-shutdown-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .expect("private shutdown fixture directory");
    let (svc, _events) = service(0);
    let ptmx_count = || -> usize {
        if !std::path::Path::new("/proc/self/fd").exists() {
            return 0;
        }
        std::fs::read_dir("/proc/self/fd")
            .expect("read fd directory")
            .map(|entry| match entry {
                Ok(entry) => match std::fs::read_link(entry.path()) {
                    Ok(target)
                        if target == std::path::Path::new("/dev/ptmx")
                            || target == std::path::Path::new("/dev/pts/ptmx") =>
                    {
                        1
                    }
                    Ok(_) | Err(_) => 0,
                },
                Err(_) => 0,
            })
            .sum()
    };
    let baseline_ptmx = ptmx_count();
    let sh = thegn_core::util::which_path("sh").unwrap_or_else(|| "/bin/sh".into());
    let spawned = crate::daemon::fork::spawn_session(
            &svc,
            crate::daemon::fork::SpawnRequest {
                id: "shutdown-reap".into(),
                argv: vec![
                    sh,
                    "-c".into(),
                    "trap '' TERM; (trap '' TERM; exec sleep 60) & echo $! > gc.pid; echo $$ > c.pid; wait".into(),
                ],
                cwd: Some(temp.path().to_string_lossy().into_owned()),
                env: Vec::new(),
                rows: 24,
                cols: 80,
                worktree: None,
                program: "sh".into(),
                agent_launch: false,
                recipe: None,
                forked_from: None,
                parent_session: None,
                handoff: None,
                prompt_file: None,
                secret_env_file: None,
            },
        )
        .await
        .expect("spawn real daemon session");
    assert_eq!(spawned.id, "shutdown-reap");

    let child_pid_file = temp.path().join("c.pid");
    let grandchild_pid_file = temp.path().join("gc.pid");
    let read_pid = |path: &std::path::Path| -> Option<i64> {
        match std::fs::read_to_string(path) {
            Ok(contents) => contents.trim().parse().ok(),
            Err(_) => None,
        }
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut child_pid = None;
    let mut grandchild_pid = None;
    while std::time::Instant::now() < deadline {
        child_pid = read_pid(&child_pid_file);
        grandchild_pid = read_pid(&grandchild_pid_file);
        if child_pid.is_some() && grandchild_pid.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        child_pid.is_some(),
        "session shell did not publish a numeric pid"
    );
    assert!(
        grandchild_pid.is_some(),
        "session grandchild did not publish a numeric pid"
    );
    let child_pid = child_pid.expect("session shell pid was validated");
    let grandchild_pid = grandchild_pid.expect("session grandchild pid was validated");
    if std::path::Path::new("/proc/self/fd").exists() {
        assert!(
            ptmx_count() > baseline_ptmx,
            "PTY master fd count did not rise after spawning a session"
        );
    }
    assert!(crate::platform::pid_alive(child_pid));
    assert!(crate::platform::pid_alive(grandchild_pid));

    svc.shutdown_sessions().await;

    assert!(
        svc.sessions.lock().await.is_empty(),
        "session table must drain"
    );
    assert!(
        svc.actor_tasks.lock().await.is_empty(),
        "actor tasks must join"
    );
    assert!(
        awaited_process_death(child_pid).await,
        "session shell {child_pid} remained alive after shutdown"
    );
    assert!(
        awaited_process_death(grandchild_pid).await,
        "session grandchild {grandchild_pid} remained alive after shutdown"
    );
    if std::path::Path::new("/proc/self/fd").exists() {
        assert_eq!(
            ptmx_count(),
            baseline_ptmx,
            "PTY master fd leaked after shutdown"
        );
    }
}

/// Drain one Lease frame (skip any non-lease frames like `Sessions`).
fn next_lease(
    rx: &mut broadcast::Receiver<Arc<EventFrame>>,
) -> (String, LeaseEventKind, Option<i64>) {
    loop {
        let frame = rx.try_recv().expect("a lease frame was emitted");
        if let EventFrame::Lease {
            session,
            kind,
            expires_at,
        } = &*frame
        {
            return (session.clone(), *kind, *expires_at);
        }
    }
}

/// grace_ms == 0 ⇒ the never-reap default: an UNTIMED relay lease
/// (`expires_at IS NULL`) and an `Opened` frame carrying `None`. The
/// reaper's `plan_leases` skips null-expiry leases, so the session lives
/// until it is explicitly killed or reattached.
#[tokio::test]
async fn idle_with_zero_grace_opens_untimed_lease() {
    let (svc, mut rx) = service(0);
    svc.on_session_idle("s1").await;

    let rows = leases(&svc);
    assert_eq!(rows.len(), 1, "exactly one relay lease");
    assert_eq!(rows[0].session_id, "s1");
    assert_eq!(rows[0].kind, "relay");
    assert_eq!(rows[0].expires_at, None, "grace 0 ⇒ untimed lease");

    let (session, kind, expires) = next_lease(&mut rx);
    assert_eq!(session, "s1");
    assert_eq!(kind, LeaseEventKind::Opened);
    assert_eq!(expires, None);
}

/// grace_ms > 0 ⇒ a timed relay lease whose `expires_at` is `now + grace`,
/// and the `Opened` frame carries the same instant. A regression that
/// inverts the `grace_ms > 0` guard (untimed when it should be timed, or
/// vice versa) fails one of these two tests.
#[tokio::test]
async fn idle_with_positive_grace_opens_timed_lease() {
    let grace = 60_000; // 60s
    let before = now_ms();
    let (svc, mut rx) = service(grace);
    svc.on_session_idle("s1").await;
    let after = now_ms();

    let rows = leases(&svc);
    assert_eq!(rows.len(), 1);
    let exp = rows[0].expires_at.expect("grace > 0 ⇒ timed lease");
    assert!(
        exp >= before + grace && exp <= after + grace,
        "expires_at must be now+grace: {exp} not in [{}, {}]",
        before + grace,
        after + grace,
    );

    let (_, kind, frame_exp) = next_lease(&mut rx);
    assert_eq!(kind, LeaseEventKind::Opened);
    assert_eq!(frame_exp, Some(exp), "frame expiry matches the DB lease");
}

/// Re-detach refreshes: a second idle transition RELEASES the prior lease
/// and PUTs a fresh one, so the session never accumulates duplicate leases
/// (a leak that would keep resurrecting a reaped PTY).
#[tokio::test]
async fn re_idle_replaces_the_prior_lease() {
    let (svc, _rx) = service(60_000);
    svc.on_session_idle("s1").await;
    let first = leases(&svc);
    assert_eq!(first.len(), 1);
    svc.on_session_idle("s1").await;
    let second = leases(&svc);
    assert_eq!(second.len(), 1, "release-then-put keeps exactly one lease");
    assert_ne!(
        first[0].lease_id, second[0].lease_id,
        "the lease was replaced, not left stale"
    );
}

/// Attaching (or the session ending) makes it busy: the relay lease is
/// released and a `Released` frame is emitted. This is the path that must
/// cancel the grace period so a returning client's session is NOT reaped.
#[tokio::test]
async fn busy_releases_the_lease() {
    let (svc, mut rx) = service(60_000);
    svc.on_session_idle("s1").await;
    assert_eq!(leases(&svc).len(), 1);
    // best-effort: test drain: the opened frame is not what this test asserts on
    let _ = next_lease(&mut rx); // drain the Opened frame

    svc.on_session_busy("s1").await;
    assert!(leases(&svc).is_empty(), "busy releases the relay lease");

    let (session, kind, expires) = next_lease(&mut rx);
    assert_eq!(session, "s1");
    assert_eq!(kind, LeaseEventKind::Released);
    assert_eq!(expires, None);
}

/// The reap contract the `lease_loop` relies on, driven at the store level
/// (the loop's DB half): a timed lease already past its expiry is returned
/// by `reap_expired_leases` (⇒ the loop kills its PTY + emits `Reaped`),
/// while an UNTIMED lease (grace 0) is never reaped. Inverting the grace
/// guard would either reap sessions that should survive or leak abandoned
/// ones — this pins the boundary.
#[tokio::test]
async fn expired_lease_is_reaped_untimed_is_not() {
    let (svc, _rx) = service(60_000);
    // A timed lease already expired 1s ago.
    {
        let db = svc.db.lock().unwrap();
        let past = now_ms() - 1000;
        db.put_lease("expired", &svc.daemon_id, None, "relay", Some(past), past)
            .unwrap();
        // An untimed (never-reap) lease.
        db.put_lease("forever", &svc.daemon_id, None, "relay", None, now_ms())
            .unwrap();
    }
    let reaped = {
        let db = svc.db.lock().unwrap();
        db.reap_expired_leases(&svc.daemon_id, now_ms()).unwrap()
    };
    assert_eq!(reaped.len(), 1, "only the expired timed lease is reaped");
    assert_eq!(reaped[0].session_id, "expired");
    let remaining = leases(&svc);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].session_id, "forever", "untimed lease survives");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_deadline_kills_the_process_group_of_an_aborted_actor() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::Builder::new()
        .prefix("thegn-shutdown-deadline-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .expect("private shutdown fixture directory");
    let sh = thegn_core::util::which_path("sh").unwrap_or_else(|| "/bin/sh".into());
    let (pane_tx, _pane_rx) = mpsc::channel(256);
    let pty = crate::pane_pty::open_pty(
        0,
        &[
            sh,
            "-c".into(),
            "trap '' TERM HUP; echo $$ > c.pid; exec sleep 30".into(),
        ],
        Some(temp.path()),
        &[],
        24,
        80,
        pane_tx,
        None,
        None,
        None,
    )
    .expect("open silent PTY child");
    let child_pid_file = temp.path().join("c.pid");
    let pid_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let child_pid = loop {
        if let Ok(contents) = std::fs::read_to_string(&child_pid_file)
            && let Ok(pid) = contents.trim().parse::<i64>()
        {
            break pid;
        }
        assert!(
            std::time::Instant::now() < pid_deadline,
            "PTY child did not publish its pid"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    };

    let (svc, _events) = service(0);
    let (msg_tx, _msg_rx) = mpsc::channel(1);
    assert!(msg_tx.try_send(SessionMsg::Kill).is_ok());
    svc.sessions.lock().await.insert(
        "s1".into(),
        SessionEntry {
            process: Some(pty.process.clone()),
            ..shutdown_test_entry(msg_tx)
        },
    );
    svc.actor_tasks.lock().await.push(tokio::spawn(async {
        std::future::pending::<()>().await;
    }));

    let result = tokio::time::timeout(
        std::time::Duration::from_millis(50)
            + SHUTDOWN_REAP_DEADLINE
            + std::time::Duration::from_secs(1),
        svc.shutdown_sessions_within(std::time::Duration::from_millis(50)),
    )
    .await;
    let child_died = awaited_process_death(child_pid).await;
    let _exit_code = pty.process.terminate_and_reap();
    assert!(
        result.is_ok(),
        "shutdown exceeded its bounded reap deadline"
    );
    assert!(child_died, "owned PTY child {child_pid} survived shutdown");
    assert!(svc.sessions.lock().await.is_empty());
}
