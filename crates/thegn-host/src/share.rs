//! In-process supervisor for ingress shares (`[share]`).
//!
//! It manages per-worktree `bore` (or future) tunnel-client children as
//! **background subprocesses** (not PTY panes). Each share runs on its own OS thread that drives
//! `thegn_svc::share` — spawn the client, wait for its URL, then block on
//! the child — and reports state back over a tokio mpsc channel, pulsing the
//! `TerminalWaker` exactly as the config/LSP/refresh producers do.
//!
//! The supervisor itself is pure bookkeeping (no DB, no rendering). Its event
//! persistence projection is generation-fenced; the loop re-syncs the
//! `crate::chrome::FrameModel` from `ShareSupervisor::views`.

use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use termwiz::terminal::TerminalWaker;
use thegn_core::config::ShareConfig;
use thegn_core::share::build_share_spec;
use thegn_core::store::WorktreeAuxStore;
use thegn_svc::share::PublicEndpoint;
use thegn_svc::share::ShareProvider;
use tokio::sync::mpsc::UnboundedSender;

/// A status update from a share's supervisor thread back to the event loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareEvent {
    /// The tunnel reported its public URL.
    Up {
        worktree: String,
        port: u16,
        generation: u64,
        provider: &'static str,
        url: PublicEndpoint,
    },
    /// The tunnel client exited (clean stop, crash, or `stop()` kill).
    Down {
        worktree: String,
        port: u16,
        generation: u64,
    },
    /// Bring-up failed (no URL within the timeout, spawn error, …).
    Failed {
        worktree: String,
        port: u16,
        generation: u64,
        provider: &'static str,
        error: String,
        teardown_unverified: bool,
    },
}

pub(crate) enum SharePersist {
    MarkFailed {
        worktree: String,
        port: u16,
        generation: u64,
        provider: String,
    },
    Upsert {
        worktree: String,
        port: u16,
        generation: u64,
        provider: String,
        url: String,
    },
    MarkStopping {
        worktree: String,
        port: u16,
        generation: u64,
        provider: String,
    },
    DeleteIfOwned {
        worktree: String,
        port: u16,
        generation: u64,
    },
}

/// Pure projection of a supervisor event into its durable operation.
pub(crate) fn share_persist_for(ev: &ShareEvent) -> SharePersist {
    match ev {
        ShareEvent::Up {
            worktree,
            port,
            generation,
            provider,
            url,
        } => SharePersist::Upsert {
            worktree: worktree.clone(),
            port: *port,
            generation: *generation,
            provider: (*provider).to_string(),
            url: url.canonical(),
        },
        ShareEvent::Down {
            worktree,
            port,
            generation,
        } => SharePersist::DeleteIfOwned {
            worktree: worktree.clone(),
            port: *port,
            generation: *generation,
        },
        ShareEvent::Failed {
            worktree,
            port,
            generation,
            provider,
            teardown_unverified: true,
            ..
        } => SharePersist::MarkFailed {
            worktree: worktree.clone(),
            port: *port,
            generation: *generation,
            provider: (*provider).to_string(),
        },
        ShareEvent::Failed {
            worktree,
            port,
            generation,
            ..
        } => SharePersist::DeleteIfOwned {
            worktree: worktree.clone(),
            port: *port,
            generation: *generation,
        },
    }
}

pub(crate) fn apply_share_persist(db: &thegn_core::db::Db, op: SharePersist) {
    match op {
        SharePersist::MarkFailed {
            worktree,
            port,
            generation,
            provider,
        } => {
            if let Err(error) =
                db.upsert_share(&worktree, port, generation, &provider, None, "failed")
            {
                tracing::warn!(
                    target: "thegn::db",
                    %error,
                    "share failure state could not be persisted"
                );
            }
        }
        SharePersist::Upsert {
            worktree,
            port,
            generation,
            provider,
            url,
        } => {
            if let Err(error) =
                db.upsert_share(&worktree, port, generation, &provider, Some(&url), "up")
            {
                tracing::warn!(
                    target: "thegn::db",
                    %error,
                    "share lifecycle state could not be persisted"
                );
            }
        }
        SharePersist::MarkStopping {
            worktree,
            port,
            generation,
            provider,
        } => match db.mark_share_stopping_if_owned(&worktree, port, generation, &provider) {
            Ok(true) => {}
            Ok(false) => tracing::debug!(
                target: "thegn::db",
                %worktree,
                port,
                generation,
                "stale share stopping write left another generation intact"
            ),
            Err(error) => {
                tracing::debug!(target: "thegn::db", %error, "share stopping persist failed");
            }
        },
        SharePersist::DeleteIfOwned {
            worktree,
            port,
            generation,
        } => match db.delete_share_generation(&worktree, port, generation) {
            Ok(true) => {}
            Ok(false) => {
                tracing::debug!(target: "thegn::db", %worktree, port, generation, "stale share delete left another generation intact")
            }
            Err(error) => {
                tracing::warn!(
                    target: "thegn::db",
                    %error,
                    "share lifecycle record could not be deleted"
                )
            }
        },
    }
}

/// Liveness of a share row's recorded owner (one /proc read for a recorded owner; none otherwise).
/// An unreadable or mismatched `/proc/<pid>/stat` is treated as exited; on Linux this is reliable
/// only when the CLI and host share the same pid namespace and procfs is readable.
pub(crate) fn owner_state_of(row: &thegn_core::db::ShareRow) -> thegn_core::share::ShareOwnerState {
    thegn_core::share::share_owner_state(
        row.owner,
        row.owner
            .and_then(|owner| crate::platform::process_start_ticks(owner.pid)),
    )
}

/// Startup restore must not respawn a row that a live process other than this one owns.
pub(crate) fn restore_skips_live_foreign_owner(
    row: &thegn_core::db::ShareRow,
    own_pid: u32,
    live_start_ticks: impl Fn(u32) -> Option<u64>,
) -> bool {
    match row.owner {
        Some(owner) if owner.pid != own_pid => {
            thegn_core::share::share_owner_state(Some(owner), live_start_ticks(owner.pid))
                == thegn_core::share::ShareOwnerState::Alive
        }
        _ => false,
    }
}

/// What startup restore does with one saved share row (THE-341 f).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestorePlan {
    /// A live foreign `thegn share start` owns the row: do nothing.
    Skip,
    /// Restart the share through the supervisor (an `up` row or a prior failed-restore `unknown`).
    Start,
    /// A `starting` row whose recorded owner exited: record it as a visible `failed` tombstone.
    MarkFailed,
    /// Nothing to do (stopping, failed, a live owner, an unrecorded owner, legacy state text).
    Leave,
}

pub(crate) fn restore_plan(
    row: &thegn_core::db::ShareRow,
    own_pid: u32,
    live_start_ticks: impl Fn(u32) -> Option<u64>,
) -> RestorePlan {
    if restore_skips_live_foreign_owner(row, own_pid, &live_start_ticks) {
        return RestorePlan::Skip;
    }

    let Some(state) = thegn_core::share::ShareState::parse(&row.state) else {
        return RestorePlan::Leave;
    };
    match state {
        thegn_core::share::ShareState::Up | thegn_core::share::ShareState::Unknown => {
            RestorePlan::Start
        }
        thegn_core::share::ShareState::Starting => {
            let owner = thegn_core::share::share_owner_state(
                row.owner,
                row.owner.and_then(|owner| live_start_ticks(owner.pid)),
            );
            if owner == thegn_core::share::ShareOwnerState::Exited
                && state.recovery(owner) == thegn_core::share::ShareRecovery::TearDownThenFail
            {
                RestorePlan::MarkFailed
            } else {
                RestorePlan::Leave
            }
        }
        thegn_core::share::ShareState::Stopping | thegn_core::share::ShareState::Failed => {
            RestorePlan::Leave
        }
    }
}

/// Record a restore outcome through the guarded `upsert_share` for this row's identity.
pub(crate) fn mark_restored_row(
    store: &dyn WorktreeAuxStore,
    row: &thegn_core::db::ShareRow,
    to: thegn_core::share::ShareState,
) -> anyhow::Result<()> {
    store.upsert_share(
        &row.worktree,
        row.local_port,
        row.generation,
        &row.provider,
        row.public_url.as_deref(),
        to.as_str(),
    )
}

/// Durable operation for an event the supervisor accepted. `other_generation_live` is whether
/// another generation still occupies the same (worktree, port). Only an unconditional upsert is
/// suppressed then (it would overwrite the newer generation's row); a fenced delete always runs
/// because it can only remove this generation's own row.
pub(crate) fn accepted_share_persist(
    ev: &ShareEvent,
    other_generation_live: bool,
) -> Option<SharePersist> {
    match share_persist_for(ev) {
        SharePersist::MarkFailed { .. } if other_generation_live => None,
        op => Some(op),
    }
}

/// The lifecycle state of one share, as the UI sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareState {
    Starting,
    Up(PublicEndpoint),
    Failed(String),
    Stopping,
}

/// A small render-facing snapshot of one share (mirrored into `FrameModel`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShareView {
    pub worktree: String,
    pub port: u16,
    /// The canonical public URL, socket authority, or opaque ticket.
    /// `None` while starting/stopping or on failure.
    pub url: Option<String>,
    /// Typed endpoint used by actions that need to distinguish a browser URL
    /// from an opaque ticket or socket authority.
    pub endpoint: Option<PublicEndpoint>,
    pub failed: bool,
    pub stopping: bool,
    /// The failure reason when `failed` — surfaced in the panel row; without it
    /// the user saw the word "failed" and nothing else.
    pub error: Option<String>,
    /// Provider id (`bore`/`frp`/`tailscale`/`iroh`) — drives the panel glyph.
    pub provider: &'static str,
    /// Whether the share is reachable from the public internet (safety badge).
    pub public: bool,
}

impl ShareView {
    /// The reach glyph: 🌐 public, 👥 team (tailscale serve), 🔗 peer (iroh).
    pub fn reach_glyph(&self) -> char {
        if self.public {
            '\u{1f310}' // 🌐
        } else if self.provider == "iroh" {
            '\u{1f517}' // 🔗
        } else {
            '\u{1f465}' // 👥
        }
    }

    pub fn copy_value(&self) -> Option<String> {
        self.endpoint.as_ref().map(PublicEndpoint::canonical)
    }

    pub fn browser_url(&self) -> Option<&str> {
        self.endpoint.as_ref().and_then(PublicEndpoint::as_url)
    }
}

/// How to tear a sidecar-serve share down (tailscale): the sidecar container +
/// the plan whose `down_argv` removes the serve. Set by the serve thread.
#[derive(Clone)]
struct ServeTeardown {
    sidecar: String,
    serve: thegn_svc::share::ServePlan,
}

/// Cross-thread handle to one running share: lets `ShareSupervisor::stop` /
/// shutdown signal and tear it down. A `Process` share carries a `pid` to
/// SIGTERM; a `SidecarServe` share carries a `teardown` to run `down_argv`.
struct Shared {
    shutdown: AtomicBool,
    endpoint_conflict: AtomicBool,
    /// Set when the last stop of a process share failed; the child may still be running.
    stop_failed: AtomicBool,
    stop: Mutex<Option<thegn_svc::share::StopHandle>>,
    teardown: Mutex<Option<ServeTeardown>>,
}

fn take_teardown(shared: &Shared) -> Option<ServeTeardown> {
    shared.teardown.lock().unwrap().take()
}

fn claim_teardown_for_stop(shared: &Shared) -> Option<ServeTeardown> {
    take_teardown(shared)
}

