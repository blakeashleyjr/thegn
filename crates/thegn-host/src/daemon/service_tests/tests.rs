//! Shared rigs and helpers for the `DaemonService` tests. The tests themselves
//! live in one `<domain>_tests.rs` file per domain, next to this file. A helper
//! that only one domain uses lives in that domain's file.

use super::*;

#[path = "approvals_tests.rs"]
mod approvals;
#[path = "calendar_tests.rs"]
mod calendar;
#[path = "ci_tests.rs"]
mod ci;
#[path = "dispatch_tests.rs"]
mod dispatch;
#[path = "events_tests.rs"]
mod events;
#[path = "fork_tests.rs"]
mod fork;
#[path = "git_tests.rs"]
mod git;
#[path = "issues_tests.rs"]
mod issues;
#[path = "layout_tests.rs"]
mod layout;
#[path = "lead_tests.rs"]
mod lead;
#[path = "lifecycle_tests.rs"]
mod lifecycle;
#[path = "run_exits_tests.rs"]
mod run_exits;
#[path = "sessions_tests.rs"]
mod sessions;
#[path = "tombstones_tests.rs"]
mod tombstones;
#[path = "worktrees_tests.rs"]
mod worktrees;

pub(crate) fn shutdown_test_entry(msg_tx: mpsc::Sender<SessionMsg>) -> SessionEntry {
    SessionEntry {
        msg_tx,
        exit_result: Arc::new(std::sync::Mutex::new(None)),
        meta: SessionMeta {
            id: "s1".into(),
            worktree: None,
            program: "test".into(),
            agent_launch: false,
            cwd: None,
            created_at_ms: 0,
            pid: None,
            forked_from: None,
            parent_session: None,
        },
        live: Arc::new(Mutex::new(LiveMeta {
            rows: 24,
            cols: 80,
            attached: 0,
            ..Default::default()
        })),
        recipe: None,
        process: None,
        lead_opener: None,
        draft: Default::default(),
    }
}

#[cfg(unix)]
async fn awaited_process_death(pid: i64) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        if !crate::platform::pid_alive(pid) || process_is_zombie(pid) {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    !crate::platform::pid_alive(pid) || process_is_zombie(pid)
}

#[cfg(unix)]
fn process_is_zombie(pid: i64) -> bool {
    let stat_path = std::path::PathBuf::from(format!("/proc/{pid}/stat"));
    if !stat_path.exists() {
        return false;
    }
    let Ok(stat) = std::fs::read_to_string(stat_path) else {
        return false;
    };
    stat.rsplit_once(')')
        .and_then(|(_, fields)| fields.split_whitespace().next())
        == Some("Z")
}

/// A service whose registry holds `repo` as a workspace root and `wt` as a
/// registered worktree of it.
async fn service_with_registered(repo: &std::path::Path, wt: &std::path::Path) -> DaemonService {
    let (svc, _rx) = service(0);
    let (repo, wt) = (repo.display().to_string(), wt.display().to_string());
    svc.with_db(move |db| {
        use thegn_core::store::WorkspaceStore;
        db.put_workspace(&repo, "repo", "repo")?;
        db.put_worktree("repo/feature", &repo, &wt, "feature", None, None)?;
        Ok(())
    })
    .await
    .unwrap();
    svc
}

fn assert_uniform_miss(e: &ControlError, shown: &str) {
    match e {
        ControlError::NotFound(m) => {
            assert_eq!(m, &format!("worktree not registered with thegn: {shown}"));
        }
        other => panic!("expected uniform NotFound, got {other:?}"),
    }
}

fn ws(path: &str) -> thegn_core::models::WorkspaceRow {
    thegn_core::models::WorkspaceRow {
        repo_path: path.into(),
        name: "w".into(),
        created_at: 0,
        last_active: 0,
        kind: "repo".into(),
    }
}

fn wt_row(path: &str, root: &str, location: &str) -> thegn_core::models::WorktreeRow {
    use thegn_core::store::WorkspaceStore;
    let db = Db::open_memory().unwrap();
    db.put_worktree("t", root, path, "b", Some(location), None)
        .unwrap();
    db.worktrees().unwrap().remove(0)
}

/// Build a service with an in-memory DB and no live sessions — enough to
/// exercise the lease bookkeeping glue (`on_session_idle` / `on_session_busy`)
/// in isolation from the PTY actors, which is exactly the untested seam.
fn service(grace_ms: i64) -> (DaemonService, broadcast::Receiver<Arc<EventFrame>>) {
    service_with_config(grace_ms, thegn_core::config::Config::default())
}

