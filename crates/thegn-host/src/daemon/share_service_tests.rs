use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use tempfile::TempDir;
use thegn_core::db::Db;
use thegn_core::graveyard::Graveyard;
use thegn_core::store::WorkspaceStore;
use thegn_svc::share::PublicEndpoint;
use tokio::sync::broadcast;

use super::*;
use crate::daemon::session::IdleTransition;
use crate::daemon::tombstone::{MAX_TOMBSTONES, TOMBSTONE_TTL_MS};
use crate::daemon::views::ServiceBuilder;

const WORKTREE: &str = "/srv/repos/app";

/// A service over an in-memory store with `WORKTREE` registered and the view
/// hub bound to it, as a running daemon has.
fn service() -> (Arc<DaemonService>, TempDir) {
    let profile = tempfile::Builder::new()
        .prefix("share-service-")
        .tempdir()
        .expect("private profile tempdir");
    thegn_core::fsperm::ensure_private_dir(profile.path()).expect("private profile permissions");
    let (events, _rx) = broadcast::channel(16);
    let (idle_tx, _idle_rx) = mpsc::unbounded_channel::<IdleTransition>();
    let db = Db::open_memory().expect("db");
    db.put_worktree("app", "/srv/repos", WORKTREE, "main", None, None)
        .expect("register the worktree");
    let svc = Arc::new(DaemonService {
        daemon_id: "test".into(),
        sessions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        shared_layouts: Arc::new(Mutex::new(HashMap::new())),
        layout_owners: Arc::new(Mutex::new(HashMap::new())),
        layout_admissions: Arc::new(Mutex::new(HashMap::new())),
        actor_tasks: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        shutdown_serial: tokio::sync::Mutex::new(()),
        launch_admission: tokio::sync::Mutex::new(()),
        launch_preparations: crate::daemon::service::LaunchPreparationLocks::new(),
        accepting: AtomicBool::new(true),
        session_opens: std::sync::atomic::AtomicU64::new(0),
        tombs: Arc::new(tokio::sync::Mutex::new(Graveyard::new(
            MAX_TOMBSTONES,
            TOMBSTONE_TTL_MS,
        ))),
        native_ids: Mutex::new(HashMap::new()),
        spawning_relaunches: Arc::new(Mutex::new(HashMap::new())),
        launches: Mutex::new(crate::daemon::stage_launch::LaunchRegistry::default()),
        views: ViewHub::new(events.clone()),
        events,
        db: Arc::new(Mutex::new(db)),
        grace_ms: 0,
        idle_tx,
        shutdown: tokio_util::sync::CancellationToken::new(),
        seatbelt_log: crate::daemon::seatbelt_log::SeatbeltLogSupervisor::inactive(),
        config: Arc::new(thegn_core::config::Config::default()),
        profile_root: profile.path().to_path_buf(),
        endpoint: std::sync::RwLock::new("/tmp/test.sock".into()),
        workers: Default::default(),
        shares: Default::default(),
        calendar_reminders: Default::default(),
    });
    svc.views
        .bind(Arc::new(ServiceBuilder(Arc::downgrade(&svc))));
    (svc, profile)
}

/// Put a share on the service's supervisor as `shares.start` leaves it the
/// moment before its tunnel reports, and return the channel its supervisor
/// thread would report on. No tunnel client is launched.
fn starting_share(
    svc: &DaemonService,
    port: u16,
    generation: u64,
) -> mpsc::UnboundedSender<ShareEvent> {
    let mut shares = lock(&svc.shares.shared.shares);
    crate::share::seed_starting_instance_for_test(
        &mut shares.supervisor,
        WORKTREE,
        port,
        generation,
    );
    svc.shares.events(&mut shares, &svc.db, &svc.views)
}

fn up(port: u16, generation: u64) -> ShareEvent {
    ShareEvent::Up {
        worktree: WORKTREE.into(),
        port,
        generation,
        provider: "bore",
        url: PublicEndpoint::parse_url("http://bore.pub:4100").expect("valid URL"),
    }
}

async fn share_row(svc: &DaemonService, port: u16) -> Option<thegn_core::models::ShareRow> {
    svc.with_db(move |db| {
        Ok(db
            .list_shares()?
            .into_iter()
            .find(|row| row.worktree == WORKTREE && row.local_port == port))
    })
    .await
    .expect("store read")
}

