//! Hosting [`DaemonService`] inside another process, without `daemon::run`.
//!
//! `[daemon] enabled = false` does not get a second data path: the frontend
//! reaches the same service through the same [`thegn_svc::control::ControlApi`]
//! (see `crate::control_handle`). This module is the service side of that
//! promise. It builds the object the way `daemon::run` does, minus everything
//! that makes a daemon a *daemon*:
//!
//! - no listener (a caller that wants one asks for it: [`serve_local`], on a
//!   private per-process path, never the daemon's),
//! - no registry row, heartbeat, lease reaper or idle exit — sessions die with
//!   the host process, which is what `enabled = false` already means,
//! - **no background producer.** The push inbox, `pipeline_retry`,
//!   `pipeline_reaper` and the daemon-event automation subscription are started
//!   only by `daemon::run`; nothing in a UI process starts the first three, and
//!   the UI's own `automation_runtime::install` is a separate, UI-side
//!   subscription. Until a slice moves a producer here, an in-process service
//!   does not run it, which is a behaviour difference from a daemon that the
//!   migration owns. [`Producer`] names them and [`spawn_producer`] starts one;
//!   the in-process host guards the call so each producer has exactly one owner
//!   per process (`InProcessHost::start_producers`). Nothing starts by default.
//!
//! Construction spawns nothing and touches no file, so an idle in-process
//! service costs the 0%-idle loop nothing (the `idle_tests` in
//! `control_handle` pin that).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use thegn_core::config::Config;
use thegn_core::control_wire::EventFrame;
use thegn_core::store::ControlStore;

use super::service::{DaemonService, SharedDb};
use super::{stage_launch, tombstone, views};

/// Everything an in-process service needs from its host.
pub(crate) struct InProcessSeed {
    pub config: Arc<Config>,
    /// The service's database connection. The host decides when and where to
    /// open it; the service never opens one on its own.
    pub db: SharedDb,
    /// The daemon's canonical socket path, used only to choose *where* the
    /// host's own socket lives (its directory). The host never binds this path:
    /// it binds a private per-process sibling ([`private_socket_path`]) so it can
    /// never sit on, or hand panes, another service's endpoint. The host
    /// replaces this field with the path it will bind before the service reads
    /// it, so `THEGN_CONTROL_SOCKET` in a pane is either that path (bound) or
    /// unreachable.
    pub socket: PathBuf,
    pub profile_root: PathBuf,
}

impl DaemonService {
    /// Build a service hosted in this process. Cheap and synchronous: no task,
    /// thread, timer, file or socket is created. The view hub is bound to the
    /// service, and runs nothing until a subscription holds a topic.
    pub(crate) fn new_in_process(seed: InProcessSeed) -> Arc<Self> {
        let (events, _) = broadcast::channel::<Arc<EventFrame>>(1024);
        // Actors report idle/busy transitions here. Nothing consumes them
        // in-process (no lease, no idle exit), and the senders ignore a closed
        // channel, so the receiver is dropped at once instead of accumulating.
        let (idle_tx, _idle_rx) = mpsc::unbounded_channel();
        let svc = Arc::new(DaemonService {
            daemon_id: in_process_id(),
            sessions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            shared_layouts: Arc::new(Mutex::new(HashMap::new())),
            layout_owners: Arc::new(Mutex::new(HashMap::new())),
            layout_admissions: Arc::new(Mutex::new(HashMap::new())),
            actor_tasks: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            shutdown_serial: tokio::sync::Mutex::new(()),
            launch_admission: tokio::sync::Mutex::new(()),
            launch_preparations: super::service::LaunchPreparationLocks::new(),
            accepting: std::sync::atomic::AtomicBool::new(true),
            session_opens: std::sync::atomic::AtomicU64::new(0),
            tombs: Arc::new(tokio::sync::Mutex::new(
                thegn_core::graveyard::Graveyard::new(
                    tombstone::MAX_TOMBSTONES,
                    tombstone::TOMBSTONE_TTL_MS,
                ),
            )),
            native_ids: Mutex::new(HashMap::new()),
            spawning_relaunches: Arc::new(Mutex::new(HashMap::new())),
            launches: Mutex::new(stage_launch::LaunchRegistry::default()),
            views: views::ViewHub::new(events.clone()),
            events,
            db: seed.db,
            grace_ms: thegn_core::time_policy::duration_millis(seed.config.daemon.lease_grace_secs),
            idle_tx,
            shutdown: CancellationToken::new(),
            // No supervisor task in-process: nothing is spawned at construction.
            seatbelt_log: super::seatbelt_log::SeatbeltLogSupervisor::inactive(),
            config: seed.config,
            profile_root: seed.profile_root,
            // Empty until the private socket is bound (`serve_local`): panes
            // are told nothing rather than an unbound path.
            endpoint: std::sync::RwLock::new(String::new()),
            workers: Default::default(),
            shares: Default::default(),
            lifecycle: Default::default(),
        });
        // The view publisher builds topics through the service it lives in.
        svc.views
            .bind(Arc::new(views::ServiceBuilder(Arc::downgrade(&svc))));
        svc
    }
}

