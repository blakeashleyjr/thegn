use super::*;

const FORK_WRITER_MARKER: &str = "the-3410-controlled-handoff";

struct ForkWriterGate {
    started: tokio::sync::oneshot::Sender<std::path::PathBuf>,
    release: std::sync::mpsc::Receiver<()>,
}

static FORK_WRITER_GATE: std::sync::Mutex<Option<ForkWriterGate>> = std::sync::Mutex::new(None);

static FORK_WRITER_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn controlled_fork_handoff(child: &str, text: &str) -> anyhow::Result<std::path::PathBuf> {
    let path = crate::daemon::fork::write_handoff(child, text)?;
    if !text.contains(FORK_WRITER_MARKER) {
        return Ok(path);
    }
    let gate = FORK_WRITER_GATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
        .ok_or_else(|| anyhow::anyhow!("missing controlled fork writer gate"))?;
    gate.started
        .send(path.clone())
        .map_err(|_| anyhow::anyhow!("fork writer test stopped waiting"))?;
    gate.release
        .recv_timeout(std::time::Duration::from_secs(10))
        .map_err(|error| anyhow::anyhow!("fork writer was not released: {error}"))?;
    Ok(path)
}

struct ResetForkWriter;

impl Drop for ResetForkWriter {
    fn drop(&mut self) {
        crate::daemon::fork::set_test_handoff_writer(None);
    }
}