/// The drain task persists off the runtime threads: wait for its row.
async fn row_in_state(svc: &DaemonService, port: u16, state: &str) -> thegn_core::models::ShareRow {
    for _ in 0..500 {
        if let Some(row) = share_row(svc, port).await
            && row.state == state
            && row.owner.is_some()
        {
            return row;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no `{state}` share row for port {port} within 5s");
}

async fn shares_topic(svc: &DaemonService) -> Vec<thegn_core::view::ShareViewItem> {
    let reply = svc.views.get(&TopicId::Shares).await.expect("shares topic");
    serde_json::from_value::<thegn_core::view::SharesView>(reply.body)
        .expect("a shares body")
        .items
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_share_outlives_every_client() {
    let (svc, _profile) = service();
    assert!(!svc.shares.holds_daemon(), "a fresh service holds nothing");

    let events = starting_share(&svc, 3000, 7);
    events.send(up(3000, 7)).expect("drain task is running");
    let row = row_in_state(&svc, 3000, "up").await;
    assert_eq!(row.generation, 7);
    assert_eq!(row.public_url.as_deref(), Some("http://bore.pub:4100"));
    assert_eq!(
        row.owner,
        service_owner(),
        "the row names the service process, so a client's restore leaves it alone"
    );

    // A client attaches, reads the share, then goes away. So does a second.
    for _ in 0..2 {
        let mut client = svc.views.connect();
        client.control.subscribe(&[TopicId::Shares]);
        let frame = tokio::time::timeout(Duration::from_secs(5), client.frames.recv())
            .await
            .expect("a shares frame within 5s");
        assert!(frame.is_some(), "the subscription delivered a frame");
        drop(client);
    }

    // No client is left. The share is still supervised, still recorded, still
    // published, and it keeps an otherwise idle daemon from exiting.
    let held = svc.shares.share_views();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].url.as_deref(), Some("http://bore.pub:4100"));
    assert!(svc.shares.holds_daemon());
    assert!(
        !crate::daemon::close_admission_if_idle(&svc, 0).await,
        "idle-exit must not reap a daemon that holds a share"
    );
    let items = shares_topic(&svc).await;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].target, "3000");
    assert_eq!(items[0].state, "up");
    assert!(items[0].service_owned);
    assert_eq!(items[0].url.as_deref(), Some("http://bore.pub:4100"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_with_no_share_is_still_idle() {
    let (svc, _profile) = service();
    assert!(crate::daemon::close_admission_if_idle(&svc, 0).await);
}

#[tokio::test]
async fn local_worktree_alias_resolves_to_the_registered_service_key() {
    let (svc, profile) = service();
    let registered = profile.path().join("registered");
    std::fs::create_dir(&registered).expect("create registered worktree fixture");
    let registered = registered.to_string_lossy().into_owned();
    svc.with_db({
        let registered = registered.clone();
        move |db| {
            db.put_worktree("alias", "/srv/repos", &registered, "main", None, None)?;
            Ok(())
        }
    })
    .await
    .expect("register fixture worktree");
    let alias = format!("{registered}/");

    assert_eq!(
        svc.canonical_worktree(&alias).await.expect("resolve alias"),
        registered
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_starting_service_share_is_on_the_topic_before_it_has_a_row() {
    let (svc, _profile) = service();
    let _events = starting_share(&svc, 3000, 1);
    let items = shares_topic(&svc).await;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].state, "starting");
    assert!(items[0].service_owned);
    assert_eq!(items[0].url, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_refuses_a_port_another_owner_recorded() {
    let (svc, _profile) = service();
    svc.with_db(|db| db.upsert_share(WORKTREE, 3000, 4, "bore", Some("http://bore.pub:9"), "up"))
        .await
        .expect("seed a foreign row");
    let error = svc
        .native_shares_start(ShareStartReq {
            worktree: WORKTREE.into(),
            port: 3000,
            reach: None,
        })
        .await
        .expect_err("a foreign record is not started over");
    assert!(matches!(error, ControlError::Conflict(_)), "{error:?}");
    assert!(!svc.shares.holds_daemon(), "nothing was started");
    let row = share_row(&svc, 3000)
        .await
        .expect("the foreign row is untouched");
    assert_eq!((row.generation, row.state.as_str()), (4, "up"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_validates_before_touching_anything() {
    let (svc, _profile) = service();
    let start = |worktree: &str, port: u16, reach: Option<&str>| {
        svc.native_shares_start(ShareStartReq {
            worktree: worktree.into(),
            port,
            reach: reach.map(str::to_owned),
        })
    };
    assert!(matches!(
        start("relative/path", 3000, None).await,
        Err(ControlError::InvalidArgument(_))
    ));
    assert!(matches!(
        start(WORKTREE, 0, None).await,
        Err(ControlError::InvalidArgument(_))
    ));
    assert!(matches!(
        start("/srv/repos/unknown", 3000, None).await,
        Err(ControlError::NotFound(_))
    ));
    assert!(matches!(
        start(WORKTREE, 3000, Some("everyone")).await,
        Err(ControlError::InvalidArgument(_))
    ));
    assert!(!svc.shares.holds_daemon());
    assert!(
        lock(&svc.shares.shared.shares).events.is_none(),
        "no drain task for a refused start"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_leaves_a_share_the_service_does_not_own() {
    let (svc, _profile) = service();
    svc.with_db(|db| db.upsert_share(WORKTREE, 3000, 4, "bore", Some("http://bore.pub:9"), "up"))
        .await
        .expect("seed a foreign row");
    let reply = svc
        .native_shares_stop(ShareStopReq {
            worktree: WORKTREE.into(),
            port: Some(3000),
        })
        .await
        .expect("stop answers");
    assert!(reply.stopped.is_empty() && reply.stopping.is_empty() && reply.failed.is_empty());
    assert!(
        share_row(&svc, 3000).await.is_some(),
        "a client's row is not the service's to delete"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_takes_down_a_service_share() {
    let (svc, _profile) = service();
    let events = starting_share(&svc, 3000, 7);
    events.send(up(3000, 7)).expect("drain task is running");
    row_in_state(&svc, 3000, "up").await;
    let reply = svc
        .native_shares_stop(ShareStopReq {
            worktree: WORKTREE.into(),
            port: Some(3000),
        })
        .await
        .expect("stop answers");
    assert_eq!(
        [reply.stopped.as_slice(), reply.stopping.as_slice()].concat(),
        vec![3000],
        "{reply:?}"
    );
    // The supervisor thread's exit report finishes a pending stop.
    events
        .send(ShareEvent::Down {
            worktree: WORKTREE.into(),
            port: 3000,
            generation: 7,
        })
        .expect("drain task is running");
    for _ in 0..500 {
        if share_row(&svc, 3000).await.is_none() && !svc.shares.holds_daemon() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the stopped share was still recorded or held after 5s");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_keeps_an_up_row_for_the_next_owner_to_restore() {
    let (svc, _profile) = service();
    let events = starting_share(&svc, 3000, 7);
    events.send(up(3000, 7)).expect("drain task is running");
    row_in_state(&svc, 3000, "up").await;
    svc.shares.shutdown(&svc.db).await;
    assert!(!svc.shares.holds_daemon());
    let row = share_row(&svc, 3000)
        .await
        .expect("the row survives shutdown");
    assert_eq!(row.state, "up");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forwards_validate_and_remove_reports_what_it_did() {
    let (svc, _profile) = service();
    assert!(matches!(
        svc.native_forwards_add(ForwardAddReq {
            worktree: WORKTREE.into(),
            container_port: 0,
        })
        .await,
        Err(ControlError::InvalidArgument(_))
    ));
    assert!(matches!(
        svc.native_forwards_add(ForwardAddReq {
            worktree: "/srv/repos/unknown".into(),
            container_port: 8080,
        })
        .await,
        Err(ControlError::NotFound(_))
    ));
    let reply = svc
        .native_forwards_remove(ForwardRemoveReq {
            worktree: WORKTREE.into(),
            container_port: 8080,
        })
        .await
        .expect("remove answers");
    assert!(!reply.removed, "nothing was forwarded");
    assert!(!svc.shares.holds_daemon());
}