/// A random id in the registry's shape. It never reaches the registry
/// (in-process hosts register nothing) but keys lease rows if a later slice
/// stores any, so two hosts sharing one database cannot collide.
///
/// [`IN_PROCESS_ID_PREFIX`] marks it as unregistered: no other process can tell
/// from the registry whether this host is still running.
fn in_process_id() -> String {
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_err() {
        // No entropy: fall back to the pid, which is unique per live host.
        return format!("{IN_PROCESS_ID_PREFIX}{}", std::process::id());
    }
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("{IN_PROCESS_ID_PREFIX}{hex}")
}

/// Prefix of every in-process host's id.
pub(super) const IN_PROCESS_ID_PREFIX: &str = "inproc-";

/// The identity a service puts in the `Hello` of every stream it serves, so a
/// client can tell what answered. One definition for every listener and for the
/// in-process transport: a stream's greeting must not depend on how it arrived.
pub(crate) fn server_label() -> String {
    format!(
        "{} thegn {}",
        thegn_core::util::hostname(),
        env!("CARGO_PKG_VERSION")
    )
}

/// A control listener bound for a hosted service. Dropping it stops accepting
/// and unlinks the socket.
pub(crate) struct LocalListener {
    stop: CancellationToken,
    path: PathBuf,
    /// The service whose exported endpoint this socket is, withdrawn on drop.
    svc: std::sync::Weak<DaemonService>,
}

impl Drop for LocalListener {
    fn drop(&mut self) {
        // The socket is going away: stop telling new sessions to dial it.
        if let Some(svc) = self.svc.upgrade() {
            svc.set_endpoint(String::new());
        }
        self.stop.cancel();
        if let Err(error) = std::fs::remove_file(&self.path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!(target: "thegn::daemon", path = %self.path.display(), %error, "could not unlink the in-process control socket");
        }
    }
}

/// Serve the service's control API on a private unix socket at `socket`, with
/// the same router, auth and audit a daemon's local listener has.
///
/// This is what keeps `THEGN_CONTROL_SOCKET` honest for a program running in a
/// pane when there is no daemon: it reaches the same service the frontend does.
/// Refuses (rather than adopts) an endpoint a live daemon already owns, so an
/// in-process host can never sit beside a daemon answering the same path.
pub(crate) async fn serve_local(svc: &Arc<DaemonService>, socket: &Path) -> Result<LocalListener> {
    let endpoint = thegn_svc::ipc::IpcEndpoint::for_socket_path(socket);
    let listener = match thegn_svc::ipc::IpcListener::bind_exclusive_with_hardening(
        &endpoint,
        svc.config.serve.local_admin,
    )
    .await
    .with_context(|| format!("bind {}", endpoint.display()))?
    {
        thegn_svc::ipc::BindOutcome::Bound(listener) => listener,
        thegn_svc::ipc::BindOutcome::AlreadyRunning => anyhow::bail!(
            "a daemon already owns {}; an in-process host will not share its endpoint",
            endpoint.display()
        ),
    };
    let state = thegn_svc::control::http::ControlState {
        api: svc.clone(),
        store: svc.db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
        shutdown: svc.shutdown.clone(),
        local_admin: svc.config.serve.local_admin,
        daemon_euid: thegn_svc::ipc::effective_uid(),
        require_approval: svc.config.serve.require_approval,
        server_label: server_label(),
        // A unix-socket listener is local-only; browsers never dial it.
        cors_origins: Vec::new(),
        event_streams: Default::default(),
        input_idempotency: Default::default(),
        // This is the host's own local listener, not the Lead's confined one
        // (`daemon::lead_caps::listener` is the only place that sets this).
        lead_listener: false,
        // The same sliding Lead-token refresh the daemon's local listener has.
        lead_token_ttl_secs: super::lead_token_ttl_secs(&svc.config),
        device_token_idle_secs: super::device_token_secs(&svc.config).0,
        device_token_max_secs: super::device_token_secs(&svc.config).1,
    };
    // The listener is the host's own service's door for programs in its panes,
    // not a daemon: a program there must not be able to end the UI's service.
    let app =
        thegn_svc::control::http::router(state).layer(axum::middleware::from_fn(refuse_shutdown));
    let stop = svc.shutdown.child_token();
    let stopped = stop.clone();
    tokio::spawn(async move {
        let served = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<thegn_svc::ipc::IpcConnectInfo>(),
        )
        .with_graceful_shutdown(stopped.cancelled_owned())
        .await;
        if let Err(error) = served {
            tracing::warn!(target: "thegn::daemon", %error, "in-process control listener exited");
        }
    });
    // Bound and serving: from now on sessions are handed this path, and not a
    // moment before.
    svc.set_endpoint(endpoint.display());
    Ok(LocalListener {
        stop,
        path: socket.to_path_buf(),
        svc: Arc::downgrade(svc),
    })
}