/// [`service`] with a caller-supplied config — the transport-retry tests
/// shrink the backoff so a park→re-check cycle runs in milliseconds.
pub(crate) fn service_with_config(
    grace_ms: i64,
    config: thegn_core::config::Config,
) -> (DaemonService, broadcast::Receiver<Arc<EventFrame>>) {
    service_with_feed_capacity(grace_ms, config, 64)
}

/// [`service_with_config`] with a chosen event-feed capacity, so a test can
/// make a waiter's receiver lag with a handful of frames.
fn service_with_feed_capacity(
    grace_ms: i64,
    config: thegn_core::config::Config,
    capacity: usize,
) -> (DaemonService, broadcast::Receiver<Arc<EventFrame>>) {
    static NEXT_ROOT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let (events, rx) = broadcast::channel(capacity);
    let (idle_tx, _idle_rx) = mpsc::unbounded_channel();
    let svc = DaemonService {
        lifecycle: Default::default(),
        daemon_id: "d0".into(),
        sessions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        shared_layouts: Arc::new(Mutex::new(HashMap::new())),
        layout_owners: Arc::new(Mutex::new(HashMap::new())),
        layout_admissions: Arc::new(Mutex::new(HashMap::new())),
        actor_tasks: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        shutdown_serial: tokio::sync::Mutex::new(()),
        session_opens: std::sync::atomic::AtomicU64::new(0),
        launch_admission: tokio::sync::Mutex::new(()),
        launch_preparations: LaunchPreparationLocks::new(),
        accepting: std::sync::atomic::AtomicBool::new(true),
        tombs: Arc::new(tokio::sync::Mutex::new(Graveyard::new(
            super::super::tombstone::MAX_TOMBSTONES,
            super::super::tombstone::TOMBSTONE_TTL_MS,
        ))),
        native_ids: Mutex::new(HashMap::new()),
        spawning_relaunches: Arc::new(Mutex::new(HashMap::new())),
        launches: Mutex::new(crate::daemon::stage_launch::LaunchRegistry::default()),
        views: super::super::views::ViewHub::new(events.clone()),
        events,
        db: Arc::new(Mutex::new(Db::open_memory().expect("in-memory db"))),
        grace_ms,
        idle_tx,
        shutdown: tokio_util::sync::CancellationToken::new(),
        seatbelt_log: crate::daemon::seatbelt_log::SeatbeltLogSupervisor::inactive(),
        config: Arc::new(config),
        profile_root: std::env::temp_dir().join(format!(
            "tg-daemon-service-{}-{}",
            std::process::id(),
            NEXT_ROOT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )),
        endpoint: std::sync::RwLock::new("/run/test.sock".into()),
        workers: Default::default(),
        shares: Default::default(),
    };
    (svc, rx)
}

fn isolated_state() -> crate::daemon::support::IsolatedState {
    crate::daemon::support::IsolatedState::new()
}

/// Router state for a local-admin HTTP listener over `svc`.
fn dispatch_put_http_state(svc: Arc<DaemonService>) -> thegn_svc::control::http::ControlState {
    thegn_svc::control::http::ControlState {
        api: svc.clone(),
        store: svc.db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
        shutdown: svc.shutdown.clone(),
        local_admin: true,
        daemon_euid: thegn_svc::ipc::effective_uid(),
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

/// A real git worktree (canonical path, so macOS `/private/var` aliasing
/// cannot skew comparisons).
fn git_worktree() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap();
    assert!(thegn_core::util::git_ok(
        &path,
        &["init", "--initial-branch=main"]
    ));
    (dir, path)
}

fn leases(svc: &DaemonService) -> Vec<LeaseRow> {
    svc.db.lock().unwrap().leases(&svc.daemon_id).unwrap()
}

/// A fake live entry for `id` whose mailbox the test drives by hand.
fn fake_live_entry(msg_tx: mpsc::Sender<SessionMsg>, id: &str) -> SessionEntry {
    SessionEntry {
        msg_tx,
        exit_result: Arc::new(std::sync::Mutex::new(None)),
        meta: SessionMeta {
            id: id.into(),
            worktree: None,
            program: "claude".into(),
            agent_launch: false,
            cwd: None,
            created_at_ms: 0,
            pid: None,
            forked_from: None,
            parent_session: None,
        },
        live: Arc::new(Mutex::new(LiveMeta {
            rows: 24,
            cols: 80,
            attached: 0,
            ..Default::default()
        })),
        recipe: None,
        process: None,
        lead_opener: None,
        draft: Default::default(),
    }
}
