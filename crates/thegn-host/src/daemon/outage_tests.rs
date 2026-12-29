//! A dead daemon seen from its panes: two `LazyDaemonSource`s pinned to a unix
//! socket nobody listens on, and an injected `ensure` that hands back a stub
//! daemon instead of starting a real process.

use super::*;
use crate::daemon::client::{DaemonUnreachable, LazyDaemonSource, addr_key, pane_client_id};
use crate::pane_source::ExecSource as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use thegn_svc::control::SessionInfo;
use thegn_svc::control::client::ControlAddr;
use thegn_svc::provider::ExecSpec;

/// A daemon that only answers its roster, listing `sessions`.
async fn stub_daemon(sessions: &[&str]) -> (ControlClient, tokio::task::JoinHandle<()>) {
    let roster: Vec<SessionInfo> = sessions
        .iter()
        .map(|id| SessionInfo {
            id: (*id).into(),
            ..Default::default()
        })
        .collect();
    let body = serde_json::json!({ "sessions": roster });
    let app = axum::Router::new().route(
        "/v1/sessions",
        axum::routing::get(move || async move { axum::Json(body) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = ControlClient::new(ControlAddr::Tcp {
        addr,
        token: "fixture".into(),
    });
    (client, server)
}

/// Counts its calls and answers slowly enough for concurrent panes to overlap.
fn counted_ensure(
    calls: &Arc<AtomicUsize>,
    outcome: std::result::Result<ControlClient, &'static str>,
) -> EnsureFn {
    let calls = Arc::clone(calls);
    Arc::new(move |_| {
        calls.fetch_add(1, Ordering::SeqCst);
        let outcome = outcome.clone();
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            outcome.map_err(anyhow::Error::msg)
        })
    })
}

fn pane(
    client: ControlClient,
    control_addr: Option<ControlAddr>,
    ensure: &EnsureFn,
) -> LazyDaemonSource {
    LazyDaemonSource {
        cfg: DaemonConfig::default(),
        control_addr,
        worktree: None,
        pane_request_id: None,
        admission_root: None,
        secret_env_file_path: None,
        secret_env_file: None,
        attached_once: Default::default(),
        gap_streak: Default::default(),
        last_client: Mutex::new(PinnedDaemon {
            client: Some(client),
            ensure: Arc::clone(ensure),
            ..Default::default()
        }),
        client_id: pane_client_id(),
    }
}

fn dead_client(root: &tempfile::TempDir) -> ControlClient {
    ControlClient::new(ControlAddr::Unix(root.path().join("dead.sock")))
}

fn shell() -> ExecSpec {
    ExecSpec {
        argv: vec!["sh".into()],
        tty: true,
        cols: 80,
        rows: 24,
        env: Vec::new(),
        cwd: None,
    }
}

#[tokio::test]
async fn panes_of_a_dead_daemon_share_one_restart_and_one_notice() {
    let root = tempfile::tempdir().unwrap();
    let dead = dead_client(&root);
    let (replacement, server) = stub_daemon(&[]).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let ensure = counted_ensure(&calls, Ok(replacement.clone()));
    let (first, second, late) = (
        pane(dead.clone(), None, &ensure),
        pane(dead.clone(), None, &ensure),
        pane(dead.clone(), None, &ensure),
    );

    let (a, b) = tokio::join!(first.session_absent("one"), second.session_absent("two"));
    assert!(
        a.unwrap() && b.unwrap(),
        "both sessions died with the daemon"
    );
    // A pane that only looks after the restart finished joins the same outage.
    assert!(late.session_absent("three").await.unwrap());

    assert_eq!(calls.load(Ordering::SeqCst), 1, "one restart for all panes");
    let notices = [&first, &second, &late].map(|pane| pane.take_daemon_outage().unwrap());
    assert!(
        notices
            .iter()
            .all(|notice| Arc::ptr_eq(notice, &notices[0]))
    );
    assert!(
        notices[0]
            .message()
            .starts_with("pane daemon stopped unexpectedly; 3 sessions lost"),
        "{}",
        notices[0].message()
    );
    assert!(first.take_daemon_outage().is_none(), "reported once");
    for pane in [&first, &second, &late] {
        let pinned = pane.last_client.lock().unwrap();
        assert_eq!(
            addr_key(pinned.client.as_ref().unwrap().addr()),
            addr_key(replacement.addr()),
            "the reopen goes to the replacement daemon"
        );
    }
    server.abort();
}

/// The replacement normally binds the same socket path, so a pane that looks
/// late gets a clean "not in my roster" and must still count as lost.
#[cfg(unix)]
#[tokio::test]
async fn a_late_pane_on_a_reused_socket_counts_towards_the_outage() {
    let root = tempfile::tempdir().unwrap();
    let dead = dead_client(&root);
    let (replacement, server) = stub_daemon(&[]).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let ensure = counted_ensure(&calls, Ok(replacement));
    let first = pane(dead.clone(), None, &ensure);
    let late = pane(dead.clone(), None, &ensure);
    assert!(first.session_absent("one").await.unwrap());

    let listener = tokio::net::UnixListener::bind(root.path().join("dead.sock")).unwrap();
    let app = axum::Router::new().route(
        "/v1/sessions",
        axum::routing::get(|| async { axum::Json(serde_json::json!({ "sessions": [] })) }),
    );
    let reused = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    assert!(late.session_absent("two").await.unwrap());

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let notice = late
        .take_daemon_outage()
        .expect("late pane joins the outage");
    assert!(Arc::ptr_eq(&notice, &first.take_daemon_outage().unwrap()));
    assert!(notice.message().contains("2 sessions lost"));
    // A later reap on the healthy replacement is not part of the outage.
    assert!(late.session_absent("three").await.unwrap());
    assert!(late.take_daemon_outage().is_none());
    server.abort();
    reused.abort();
}

#[tokio::test]
async fn a_selected_peer_is_never_restarted() {
    let root = tempfile::tempdir().unwrap();
    let dead = dead_client(&root);
    let calls = Arc::new(AtomicUsize::new(0));
    let ensure = counted_ensure(&calls, Err("must not run"));

    // Even a selected unix endpoint is somebody else's daemon.
    let selected = pane(dead.clone(), Some(dead.addr().clone()), &ensure);
    assert!(selected.session_absent("one").await.is_err());

    // A refused TCP endpoint is remote whatever selected it.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    drop(listener);
    let remote = ControlClient::new(ControlAddr::Tcp {
        addr,
        token: "fixture".into(),
    });
    let remote = pane(remote, None, &ensure);
    assert!(remote.session_absent("one").await.is_err());

    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(selected.take_daemon_outage().is_none());
    assert!(remote.take_daemon_outage().is_none());
}

#[tokio::test]
async fn a_session_the_replacement_still_holds_is_kept() {
    let root = tempfile::tempdir().unwrap();
    let (replacement, server) = stub_daemon(&["alive"]).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let ensure = counted_ensure(&calls, Ok(replacement.clone()));
    let pane = pane(dead_client(&root), None, &ensure);

    assert!(!pane.session_absent("alive").await.unwrap());
    assert!(pane.take_daemon_outage().is_none(), "nothing was lost");
    assert_eq!(
        addr_key(
            pane.last_client
                .lock()
                .unwrap()
                .client
                .as_ref()
                .unwrap()
                .addr()
        ),
        addr_key(replacement.addr()),
        "the retry attaches where the session lives"
    );
    server.abort();
}

#[tokio::test]
async fn a_failed_restart_is_shared_and_not_repeated_by_the_reopen() {
    let root = tempfile::tempdir().unwrap();
    let dead = dead_client(&root);
    let calls = Arc::new(AtomicUsize::new(0));
    let ensure = counted_ensure(&calls, Err("did not come up"));
    let (first, second) = (
        pane(dead.clone(), None, &ensure),
        pane(dead.clone(), None, &ensure),
    );
    let (a, b) = tokio::join!(first.session_absent("one"), second.session_absent("two"));
    assert!(a.unwrap() && b.unwrap());

    for pane in [&first, &second] {
        let Err(error) = pane.open(&shell()).await else {
            panic!("no daemon to open on");
        };
        assert!(error.downcast_ref::<DaemonUnreachable>().is_some());
        assert!(format!("{error:#}").contains("did not come up"));
        assert!(pane.take_daemon_outage().is_some());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn closing_the_first_pane_does_not_cancel_the_shared_restart() {
    let root = tempfile::tempdir().unwrap();
    let dead = dead_client(&root);
    let (replacement, server) = stub_daemon(&[]).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let ensure = counted_ensure(&calls, Ok(replacement));
    let closing = pane(dead.clone(), None, &ensure);
    let staying = pane(dead.clone(), None, &ensure);

    let cut = tokio::time::timeout(Duration::from_millis(20), closing.session_absent("one")).await;
    assert!(cut.is_err(), "the closing pane left mid-restart");
    assert!(staying.session_absent("two").await.unwrap());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(
        staying
            .take_daemon_outage()
            .unwrap()
            .message()
            .contains("1 session lost"),
        "a closed pane lost nothing"
    );
    server.abort();
}

#[tokio::test]
async fn a_second_death_is_a_new_outage() {
    let root = tempfile::tempdir().unwrap();
    let endpoint = addr_key(dead_client(&root).addr());
    let (replacement, server) = stub_daemon(&[]).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let ensure = counted_ensure(&calls, Ok(replacement));
    let cfg = DaemonConfig::default();

    let first = declare(&endpoint, 0, &cfg, &ensure);
    assert!(first.restart.clone().await.is_ok());
    // Pinned before the first death: still the first outage.
    assert!(Arc::ptr_eq(
        &declare(&endpoint, 0, &cfg, &ensure).notice,
        &first.notice
    ));
    // Pinned after the restart: the replacement died too.
    let second = declare(&endpoint, generation(&endpoint), &cfg, &ensure);
    assert!(!Arc::ptr_eq(&second.notice, &first.notice));
    assert!(second.restart.await.is_ok());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    server.abort();
}

/// The view feed also calls `ensure_daemon` and often beats the panes to it.
/// Its restart must be the panes' outage, not a silent swap that leaves them
/// with an unexplained empty roster.
#[tokio::test]
async fn another_callers_restart_is_the_panes_outage() {
    let root = tempfile::tempdir().unwrap();
    let dead = dead_client(&root);
    let endpoint = addr_key(dead.addr());
    let cfg = DaemonConfig::default();
    let (replacement, server) = stub_daemon(&[]).await;
    let first_starts = Arc::new(AtomicUsize::new(0));
    let first_start = counted_ensure(&first_starts, Ok(dead.clone()));
    let nothing = || async { None }.boxed();
    // The first start of a session is no outage.
    ensure_shared(&endpoint, &cfg, &first_start, nothing)
        .await
        .unwrap();
    assert_eq!(generation(&endpoint), 0);

    let restarts = Arc::new(AtomicUsize::new(0));
    let restart = counted_ensure(&restarts, Ok(replacement));
    let pane = pane(dead, None, &restart);
    let (feed, other, absent) = tokio::join!(
        ensure_shared(&endpoint, &cfg, &restart, nothing),
        ensure_shared(&endpoint, &cfg, &restart, nothing),
        pane.session_absent("one"),
    );
    assert!(feed.is_ok() && other.is_ok() && absent.unwrap());
    assert_eq!(
        restarts.load(Ordering::SeqCst),
        1,
        "one restart for everyone"
    );
    assert_eq!(generation(&endpoint), 1);
    assert!(
        pane.take_daemon_outage()
            .expect("the pane names the outage")
            .message()
            .contains("1 session lost")
    );
    server.abort();
}

#[test]
fn the_notice_counts_sessions_and_names_a_known_reason() {
    let unknown = DaemonOutage::new(None);
    unknown.add_lost_session("a");
    // A second pane on the same session is not a second loss.
    unknown.add_lost_session("a");
    assert_eq!(
        unknown.message(),
        "pane daemon stopped unexpectedly; 1 session lost"
    );
    let known = DaemonOutage::new(Some("signal: 9 (SIGKILL)".into()));
    known.add_lost_session("a");
    known.add_lost_session("b");
    assert_eq!(
        known.message(),
        "pane daemon stopped unexpectedly; 2 sessions lost (signal: 9 (SIGKILL))"
    );
}