/// `POST /v1/daemon/shutdown`: the one verb that would end the host's own
/// service (kill every session, stop accepting, cancel the listener) from a
/// program running in one of its panes. A daemon's local listener accepts it
/// because stopping the daemon is the point; here the service belongs to the
/// terminal UI, which stops it when it quits. Refused with a typed error that
/// says so, before any handler (or scope check) runs.
async fn refuse_shutdown(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    if is_shutdown_request(request.method(), request.uri().path()) {
        return thegn_svc::control::ControlError::FailedPrecondition(
            "this control socket belongs to a terminal UI's own service; quit the UI to stop it"
                .into(),
        )
        .into_response();
    }
    next.run(request).await
}

/// Whether a request is the daemon shutdown call, however the path is spelled
/// (a trailing slash is the same route to the router's eyes in some clients).
pub(crate) fn is_shutdown_request(method: &axum::http::Method, path: &str) -> bool {
    method == axum::http::Method::POST && path.trim_end_matches('/') == "/v1/daemon/shutdown"
}

// --- private per-process control sockets ----------------------------------------

/// Every private socket an in-process host binds is named `tui-<pid>-<n>.sock`
/// (and its bind lock `…sock.lock`). The prefix makes them recognisable to the
/// sweep that removes a dead process's leftovers, and distinct from the daemon's
/// `daemon.sock` and anything a user configured.
const PRIVATE_SOCKET_PREFIX: &str = "tui-";

/// The path an in-process host binds: a sibling of the daemon's canonical
/// socket, named for this process and for the `ordinal`th host it has built
/// (a process builds one in production; tests build several).
///
/// Never the canonical path itself. If it were, a second frontend with the
/// daemon disabled (or a nested `thegn` in a pane) would find the path taken,
/// fail to bind, and — because panes are told the service's endpoint whether or
/// not it bound — hand every pane the *other* process's service, so
/// `thegn notify` or `thegn wt new` from that pane would act on the wrong UI.
pub(crate) fn private_socket_path(canonical: &Path, pid: u32, ordinal: u32) -> PathBuf {
    canonical.with_file_name(format!("{PRIVATE_SOCKET_PREFIX}{pid}-{ordinal}.sock"))
}

