//! A dead daemon seen from its panes and from the other `ensure_daemon`
//! callers. A `World` scripts what a lookup finds and what a launch brings up,
//! and its gates hold either of them open, so no test starts a real process.

use super::*;
use crate::daemon::client::{DaemonUnreachable, LazyDaemonSource, pane_client_id};
use crate::daemon::lifecycle_record::ExitNote;
use crate::pane_source::ExecSource as _;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;
use thegn_svc::provider::ExecSpec;

#[derive(Default)]
struct World {
    /// The daemon a lookup finds.
    live: Mutex<Option<ControlClient>>,
    /// Makes every lookup inconclusive.
    unclear: Mutex<bool>,
    /// The daemon a launch brings up; `None` fails the launch.
    replacement: Mutex<Option<ControlClient>>,
    identity: Mutex<Option<Identity>>,
    lookups: AtomicUsize,
    launches: AtomicUsize,
    /// Held by a test to keep a lookup that has its answer from returning.
    lookup_gate: tokio::sync::Mutex<()>,
    /// Held by a test to keep a launch pending.
    launch_gate: tokio::sync::Mutex<()>,
}

impl World {
    /// `replacement` is what a launch brings up.
    fn new(replacement: Option<ControlClient>) -> (Arc<Self>, Arc<Supervisor>) {
        let world = Arc::new(Self {
            replacement: Mutex::new(replacement),
            ..Self::default()
        });
        let (lookup, launch, identify) = (world.clone(), world.clone(), world.clone());
        let supervisor = Supervisor::new(Hooks {
            lookup: Box::new(move |_| Box::pin(lookup.clone().lookup())),
            launch: Box::new(move |_| Box::pin(launch.clone().launch())),
            identify: Box::new(move |_| {
                let identity = identify.identity.lock().unwrap().clone();
                Box::pin(async move { identity })
            }),
        });
        (world, supervisor)
    }

    async fn lookup(self: Arc<Self>) -> Result<Lookup> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        let unclear = *self.unclear.lock().unwrap();
        let live = self.live.lock().unwrap().clone();
        drop(self.lookup_gate.lock().await);
        if unclear {
            bail!("the health check timed out");
        }
        Ok(live.map_or(Lookup::Absent, Lookup::Live))
    }

    async fn launch(self: Arc<Self>) -> Result<ControlClient> {
        self.launches.fetch_add(1, Ordering::SeqCst);
        drop(self.launch_gate.lock().await);
        let launched = self.replacement.lock().unwrap().clone();
        *self.live.lock().unwrap() = launched.clone();
        launched.ok_or_else(|| anyhow!("did not come up"))
    }

    fn launches(&self) -> usize {
        self.launches.load(Ordering::SeqCst)
    }

    fn set_live(&self, client: Option<&ControlClient>) {
        *self.live.lock().unwrap() = client.cloned();
    }
}

/// Make `client` the daemon this process uses.
async fn use_daemon(world: &World, supervisor: &Arc<Supervisor>, client: &ControlClient) {
    world.set_live(Some(client));
    supervisor.ensure(&DaemonConfig::default()).await.unwrap();
    assert_eq!(supervisor.generation(), 0, "a first daemon is no outage");
}

async fn until(what: &str, done: impl Fn() -> bool) {
    let poll = async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), poll)
        .await
        .unwrap_or_else(|_| panic!("never happened: {what}"));
}