async fn open_fork_history_source(service: &DaemonService) -> SessionInfo {
    let sh = thegn_core::util::which_path("sh").unwrap_or_else(|| "/bin/sh".into());
    let source = service
        .open(OpenSpec {
            argv: vec![
                sh,
                "-c".into(),
                format!("printf '{FORK_WRITER_MARKER}\\n'; while :; do sleep 1; done"),
            ],
            // Without a size the pane is one column and wraps the marker.
            rows: 24,
            cols: 80,
            ..Default::default()
        })
        .await
        .expect("open fork history source");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let frame = service.snapshot(&source.id).await.expect("source snapshot");
        if let EventFrame::PaneSnapshot { bytes, .. } = &frame
            && String::from_utf8_lossy(bytes).contains(FORK_WRITER_MARKER)
        {
            return source;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "source history arrived; last frame: {frame:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// Exercise the actual control-plane fork through `ControlApi`. This keeps
/// the source alive while checking that resize state reaches the child,
/// identity and handoff data cross only through the child environment,
/// adopt placement is recorded, and validation/dead-session failures do
/// not create another daemon entry.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn fork_control_path_inherits_geometry_and_cleans_handoff() {
    use std::os::unix::fs::PermissionsExt;
    use thegn_core::store::IntentStore;

    let _state = crate::daemon::support::IsolatedState::new();
    let (svc, _events) = service(0);
    let sh = thegn_core::util::which_path("sh").unwrap_or_else(|| "/bin/sh".into());
    let script = "i=0; while [ $i -lt 2005 ]; do printf 'source-line-%s\\n' $i; i=$((i+1)); done; if [ -n \"$THEGN_FORKED_FROM\" ]; then printf 'forked=%s\\n' \"$THEGN_FORKED_FROM\"; printf 'scrollback-name=%s\\n' \"${THEGN_FORK_SCROLLBACK##*/}\"; printf 'scrollback-len=%s\\n' \"${#THEGN_FORK_SCROLLBACK}\"; printf 'fork-env-end\\n'; fi; while :; do sleep 1; done";
    let source = svc
        .open(OpenSpec {
            argv: vec![sh, "-c".into(), script.into()],
            rows: 24,
            cols: 80,
            ..Default::default()
        })
        .await
        .expect("open source");
    svc.resize(&source.id, 41, 137)
        .await
        .expect("resize source");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let snapshot = svc.snapshot(&source.id).await.expect("source lives");
        if let EventFrame::PaneSnapshot {
            rows, cols, bytes, ..
        } = snapshot
            && rows == 41
            && cols == 137
            && String::from_utf8_lossy(&bytes).contains("source-line-2004")
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "source output/resize arrived"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    let child = svc
        .fork(ForkSpec {
            session: source.id.clone(),
            scrollback: true,
            adopt: true,
            tab: true,
            ..Default::default()
        })
        .await
        .expect("fork source");
    assert_ne!(child.id, source.id, "fork allocates a new daemon id");
    assert_ne!(child.pid, source.pid, "fork allocates a new child pid");
    assert_eq!((child.rows, child.cols), (41, 137));
    assert_eq!(child.forked_from.as_deref(), Some(source.id.as_str()));

    let handoff = _state
        .state_home()
        .join("thegn/forks")
        .join(format!("{}.txt", child.id));
    let history = std::fs::read_to_string(&handoff).expect("handoff exists");
    assert!(history.lines().count() <= 2_000, "snapshot bound is shared");
    assert!(history.contains("source-line-2004"));
    assert_eq!(
        std::fs::metadata(&handoff).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let intents = svc
        .db
        .lock()
        .unwrap()
        .take_intents("adopt_session")
        .unwrap();
    assert_eq!(intents.len(), 1);
    assert!(intents[0].payload.contains(&child.id));
    assert!(intents[0].payload.contains("\"tab\":true"));

    let mut child_text = String::new();
    let child_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !child_text.contains("fork-env-end") {
        if let EventFrame::PaneSnapshot { bytes, .. } =
            svc.snapshot(&child.id).await.expect("child lives")
        {
            child_text = String::from_utf8_lossy(&bytes).into_owned();
        }
        let tail: String = child_text
            .chars()
            .rev()
            .take(400)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        assert!(
            std::time::Instant::now() < child_deadline,
            "child fork environment end marker arrived; last output tail: {tail:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(child_text.contains(&format!("forked={}", source.id)));
    assert!(child_text.contains(&format!("scrollback-name={}.txt", child.id)));
    assert!(child_text.contains(&format!(
        "scrollback-len={}",
        handoff.to_string_lossy().chars().count()
    )));
    svc.kill(&child.id).await.expect("kill child");
    let cleanup_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while handoff.exists() {
        assert!(
            std::time::Instant::now() < cleanup_deadline,
            "handoff cleaned on exit"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    let before = svc
        .list_sessions()
        .await
        .expect("list after child exit")
        .len();
    let invalid = svc
        .fork(ForkSpec {
            session: "native-id".into(),
            harness: Some("pi".into()),
            ..Default::default()
        })
        .await
        .expect_err("reserved harness must not spawn");
    assert!(invalid.to_string().contains("reserved"));
    assert_eq!(
        svc.list_sessions()
            .await
            .expect("list after validation")
            .len(),
        before
    );

    svc.kill(&source.id).await.expect("kill source");
    let dead_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if svc
            .list_sessions()
            .await
            .expect("list after source exit")
            .iter()
            .any(|row| row.id == source.id && row.exited_at_ms.is_some())
        {
            break;
        }
        assert!(
            std::time::Instant::now() < dead_deadline,
            "source tombstone published"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let dead = svc
        .fork(ForkSpec {
            session: source.id,
            ..Default::default()
        })
        .await
        .expect_err("dead session must not fork");
    assert!(dead.to_string().contains("sessions.open"));
    // `EnvVarGuard` restores the caller's state root after all daemon work
    // has stopped, so this test never touches the normal profile.
}

/// A rejected lineage insert must leave the fork successful while the
/// daemon warning includes the real SQLite cause and child id.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn fork_lineage_database_failure_is_logged_without_failing_fork() {
    use std::io::{self, Write};

    #[derive(Clone)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
        type Writer = Self;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    let _state = crate::daemon::support::IsolatedState::new();
    let (service, _events) = service(0);
    let sh = thegn_core::util::which_path("sh").unwrap_or_else(|| "/bin/sh".into());
    let source = service
        .open(OpenSpec {
            argv: vec![sh, "-c".into(), "while :; do sleep 1; done".into()],
            ..Default::default()
        })
        .await
        .expect("open source");
    service
        .db
        .lock()
        .unwrap()
        .conn_for_test()
        .execute_batch(
            "CREATE TRIGGER reject_session_fork BEFORE INSERT ON session_forks \
                 BEGIN SELECT RAISE(ABORT, 'injected lineage database cause'); END;",
        )
        .expect("install lineage failure trigger");

    let capture = Capture(Arc::new(Mutex::new(Vec::new())));
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .without_time()
        .with_ansi(false)
        .with_writer(capture.clone())
        .finish();
    let _subscriber = tracing::subscriber::set_default(subscriber);
    let child = ControlApi::fork(
        &service,
        ForkSpec {
            session: source.id.clone(),
            ..Default::default()
        },
    )
    .await
    .expect("lineage failure does not fail an otherwise successful fork");
    let log = String::from_utf8(capture.0.lock().unwrap().clone()).expect("UTF-8 log");
    assert!(log.contains("WARN"), "log: {log}");
    assert!(log.contains(&child.id), "log: {log}");
    assert!(
        log.contains("injected lineage database cause"),
        "log: {log}"
    );
    assert!(!log.contains("the daemon could not complete the request"));
    service.kill(&child.id).await.expect("kill child");
    service.kill(&source.id).await.expect("kill source");
}

/// A blocked handoff writer must not prevent a sibling task from running
/// on the same current-thread runtime while the fork request is pending.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn fork_request_schedules_handoff_off_current_thread_runtime() {
    let _test_lock = FORK_WRITER_TEST_LOCK.lock().await;
    let _state = crate::daemon::support::IsolatedState::new();
    let (service, _events) = service(0);
    let service = Arc::new(service);
    let source = open_fork_history_source(&service).await;
    let source_id = source.id.clone();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *FORK_WRITER_GATE.lock().unwrap() = Some(ForkWriterGate {
        started: started_tx,
        release: release_rx,
    });
    crate::daemon::fork::set_test_handoff_writer(Some(controlled_fork_handoff));
    let _reset_writer = ResetForkWriter;

    let fork_service = Arc::clone(&service);
    let fork = tokio::spawn(async move {
        ControlApi::fork(
            fork_service.as_ref(),
            ForkSpec {
                session: source_id,
                scrollback: true,
                ..Default::default()
            },
        )
        .await
    });
    let path = tokio::time::timeout(std::time::Duration::from_secs(5), started_rx)
        .await
        .expect("handoff writer started")
        .expect("writer returned its path");
    let (progress_tx, progress_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _sent = progress_tx.send(());
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), progress_rx)
        .await
        .expect("sibling task ran while writer was blocked")
        .expect("progress signal");
    release_tx.send(()).expect("release blocked handoff writer");
    let child = fork
        .await
        .expect("fork task joined")
        .expect("fork succeeded");
    assert!(
        path.exists(),
        "child actor owns the handoff after fork succeeds"
    );
    service.kill(&child.id).await.expect("kill child");
    let cleanup_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while path.exists() {
        assert!(
            std::time::Instant::now() < cleanup_deadline,
            "child actor cleaned its handoff"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    service.kill(&source.id).await.expect("kill source");
}

/// Cancelling a fork after its blocking writer starts leaves cleanup with
/// the writer until it finishes, then removes the unowned handoff file.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn cancelled_fork_cleans_handoff_after_writer_finishes() {
    let _test_lock = FORK_WRITER_TEST_LOCK.lock().await;
    let _state = crate::daemon::support::IsolatedState::new();
    let (service, _events) = service(0);
    let service = Arc::new(service);
    let source = open_fork_history_source(&service).await;
    let source_id = source.id.clone();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *FORK_WRITER_GATE.lock().unwrap() = Some(ForkWriterGate {
        started: started_tx,
        release: release_rx,
    });
    crate::daemon::fork::set_test_handoff_writer(Some(controlled_fork_handoff));
    let _reset_writer = ResetForkWriter;

    let fork_service = Arc::clone(&service);
    let fork = tokio::spawn(async move {
        ControlApi::fork(
            fork_service.as_ref(),
            ForkSpec {
                session: source_id,
                scrollback: true,
                ..Default::default()
            },
        )
        .await
    });
    let path = tokio::time::timeout(std::time::Duration::from_secs(5), started_rx)
        .await
        .expect("handoff writer started")
        .expect("writer returned its path");
    fork.abort();
    assert!(
        fork.await
            .expect_err("fork task is cancelled")
            .is_cancelled()
    );
    release_tx.send(()).expect("release blocked handoff writer");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "orphan handoff was removed"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    service.kill(&source.id).await.expect("kill source");
}

/// A fork whose registration is refused by a concurrent shutdown never
/// runs its actor, so the actor's teardown cannot remove the handoff file.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn spawn_refused_after_open_removes_the_fork_handoff() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::Builder::new()
        .prefix("thegn-refused-handoff-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .expect("private spawn fixture directory");
    let handoff = temp.path().join("handoff.txt");
    std::fs::write(&handoff, "scrollback context").expect("handoff fixture");
    let sh = thegn_core::util::which_path("sh").unwrap_or_else(|| "/bin/sh".into());
    let (svc, _events) = service(0);
    let sessions = svc.sessions.lock().await;
    let spawn = crate::daemon::fork::spawn_session(
        &svc,
        crate::daemon::fork::SpawnRequest {
            id: "refused-fork".into(),
            argv: vec![sh, "-c".into(), "echo $$ > c.pid; exec sleep 30".into()],
            cwd: Some(temp.path().to_string_lossy().into_owned()),
            env: Vec::new(),
            rows: 24,
            cols: 80,
            worktree: None,
            program: "sh".into(),
            agent_launch: false,
            recipe: None,
            forked_from: Some("source".into()),
            parent_session: None,
            handoff: Some(crate::daemon::fork::HandoffOwner::owning(handoff.clone())),
            prompt_file: None,
            secret_env_file: None,
        },
    );
    let child_pid_file = temp.path().join("c.pid");
    let wait_for_child = async {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if let Ok(contents) = std::fs::read_to_string(&child_pid_file)
                && let Ok(pid) = contents.trim().parse::<i64>()
            {
                svc.accepting
                    .store(false, std::sync::atomic::Ordering::Release);
                drop(sessions);
                return pid;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "spawned child did not publish its pid"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    let (spawn_result, child_pid) = tokio::join!(spawn, wait_for_child);
    assert!(matches!(spawn_result, Err(ControlError::Conflict(_))));
    assert!(awaited_process_death(child_pid).await);
    // The owner's drop removes the file on the blocking pool.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while handoff.exists() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        !handoff.exists(),
        "a refused fork left its scrollback handoff behind"
    );
}