/// The next ordinal for [`private_socket_path`] in this process.
pub(crate) fn next_private_ordinal() -> u32 {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// The pid that owns a private-socket file name (`tui-<pid>-<n>.sock` or its
/// `.lock`), or `None` for any other name.
pub(crate) fn private_socket_owner(name: &str) -> Option<u32> {
    let rest = name.strip_prefix(PRIVATE_SOCKET_PREFIX)?;
    let rest = rest.strip_suffix(".lock").unwrap_or(rest);
    let rest = rest.strip_suffix(".sock")?;
    let (pid, ordinal) = rest.split_once('-')?;
    ordinal.parse::<u32>().ok()?;
    pid.parse().ok()
}

/// The names in `names` that are a dead process's private-socket leftovers:
/// private-socket names whose owner is not `own_pid` and is not `alive`.
/// Pure so the rule is tested without processes.
pub(crate) fn dead_private_sockets<'a>(
    names: impl IntoIterator<Item = &'a str>,
    own_pid: u32,
    alive: impl Fn(u32) -> bool,
) -> Vec<&'a str> {
    names
        .into_iter()
        .filter(|name| private_socket_owner(name).is_some_and(|pid| pid != own_pid && !alive(pid)))
        .collect()
}

/// Remove the private sockets (and their locks) that processes which no longer
/// exist left in `dir`. Best effort: a crash leaves them, the next start tidies
/// them, and a failure here never stops a host starting. Blocking (a directory
/// scan): call it off the loop. Never follows a symlink. Returns how many
/// entries were removed.
pub(crate) fn sweep_dead_private_sockets(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let names: Vec<String> = entries
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect();
    let dead = dead_private_sockets(
        names.iter().map(String::as_str),
        std::process::id(),
        |pid| crate::platform::pid_alive(i64::from(pid)),
    );
    let mut removed = 0;
    for name in dead {
        let path = dir.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() || meta.is_dir() => continue,
            Ok(_) => {}
            Err(_) => continue,
        }
        match std::fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::debug!(target: "thegn::daemon", path = %path.display(), %error, "could not remove a dead host's control socket");
            }
        }
    }
    removed
}

// --- producers ---------------------------------------------------------------------

/// A background producer `daemon::run` starts and an in-process service does
/// not, by default. Each has exactly one owner per process: `daemon::run` in a
/// daemon, the in-process host (through `InProcessHost::start_producers`) in a
/// UI process. A migration slice that moves a producer behind the service starts
/// it here and deletes the UI-side copy in the same change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[allow(dead_code)] // no slice has moved a producer behind the service yet; tests construct them
pub(crate) enum Producer {
    /// The push command inbox (a no-op unless `[notifications.push.inbox]` is on).
    PushInbox,
    /// Relaunches headless pipeline workers killed by a transport failure.
    PipelineRetry,
    /// Closes roster rows whose worker committed and died.
    PipelineReaper,
    /// Feeds daemon session events to the automation engine. The UI's own
    /// `automation_runtime::install` is a different subscription; a slice that
    /// starts this one removes that one, or a rule would fire twice.
    AutomationEvents,
}

impl Producer {
    /// Every producer `daemon::run` starts besides the lease and heartbeat
    /// loops, which describe a daemon's registry presence and do not apply here.
    #[allow(dead_code)] // the producer-migration slices start these; tests pin the set
    pub(crate) const ALL: [Producer; 4] = [
        Self::PushInbox,
        Self::PipelineRetry,
        Self::PipelineReaper,
        Self::AutomationEvents,
    ];
}