fn claim_teardown_for_supervisor(shared: &Shared) -> Option<ServeTeardown> {
    take_teardown(shared)
}

fn release_teardown(shared: &Shared, teardown: ServeTeardown) {
    let mut slot = shared.teardown.lock().unwrap();
    if slot.is_none() {
        *slot = Some(teardown);
    }
}

fn restore_unstarted_teardown(shared: &Shared, pending: &Mutex<Option<ServeTeardown>>) {
    if let Some(teardown) = pending.lock().unwrap().take() {
        release_teardown(shared, teardown);
    }
}

fn retain_teardown_on_failure(
    shared: &Shared,
    teardown: ServeTeardown,
    result: Result<(), String>,
) -> Result<(), String> {
    if result.is_err() {
        release_teardown(shared, teardown);
    }
    result
}

fn run_teardown_attempt(
    shared: &Shared,
    teardown: ServeTeardown,
    run: impl FnOnce(&ServeTeardown) -> Result<(), String>,
) -> Result<(), String> {
    let result = run(&teardown);
    retain_teardown_on_failure(shared, teardown, result)
}

impl Shared {
    fn new() -> Arc<Self> {
        Arc::new(Shared {
            shutdown: AtomicBool::new(false),
            endpoint_conflict: AtomicBool::new(false),
            stop_failed: AtomicBool::new(false),
            stop: Mutex::new(None),
            teardown: Mutex::new(None),
        })
    }
}

struct ShareInstance {
    worktree: String,
    port: u16,
    generation: u64,
    provider: &'static str,
    public: bool,
    state: ShareState,
    shared: Arc<Shared>,
    event_tx: Option<UnboundedSender<ShareEvent>>,
    event_waker: Option<TerminalWaker>,
}

impl ShareInstance {
    fn kill(&self) -> Result<(), String> {
        self.kill_with(false)
    }

    fn kill_now(&self) {
        if let Err(error) = self.kill_with(true) {
            tracing::debug!(%error, "share kill_now failed");
        }
    }

    fn kill_with(&self, immediate: bool) -> Result<(), String> {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        let mut stop_result = Ok(());
        if let Some(handle) = self.shared.stop.lock().unwrap().as_ref() {
            let outcome = if immediate {
                handle.stop_now()
            } else {
                handle.stop()
            };
            match outcome {
                thegn_svc::share::StopOutcome::Failed(error) => {
                    tracing::warn!(%error, worktree = %self.worktree, port = self.port, "share child termination failed");
                    stop_result = Err(error);
                }
                thegn_svc::share::StopOutcome::Terminated
                | thegn_svc::share::StopOutcome::AlreadyExited => {}
            }
        }
        // Sidecar-serve teardown shells into the VPN sidecar; do it off the loop.
        if let Some(td) = claim_teardown_for_stop(&self.shared) {
            let pending_teardown = Arc::new(Mutex::new(Some(td)));
            let worker_teardown = pending_teardown.clone();
            let worker_shared = self.shared.clone();
            let tx = self.event_tx.clone();
            let waker = self.event_waker.clone();
            let worker_tx = tx.clone();
            let worker_waker = waker.clone();
            let worktree = self.worktree.clone();
            let port = self.port;
            let generation = self.generation;
            let provider = self.provider;
            let spawn = thegn_core::thread_name::try_spawn_named("thegn-share-dn", move || {
                crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
                let Some(td) = worker_teardown.lock().unwrap().take() else {
                    return;
                };
                let result = run_teardown_attempt(&worker_shared, td, |td| {
                    thegn_svc::share::serve_down_for_worktree(
                        &td.sidecar,
                        std::path::Path::new(&worktree),
                        &td.serve,
                    )
                    .map_err(|error| error.to_string())
                });
                let event = match result {
                    Ok(()) => ShareEvent::Down {
                        worktree,
                        port,
                        generation,
                    },
                    Err(error) => ShareEvent::Failed {
                        worktree,
                        port,
                        generation,
                        provider,
                        error: format!("{error}; stop it again to retry"),
                        teardown_unverified: true,
                    },
                };
                if let Some(tx) = worker_tx
                    && let Err(error) = tx.send(event)
                {
                    tracing::debug!(%error, "share teardown acknowledgement receiver is gone");
                }
                if let Some(waker) = worker_waker
                    && let Err(error) = waker.wake()
                {
                    tracing::debug!(%error, "share teardown waker is unavailable");
                }
            });
            if let Err(error) = spawn {
                restore_unstarted_teardown(&self.shared, &pending_teardown);
                tracing::warn!(%error, "could not spawn share teardown worker");
                if let Some(tx) = tx
                    && let Err(send_error) = tx.send(ShareEvent::Failed {
                        worktree: self.worktree.clone(),
                        port: self.port,
                        generation: self.generation,
                        provider: self.provider,
                        error: format!(
                            "share: teardown unverified; could not start teardown worker: {error}; stop it again to retry"
                        ),
                        teardown_unverified: true,
                    })
                {
                    tracing::debug!(%send_error, "share teardown failure receiver is gone");
                }
                if let Some(waker) = waker
                    && let Err(wake_error) = waker.wake()
                {
                    tracing::debug!(%wake_error, "share teardown waker is unavailable");
                }
            }
        }
        stop_result
    }
}

/// Tracks the live ingress shares. An event-loop local, mirroring
/// `crate::pins::PinSupervisor`.
#[derive(Default)]
pub struct ShareSupervisor {
    instances: Vec<ShareInstance>,
}

pub(crate) struct StopShares {
    pub(crate) removed: Vec<(u16, u64)>,
    pub(crate) pending: Vec<(u16, u64)>,
    pub(crate) failed: Vec<StopFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StopFailure {
    pub(crate) port: u16,
    pub(crate) generation: u64,
    pub(crate) provider: &'static str,
    pub(crate) error: String,
}

pub(crate) fn stop_failure_persist(worktree: &str, failure: &StopFailure) -> SharePersist {
    SharePersist::MarkFailed {
        worktree: worktree.to_owned(),
        port: failure.port,
        generation: failure.generation,
        provider: failure.provider.to_owned(),
    }
}

pub(crate) fn stop_status(stopped: &StopShares, port: Option<u16>) -> String {
    if let Some(failure) = stopped.failed.first() {
        return match port {
            Some(port) => {
                format!(
                    "Share :{port} could not be stopped: {}; press x to retry",
                    failure.error
                )
            }
            None => format!(
                "Could not stop {} share(s): {}; stop again to retry",
                stopped.failed.len(),
                failure.error
            ),
        };
    }

    if stopped.removed.is_empty() && stopped.pending.is_empty() {
        return match port {
            Some(port) => format!("Share :{port} was already down"),
            None => "No active shares on this worktree".into(),
        };
    }

    if stopped.pending.is_empty() {
        return match port {
            Some(port) => format!("Stopped share :{port}"),
            None => format!("Stopped {} share(s)", stopped.removed.len()),
        };
    }

    match port {
        Some(port) => format!("Stopping share :{port}…"),
        None => format!(
            "Stopping {} share(s)…",
            stopped.removed.len() + stopped.pending.len()
        ),
    }
}

pub(crate) fn verified_stop_status(
    ev: &ShareEvent,
    was_stopping: bool,
    other_generation_live: bool,
) -> Option<String> {
    match ev {
        ShareEvent::Down { port, .. } if was_stopping && !other_generation_live => {
            Some(format!("Stopped share :{port}"))
        }
        _ => None,
    }
}

pub(crate) fn teardown_failure(teardown: &thegn_svc::share::ShareTeardown) -> Option<String> {
    let mut failures = Vec::new();
    if let thegn_svc::share::StopOutcome::Failed(error) = &teardown.outcome {
        failures.push(error.clone());
    }
    if teardown.leaked_readers > 0 {
        failures.push(format!(
            "{} provider output reader(s) did not stop",
            teardown.leaked_readers
        ));
    }
    (!failures.is_empty()).then(|| failures.join("; "))
}

static NEXT_SHARE_GENERATION: AtomicU64 = AtomicU64::new(1);
static SHARE_PROCESS_NONCE: OnceLock<u64> = OnceLock::new();

fn provider_teardown_is_shared(provider: &str) -> bool {
    // `BuiltinProvider::kind` and `launch` in thegn-svc map tailscale alone to
    // SidecarServe; its route state is shared by port across generations.
    provider == "tailscale"
}

impl ShareSupervisor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a share already exists for `(worktree, port)`.
    pub fn has(&self, worktree: &str, port: u16) -> bool {
        self.instances.iter().any(|i| {
            i.worktree == worktree && i.port == port && !matches!(i.state, ShareState::Stopping)
        })
    }

    pub(crate) fn is_stopping(&self, worktree: &str, port: u16, generation: u64) -> bool {
        self.instances.iter().any(|instance| {
            instance.worktree == worktree
                && instance.port == port
                && instance.generation == generation
                && matches!(instance.state, ShareState::Stopping)
        })
    }

    fn sidecar_teardown_pending(&self, worktree: &str, port: u16) -> bool {
        self.instances.iter().any(|instance| {
            instance.worktree == worktree
                && instance.port == port
                && matches!(instance.state, ShareState::Stopping)
                && provider_teardown_is_shared(instance.provider)
        })
    }

    fn sidecar_restart_refusal(&self, worktree: &str, port: u16) -> Option<String> {
        self.sidecar_teardown_pending(worktree, port)
            .then(|| format!("port {port} is still stopping; wait for its teardown to finish"))
    }

    pub fn has_other_generation(&self, worktree: &str, port: u16, generation: u64) -> bool {
        self.instances
            .iter()
            .any(|i| i.worktree == worktree && i.port == port && i.generation != generation)
    }

    /// Generation of the live, non-stopping share at `(worktree, port)`.
    pub fn generation_of(&self, worktree: &str, port: u16) -> Option<u64> {
        self.instances
            .iter()
            .find(|i| {
                i.worktree == worktree && i.port == port && !matches!(i.state, ShareState::Stopping)
            })
            .map(|i| i.generation)
    }

    /// Render-facing snapshot of all shares for `worktree` (badge + panel).
    pub fn views(&self, worktree: &str) -> Vec<ShareView> {
        self.instances
            .iter()
            .filter(|i| i.worktree == worktree)
            .map(|i| ShareView {
                worktree: i.worktree.clone(),
                port: i.port,
                url: match &i.state {
                    ShareState::Up(u) => Some(u.canonical()),
                    _ => None,
                },
                endpoint: match &i.state {
                    ShareState::Up(endpoint) => Some(endpoint.clone()),
                    _ => None,
                },
                failed: matches!(i.state, ShareState::Failed(_)),
                stopping: matches!(i.state, ShareState::Stopping),
                error: match &i.state {
                    ShareState::Failed(e) => Some(e.clone()),
                    _ => None,
                },
                provider: i.provider,
                public: i.public,
            })
            .collect()
    }