/// A daemon that answers its health check and its roster, listing `sessions`.
async fn stub_daemon(sessions: &[&str]) -> (ControlClient, tokio::task::JoinHandle<()>) {
    let roster: Vec<SessionInfo> = sessions
        .iter()
        .map(|id| SessionInfo {
            id: (*id).into(),
            ..Default::default()
        })
        .collect();
    let body = serde_json::json!({ "sessions": roster });
    let app = axum::Router::new()
        .route(
            "/v1/sessions",
            axum::routing::get(move || async move { axum::Json(body) }),
        )
        .route(
            "/health",
            axum::routing::get(|| async { axum::Json(serde_json::json!({ "ok": true })) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (tcp_client(addr), server)
}

fn tcp_client(addr: String) -> ControlClient {
    ControlClient::new(ControlAddr::Tcp {
        addr,
        token: "fixture".into(),
    })
}

/// A daemon with an empty roster on the local socket `path`.
async fn local_daemon(path: &std::path::Path) -> tokio::task::JoinHandle<()> {
    let endpoint = thegn_svc::ipc::IpcEndpoint::for_socket_path(path);
    let listener = match thegn_svc::ipc::IpcListener::bind_exclusive(&endpoint)
        .await
        .unwrap()
    {
        thegn_svc::ipc::BindOutcome::Bound(listener) => listener,
        thegn_svc::ipc::BindOutcome::AlreadyRunning => panic!("fresh socket must bind"),
    };
    let app = axum::Router::new().route(
        "/v1/sessions",
        axum::routing::get(|| async { axum::Json(serde_json::json!({ "sessions": [] })) }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() })
}

fn dead_client(root: &tempfile::TempDir) -> ControlClient {
    ControlClient::new(ControlAddr::Unix(root.path().join("dead.sock")))
}

/// A pane pinned to `client` before any outage.
fn pane(
    client: &ControlClient,
    control_addr: Option<ControlAddr>,
    supervisor: &Arc<Supervisor>,
) -> LazyDaemonSource {
    LazyDaemonSource {
        cfg: DaemonConfig::default(),
        control_addr,
        worktree: None,
        pane_request_id: None,
        admission_root: None,
        secret_env_file_path: None,
        secret_env_file: None,
        server_launch: None,
        attached_once: Default::default(),
        gap_streak: Default::default(),
        last_client: Mutex::new(PinnedDaemon {
            client: Some(client.clone()),
            supervisor: Arc::clone(supervisor),
            ..Default::default()
        }),
        client_id: pane_client_id(),
    }
}

/// A local pane showing `session`, with the relay's cached child pid.
fn showing(
    client: &ControlClient,
    supervisor: &Arc<Supervisor>,
    session: &str,
) -> (LazyDaemonSource, Arc<AtomicU32>) {
    let pane = pane(client, None, supervisor);
    let pid_cell = Arc::new(AtomicU32::new(4242));
    pane.share_pid_cell(&pid_cell);
    supervisor.hold(
        &pane.client_id,
        HeldSession {
            endpoint: addr_key(client.addr()),
            generation: 0,
            session: session.into(),
            pid_cell: Some(Arc::clone(&pid_cell)),
        },
    );
    (pane, pid_cell)
}

fn pinned_endpoint(pane: &LazyDaemonSource) -> String {
    let pinned = pane.last_client.lock().unwrap();
    addr_key(pinned.client.as_ref().unwrap().addr())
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
async fn panes_of_a_dead_daemon_share_one_launch_and_one_notice() {
    let root = tempfile::tempdir().unwrap();
    let dead = dead_client(&root);
    let (replacement, server) = stub_daemon(&[]).await;
    let (world, supervisor) = World::new(Some(replacement.clone()));
    let (first, _) = showing(&dead, &supervisor, "one");
    let (second, _) = showing(&dead, &supervisor, "two");
    let (late, _) = showing(&dead, &supervisor, "three");
    // Two panes on one session lose one session.
    let (_mirror, _) = showing(&dead, &supervisor, "one");

    let (a, b) = tokio::join!(first.session_absent("one"), second.session_absent("two"));
    assert!(
        a.unwrap() && b.unwrap(),
        "both sessions died with the daemon"
    );
    let notice = first.take_daemon_outage().unwrap();
    assert_eq!(
        notice.publish().as_deref(),
        Some("pane daemon stopped unexpectedly; 3 sessions lost"),
        "the first status already counts the pane that has not recovered yet"
    );
    assert!(first.take_daemon_outage().is_none(), "reported once");

    // A pane that only looks after the launch finished joins the same outage.
    assert!(late.session_absent("three").await.unwrap());
    for pane in [&second, &late] {
        let same = pane.take_daemon_outage().unwrap();
        assert!(Arc::ptr_eq(&same, &notice));
        assert!(same.publish().is_none(), "one status for the outage");
    }
    assert_eq!(world.launches(), 1, "one launch for all panes");
    assert_eq!(supervisor.generation(), 1);
    for pane in [&first, &second, &late] {
        assert_eq!(
            pinned_endpoint(pane),
            addr_key(replacement.addr()),
            "the reopen goes to the replacement daemon"
        );
    }
    server.abort();
}

/// The replacement normally binds the same socket path, so a pane that looks
/// late gets a clean "not in my roster" and must still count as lost.
#[tokio::test]
async fn a_late_pane_on_a_reused_socket_belongs_to_the_outage() {
    if !crate::platform::sound_process::test_support::UNIX {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let dead = dead_client(&root);
    let (replacement, server) = stub_daemon(&[]).await;
    let (world, supervisor) = World::new(Some(replacement));
    let (first, _) = showing(&dead, &supervisor, "one");
    let (late, _) = showing(&dead, &supervisor, "two");
    assert!(first.session_absent("one").await.unwrap());

    let reused = local_daemon(&root.path().join("dead.sock")).await;
    assert!(late.session_absent("two").await.unwrap());

    assert_eq!(world.launches(), 1);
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

/// Nothing here proves a death: a lookup that timed out, one that missed the
/// daemon, and then an ordinary reap of a session the daemon no longer lists.
#[tokio::test]
async fn a_transient_probe_failure_before_an_ordinary_reap_is_no_outage() {
    let (daemon, server) = stub_daemon(&[]).await;
    let (world, supervisor) = World::new(None);
    use_daemon(&world, &supervisor, &daemon).await;
    let (pane, pid_cell) = showing(&daemon, &supervisor, "reaped");
    let endpoint = addr_key(daemon.addr());

    *world.unclear.lock().unwrap() = true;
    assert!(supervisor.ensure(&DaemonConfig::default()).await.is_err());
    *world.unclear.lock().unwrap() = false;
    world.set_live(None);
    assert!(
        supervisor.ensure(&DaemonConfig::default()).await.is_ok(),
        "the daemon in use still answers, so it stays in use"
    );

    assert!(pane.session_absent("reaped").await.unwrap());
    assert!(pane.take_daemon_outage().is_none());
    assert!(supervisor.since(&endpoint, 0).is_none());
    assert_eq!(supervisor.generation(), 0);
    assert_eq!(world.launches(), 0);
    assert_eq!(pid_cell.load(Ordering::Relaxed), 4242);
    server.abort();
}

/// The same over a unix socket, the endpoint kind a pane may call lost.
#[tokio::test]
async fn a_local_reap_after_a_transient_probe_failure_is_no_outage() {
    if !crate::platform::sound_process::test_support::UNIX {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("daemon.sock");
    let server = local_daemon(&path).await;
    let daemon = ControlClient::new(ControlAddr::Unix(path));
    let (world, supervisor) = World::new(None);
    use_daemon(&world, &supervisor, &daemon).await;
    let (pane, _) = showing(&daemon, &supervisor, "reaped");

    *world.unclear.lock().unwrap() = true;
    assert!(supervisor.ensure(&DaemonConfig::default()).await.is_err());
    assert!(pane.session_absent("reaped").await.unwrap());
    assert!(pane.take_daemon_outage().is_none());
    assert_eq!(supervisor.generation(), 0);
    assert_eq!(world.launches(), 0);
    server.abort();
}

/// Something holds the endpoint but does not answer: not proof, so no launch.
#[tokio::test]
async fn a_silent_endpoint_is_neither_an_outage_nor_replaced() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent = tcp_client(listener.local_addr().unwrap().to_string());
    let server = tokio::spawn(async move {
        while let Ok((connection, _)) = listener.accept().await {
            drop(connection);
        }
    });
    let (world, supervisor) = World::new(None);
    use_daemon(&world, &supervisor, &silent).await;
    world.set_live(None);

    let Err(error) = supervisor.ensure(&DaemonConfig::default()).await else {
        panic!("the daemon in use does not answer");
    };
    assert!(format!("{error:#}").contains("not starting another daemon"));
    assert_eq!(world.launches(), 0);
    assert_eq!(supervisor.generation(), 0);
    server.abort();
}

#[tokio::test]
async fn a_selected_peer_is_never_restarted() {
    let root = tempfile::tempdir().unwrap();
    let dead = dead_client(&root);
    let (world, supervisor) = World::new(None);

    // Even a selected unix endpoint is somebody else's daemon.
    let selected = pane(&dead, Some(dead.addr().clone()), &supervisor);
    assert!(selected.session_absent("one").await.is_err());

    // A refused TCP endpoint is remote whatever selected it.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    drop(listener);
    let remote = pane(&tcp_client(addr), None, &supervisor);
    assert!(remote.session_absent("one").await.is_err());

    assert_eq!(world.lookups.load(Ordering::SeqCst), 0);
    assert_eq!(world.launches(), 0);
    assert_eq!(supervisor.generation(), 0);
    assert!(selected.take_daemon_outage().is_none());
    assert!(remote.take_daemon_outage().is_none());
}

#[tokio::test]
async fn a_session_the_replacement_still_holds_is_kept_and_not_counted() {
    let root = tempfile::tempdir().unwrap();
    let dead = dead_client(&root);
    let (replacement, server) = stub_daemon(&["alive"]).await;
    let (_world, supervisor) = World::new(Some(replacement.clone()));
    let (kept, _) = showing(&dead, &supervisor, "alive");
    let (lost, _) = showing(&dead, &supervisor, "gone");

    assert!(!kept.session_absent("alive").await.unwrap());
    assert!(kept.take_daemon_outage().is_none(), "nothing was lost");
    assert_eq!(
        pinned_endpoint(&kept),
        addr_key(replacement.addr()),
        "the retry attaches where the session lives"
    );
    assert!(lost.session_absent("gone").await.unwrap());
    let notice = lost.take_daemon_outage().unwrap();
    assert!(notice.message().contains("1 session lost"));
    server.abort();
}

#[tokio::test]
async fn a_failed_launch_is_kept_until_a_daemon_is_verified() {
    let root = tempfile::tempdir().unwrap();
    let dead = dead_client(&root);
    let cfg = DaemonConfig::default();
    let (world, supervisor) = World::new(None);
    use_daemon(&world, &supervisor, &dead).await;
    world.set_live(None);
    let (first, _) = showing(&dead, &supervisor, "one");
    let (second, _) = showing(&dead, &supervisor, "two");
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
    // The view feed keeps asking long after the panes gave up.
    let Err(error) = supervisor.ensure(&cfg).await else {
        panic!("no daemon to find");
    };
    assert!(format!("{error:#}").contains("did not come up"));
    assert_eq!(world.launches(), 1);

    // Somebody starts a daemon by hand; when that one dies, it is replaced.
    let (manual, manual_server) = stub_daemon(&[]).await;
    world.set_live(Some(&manual));
    supervisor.ensure(&cfg).await.unwrap();
    manual_server.abort();
    assert!(manual_server.await.is_err(), "its listener is closed");
    let (replacement, server) = stub_daemon(&[]).await;
    *world.replacement.lock().unwrap() = Some(replacement);
    world.set_live(None);
    supervisor.ensure(&cfg).await.unwrap();
    assert_eq!(world.launches(), 2);
    assert_eq!(supervisor.generation(), 2);
    server.abort();
}

#[tokio::test]
async fn a_failed_first_start_can_be_tried_again() {
    let (world, supervisor) = World::new(None);
    for _ in 0..2 {
        assert!(supervisor.ensure(&DaemonConfig::default()).await.is_err());
    }
    assert_eq!(world.launches(), 2);
    assert_eq!(supervisor.generation(), 0);
}

#[tokio::test]
async fn closing_the_first_pane_does_not_cancel_the_shared_launch() {
    let root = tempfile::tempdir().unwrap();
    let dead = dead_client(&root);
    let (replacement, server) = stub_daemon(&[]).await;
    let (world, supervisor) = World::new(Some(replacement));
    let (closing, _) = showing(&dead, &supervisor, "one");
    let (staying, _) = showing(&dead, &supervisor, "two");

    let pending = world.launch_gate.lock().await;
    tokio::select! {
        _ = closing.session_absent("one") => panic!("the launch is still pending"),
        () = until("the launch starts", || world.launches() == 1) => {}
    }
    drop(closing);
    drop(pending);
    assert!(staying.session_absent("two").await.unwrap());
    assert_eq!(world.launches(), 1);
    let notice = staying.take_daemon_outage().unwrap();
    assert!(
        notice.message().contains("1 session lost"),
        "a closed pane lost nothing"
    );
    server.abort();
}

#[test]
fn a_second_death_is_a_new_outage() {
    let root = tempfile::tempdir().unwrap();
    let endpoint = addr_key(dead_client(&root).addr());
    let (_world, supervisor) = World::new(None);

    let first = supervisor.declare(&endpoint, 0);
    // Pinned before the first death: still the first outage.
    let again = supervisor.declare(&endpoint, 0);
    assert!(Arc::ptr_eq(&again.notice, &first.notice));
    // Pinned after the replacement: that one died too.
    let second = supervisor.declare(&endpoint, supervisor.generation());
    assert!(!Arc::ptr_eq(&second.notice, &first.notice));
    assert_eq!(supervisor.generation(), 2);
}

/// The view feed also calls `ensure_daemon` and often beats the panes to it.
/// Its launch must be the panes' outage, whatever they learn in between, and
/// no pane may keep the pid of a dead session child while the launch runs.
#[tokio::test]
async fn a_pane_that_proves_the_loss_during_the_feeds_launch_joins_it() {
    let root = tempfile::tempdir().unwrap();
    let dead = dead_client(&root);
    let (replacement, server) = stub_daemon(&[]).await;
    let (world, supervisor) = World::new(Some(replacement));
    use_daemon(&world, &supervisor, &dead).await;
    world.set_live(None);
    let (pane, pid) = showing(&dead, &supervisor, "one");
    let (idle, idle_pid) = showing(&dead, &supervisor, "two");

    let pending = world.launch_gate.lock().await;
    let cfg = DaemonConfig::default();
    let (feed, other, absent, ()) = tokio::join!(
        supervisor.ensure(&cfg),
        supervisor.ensure(&cfg),
        async {
            until("the feed launches", || world.launches() == 1).await;
            pane.session_absent("one").await
        },
        async {
            until("the feed launches", || world.launches() == 1).await;
            assert_eq!(pid.load(Ordering::Relaxed), 0);
            assert_eq!(idle_pid.load(Ordering::Relaxed), 0);
            // Let the pane prove the loss and start waiting.
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(pending);
        },
    );
    assert!(feed.is_ok() && other.is_ok() && absent.unwrap());
    assert_eq!(world.launches(), 1, "one launch for everyone");
    assert_eq!(supervisor.generation(), 1);
    let notice = pane
        .take_daemon_outage()
        .expect("the pane names the outage");
    assert!(notice.message().contains("2 sessions lost"));
    assert!(idle.session_absent("two").await.unwrap());
    assert!(Arc::ptr_eq(&idle.take_daemon_outage().unwrap(), &notice));
    server.abort();
}

/// The pane alone, with nobody else asking: its pid goes before the wait.
#[tokio::test]
async fn a_pane_withdraws_its_pid_before_it_waits_for_the_launch() {
    let root = tempfile::tempdir().unwrap();
    let dead = dead_client(&root);
    let (replacement, server) = stub_daemon(&[]).await;
    let (world, supervisor) = World::new(Some(replacement));
    let (pane, pid) = showing(&dead, &supervisor, "one");

    let pending = world.launch_gate.lock().await;
    let (absent, ()) = tokio::join!(pane.session_absent("one"), async {
        until("the launch starts", || world.launches() == 1).await;
        assert_eq!(pid.load(Ordering::Relaxed), 0);
        drop(pending);
    });
    assert!(absent.unwrap());
    server.abort();
}

/// The daemon answers the feed's lookup, dies, and a pane proves that before
/// the feed gets to use the answer.
#[tokio::test]
async fn a_daemon_that_dies_after_the_lookup_is_replaced_once() {
    let root = tempfile::tempdir().unwrap();
    let dead = dead_client(&root);
    let (replacement, server) = stub_daemon(&[]).await;
    let (world, supervisor) = World::new(Some(replacement.clone()));
    use_daemon(&world, &supervisor, &dead).await;
    let (pane, _) = showing(&dead, &supervisor, "one");

    let answered = world.lookup_gate.lock().await;
    let cfg = DaemonConfig::default();
    let (feed, absent, ()) = tokio::join!(
        supervisor.ensure(&cfg),
        async {
            until("the lookup has its answer", || {
                world.lookups.load(Ordering::SeqCst) == 2
            })
            .await;
            pane.session_absent("one").await
        },
        async {
            until("the pane declares the outage", || {
                supervisor.generation() == 1
            })
            .await;
            world.set_live(None);
            drop(answered);
        },
    );
    assert_eq!(addr_key(feed.unwrap().addr()), addr_key(replacement.addr()));
    assert!(absent.unwrap());
    assert_eq!(world.launches(), 1);
    assert_eq!(supervisor.generation(), 1);
    server.abort();
}

/// The daemon in use was found through the registry on another socket than the
/// configured one. Its loss is still the panes' outage.
#[tokio::test]
async fn an_outage_is_keyed_by_the_socket_in_use_not_the_configured_one() {
    let root = tempfile::tempdir().unwrap();
    let dead = dead_client(&root);
    let configured = root.path().join("configured.sock");
    let cfg = DaemonConfig {
        socket: configured.to_string_lossy().into_owned(),
        ..DaemonConfig::default()
    };
    let (replacement, server) = stub_daemon(&[]).await;
    let (world, supervisor) = World::new(Some(replacement));
    use_daemon(&world, &supervisor, &dead).await;
    world.set_live(None);
    let (pane, _) = showing(&dead, &supervisor, "one");

    supervisor.ensure(&cfg).await.unwrap();
    assert!(supervisor.since(&addr_key(dead.addr()), 0).is_some());
    assert!(
        supervisor
            .since(&addr_key(&ControlAddr::Unix(configured)), 0)
            .is_none()
    );
    assert!(pane.session_absent("one").await.unwrap());
    assert!(pane.take_daemon_outage().is_some());
    assert_eq!(world.launches(), 1);
    assert_eq!(supervisor.generation(), 1);
    server.abort();
}

fn identity(daemon_id: &str, pid: i64, started_at_ms: i64) -> Identity {
    Identity {
        daemon_id: daemon_id.into(),
        pid,
        started_at_ms,
    }
}

#[tokio::test]
async fn an_outage_names_the_process_that_was_in_use() {
    let root = tempfile::tempdir().unwrap();
    let dead = dead_client(&root);
    let endpoint = addr_key(dead.addr());
    let (world, supervisor) = World::new(None);
    *world.identity.lock().unwrap() = Some(identity("d1", 7, 1_000));
    use_daemon(&world, &supervisor, &dead).await;

    let outage = supervisor.declare(&endpoint, 0);
    assert_eq!(outage.identity, Some(identity("d1", 7, 1_000)));
    // Nothing was verified since, so the next outage may not reuse the name.
    let next = supervisor.declare(&endpoint, outage.generation);
    assert_eq!(next.identity, None);
}

#[test]
fn the_reason_belongs_to_the_dead_daemon_only() {
    let died = identity("d1", 7, 1_000);
    let note = ExitNote::default();
    note.start("d1", 7, "test", 1_000);
    note.cause(Reason::Sigterm);
    let exit = note.exit(2_000).unwrap();

    // Started by another process: only its own exit record exists.
    let records = [exit.clone()];
    assert_eq!(exit_reason(&records, &died).as_deref(), Some("SIGTERM"));

    let others = [
        // An earlier process with the same pid, and another child.
        Record::wait_status(7, "exit status: 3".into(), 900),
        Record::wait_status(8, "exit status: 4".into(), 1_500),
    ];
    assert_eq!(exit_reason(&others, &died), None);

    // Our waiter wrote late, after the replacement had started, and the pid was
    // reused after that.
    let late = [
        exit,
        Record::wait_status(7, "signal: 9 (SIGKILL)".into(), 5_000),
        Record::wait_status(7, "exit status: 5".into(), 9_000),
    ];
    assert_eq!(
        exit_reason(&late, &died).as_deref(),
        Some("signal: 9 (SIGKILL)")
    );
    let replacement = identity("d2", 11, 3_000);
    assert_eq!(
        exit_reason(&late, &replacement),
        None,
        "the late status is not the next outage's reason"
    );
}

#[test]
fn the_notice_is_settled_once_and_names_a_known_reason() {
    let unknown = DaemonOutage::default();
    unknown.settle(1, None);
    assert_eq!(
        unknown.message(),
        "pane daemon stopped unexpectedly; 1 session lost"
    );
    let known = DaemonOutage::default();
    known.settle(2, Some("signal: 9 (SIGKILL)".into()));
    known.settle(5, None);
    assert_eq!(
        known.message(),
        "pane daemon stopped unexpectedly; 2 sessions lost (signal: 9 (SIGKILL))"
    );
}