/// Start `which` on the service. The caller guarantees this is the producer's
/// only owner in the process (the in-process host does, once per producer).
/// Must be called inside a tokio runtime.
pub(crate) fn spawn_producer(svc: &Arc<DaemonService>, which: Producer) {
    match which {
        Producer::PushInbox => super::inbox::spawn(
            &svc.config,
            svc.clone(),
            svc.db.clone(),
            svc.shutdown.clone(),
            server_label(),
        ),
        Producer::PipelineRetry => {
            super::pipeline_retry::spawn(svc.clone(), svc.events.subscribe());
        }
        Producer::PipelineReaper => super::pipeline_reaper::spawn(svc.clone()),
        Producer::AutomationEvents => {
            crate::automation_runtime::subscribe_daemon_events(
                svc.events.subscribe(),
                &svc.config,
                super::automation_live_sessions(svc),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The endpoint sessions are handed is empty until the private socket is
    /// bound, is that socket while it is bound, and is withdrawn when the
    /// listener goes — never a path nothing listens on.
    #[tokio::test]
    async fn sessions_are_handed_the_endpoint_only_while_it_is_bound() {
        let state = crate::daemon::support::IsolatedState::new();
        let svc = DaemonService::new_in_process(InProcessSeed {
            config: Arc::new(thegn_core::config::Config::default()),
            db: Arc::new(Mutex::new(
                thegn_core::db::Db::open_memory().expect("in-memory db"),
            )),
            socket: state.root().join("ctl").join("c.sock"),
            profile_root: state.root().join("profile"),
        });
        assert_eq!(svc.endpoint(), "", "nothing is bound yet");
        assert_eq!(
            svc.dispatch_epoch(),
            None,
            "an unregistered host signs no run"
        );
        let socket = state.root().join("ctl").join("tui-1-0.sock");
        thegn_svc::ipc::prepare_control_directory(socket.parent().unwrap(), true)
            .expect("private socket directory");
        let listener = serve_local(&svc, &socket).await.expect("bind");
        assert_eq!(
            svc.endpoint(),
            thegn_svc::ipc::IpcEndpoint::for_socket_path(&socket).display()
        );
        drop(listener);
        assert_eq!(svc.endpoint(), "", "withdrawn with the socket");
    }

    #[test]
    fn a_private_socket_is_a_named_sibling_of_the_canonical_path() {
        let canonical = Path::new("/run/user/1000/thegn/abc/daemon.sock");
        let own = private_socket_path(canonical, 4242, 0);
        assert_eq!(own, Path::new("/run/user/1000/thegn/abc/tui-4242-0.sock"));
        assert_ne!(own, canonical, "never the daemon's own path");
        assert_ne!(
            private_socket_path(canonical, 4242, 1),
            own,
            "two hosts in one process do not collide"
        );
    }

    #[test]
    fn only_private_socket_names_have_an_owner() {
        assert_eq!(private_socket_owner("tui-4242-0.sock"), Some(4242));
        assert_eq!(private_socket_owner("tui-4242-17.sock.lock"), Some(4242));
        for other in [
            "daemon.sock",
            "daemon.sock.lock",
            "tui-.sock",
            "tui-x-0.sock",
            "tui-4242.sock",
            "tui-4242-0",
            "tui-4242-y.sock",
            "other-4242-0.sock",
        ] {
            assert_eq!(private_socket_owner(other), None, "{other}");
        }
    }

    #[test]
    fn the_sweep_picks_dead_owners_only_and_never_ours_or_the_daemons() {
        let names = [
            "daemon.sock",
            "tui-100-0.sock",
            "tui-100-0.sock.lock",
            "tui-200-0.sock",
            "tui-300-1.sock",
            "notes.txt",
        ];
        // 100 is gone, 200 is alive, 300 is us.
        let dead = dead_private_sockets(names, 300, |pid| pid == 200);
        assert_eq!(dead, vec!["tui-100-0.sock", "tui-100-0.sock.lock"]);
    }

    #[test]
    fn sweeping_removes_a_dead_hosts_files_and_leaves_everything_else() {
        let dir = tempfile::tempdir().unwrap();
        // A pid that cannot belong to a live process.
        let dead = format!("tui-{}-0.sock", i32::MAX);
        let ours = format!("tui-{}-0.sock", std::process::id());
        let lock = format!("{dead}.lock");
        for name in [dead.as_str(), lock.as_str(), ours.as_str(), "daemon.sock"] {
            std::fs::write(dir.path().join(name), b"").unwrap();
        }
        assert_eq!(sweep_dead_private_sockets(dir.path()), 2);
        assert!(!dir.path().join(&dead).exists());
        assert!(!dir.path().join(&lock).exists());
        assert!(dir.path().join(&ours).exists(), "our own socket stays");
        assert!(
            dir.path().join("daemon.sock").exists(),
            "the daemon's stays"
        );
        assert_eq!(sweep_dead_private_sockets(&dir.path().join("missing")), 0);
    }

    #[test]
    fn only_the_daemon_shutdown_post_is_the_shutdown_request() {
        use axum::http::Method;
        assert!(is_shutdown_request(&Method::POST, "/v1/daemon/shutdown"));
        assert!(is_shutdown_request(&Method::POST, "/v1/daemon/shutdown/"));
        assert!(!is_shutdown_request(&Method::GET, "/v1/daemon/shutdown"));
        assert!(!is_shutdown_request(&Method::POST, "/v1/sessions"));
        assert!(!is_shutdown_request(&Method::POST, "/v1/daemon/shutdown2"));
    }
}