    /// Start a share for `port` on `worktree`. Returns a human error if sharing
    /// is disabled or a share already runs for this `(worktree, port)`.
    pub fn start(
        &mut self,
        cfg: &ShareConfig,
        worktree: &str,
        port: u16,
        reach: Option<thegn_core::config::ShareReach>,
        tx: &UnboundedSender<ShareEvent>,
        waker: &TerminalWaker,
    ) -> Result<(), String> {
        // A FAILED instance without an unconfirmed process stop must not block
        // a retry: its supervisor thread is gone (it never emits `Down`).
        self.instances.retain(|i| {
            !(i.worktree == worktree
                && i.port == port
                && matches!(i.state, ShareState::Failed(_))
                && !i.shared.stop_failed.load(Ordering::SeqCst)
                && i.shared.teardown.lock().unwrap().is_none())
        });
        if let Some(error) = self.stop_failed_refusal(worktree, port) {
            return Err(error);
        }
        if let Some(error) = self.sidecar_restart_refusal(worktree, port) {
            return Err(error);
        }
        if self.has(worktree, port) {
            if self.instances.iter().any(|instance| {
                instance.worktree == worktree
                    && instance.port == port
                    && matches!(instance.state, ShareState::Failed(_))
                    && instance.shared.teardown.lock().unwrap().is_some()
            }) {
                return Err(format!(
                    "teardown of :{port} is unverified; stop it to retry"
                ));
            }
            return Err(format!("already sharing port {port}"));
        }
        let label = thegn_core::share::label_for(worktree);
        let Some(spec) = build_share_spec(cfg, &label, port, reach) else {
            return Err("sharing is disabled (set [share] provider, or that reach)".into());
        };
        let public = spec.visibility == thegn_core::config::ShareVisibility::Public;
        // Safety guard: never expose to the public internet unless opted in.
        if public && !cfg.allow_public {
            return Err(
                "public sharing is disabled (set [share] allow_public = true to enable)".into(),
            );
        }
        let provider = thegn_svc::share::for_provider(&spec).kind();
        let sequence = NEXT_SHARE_GENERATION
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                current.checked_add(1)
            })
            .map_err(|_| "share generation counter exhausted".to_string())?;
        let process_nonce = *SHARE_PROCESS_NONCE.get_or_init(|| {
            let started = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64;
            started ^ u64::from(std::process::id()).rotate_left(17)
        });
        let generation = process_nonce.wrapping_add(sequence);
        let shared = Shared::new();
        let t_shared = shared.clone();
        let t_tx = tx.clone();
        let t_waker = waker.clone();
        let wt = worktree.to_string();
        thegn_core::thread_name::try_spawn_named("thegn-share", move || {
            // Utility: the user started this share and is watching for its URL.
            crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
            supervise(spec, wt, port, generation, t_tx, t_waker, t_shared)
        })
        .map_err(|e| format!("could not spawn share supervisor: {e}"))?;
        self.instances.push(ShareInstance {
            worktree: worktree.to_string(),
            port,
            generation,
            provider,
            public,
            state: ShareState::Starting,
            shared,
            event_tx: Some(tx.clone()),
            event_waker: Some(waker.clone()),
        });
        Ok(())
    }

    /// Apply an event from a supervisor thread. Returns `true` if UI state
    /// changed (so the loop can flip the chrome `dirty` flag).
    pub fn on_event(&mut self, ev: ShareEvent) -> bool {
        match ev {
            ShareEvent::Up {
                worktree,
                port,
                generation,
                url,
                ..
            } => match self.find_mut(&worktree, port, generation) {
                Some(i) if matches!(i.state, ShareState::Starting) => {
                    i.state = ShareState::Up(url);
                    true
                }
                _ => {
                    tracing::debug!(%worktree, port, generation, "dropped stale share Up event");
                    false
                }
            },
            ShareEvent::Failed {
                worktree,
                port,
                generation,
                error,
                teardown_unverified,
                ..
            } => match self
                .instances
                .iter()
                .find(|i| i.worktree == worktree && i.port == port && i.generation == generation)
                .map(|i| i.state.clone())
            {
                Some(_) if teardown_unverified => {
                    let Some(i) = self.find_mut(&worktree, port, generation) else {
                        return false;
                    };
                    i.shared.stop_failed.store(true, Ordering::SeqCst);
                    i.state = ShareState::Failed(error);
                    true
                }
                Some(ShareState::Starting | ShareState::Up(_)) => {
                    let Some(i) = self.find_mut(&worktree, port, generation) else {
                        return false;
                    };
                    i.state = ShareState::Failed(error);
                    true
                }
                Some(ShareState::Stopping) => {
                    self.instances.retain(|i| {
                        !(i.worktree == worktree && i.port == port && i.generation == generation)
                    });
                    true
                }
                _ => {
                    tracing::debug!(%worktree, port, generation, "dropped stale share Failed event");
                    false
                }
            },
            ShareEvent::Down {
                worktree,
                port,
                generation,
            } => {
                let before = self.instances.len();
                self.instances.retain(|i| {
                    !(i.worktree == worktree && i.port == port && i.generation == generation)
                });
                let changed = before != self.instances.len();
                if !changed {
                    tracing::debug!(%worktree, port, generation, "dropped stale share Down event");
                }
                changed
            }
        }
    }

    /// Stop shares on `worktree`: a specific `port`, or all (`None`). Removed
    /// pairs have no running supervisor and can be deleted now;
    /// `pending` pairs stay until that generation's terminal event owns both
    /// the row delete and removal from the live list.
    pub(crate) fn stop(&mut self, worktree: &str, port: Option<u16>) -> StopShares {
        self.stop_with(worktree, port, ShareInstance::kill)
    }

    fn stop_failed_refusal(&self, worktree: &str, port: u16) -> Option<String> {
        self.instances
            .iter()
            .any(|instance| {
                instance.worktree == worktree
                    && instance.port == port
                    && instance.shared.stop_failed.load(Ordering::SeqCst)
            })
            .then(|| format!("share :{port} could not be stopped; stop it again before restarting"))
    }

    fn stop_with(
        &mut self,
        worktree: &str,
        port: Option<u16>,
        mut kill: impl FnMut(&ShareInstance) -> Result<(), String>,
    ) -> StopShares {
        let mut stopped = StopShares {
            removed: Vec::new(),
            pending: Vec::new(),
            failed: Vec::new(),
        };
        // A failed instance without teardown has no worker left to await.
        self.instances.retain(|i| {
            let matched = i.worktree == worktree && port.is_none_or(|p| p == i.port);
            if matched
                && matches!(i.state, ShareState::Failed(_))
                && !i.shared.stop_failed.load(Ordering::SeqCst)
                && i.shared.teardown.lock().unwrap().is_none()
            {
                stopped.removed.push((i.port, i.generation));
                false
            } else {
                true
            }
        });
        for i in &mut self.instances {
            let matched = i.worktree == worktree && port.is_none_or(|p| p == i.port);
            if matched && matches!(i.state, ShareState::Stopping) {
                stopped.pending.push((i.port, i.generation));
            } else if matched
                && matches!(i.state, ShareState::Failed(_))
                && i.shared.stop_failed.load(Ordering::SeqCst)
                && i.shared.stop.lock().unwrap().is_none()
                && i.shared.teardown.lock().unwrap().is_none()
            {
                let error = "teardown remains unverified; recovery is unavailable".to_string();
                stopped.failed.push(StopFailure {
                    port: i.port,
                    generation: i.generation,
                    provider: i.provider,
                    error,
                });
            } else if matched {
                match kill(i) {
                    Ok(()) => {
                        i.shared.stop_failed.store(false, Ordering::SeqCst);
                        stopped.pending.push((i.port, i.generation));
                        // Retain this generation until its worker acknowledges teardown.
                        i.state = ShareState::Stopping;
                    }
                    Err(error) => {
                        i.shared.stop_failed.store(true, Ordering::SeqCst);
                        i.state = ShareState::Failed(format!(
                            "could not be stopped: {error}; stop it again to retry"
                        ));
                        stopped.failed.push(StopFailure {
                            port: i.port,
                            generation: i.generation,
                            provider: i.provider,
                            error,
                        });
                    }
                }
            }
        }
        stopped
    }

    /// Immediately kill every child (teardown on quit).
    pub(crate) fn shutdown_all(&mut self) -> Vec<SharePersist> {
        let stopping = self
            .instances
            .iter()
            .filter_map(|instance| {
                let teardown_uncertain = matches!(instance.state, ShareState::Stopping)
                    || (matches!(instance.state, ShareState::Failed(_))
                        && instance.shared.teardown.lock().unwrap().is_some());
                if provider_teardown_is_shared(instance.provider) && teardown_uncertain {
                    Some(SharePersist::MarkStopping {
                        worktree: instance.worktree.clone(),
                        port: instance.port,
                        generation: instance.generation,
                        provider: instance.provider.to_string(),
                    })
                } else if matches!(instance.state, ShareState::Stopping) {
                    Some(SharePersist::DeleteIfOwned {
                        worktree: instance.worktree.clone(),
                        port: instance.port,
                        generation: instance.generation,
                    })
                } else {
                    None
                }
            })
            .collect();
        for i in &self.instances {
            i.kill_now();
        }
        self.instances.clear();
        stopping
    }

    fn find_mut(
        &mut self,
        worktree: &str,
        port: u16,
        generation: u64,
    ) -> Option<&mut ShareInstance> {
        self.instances
            .iter_mut()
            .find(|i| i.worktree == worktree && i.port == port && i.generation == generation)
    }
}

/// Kill children and persist uncertain sidecar teardown on every supervisor
/// exit path. Explicit `shutdown_all` empties the supervisor first, so Drop
/// does not repeat its teardown or persistence work.
impl Drop for ShareSupervisor {
    fn drop(&mut self) {
        self.recover_on_drop(|op| {
            crate::db_task::persist_critical(move |db| apply_share_persist(db, op));
        });
    }
}

impl ShareSupervisor {
    fn recover_on_drop(&mut self, mut persist: impl FnMut(SharePersist)) {
        for op in self.shutdown_all() {
            persist(op);
        }
    }
}

/// The per-share supervisor thread: build the plan, bring the tunnel up, report
/// its URL, then block on the child and report when it goes down.
// off-loop: runs on the per-share supervisor std::thread (see the spawn above).
fn supervise(
    spec: thegn_core::share::ShareSpec,
    worktree: String,
    port: u16,
    generation: u64,
    tx: UnboundedSender<ShareEvent>,
    waker: TerminalWaker,
    shared: Arc<Shared>,
) {
    use thegn_svc::share::{self, ShareLaunch};

    let provider = share::for_provider(&spec).kind();
    let emit = |ev: ShareEvent| {
        if let Err(error) = tx.send(ev) {
            tracing::debug!(%error, "share event receiver is gone");
        }
        if let Err(error) = waker.wake() {
            tracing::debug!(%error, "share waker is unavailable");
        }
    };
    let fail = |e: String, teardown_unverified: bool| {
        if shared.shutdown.load(Ordering::SeqCst) && !teardown_unverified {
            if let Err(error) = tx.send(ShareEvent::Down {
                worktree: worktree.clone(),
                port,
                generation,
            }) {
                tracing::debug!(%error, "share shutdown acknowledgement receiver is gone");
            }
            if let Err(error) = waker.wake() {
                tracing::debug!(%error, "share shutdown waker is unavailable");
            }
            return;
        }
        if let Err(error) = tx.send(ShareEvent::Failed {
            worktree: worktree.clone(),
            port,
            generation,
            provider,
            error: e,
            teardown_unverified,
        }) {
            tracing::debug!(%error, "share failure receiver is gone");
        }
        if let Err(error) = waker.wake() {
            tracing::debug!(%error, "share failure waker is unavailable");
        }
    };

    if shared.shutdown.load(Ordering::SeqCst) {
        emit(ShareEvent::Down {
            worktree,
            port,
            generation,
        });
        return;
    }

    let launch = match share::for_provider(&spec).launch() {
        Ok(l) => l,
        Err(e) => {
            let unverified = e
                .downcast_ref::<share::TeardownUnverified>()
                .is_some();
            return fail(e.to_string(), unverified);
        }
    };

    match launch {
        // Process providers (bore/frp/dumbpipe): spawn the child, report its URL,
        // then block on it so we emit `Down` when it exits.
        ShareLaunch::Process(plan) => {
            let statedir = match share::share_state_dir(
                std::path::Path::new(&worktree),
                provider,
                port,
                generation,
            ) {
                Ok(path) => path,
                Err(e) => return fail(e.to_string(), false),
            };
            match share::start_cancellable(&plan, &statedir, spec.ready_timeout, &shared.shutdown) {
                Ok(running) => {
                    let stop_handle = running.stop_handle();
                    *shared.stop.lock().unwrap() = Some(stop_handle.clone());
                    let conflict_shared = shared.clone();
                    running.on_endpoint_conflict(Box::new(move || {
                        conflict_shared
                            .endpoint_conflict
                            .store(true, Ordering::Release);
                        if let thegn_svc::share::StopOutcome::Failed(error) = stop_handle.stop() {
                            tracing::warn!(%error, "share endpoint-conflict termination failed");
                        }
                    }));
                    if shared.shutdown.load(Ordering::SeqCst) {
                        let teardown = running.stop_verified();
                        match teardown_failure(&teardown) {
                            Some(error) => emit(ShareEvent::Failed {
                                worktree,
                                port,
                                generation,
                                provider,
                                error: format!(
                                    "share teardown was not verified: {error}; stop it again to retry"
                                ),
                                teardown_unverified: true,
                            }),
                            None => emit(ShareEvent::Down {
                                worktree,
                                port,
                                generation,
                            }),
                        }
                        return;
                    }
                    emit(ShareEvent::Up {
                        worktree: worktree.clone(),
                        port,
                        generation,
                        provider,
                        url: running.public_url.clone(),
                    });
                    let teardown = running.wait_verified();
                    *shared.stop.lock().unwrap() = None;
                    if let Some(error) = teardown_failure(&teardown) {
                        emit(ShareEvent::Failed {
                            worktree,
                            port,
                            generation,
                            provider,
                            error: format!(
                                "share teardown was not verified: {error}; stop it again to retry"
                            ),
                            teardown_unverified: true,
                        });
                    } else if shared.endpoint_conflict.load(Ordering::Acquire) {
                        fail(
                            "provider announced a different public endpoint; share stopped".into(),
                            false,
                        );
                    } else {
                        emit(ShareEvent::Down {
                            worktree,
                            port,
                            generation,
                        });
                    }
                }
                Err(e) if e.downcast_ref::<share::ShareStartCancelled>().is_some() => {
                    emit(ShareEvent::Down {
                        worktree,
                        port,
                        generation,
                    });
                }
                Err(e) => {
                    let unverified = e
                        .downcast_ref::<share::TeardownUnverified>()
                        .is_some();
                    fail(e.to_string(), unverified)
                }
            }
        }
        // tailscale: drive `serve`/`funnel` inside the worktree's VPN sidecar.
        // There is no child to wait on; the serve persists until `stop`/shutdown
        // runs `down_argv` (held in `shared.teardown`) or the sidecar dies.
        ShareLaunch::SidecarServe(serve) => {
            if shared.shutdown.load(Ordering::SeqCst) {
                emit(ShareEvent::Down {
                    worktree,
                    port,
                    generation,
                });
                return;
            }
            // Profile-aware — the sidecar rides the container's real name.
            let sidecar = thegn_core::sandbox::vpn_sidecar_name(
                &thegn_core::sandbox::container_name_with_profile(
                    &worktree,
                    Some(&thegn_core::profile::name()),
                ),
            );
            match share::serve_up_for_worktree(&sidecar, std::path::Path::new(&worktree), &serve) {
                Ok(url) => {
                    let teardown_sidecar = sidecar.clone();
                    let teardown = ServeTeardown {
                        sidecar: teardown_sidecar.clone(),
                        serve: serve.clone(),
                    };
                    *shared.teardown.lock().unwrap() = Some(teardown);
                    if shared.shutdown.load(Ordering::SeqCst) {
                        let Some(teardown) = claim_teardown_for_supervisor(&shared) else {
                            // The stop path already claimed teardown and will report its result.
                            return;
                        };
                        let result = run_teardown_attempt(&shared, teardown, |td| {
                            share::serve_down_for_worktree(
                                &teardown_sidecar,
                                std::path::Path::new(&worktree),
                                &td.serve,
                            )
                            .map_err(|error| error.to_string())
                        });
                        match result {
                            Ok(()) => emit(ShareEvent::Down {
                                worktree,
                                port,
                                generation,
                            }),
                            Err(error) => emit(ShareEvent::Failed {
                                worktree,
                                port,
                                generation,
                                provider,
                                error: format!("{error}; stop it again to retry"),
                                teardown_unverified: true,
                            }),
                        }
                        return;
                    }
                    emit(ShareEvent::Up {
                        worktree,
                        port,
                        generation,
                        provider,
                        url,
                    });
                }
                Err(e) => {
                    let unverified = e
                        .downcast_ref::<share::TeardownUnverified>()
                        .is_some();
                    fail(e.to_string(), unverified)
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn seed_failed_instance_for_test(
    supervisor: &mut ShareSupervisor,
    worktree: &str,
    port: u16,
    generation: u64,
) {
    supervisor.instances.push(ShareInstance {
        worktree: worktree.into(),
        port,
        generation,
        provider: "bore",
        public: true,
        state: ShareState::Failed("test failure".into()),
        shared: Shared::new(),
        event_tx: None,
        event_waker: None,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kill_during_bring_up_sets_the_cancellation_flag() {
        let shared = Shared::new();
        let instance = ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 41,
            provider: "bore",
            public: true,
            state: ShareState::Starting,
            shared: shared.clone(),
            event_tx: None,
            event_waker: None,
        };
        let state = tempfile::tempdir().expect("private temporary state");
        let plan = thegn_svc::share::SharePlan {
            program: if cfg!(windows) {
                "powershell.exe"
            } else {
                "sh"
            }
            .into(),
            args: if cfg!(windows) {
                vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    "Start-Sleep -Seconds 30".into(),
                ]
            } else {
                vec!["-c".into(), "exec sleep 30".into()]
            },
            env: Vec::new(),
            files: Vec::new(),
            url_rule: thegn_svc::share::UrlRule::AfterMarker {
                marker: "public: ".into(),
                scheme: "https".into(),
            },
        };
        let startup_shared = shared.clone();
        let state_path = state.path().to_path_buf();
        let starter = std::thread::spawn(move || {
            thegn_svc::share::start_cancellable(
                &plan,
                &state_path,
                std::time::Duration::from_secs(10),
                &startup_shared.shutdown,
            )
        });
        instance.kill().expect("no stop handle installed yet");
        let result = starter.join().expect("startup thread");
        assert!(result.is_err_and(|error| {
            error
                .downcast_ref::<thegn_svc::share::ShareStartCancelled>()
                .is_some()
        }));
    }

    #[test]
    fn kill_with_a_reaped_child_handle_does_not_signal_a_pid() {
        let state = tempfile::tempdir().expect("private temporary state");
        let plan = thegn_svc::share::SharePlan {
            program: if cfg!(windows) {
                "powershell.exe"
            } else {
                "sh"
            }
            .into(),
            args: if cfg!(windows) {
                vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    "Start-Sleep -Seconds 30".into(),
                ]
            } else {
                vec!["-c".into(), "exec sleep 30".into()]
            },
            env: Vec::new(),
            files: Vec::new(),
            url_rule: thegn_svc::share::UrlRule::Fixed("http://fixed.example".into()),
        };
        let running =
            thegn_svc::share::start(&plan, state.path(), std::time::Duration::from_secs(2))
                .expect("start share");
        let handle = running.stop_handle();
        assert_eq!(handle.stop(), thegn_svc::share::StopOutcome::Terminated);
        running.wait();
        let shared = Shared::new();
        *shared.stop.lock().unwrap() = Some(handle.clone());
        let shared_for_assert = shared.clone();
        let instance = ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 42,
            provider: "bore",
            public: true,
            state: ShareState::Up(
                thegn_svc::share::PublicEndpoint::parse_url("http://fixed.example")
                    .expect("valid URL"),
            ),
            shared,
            event_tx: None,
            event_waker: None,
        };
        instance.kill().expect("already reaped child is stopped");
        assert!(shared_for_assert.shutdown.load(Ordering::SeqCst));
        // The reaped flag protects against PID reuse; the svc test
        // `stop_handle_is_idempotent_and_never_signals_a_reaped_child` covers
        // that behavior directly.
    }

    #[test]
    fn sidecar_teardown_has_one_claimant_and_releases_the_mutex_before_work() {
        fn check_race(stop_claims_first: bool) {
            let shared = Shared::new();
            *shared.teardown.lock().unwrap() = Some(ServeTeardown {
                sidecar: "example-sidecar".into(),
                serve: thegn_svc::share::ServePlan {
                    up_argv: Vec::new(),
                    down_argv: Vec::new(),
                    scheme: "https".into(),
                    port: 3000,
                    local_port: 3000,
                },
            });
            let entered = Arc::new(std::sync::Barrier::new(2));
            let release = Arc::new(std::sync::Barrier::new(2));
            let teardown_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let terminal_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let worker_shared = shared.clone();
            let worker_entered = entered.clone();
            let worker_release = release.clone();
            let worker_teardown_count = teardown_count.clone();
            let worker_terminal_count = terminal_count.clone();
            let worker = std::thread::spawn(move || {
                let claimed = if stop_claims_first {
                    claim_teardown_for_stop(&worker_shared)
                } else {
                    claim_teardown_for_supervisor(&worker_shared)
                };
                let Some(claimed) = claimed else {
                    return;
                };
                let result = run_teardown_attempt(&worker_shared, claimed, |_| {
                    worker_entered.wait();
                    // Model the blocking sidecar command while keeping the shared mutex free.
                    worker_release.wait();
                    Ok(())
                });
                assert!(result.is_ok());
                worker_teardown_count.fetch_add(1, Ordering::SeqCst);
                worker_terminal_count.fetch_add(1, Ordering::SeqCst);
            });
            entered.wait();
            let other_claim = if stop_claims_first {
                claim_teardown_for_supervisor(&shared)
            } else {
                claim_teardown_for_stop(&shared)
            };
            assert!(other_claim.is_none());
            assert!(shared.teardown.lock().unwrap().is_none());
            release.wait();
            worker.join().expect("teardown claimant exits");
            assert_eq!(teardown_count.load(Ordering::SeqCst), 1);
            assert_eq!(terminal_count.load(Ordering::SeqCst), 1);
        }

        check_race(true);
        check_race(false);
    }

    #[test]
    fn on_event_transitions_and_views() {
        let mut sup = ShareSupervisor::new();
        // Seed an instance without spawning a thread (test the bookkeeping).
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 7,
            provider: "bore",
            public: true,
            state: ShareState::Starting,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        assert!(sup.views("/wt")[0].url.is_none());
        assert!(sup.on_event(ShareEvent::Up {
            worktree: "/wt".into(),
            port: 3000,
            generation: 7,
            provider: "bore",
            url: PublicEndpoint::parse_url("http://bore.pub:1").expect("valid URL"),
        }));
        let v = sup.views("/wt");
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].port, 3000);
        assert_eq!(v[0].url.as_deref(), Some("http://bore.pub:1"));
        assert!(!v[0].failed);

        // An event for an unknown share is a no-op.
        assert!(!sup.on_event(ShareEvent::Up {
            worktree: "/other".into(),
            port: 9,
            generation: 7,
            provider: "bore",
            url: PublicEndpoint::parse_url("https://other.test").expect("valid URL"),
        }));

        // Down removes it.
        assert!(sup.on_event(ShareEvent::Down {
            worktree: "/wt".into(),
            port: 3000,
            generation: 7,
        }));
        assert!(sup.views("/wt").is_empty());
    }

    #[test]
    fn failed_event_marks_view() {
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 8080,
            generation: 8,
            provider: "bore",
            public: true,
            state: ShareState::Starting,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        assert!(sup.on_event(ShareEvent::Failed {
            worktree: "/wt".into(),
            port: 8080,
            generation: 8,
            provider: "bore",
            error: "boom".into(),
            teardown_unverified: false,
        }));
        let v = sup.views("/wt");
        assert!(v[0].failed);
        assert!(v[0].url.is_none());
    }

    #[test]
    fn unverified_teardown_keeps_a_visible_failed_share() {
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 443,
            generation: 9,
            provider: "tailscale",
            public: true,
            state: ShareState::Stopping,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        let reason = "teardown unverified: still served; stop it again to retry";
        assert!(sup.on_event(ShareEvent::Failed {
            worktree: "/wt".into(),
            port: 443,
            generation: 9,
            provider: "tailscale",
            error: reason.into(),
            teardown_unverified: true,
        }));
        assert_eq!(sup.instances.len(), 1);
        assert_eq!(sup.instances[0].state, ShareState::Failed(reason.into()));
        let views = sup.views("/wt");
        assert_eq!(views.len(), 1);
        assert!(views[0].failed);
        assert_eq!(views[0].error.as_deref(), Some(reason));
    }

    #[test]
    fn unverified_teardown_keeps_the_saved_row() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        let up = ShareEvent::Up {
            worktree: "/wt".into(),
            port: 443,
            generation: 9,
            provider: "tailscale",
            url: PublicEndpoint::parse_url("https://host.ts.net").unwrap(),
        };
        apply_share_persist(&db, share_persist_for(&up));
        let failed = ShareEvent::Failed {
            worktree: "/wt".into(),
            port: 443,
            generation: 9,
            provider: "tailscale",
            error: "teardown unverified: still served; stop it again to retry".into(),
            teardown_unverified: true,
        };
        assert!(matches!(
            share_persist_for(&failed),
            SharePersist::MarkFailed { .. }
        ));
        apply_share_persist(&db, share_persist_for(&failed));
        let rows = db.list_shares().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].local_port, 443);
        assert_eq!(rows[0].generation, 9);
        assert_eq!(rows[0].state, "failed");
    }

    #[test]
    fn stopping_an_unverified_share_retries_the_teardown() {
        let mut sup = ShareSupervisor::new();
        let shared = Shared::new();
        *shared.teardown.lock().unwrap() = Some(ServeTeardown {
            sidecar: "sidecar".into(),
            serve: thegn_svc::share::ServePlan {
                up_argv: vec!["tailscale".into(), "serve".into()],
                down_argv: vec!["tailscale".into(), "serve".into(), "off".into()],
                scheme: "https".into(),
                port: 443,
                local_port: 3000,
            },
        });
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 443,
            generation: 9,
            provider: "tailscale",
            public: true,
            state: ShareState::Failed("teardown unverified".into()),
            shared: shared.clone(),
            event_tx: None,
            event_waker: None,
        });
        let failed_claim = claim_teardown_for_stop(&shared).expect("failed teardown claim");
        assert!(
            run_teardown_attempt(&shared, failed_claim, |_| {
                Err("sidecar unavailable".into())
            })
            .is_err()
        );
        assert!(shared.teardown.lock().unwrap().is_some());

        let mut retries = 0;
        let stopped = sup.stop_with("/wt", Some(443), |instance| {
            let teardown = claim_teardown_for_stop(&instance.shared)
                .ok_or_else(|| "retry plan missing".to_string())?;
            run_teardown_attempt(&instance.shared, teardown, |_| {
                retries += 1;
                Ok(())
            })
        });
        assert_eq!(retries, 1);
        assert!(stopped.removed.is_empty());
        assert_eq!(stopped.pending, vec![(443, 9)]);
        assert!(matches!(sup.instances[0].state, ShareState::Stopping));
    }

    #[test]
    fn failed_teardown_worker_spawn_restores_the_claimed_plan() {
        let shared = Shared::new();
        *shared.teardown.lock().unwrap() = Some(ServeTeardown {
            sidecar: "example-sidecar".into(),
            serve: thegn_svc::share::ServePlan {
                up_argv: Vec::new(),
                down_argv: Vec::new(),
                scheme: "https".into(),
                port: 443,
                local_port: 443,
            },
        });
        let claimed = claim_teardown_for_stop(&shared).expect("claimed teardown");
        let pending = Mutex::new(Some(claimed));
        restore_unstarted_teardown(&shared, &pending);
        assert!(pending.lock().unwrap().is_none());
        assert_eq!(
            shared
                .teardown
                .lock()
                .unwrap()
                .as_ref()
                .map(|td| td.sidecar.as_str()),
            Some("example-sidecar")
        );
    }

    #[test]
    fn stale_generation_cannot_change_or_remove_restarted_share() {
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 22,
            provider: "bore",
            public: true,
            state: ShareState::Up(
                PublicEndpoint::parse_url("https://new.test").expect("valid URL"),
            ),
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        assert!(!sup.on_event(ShareEvent::Up {
            worktree: "/wt".into(),
            port: 3000,
            generation: 21,
            provider: "bore",
            url: PublicEndpoint::parse_url("https://old.test").expect("valid URL"),
        }));
        assert!(!sup.on_event(ShareEvent::Failed {
            worktree: "/wt".into(),
            port: 3000,
            generation: 21,
            provider: "bore",
            error: "late failure".into(),
            teardown_unverified: false,
        }));
        assert!(!sup.on_event(ShareEvent::Down {
            worktree: "/wt".into(),
            port: 3000,
            generation: 21
        }));
        assert_eq!(sup.views("/wt")[0].url.as_deref(), Some("https://new.test"));
    }

    #[test]
    fn matching_failure_terminates_a_live_share_view() {
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 22,
            provider: "bore",
            public: true,
            state: ShareState::Up(
                PublicEndpoint::parse_url("https://new.test").expect("valid URL"),
            ),
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        assert!(sup.on_event(ShareEvent::Failed {
            worktree: "/wt".into(),
            port: 3000,
            generation: 22,
            provider: "bore",
            error: "provider announced a different public endpoint; share stopped".into(),
            teardown_unverified: false,
        }));
        let views = sup.views("/wt");
        let view = &views[0];
        assert!(view.failed);
        assert!(view.url.is_none());
    }

    #[test]
    fn stop_retains_stopping_generation_until_down_acknowledgement() {
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 31,
            provider: "bore",
            public: true,
            state: ShareState::Starting,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        let stopped = sup.stop("/wt", Some(3000));
        assert!(stopped.removed.is_empty());
        assert_eq!(stopped.pending, vec![(3000, 31)]);
        assert_eq!(sup.generation_of("/wt", 3000), None);
        assert_eq!(sup.instances.len(), 1);
        assert!(matches!(sup.instances[0].state, ShareState::Stopping));
        assert!(sup.views("/wt")[0].stopping);
        assert!(sup.on_event(ShareEvent::Down {
            worktree: "/wt".into(),
            port: 3000,
            generation: 31
        }));
        assert!(sup.instances.is_empty());
    }

    #[test]
    fn failed_acknowledges_a_stopped_starting_generation() {
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 51,
            provider: "bore",
            public: true,
            state: ShareState::Starting,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        let stopped = sup.stop("/wt", Some(3000));
        assert!(stopped.removed.is_empty());
        assert_eq!(stopped.pending, vec![(3000, 51)]);
        assert!(sup.on_event(ShareEvent::Failed {
            worktree: "/wt".into(),
            port: 3000,
            generation: 51,
            provider: "bore",
            error: "startup failed during stop".into(),
            teardown_unverified: false,
        }));
        assert!(sup.instances.is_empty());
    }

    #[test]
    fn ticket_is_copied_as_data_and_never_opened_as_a_url() {
        // Acceptance: opaque tickets are clipboard data, not browser URLs or
        // shell commands.
        let endpoint = PublicEndpoint::parse_ticket("opaque-ticket_7").expect("valid ticket");
        let view = ShareView {
            worktree: "/wt".into(),
            port: 3000,
            url: Some(endpoint.canonical()),
            endpoint: Some(endpoint),
            failed: false,
            stopping: false,
            error: None,
            provider: "iroh",
            public: false,
        };
        assert_eq!(view.copy_value().as_deref(), Some("opaque-ticket_7"));
        assert!(view.browser_url().is_none());
        assert_eq!(
            thegn_svc::lsp::sanitize_for_terminal(view.copy_value().as_deref().unwrap()),
            "opaque-ticket_7"
        );
    }

    #[test]
    fn url_and_socket_endpoints_project_to_copy_and_browser_values() {
        // Acceptance: clipboard and browser projections preserve the endpoint
        // type, including URL default-port canonicalization and socket data.
        let url = thegn_svc::share::UrlRule::Fixed("https://Example.com:443".into())
            .fixed()
            .expect("valid URL endpoint");
        let url_view = ShareView {
            worktree: "/wt".into(),
            port: 3000,
            url: Some(url.canonical()),
            endpoint: Some(url),
            failed: false,
            stopping: false,
            error: None,
            provider: "bore",
            public: true,
        };
        assert_eq!(
            url_view.copy_value().as_deref(),
            Some("https://example.com")
        );
        assert_eq!(url_view.browser_url(), Some("https://example.com"));

        let socket = thegn_svc::share::UrlRule::Fixed("bore.pub:4123".into())
            .fixed()
            .expect("valid socket endpoint");
        let socket_view = ShareView {
            worktree: "/wt".into(),
            port: 3000,
            url: Some(socket.canonical()),
            endpoint: Some(socket),
            failed: false,
            stopping: false,
            error: None,
            provider: "bore",
            public: true,
        };
        assert_eq!(socket_view.copy_value().as_deref(), Some("bore.pub:4123"));
        assert!(socket_view.browser_url().is_none());
    }

    #[test]
    fn fenced_persistence_keeps_new_up_after_old_down() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        let up = ShareEvent::Up {
            worktree: "/wt".into(),
            port: 3000,
            generation: 2,
            provider: "bore",
            url: PublicEndpoint::parse_url("https://new.test").unwrap(),
        };
        apply_share_persist(&db, share_persist_for(&up));
        let old_down = ShareEvent::Down {
            worktree: "/wt".into(),
            port: 3000,
            generation: 1,
        };
        apply_share_persist(&db, share_persist_for(&old_down));
        assert_eq!(db.list_shares().unwrap()[0].generation, 2);

        let failed = ShareEvent::Failed {
            worktree: "/wt".into(),
            port: 3000,
            generation: 2,
            provider: "bore",
            error: "provider failed".into(),
            teardown_unverified: false,
        };
        apply_share_persist(&db, share_persist_for(&failed));
        assert!(db.list_shares().unwrap().is_empty());
    }

    #[test]
    fn stop_start_storm_returns_each_generation_and_live_generation_only() {
        let mut sup = ShareSupervisor::new();
        let instance = |generation| ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation,
            provider: "bore",
            public: true,
            state: ShareState::Starting,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        };
        sup.instances.push(instance(61));
        let stopped = sup.stop("/wt", Some(3000));
        assert!(stopped.removed.is_empty());
        assert_eq!(stopped.pending, vec![(3000, 61)]);
        sup.instances.push(instance(62));
        assert_eq!(sup.generation_of("/wt", 3000), Some(62));
        let stopped = sup.stop("/wt", Some(3000));
        assert!(stopped.removed.is_empty());
        assert_eq!(stopped.pending, vec![(3000, 62)]);
        assert_eq!(sup.generation_of("/wt", 3000), None);
        assert_eq!(
            sup.instances.len(),
            2,
            "both stopped generations await terminal ack"
        );
        for generation in [61, 62] {
            assert!(sup.on_event(ShareEvent::Down {
                worktree: "/wt".into(),
                port: 3000,
                generation,
            }));
        }
        assert!(sup.instances.is_empty());
    }

    #[test]
    fn fenced_deletes_are_scoped_to_worktree_even_when_ports_match() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        let first = ShareEvent::Up {
            worktree: "/wt/a".into(),
            port: 3000,
            generation: 10,
            provider: "bore",
            url: PublicEndpoint::parse_url("https://a.test").unwrap(),
        };
        let second = ShareEvent::Up {
            worktree: "/wt/b".into(),
            port: 3000,
            generation: 20,
            provider: "bore",
            url: PublicEndpoint::parse_url("https://b.test").unwrap(),
        };
        apply_share_persist(&db, share_persist_for(&first));
        apply_share_persist(&db, share_persist_for(&second));
        let down = ShareEvent::Down {
            worktree: "/wt/a".into(),
            port: 3000,
            generation: 10,
        };
        apply_share_persist(&db, share_persist_for(&down));
        let rows = db.list_shares().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].worktree, "/wt/b");
        assert_eq!(rows[0].generation, 20);
    }

    #[test]
    fn restart_refused_while_tailscale_generation_is_stopping() {
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 443,
            generation: 74,
            provider: "tailscale",
            public: true,
            state: ShareState::Stopping,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });

        // `start` delegates its pre-launch refusal to this predicate; using
        // it avoids opening a real terminal merely to construct its waker.
        assert_eq!(
            sup.sidecar_restart_refusal("/wt", 443).as_deref(),
            Some("port 443 is still stopping; wait for its teardown to finish")
        );
    }

    #[test]
    fn restart_allowed_after_tailscale_down_ack() {
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 443,
            generation: 72,
            provider: "tailscale",
            public: true,
            state: ShareState::Stopping,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });

        assert!(sup.on_event(ShareEvent::Down {
            worktree: "/wt".into(),
            port: 443,
            generation: 72,
        }));
        assert!(!sup.sidecar_teardown_pending("/wt", 443));
    }

    #[test]
    fn process_provider_restart_is_not_fenced() {
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 443,
            generation: 73,
            provider: "bore",
            public: true,
            state: ShareState::Stopping,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });

        assert!(!sup.sidecar_teardown_pending("/wt", 443));
    }

    #[test]
    fn stop_failure_keeps_a_visible_retryable_share() {
        let mut sup = ShareSupervisor::new();
        let generation = 91;
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation,
            provider: "bore",
            public: true,
            state: ShareState::Up(PublicEndpoint::parse_url("https://a.test").expect("valid URL")),
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });

        let stopped = sup.stop_with("/wt", Some(3000), |_| {
            Err("Operation not permitted (os error 1)".into())
        });

        assert!(stopped.removed.is_empty());
        assert!(stopped.pending.is_empty());
        assert_eq!(
            stopped.failed,
            vec![StopFailure {
                port: 3000,
                generation,
                provider: "bore",
                error: "Operation not permitted (os error 1)".into(),
            }]
        );
        assert_eq!(sup.instances.len(), 1);
        assert!(matches!(
            &sup.instances[0].state,
            ShareState::Failed(message) if message.contains("could not be stopped")
        ));
        let views = sup.views("/wt");
        assert_eq!(views.len(), 1);
        assert!(views[0].failed);
        assert!(
            views[0]
                .error
                .as_deref()
                .is_some_and(|error| error.contains("Operation not permitted"))
        );
    }

    #[test]
    fn stop_failure_retry_kills_again_and_clears_the_marker() {
        let mut sup = ShareSupervisor::new();
        let shared = Shared::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 92,
            provider: "bore",
            public: true,
            state: ShareState::Up(PublicEndpoint::parse_url("https://a.test").expect("valid URL")),
            shared: shared.clone(),
            event_tx: None,
            event_waker: None,
        });
        let first = sup.stop_with("/wt", Some(3000), |_| Err("denied".into()));
        assert_eq!(first.failed.len(), 1);

        let mut retries = 0;
        let retried = sup.stop_with("/wt", Some(3000), |_| {
            retries += 1;
            Ok(())
        });

        assert_eq!(retries, 1);
        assert_eq!(retried.pending, vec![(3000, 92)]);
        assert!(retried.failed.is_empty());
        assert!(matches!(sup.instances[0].state, ShareState::Stopping));
        assert!(!shared.stop_failed.load(Ordering::SeqCst));
    }

    #[test]
    fn stop_failure_refuses_a_restart_on_that_port() {
        let mut sup = ShareSupervisor::new();
        let shared = Shared::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 93,
            provider: "bore",
            public: true,
            state: ShareState::Up(PublicEndpoint::parse_url("https://a.test").expect("valid URL")),
            shared: shared.clone(),
            event_tx: None,
            event_waker: None,
        });
        let failed = sup.stop_with("/wt", Some(3000), |_| Err("denied".into()));
        assert_eq!(failed.failed.len(), 1);

        assert!(
            sup.stop_failed_refusal("/wt", 3000)
                .is_some_and(|message| message.contains(":3000"))
        );
        assert!(sup.stop_failed_refusal("/wt", 3001).is_none());
        let retried = sup.stop_with("/wt", Some(3000), |_| Ok(()));
        assert_eq!(retried.pending, vec![(3000, 93)]);
        assert!(sup.stop_failed_refusal("/wt", 3000).is_none());
    }

    #[test]
    fn stop_failure_marks_the_saved_row_failed() {
        let db = thegn_core::db::Db::open_memory().expect("in-memory database");
        let failure = StopFailure {
            port: 3000,
            generation: 94,
            provider: "bore",
            error: "denied".into(),
        };
        apply_share_persist(
            &db,
            SharePersist::Upsert {
                worktree: "/wt".into(),
                port: failure.port,
                generation: failure.generation,
                provider: failure.provider.into(),
                url: "https://a.test".into(),
            },
        );

        apply_share_persist(&db, stop_failure_persist("/wt", &failure));

        let rows = db.list_shares().expect("list saved shares");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, "failed");
        assert_eq!(rows[0].generation, failure.generation);
    }

    #[test]
    fn process_stop_is_pending_until_the_supervisor_reports_down() {
        let generation = 95;
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation,
            provider: "bore",
            public: true,
            state: ShareState::Up(PublicEndpoint::parse_url("https://a.test").expect("valid URL")),
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });

        let stopped = sup.stop_with("/wt", Some(3000), |_| Ok(()));

        assert!(stopped.removed.is_empty());
        assert_eq!(stopped.pending, vec![(3000, generation)]);
        assert!(matches!(sup.instances[0].state, ShareState::Stopping));
        assert!(sup.on_event(ShareEvent::Down {
            worktree: "/wt".into(),
            port: 3000,
            generation,
        }));
        assert!(sup.views("/wt").is_empty());
    }

    #[test]
    fn stop_during_bring_up_is_pending() {
        let generation = 96;
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation,
            provider: "frp",
            public: true,
            state: ShareState::Starting,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });

        let stopped = sup.stop_with("/wt", Some(3000), |_| Ok(()));

        assert!(stopped.removed.is_empty());
        assert_eq!(stopped.pending, vec![(3000, generation)]);
        assert!(matches!(sup.instances[0].state, ShareState::Stopping));
    }

    #[test]
    fn stopped_process_share_row_survives_until_down() {
        let db = thegn_core::db::Db::open_memory().expect("in-memory database");
        let generation = 97;
        apply_share_persist(
            &db,
            SharePersist::Upsert {
                worktree: "/wt".into(),
                port: 3000,
                generation,
                provider: "bore".into(),
                url: "https://a.test".into(),
            },
        );
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation,
            provider: "bore",
            public: true,
            state: ShareState::Up(PublicEndpoint::parse_url("https://a.test").expect("valid URL")),
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });

        // On the base implementation the early pending assertion fails; its
        // eager `removed` result is precisely what allowed immediate deletion.
        let stopped = sup.stop_with("/wt", Some(3000), |_| Ok(()));
        assert!(stopped.removed.is_empty());
        assert_eq!(stopped.pending, vec![(3000, generation)]);
        assert_eq!(db.list_shares().expect("list saved shares").len(), 1);

        let down = ShareEvent::Down {
            worktree: "/wt".into(),
            port: 3000,
            generation,
        };
        apply_share_persist(&db, share_persist_for(&down));
        assert!(db.list_shares().expect("list saved shares").is_empty());
    }

    #[test]
    fn stopping_sidecar_share_is_retained_as_stopping_on_quit() {
        let db = thegn_core::db::Db::open_memory().expect("in-memory database");
        let generation = 102;
        apply_share_persist(
            &db,
            SharePersist::Upsert {
                worktree: "/wt".into(),
                port: 3000,
                generation,
                provider: "tailscale".into(),
                url: "https://a.test".into(),
            },
        );
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation,
            provider: "tailscale",
            public: true,
            state: ShareState::Up(PublicEndpoint::parse_url("https://a.test").expect("valid URL")),
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });

        let stopped = sup.stop_with("/wt", Some(3000), |_| Ok(()));
        assert_eq!(stopped.pending, vec![(3000, generation)]);

        // Quit may happen while the detached sidecar teardown is still running.
        // Preserve a retryable row so startup will not resurrect the share as up.
        let stopping = sup.shutdown_all();
        assert!(matches!(
            stopping.as_slice(),
            [SharePersist::MarkStopping { generation: g, .. }] if *g == generation
        ));
        for op in stopping {
            apply_share_persist(&db, op);
        }
        let rows = db.list_shares().expect("list saved shares");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, "stopping");
        assert_eq!(rows[0].public_url.as_deref(), Some("https://a.test"));
        assert_eq!(
            restore_plan(&rows[0], std::process::id(), |_| None),
            RestorePlan::Leave
        );
    }

    #[test]
    fn mark_stopping_is_generation_fenced_and_inserts_only_when_absent() {
        let db = thegn_core::db::Db::open_memory().expect("in-memory database");
        apply_share_persist(
            &db,
            SharePersist::Upsert {
                worktree: "/wt".into(),
                port: 443,
                generation: 201,
                provider: "tailscale".into(),
                url: "https://owned.test".into(),
            },
        );
        let owner = thegn_core::models::ShareOwner {
            pid: 4242,
            start_ticks: 99,
        };
        assert!(
            db.set_share_owner("/wt", 443, 201, owner)
                .expect("set owner")
        );
        apply_share_persist(
            &db,
            SharePersist::MarkStopping {
                worktree: "/wt".into(),
                port: 443,
                generation: 202,
                provider: "tailscale".into(),
            },
        );
        let row = db.list_shares().expect("list shares").remove(0);
        assert_eq!(row.generation, 201);
        assert_eq!(row.state, "up");
        assert_eq!(row.public_url.as_deref(), Some("https://owned.test"));
        assert_eq!(row.owner, Some(owner));

        apply_share_persist(
            &db,
            SharePersist::MarkStopping {
                worktree: "/wt".into(),
                port: 443,
                generation: 201,
                provider: "tailscale".into(),
            },
        );
        let row = db.list_shares().expect("list shares").remove(0);
        assert_eq!(row.state, "stopping");
        assert_eq!(row.public_url.as_deref(), Some("https://owned.test"));
        assert_eq!(row.owner, Some(owner));

        let empty = thegn_core::db::Db::open_memory().expect("in-memory database");
        let mut in_flight = ShareSupervisor::new();
        in_flight.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 8443,
            generation: 203,
            provider: "tailscale",
            public: true,
            state: ShareState::Stopping,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        for op in in_flight.shutdown_all() {
            apply_share_persist(&empty, op);
        }
        let row = empty.list_shares().expect("list inserted row").remove(0);
        assert_eq!(row.generation, 203);
        assert_eq!(row.state, "stopping");
        assert_eq!(row.public_url, None);
    }

    #[test]
    fn process_provider_quit_still_deletes_a_stopped_row() {
        let db = thegn_core::db::Db::open_memory().expect("in-memory database");
        let generation = 204;
        apply_share_persist(
            &db,
            SharePersist::Upsert {
                worktree: "/wt".into(),
                port: 3000,
                generation,
                provider: "bore".into(),
                url: "https://bore.test".into(),
            },
        );
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation,
            provider: "bore",
            public: true,
            state: ShareState::Stopping,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        for op in sup.shutdown_all() {
            apply_share_persist(&db, op);
        }
        assert!(db.list_shares().expect("list shares").is_empty());
    }

    #[test]
    fn shutdown_preserves_active_restore_intent_and_ignores_failed_startup() {
        let db = thegn_core::db::Db::open_memory().expect("in-memory database");
        apply_share_persist(
            &db,
            SharePersist::Upsert {
                worktree: "/wt".into(),
                port: 443,
                generation: 206,
                provider: "tailscale".into(),
                url: "https://active.test".into(),
            },
        );
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 443,
            generation: 206,
            provider: "tailscale",
            public: true,
            state: ShareState::Up(
                PublicEndpoint::parse_url("https://active.test").expect("valid URL"),
            ),
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 444,
            generation: 207,
            provider: "tailscale",
            public: true,
            state: ShareState::Failed("startup failed".into()),
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        for op in sup.shutdown_all() {
            apply_share_persist(&db, op);
        }
        let rows = db.list_shares().expect("list shares");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].generation, 206);
        assert_eq!(rows[0].state, "up");
        assert_eq!(rows[0].public_url.as_deref(), Some("https://active.test"));
    }

    #[test]
    fn drop_recovery_persists_stopping_for_an_uncertain_sidecar_exit() {
        let db = thegn_core::db::Db::open_memory().expect("in-memory database");
        let generation = 205;
        apply_share_persist(
            &db,
            SharePersist::Upsert {
                worktree: "/wt".into(),
                port: 443,
                generation,
                provider: "tailscale".into(),
                url: "https://drop.test".into(),
            },
        );
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 443,
            generation,
            provider: "tailscale",
            public: true,
            state: ShareState::Stopping,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        sup.recover_on_drop(|op| apply_share_persist(&db, op));
        let rows = db.list_shares().expect("list shares");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, "stopping");
        assert_eq!(rows[0].generation, generation);
    }

    #[test]
    fn stop_status_reports_the_exact_outcome() {
        let failure = StopFailure {
            port: 3000,
            generation: 98,
            provider: "bore",
            error: "denied".into(),
        };
        let failed = StopShares {
            removed: Vec::new(),
            pending: Vec::new(),
            failed: vec![failure.clone(), failure.clone()],
        };
        assert_eq!(
            stop_status(&failed, Some(3000)),
            "Share :3000 could not be stopped: denied; press x to retry"
        );
        assert_eq!(
            stop_status(&failed, None),
            "Could not stop 2 share(s): denied; stop again to retry"
        );

        let down = StopShares {
            removed: Vec::new(),
            pending: Vec::new(),
            failed: Vec::new(),
        };
        assert_eq!(
            stop_status(&down, Some(3000)),
            "Share :3000 was already down"
        );
        assert_eq!(
            stop_status(&down, None),
            "No active shares on this worktree"
        );

        let removed = StopShares {
            removed: vec![(3000, 98), (3001, 99)],
            pending: Vec::new(),
            failed: Vec::new(),
        };
        assert_eq!(stop_status(&removed, Some(3000)), "Stopped share :3000");
        assert_eq!(stop_status(&removed, None), "Stopped 2 share(s)");

        let pending = StopShares {
            removed: vec![(3000, 98)],
            pending: vec![(3001, 99)],
            failed: Vec::new(),
        };
        assert_eq!(stop_status(&pending, Some(3000)), "Stopping share :3000…");
        assert_eq!(stop_status(&pending, None), "Stopping 2 share(s)…");
    }

    #[test]
    fn stop_is_reported_successful_only_after_verified_down() {
        let down = ShareEvent::Down {
            worktree: "/wt".into(),
            port: 3000,
            generation: 99,
        };
        let failed = ShareEvent::Failed {
            worktree: "/wt".into(),
            port: 3000,
            generation: 99,
            provider: "bore",
            error: "teardown deadline expired".into(),
            teardown_unverified: true,
        };

        assert_eq!(verified_stop_status(&down, false, false), None);
        assert_eq!(verified_stop_status(&failed, true, false), None);
        assert_eq!(
            verified_stop_status(&down, true, false).as_deref(),
            Some("Stopped share :3000")
        );
    }

    #[test]
    fn late_old_generation_completion_does_not_publish_port_status() {
        let mut sup = ShareSupervisor::new();
        for (generation, state) in [
            (99, ShareState::Stopping),
            (
                100,
                ShareState::Up(PublicEndpoint::parse_url("https://new.test").expect("URL")),
            ),
        ] {
            sup.instances.push(ShareInstance {
                worktree: "/wt".into(),
                port: 3000,
                generation,
                provider: "bore",
                public: true,
                state,
                shared: Shared::new(),
                event_tx: None,
                event_waker: None,
            });
        }

        let old_down = ShareEvent::Down {
            worktree: "/wt".into(),
            port: 3000,
            generation: 99,
        };
        let was_stopping = sup.is_stopping("/wt", 3000, 99);
        assert!(sup.on_event(old_down.clone()));
        let other_live = sup.has_other_generation("/wt", 3000, 99);
        assert_eq!(verified_stop_status(&old_down, was_stopping, other_live), None);
        assert!(matches!(sup.instances[0].state, ShareState::Up(_)));

        sup.instances.insert(
            0,
            ShareInstance {
                worktree: "/wt".into(),
                port: 3000,
                generation: 101,
                provider: "bore",
                public: true,
                state: ShareState::Stopping,
                shared: Shared::new(),
                event_tx: None,
                event_waker: None,
            },
        );
        let old_failed = ShareEvent::Failed {
            worktree: "/wt".into(),
            port: 3000,
            generation: 101,
            provider: "bore",
            error: "cleanup failed".into(),
            teardown_unverified: true,
        };
        assert!(sup.on_event(old_failed.clone()));
        let other_live = sup.has_other_generation("/wt", 3000, 101);
        assert_eq!(verified_stop_status(&old_failed, true, other_live), None);
        assert!(matches!(sup.instances[0].state, ShareState::Failed(_)));
        assert!(matches!(sup.instances[1].state, ShareState::Up(_)));
    }

    #[test]
    fn repeated_stop_keeps_stopping_and_unverified_generations_pending_or_failed() {
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 102,
            provider: "bore",
            public: true,
            state: ShareState::Stopping,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        let pending = sup.stop_with("/wt", Some(3000), |_| panic!("already stopping"));
        assert_eq!(pending.pending, vec![(3000, 102)]);
        assert!(pending.removed.is_empty());

        assert!(sup.on_event(ShareEvent::Failed {
            worktree: "/wt".into(),
            port: 3000,
            generation: 102,
            provider: "bore",
            error: "cleanup failed".into(),
            teardown_unverified: true,
        }));
        let failed = sup.stop_with("/wt", Some(3000), |_| panic!("owner is gone"));
        assert!(failed.pending.is_empty());
        assert!(failed.removed.is_empty());
        assert_eq!(failed.failed.len(), 1);
        assert!(matches!(sup.instances[0].state, ShareState::Failed(_)));
    }

    #[test]
    fn failed_teardown_stays_visible_and_ignores_late_prior_generation() {
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 102,
            provider: "bore",
            public: true,
            state: ShareState::Stopping,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        let failed = ShareEvent::Failed {
            worktree: "/wt".into(),
            port: 3000,
            generation: 102,
            provider: "bore",
            error: "teardown deadline expired; 1 reader did not stop".into(),
            teardown_unverified: true,
        };

        assert!(sup.on_event(failed));
        assert!(matches!(sup.instances[0].state, ShareState::Failed(_)));
        assert_eq!(sup.views("/wt").len(), 1);
        assert!(!sup.on_event(ShareEvent::Down {
            worktree: "/wt".into(),
            port: 3000,
            generation: 101,
        }));
        assert_eq!(sup.views("/wt").len(), 1);
    }

    #[test]
    fn is_stopping_matches_only_the_stopping_generation() {
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 100,
            provider: "bore",
            public: true,
            state: ShareState::Stopping,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 101,
            provider: "frp",
            public: true,
            state: ShareState::Up(PublicEndpoint::parse_url("https://b.test").expect("valid URL")),
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });

        assert!(sup.is_stopping("/wt", 3000, 100));
        assert!(!sup.is_stopping("/wt", 3000, 101));
        assert!(!sup.is_stopping("/other", 3000, 100));
        assert!(!sup.is_stopping("/wt", 3001, 100));
        assert!(!sup.is_stopping("/wt", 3000, 99));
    }

    #[test]
    fn old_generation_down_deletes_its_row_while_a_new_generation_starts() {
        let db = thegn_core::db::Db::open_memory().expect("in-memory database");
        let up61 = ShareEvent::Up {
            worktree: "/wt".into(),
            port: 3000,
            generation: 61,
            provider: "bore",
            url: PublicEndpoint::parse_url("https://old.test").expect("valid URL"),
        };
        apply_share_persist(&db, share_persist_for(&up61));

        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 61,
            provider: "bore",
            public: true,
            state: ShareState::Stopping,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 62,
            provider: "bore",
            public: true,
            state: ShareState::Starting,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });

        let down61 = ShareEvent::Down {
            worktree: "/wt".into(),
            port: 3000,
            generation: 61,
        };
        assert!(sup.on_event(down61.clone()));
        let other = sup.has_other_generation("/wt", 3000, 61);
        assert!(other);
        let op = accepted_share_persist(&down61, other).expect("fenced delete runs");
        apply_share_persist(&db, op);
        assert!(db.list_shares().expect("list saved shares").is_empty());

        let failed62 = ShareEvent::Failed {
            worktree: "/wt".into(),
            port: 3000,
            generation: 62,
            provider: "bore",
            error: "restart failed before Up".into(),
            teardown_unverified: false,
        };
        assert!(sup.on_event(failed62.clone()));
        let op = accepted_share_persist(&failed62, false).expect("failed start delete runs");
        apply_share_persist(&db, op);
        assert!(db.list_shares().expect("list saved shares").is_empty());
    }

    #[test]
    fn old_generation_unverified_failure_never_overwrites_the_new_row() {
        let db = thegn_core::db::Db::open_memory().expect("in-memory database");
        let up62 = ShareEvent::Up {
            worktree: "/wt".into(),
            port: 3000,
            generation: 62,
            provider: "bore",
            url: PublicEndpoint::parse_url("https://new.test").expect("valid URL"),
        };
        apply_share_persist(&db, share_persist_for(&up62));

        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 61,
            provider: "bore",
            public: true,
            state: ShareState::Stopping,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 62,
            provider: "bore",
            public: true,
            state: ShareState::Up(
                PublicEndpoint::parse_url("https://new.test").expect("valid URL"),
            ),
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });

        let failed61 = ShareEvent::Failed {
            worktree: "/wt".into(),
            port: 3000,
            generation: 61,
            provider: "bore",
            error: "teardown unverified".into(),
            teardown_unverified: true,
        };
        assert!(sup.on_event(failed61.clone()));
        assert!(accepted_share_persist(&failed61, true).is_none());
        let rows = db.list_shares().expect("list saved shares");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].generation, 62);
        assert_eq!(rows[0].state, "up");
    }

    #[test]
    fn accepted_persist_keeps_fenced_ops_for_replaced_generations() {
        let up = ShareEvent::Up {
            worktree: "/wt".into(),
            port: 3000,
            generation: 62,
            provider: "bore",
            url: PublicEndpoint::parse_url("https://new.test").expect("valid URL"),
        };
        let down = ShareEvent::Down {
            worktree: "/wt".into(),
            port: 3000,
            generation: 61,
        };
        let failed_verified = ShareEvent::Failed {
            worktree: "/wt".into(),
            port: 3000,
            generation: 61,
            provider: "bore",
            error: "provider failed".into(),
            teardown_unverified: false,
        };
        let failed_unverified = ShareEvent::Failed {
            worktree: "/wt".into(),
            port: 3000,
            generation: 61,
            provider: "bore",
            error: "teardown unverified".into(),
            teardown_unverified: true,
        };

        assert!(matches!(
            accepted_share_persist(&up, true),
            Some(SharePersist::Upsert { generation: 62, .. })
        ));
        assert!(matches!(
            accepted_share_persist(&down, true),
            Some(SharePersist::DeleteIfOwned { generation: 61, .. })
        ));
        assert!(matches!(
            accepted_share_persist(&failed_verified, true),
            Some(SharePersist::DeleteIfOwned { generation: 61, .. })
        ));
        assert!(accepted_share_persist(&failed_unverified, true).is_none());
        assert!(matches!(
            accepted_share_persist(&failed_unverified, false),
            Some(SharePersist::MarkFailed { generation: 61, .. })
        ));
    }

    // Positive control: duplicate Up events are rejected by the supervisor already.
    #[test]
    fn duplicate_up_for_one_generation_is_rejected() {
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 7,
            provider: "bore",
            public: true,
            state: ShareState::Starting,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });

        let first = ShareEvent::Up {
            worktree: "/wt".into(),
            port: 3000,
            generation: 7,
            provider: "bore",
            url: PublicEndpoint::parse_url("https://first.test").expect("valid URL"),
        };
        let second = ShareEvent::Up {
            worktree: "/wt".into(),
            port: 3000,
            generation: 7,
            provider: "bore",
            url: PublicEndpoint::parse_url("https://second.test").expect("valid URL"),
        };
        assert!(sup.on_event(first));
        assert!(!sup.on_event(second));
        assert_eq!(
            sup.views("/wt")[0].url.as_deref(),
            Some("https://first.test")
        );
    }

    // Positive control: a second terminal Down for a removed generation is a no-op.
    #[test]
    fn duplicate_down_is_a_noop() {
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 7,
            provider: "bore",
            public: true,
            state: ShareState::Up(PublicEndpoint::parse_url("https://up.test").expect("valid URL")),
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        let down = ShareEvent::Down {
            worktree: "/wt".into(),
            port: 3000,
            generation: 7,
        };

        assert!(sup.on_event(down.clone()));
        assert!(!sup.on_event(down));
        assert!(sup.views("/wt").is_empty());
    }

    // Positive control: an Up arriving after stop cannot revive that generation.
    #[test]
    fn delayed_up_for_a_stopping_generation_is_rejected() {
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 61,
            provider: "bore",
            public: true,
            state: ShareState::Stopping,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        let late_up = ShareEvent::Up {
            worktree: "/wt".into(),
            port: 3000,
            generation: 61,
            provider: "bore",
            url: PublicEndpoint::parse_url("https://late.test").expect("valid URL"),
        };

        assert!(!sup.on_event(late_up));
        assert!(sup.is_stopping("/wt", 3000, 61));
        assert!(sup.views("/wt")[0].url.is_none());
    }

    // Positive control: a terminal event for one provider leaves the reused port's new owner intact.
    #[test]
    fn provider_change_on_a_reused_port_keeps_generations_apart() {
        let mut sup = ShareSupervisor::new();
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 100,
            provider: "bore",
            public: true,
            state: ShareState::Stopping,
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        sup.instances.push(ShareInstance {
            worktree: "/wt".into(),
            port: 3000,
            generation: 101,
            provider: "frp",
            public: true,
            state: ShareState::Up(PublicEndpoint::parse_url("https://b.test").expect("valid URL")),
            shared: Shared::new(),
            event_tx: None,
            event_waker: None,
        });
        let failed_old = ShareEvent::Failed {
            worktree: "/wt".into(),
            port: 3000,
            generation: 100,
            provider: "bore",
            error: "old provider stopped".into(),
            teardown_unverified: false,
        };

        assert!(sup.on_event(failed_old));
        let views = sup.views("/wt");
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].provider, "frp");
        assert_eq!(views[0].url.as_deref(), Some("https://b.test"));
        assert_eq!(sup.generation_of("/wt", 3000), Some(101));
    }

    #[test]
    fn restore_skips_only_a_live_foreign_owner() {
        let row = thegn_core::db::ShareRow {
            worktree: "/wt".into(),
            local_port: 3000,
            provider: "bore".into(),
            public_url: None,
            state: "up".into(),
            created_at: 0,
            generation: 41,
            owner: Some(thegn_core::models::ShareOwner {
                pid: 22,
                start_ticks: 99,
            }),
        };
        assert!(restore_skips_live_foreign_owner(&row, 11, |_| Some(99)));
        assert!(!restore_skips_live_foreign_owner(&row, 22, |_| Some(99)));
        assert!(!restore_skips_live_foreign_owner(&row, 11, |_| Some(100)));
        assert!(!restore_skips_live_foreign_owner(&row, 11, |_| None));
        let unrecorded = thegn_core::db::ShareRow { owner: None, ..row };
        assert!(!restore_skips_live_foreign_owner(
            &unrecorded,
            11,
            |_| Some(99)
        ));
    }

    fn saved_row(state: &str, owner: Option<(u32, u64)>) -> thegn_core::db::ShareRow {
        thegn_core::db::ShareRow {
            worktree: "/wt".into(),
            local_port: 3000,
            provider: "bore".into(),
            public_url: None,
            state: state.into(),
            created_at: 0,
            generation: 41,
            owner: owner
                .map(|(pid, start_ticks)| thegn_core::models::ShareOwner { pid, start_ticks }),
        }
    }

    #[test]
    fn restore_plan_retries_up_and_unknown_rows() {
        assert_eq!(
            restore_plan(&saved_row("up", None), 11, |_| None),
            RestorePlan::Start
        );
        assert_eq!(
            restore_plan(&saved_row("up", Some((22, 99))), 11, |_| None),
            RestorePlan::Start
        );
        // A failed launch is recorded as unknown; it must be attempted again next launch.
        assert_eq!(
            restore_plan(&saved_row("unknown", None), 11, |_| None),
            RestorePlan::Start
        );
        for state in ["stopping", "failed"] {
            assert_eq!(
                restore_plan(&saved_row(state, None), 11, |_| None),
                RestorePlan::Leave
            );
        }
        assert_eq!(
            restore_plan(&saved_row("weird", None), 11, |_| None),
            RestorePlan::Leave
        );
    }

    #[test]
    fn restore_plan_marks_a_starting_row_with_an_exited_owner_failed() {
        let row = saved_row("starting", Some((22, 99)));
        assert_eq!(restore_plan(&row, 11, |_| None), RestorePlan::MarkFailed);
        assert_eq!(
            restore_plan(&row, 11, |_| Some(100)),
            RestorePlan::MarkFailed
        );
    }

    #[test]
    fn restore_plan_leaves_a_starting_row_it_cannot_prove_dead() {
        assert_eq!(
            restore_plan(&saved_row("starting", None), 11, |_| None),
            RestorePlan::Leave
        );
        assert_eq!(
            restore_plan(&saved_row("starting", Some((22, 99))), 22, |_| Some(99)),
            RestorePlan::Leave
        );
    }

    #[test]
    fn restore_plan_skips_a_live_foreign_owner() {
        for state in ["up", "starting"] {
            assert_eq!(
                restore_plan(&saved_row(state, Some((22, 99))), 11, |_| Some(99)),
                RestorePlan::Skip
            );
        }
    }

    #[test]
    fn mark_restored_row_follows_the_state_table() {
        let db = thegn_core::db::Db::open_memory().expect("in-memory database");
        let starting = saved_row("starting", None);
        db.upsert_share(
            &starting.worktree,
            starting.local_port,
            starting.generation,
            &starting.provider,
            starting.public_url.as_deref(),
            &starting.state,
        )
        .expect("insert starting share");
        mark_restored_row(&db, &starting, thegn_core::share::ShareState::Failed)
            .expect("starting may become failed");
        let failed = db.list_shares().expect("list shares").remove(0);
        assert_eq!(failed.state, "failed");
        assert_eq!(failed.generation, starting.generation);
        assert_eq!(failed.provider, starting.provider);
        assert_eq!(failed.public_url, starting.public_url);

        let up = thegn_core::db::ShareRow {
            local_port: 3001,
            ..saved_row("up", None)
        };
        db.upsert_share(
            &up.worktree,
            up.local_port,
            up.generation,
            &up.provider,
            up.public_url.as_deref(),
            &up.state,
        )
        .expect("insert up share");
        mark_restored_row(&db, &up, thegn_core::share::ShareState::Unknown)
            .expect("up may become unknown");
        let rows = db.list_shares().expect("list shares");
        assert_eq!(
            rows.iter()
                .find(|row| row.local_port == up.local_port)
                .map(|row| row.state.as_str()),
            Some("unknown")
        );
        assert_eq!(
            rows.iter()
                .find(|row| row.local_port == up.local_port)
                .map(|row| row.generation),
            Some(up.generation)
        );

        let failed_row = thegn_core::db::ShareRow {
            local_port: 3002,
            ..saved_row("failed", None)
        };
        db.upsert_share(
            &failed_row.worktree,
            failed_row.local_port,
            failed_row.generation,
            &failed_row.provider,
            failed_row.public_url.as_deref(),
            &failed_row.state,
        )
        .expect("insert failed share");
        let result = mark_restored_row(&db, &failed_row, thegn_core::share::ShareState::Unknown);
        assert!(result.as_ref().is_err_and(|error| {
            error
                .downcast_ref::<thegn_core::share::ShareTransitionRefused>()
                .is_some()
        }));
        let unchanged = db
            .list_shares()
            .expect("list shares")
            .into_iter()
            .find(|row| row.local_port == failed_row.local_port)
            .expect("failed row remains");
        assert_eq!(unchanged.state, "failed");
    }
}
