//! The daemon's session table — the one [`ControlApi`] implementation.
//!
//! Owns the map of live session actors, the daemon-wide event feed, and the
//! lease bookkeeping hooks (idle/busy transitions from actors land here). All
//! DB access is `spawn_blocking` (this runs on the daemon's tokio runtime;
//! there is no render loop in this process, but blocking a worker thread on
//! SQLite still starves the executor under load).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use tokio::sync::{broadcast, mpsc, oneshot};

use thegn_core::attention::PaneAgentState;
use thegn_core::control::relay_expiry;
use thegn_core::control_wire::{EventFrame, LeaseEventKind, PairingState};
use thegn_core::db::Db;
use thegn_core::editor::EditorTarget;
use thegn_core::graveyard::Graveyard;
use thegn_core::shared_layout::{self, LayoutError, LayoutSeed, LayoutSnapshot, LayoutUpdate};
use thegn_core::store::{
    ControlStore, IntentStore, LeaseRow, NotificationStore, PlacementStore, WorkspaceStore,
};
use thegn_svc::control::open_fields::OpenSpecSecurity as _;
use thegn_svc::control::{
    AttachKind, AttachReply, ControlApi, ControlError, ControlResult, DispatchPage, ForkSpec,
    GitFileStatus, IssueListGap, IssueListing, LOCAL_PRINCIPAL, LeadCaller, OpenSpec,
    PreviewFetchReply, PreviewFetchRequest, RecordSpec, RecordStatus, SessionActivityEvent,
    SessionFacts, SessionInfo, SessionSearchHit, SessionSearchReply, TombstoneMatchLocator,
    TombstoneReplayTail, TombstoneSearchHit, TombstoneSearchReply, ToolRunRequest, WaitCondition,
    WaitOutcome, check_pty_size,
};
use thegn_svc::git::{CliGit, GitBackend};

use super::session::{IdleTransition, LiveMeta, ProbeReply, SessionMeta, SessionMsg};
use super::tombstone::Tombstone;

const SESSION_SEARCH_MAX_RESULTS: usize = 1_000;
const SESSION_SEARCH_MAX_BYTES: usize = 256 * 1024;
const SESSION_SEARCH_JSON_RESERVE: usize = SESSION_SEARCH_MAX_RESULTS + 64;
static NEXT_LAYOUT_ADMISSION_ID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);
/// How long `sessions.search` waits for one live actor to hand over its
/// history. A wedged actor (full mailbox, stuck loop) is skipped and the reply
/// is marked truncated, rather than holding the whole request open forever.
const SESSION_SEARCH_ACTOR_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

fn session_search_scope_matches(worktree: Option<&str>, session_worktree: Option<&str>) -> bool {
    worktree.is_none_or(|path| {
        session_worktree
            .is_some_and(|session_path| std::path::Path::new(session_path).starts_with(path))
    })
}

fn admit_session_search_hit(
    hits: &mut Vec<SessionSearchHit>,
    bytes: &mut usize,
    hit: SessionSearchHit,
) -> Result<bool, serde_json::Error> {
    if hits.len() >= SESSION_SEARCH_MAX_RESULTS {
        return Ok(false);
    }
    let hit_bytes = serde_json::to_vec(&hit)?.len();
    if bytes
        .saturating_add(hit_bytes)
        .saturating_add(SESSION_SEARCH_JSON_RESERVE)
        > SESSION_SEARCH_MAX_BYTES
    {
        return Ok(false);
    }
    *bytes += hit_bytes;
    hits.push(hit);
    Ok(true)
}

fn admit_tombstone_search_hit(
    hits: &mut Vec<TombstoneSearchHit>,
    bytes: &mut usize,
    hit: TombstoneSearchHit,
) -> Result<bool, serde_json::Error> {
    if hits.len() >= SESSION_SEARCH_MAX_RESULTS {
        return Ok(false);
    }
    let hit_bytes = serde_json::to_vec(&hit)?.len();
    if bytes
        .saturating_add(hit_bytes)
        .saturating_add(SESSION_SEARCH_JSON_RESERVE)
        > SESSION_SEARCH_MAX_BYTES
    {
        return Ok(false);
    }
    *bytes += hit_bytes;
    hits.push(hit);
    Ok(true)
}

fn remote_split_spec(mut sibling: OpenSpec, launch: crate::agent::LaunchSpec) -> OpenSpec {
    sibling.argv = launch.argv;
    sibling.env = launch.env;
    sibling.cwd = launch.cwd.map(|cwd| cwd.to_string_lossy().into_owned());
    sibling.already_capped = true;
    sibling
}

fn local_split_shell(mut spec: OpenSpec) -> OpenSpec {
    if spec.argv.is_empty() {
        spec.argv
            .push(std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into()));
    }
    spec
}

fn resolve_split_launch<'a>(
    command: Option<&'a str>,
    cwd: Option<&'a str>,
    env: &'a [(String, String)],
    identity: &'a str,
    resolve: impl FnOnce(crate::agent::LaunchExtras<'a>) -> anyhow::Result<crate::agent::LaunchSpec>,
) -> anyhow::Result<crate::agent::LaunchSpec> {
    resolve(crate::agent::LaunchExtras {
        cmd_override: command,
        interactive_session_identity: Some(identity),
        working_directory: cwd,
        env,
        suppress_agent_record: true,
        ..Default::default()
    })
}

fn split_placement_is_remote(
    cfg: &thegn_core::config::Config,
    db: &Db,
    worktree: &str,
) -> anyhow::Result<(bool, Option<String>)> {
    let loc = thegn_core::remote::GitLoc::for_worktree_op_in(
        db,
        std::path::Path::new(worktree),
        "session split",
    )
    .map_err(anyhow::Error::msg)?;
    let repo_root = db
        .repo_root_for(worktree)?
        .filter(|root| !root.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| thegn_core::repo::main_worktree(std::path::Path::new(worktree)))
        .unwrap_or_else(|| std::path::PathBuf::from(worktree));
    let selection = db.effective_env_selection(worktree, &repo_root.to_string_lossy())?;
    let environment = cfg.resolve_env(&repo_root, &loc, std::path::Path::new(worktree), &selection);
    if environment.unresolved_selection {
        anyhow::bail!("the worktree's selected execution environment is unresolved");
    }
    let target_workdir = loc.is_remote().then(|| loc.path());
    if environment.is_remote() {
        return Ok((true, target_workdir));
    }
    // The placement engine's selected host is recorded as worktree tenancy,
    // while `resolve_env` intentionally describes only the configured env.
    // A live session in an engine-placed worktree already has that admission.
    if cfg.placement.enabled && !cfg.env.contains_key(&environment.name) {
        let remote = db
            .tenancy_for(worktree)?
            .is_some_and(|tenancy| tenancy.state != thegn_core::store::TenancyState::Released);
        return Ok((remote, target_workdir));
    }
    Ok((false, target_workdir))
}

/// Normal actor teardown needs about 300 ms of PTY TERM grace, 2 s for
/// recording finish, and 500 ms of output drain; the rest is scheduling slack.
const SHUTDOWN_DRAIN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);
const SHUTDOWN_REAP_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);
const SHUTDOWN_ABORT_JOIN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(1);
/// The longest graceful daemon shutdown: control drain, session drain, reap
/// and abort-join, plus one second of scheduling slack. `thegn daemon stop`
/// waits at most this long in total across all verified endpoints.
pub(crate) const SHUTDOWN_TOTAL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(
    super::CONTROL_DRAIN_DEADLINE.as_secs()
        + SHUTDOWN_DRAIN_DEADLINE.as_secs()
        + SHUTDOWN_REAP_DEADLINE.as_secs()
        + SHUTDOWN_ABORT_JOIN_DEADLINE.as_secs()
        + 1,
);

/// One live session in the daemon's table.
pub(crate) struct SessionEntry {
    pub msg_tx: mpsc::Sender<SessionMsg>,
    /// The actor's terminal code, retained by waiters independently of the
    /// bounded tombstone graveyard while they hold this live entry's slot.
    pub exit_result: Arc<std::sync::Mutex<Option<Option<i32>>>>,
    pub meta: SessionMeta,
    pub live: Arc<Mutex<LiveMeta>>,
    /// The resolved source recipe used to create this live session. It is
    /// deliberately absent only on test/legacy stubs and is never persisted.
    pub recipe: Option<thegn_core::session_fork::DaemonRecipe>,
    /// Last-resort shutdown owner; signals only the PTY process group acquired
    /// with the child, never a pid recovered from session metadata.
    pub process: Option<crate::pane_pty::PtyProcessOwner>,
    /// The pairing label of the Lead whose confined `sessions.open` launched
    /// this session (`thegn_core::lead_confine`), set only after that open
    /// passed every Lead check. The one provenance a Lead-confined
    /// `sessions.input` is allowed on. It lives on the live entry, so it
    /// ends with the session: a tombstone carries none, and an id reused by
    /// a later launch gets a fresh entry with none. In memory only: lost on
    /// a daemon restart, which fails closed (the Lead is refused). Cleared by
    /// the first non-Lead `sessions.input` (the user took the session over).
    pub lead_opener: Option<String>,
    /// The user's unfinished draft in this pane, fed by the keystrokes the user
    /// types (not by injected sends). Injected sends wait on it, see
    /// `thegn_core::input_hold`. In memory only, like `lead_opener`.
    pub draft: thegn_core::input_hold::DraftTracker,
}

/// What a session id resolves to.
///
/// Every verb that used to call `entry_tx` and 404 on a miss goes through this
/// instead, because "gone" and "finished" are different answers: a supervisor
/// asking about a session that just exited wants its exit code, not a 404.
pub(crate) enum Lookup {
    Live(mpsc::Sender<SessionMsg>),
    /// Exited recently enough to still be readable.
    Dead(Box<Tombstone>),
    /// Never existed, or long gone.
    Unknown,
}

/// Shared handle to the daemon's SQLite connection (the proxy's `SharedDb`
/// pattern: one connection, short critical sections, used off-runtime via
/// `spawn_blocking`).
pub(crate) type SharedDb = Arc<Mutex<Db>>;

/// (worktree cache key, run id, job id) of one `ci.logs` fetch.
pub(crate) type CiLogFlightKey = (String, String, String);

/// Single-flight admission for `ci.logs`: at most one request per key does the cache read and the provider
/// fetch at a time; later requests for the same key wait for it and then find the cache the first one filled.
pub(crate) struct CiLogFlights {
    slots: std::sync::Mutex<
        std::collections::BTreeMap<CiLogFlightKey, std::sync::Weak<tokio::sync::Mutex<()>>>,
    >,
}

/// Serializes sandbox preparation that resolves to the same worktree while
/// leaving unrelated worktrees free to prepare concurrently.
pub(crate) struct LaunchPreparationLocks {
    slots: Mutex<std::collections::BTreeMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    #[cfg(test)]
    preparation_hook: Mutex<Option<Arc<dyn Fn() -> bool + Send + Sync>>>,
}

pub(crate) struct LaunchPreparationGuard {
    _held: tokio::sync::OwnedMutexGuard<()>,
    #[cfg(test)]
    abort_after_hook: bool,
}

impl LaunchPreparationLocks {
    pub(crate) const fn new() -> Self {
        Self {
            slots: Mutex::new(std::collections::BTreeMap::new()),
            #[cfg(test)]
            preparation_hook: Mutex::new(None),
        }
    }

    pub(crate) async fn enter(&self, target: String) -> LaunchPreparationGuard {
        let slot = {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slots.retain(|_, slot| slot.strong_count() > 0);
            match slots.get(&target).and_then(std::sync::Weak::upgrade) {
                Some(slot) => slot,
                None => {
                    let slot = Arc::new(tokio::sync::Mutex::new(()));
                    slots.insert(target, Arc::downgrade(&slot));
                    slot
                }
            }
        };
        let held = slot.lock_owned().await;
        #[cfg(test)]
        let abort_after_hook = {
            let hook = self
                .preparation_hook
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            hook.is_some_and(|hook| hook())
        };
        LaunchPreparationGuard {
            _held: held,
            #[cfg(test)]
            abort_after_hook,
        }
    }

    #[cfg(test)]
    fn set_preparation_hook(&self, hook: Arc<dyn Fn() -> bool + Send + Sync>) {
        *self
            .preparation_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(hook);
    }
}

#[cfg(test)]
impl LaunchPreparationGuard {
    fn abort_after_test_hook(&self) -> bool {
        self.abort_after_hook
    }
}

/// Held while a request owns its key; dropping it (any return path, a panic, the end of the blocking closure) admits the next waiter.
pub(crate) struct CiLogFlight {
    _held: tokio::sync::OwnedMutexGuard<()>,
}

/// A waiting request ran out of its deadline before the earlier fetch for the same job finished.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CiLogFlightBusy;

#[derive(Debug)]
struct WorktreeCreateRegistrationFailure {
    path: String,
    rollback_failed: bool,
}

impl std::fmt::Display for WorktreeCreateRegistrationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.rollback_failed {
            write!(
                f,
                "worktrees.create registration failed; rollback failed; checkout may remain at {}",
                self.path
            )
        } else {
            write!(
                f,
                "worktrees.create could not register the worktree; rollback completed for {}",
                self.path
            )
        }
    }
}

impl std::error::Error for WorktreeCreateRegistrationFailure {}

fn worktree_create_control_error(error: anyhow::Error) -> ControlError {
    if let Some(failure) = error.downcast_ref::<WorktreeCreateRegistrationFailure>() {
        ControlError::FailedPrecondition(failure.to_string())
    } else {
        ControlError::Internal(error)
    }
}

impl CiLogFlights {
    pub(crate) const fn new() -> Self {
        Self {
            slots: std::sync::Mutex::new(std::collections::BTreeMap::new()),
        }
    }

    /// Wait up to `wait` for the key. Slots whose last holder and waiter are gone are dropped on every call, so the map is bounded by the live requests.
    pub(crate) async fn enter(
        &self,
        key: CiLogFlightKey,
        wait: std::time::Duration,
    ) -> Result<CiLogFlight, CiLogFlightBusy> {
        let slot = {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slots.retain(|_, slot| slot.strong_count() > 0);
            match slots.get(&key).and_then(std::sync::Weak::upgrade) {
                Some(slot) => slot,
                None => {
                    let slot = Arc::new(tokio::sync::Mutex::new(()));
                    slots.insert(key, Arc::downgrade(&slot));
                    slot
                }
            }
        };
        match tokio::time::timeout(wait, slot.lock_owned()).await {
            Ok(held) => Ok(CiLogFlight { _held: held }),
            Err(_) => Err(CiLogFlightBusy),
        }
    }

    #[cfg(test)]
    fn slot_count(&self) -> usize {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

pub(crate) static CI_LOG_FLIGHTS: CiLogFlights = CiLogFlights::new();

/// Bound on concurrent daemon `ci.logs` provider fetches: the daemon holds at most
/// `MAX_CONCURRENT_CI_LOG_FETCHES x LOG_COLLECTOR_PEAK_BYTES` of streamed provider log at once, however many clients call.
pub(crate) const MAX_CONCURRENT_CI_LOG_FETCHES: usize = 2;

/// One run-detail call plus one log call share this deadline; each provider
/// call's own timeout is clipped to what is left. Permit queue wait is not counted.
pub(crate) const CI_LOGS_OPERATION_DEADLINE: std::time::Duration =
    std::time::Duration::from_secs(90);

/// How long a cache-missing `ci.logs` request waits for a fetch slot before a typed busy refusal (well under the ingest wall).
pub(crate) const CI_LOG_FETCH_PERMIT_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

pub(crate) static CI_LOG_FETCH_PERMITS: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MAX_CONCURRENT_CI_LOG_FETCHES);

/// No fetch slot became free within the wait (or the semaphore was closed).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CiLogFetchBusy;

/// Async wait for a fetch slot; the permit is RAII, so dropping it on any path (panic, cancellation) frees the slot.
pub(crate) async fn acquire_fetch_permit(
    sem: &'static tokio::sync::Semaphore,
    wait: std::time::Duration,
) -> Result<tokio::sync::SemaphorePermit<'static>, CiLogFetchBusy> {
    match tokio::time::timeout(wait, sem.acquire()).await {
        Ok(Ok(permit)) => Ok(permit),
        Ok(Err(_)) | Err(_) => Err(CiLogFetchBusy),
    }
}

/// Bound on concurrent daemon `ci.runs` provider listings: at most
/// `MAX_CONCURRENT_CI_RUNS_FETCHES x` the 8 MiB runs stdout cap (plus its parsed JSON tree) is held at once,
/// however many clients call.
pub(crate) const MAX_CONCURRENT_CI_RUNS_FETCHES: usize = 2;

/// How long a cache-missing `ci.runs` request waits for a listing slot before a typed busy refusal.
pub(crate) const CI_RUNS_FETCH_PERMIT_WAIT: std::time::Duration =
    std::time::Duration::from_secs(30);

pub(crate) static CI_RUNS_FETCH_PERMITS: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MAX_CONCURRENT_CI_RUNS_FETCHES);

/// The typed refusal for a `ci.runs` request that found no listing slot in time.
fn runs_busy_error() -> ControlError {
    ControlError::Unavailable(format!(
        "{MAX_CONCURRENT_CI_RUNS_FETCHES} CI run listings are already running; retry ci.runs shortly"
    ))
}

/// Sets the shared cancel flag when dropped, so a dropped request future cancels the provider child
/// its blocking task is running. Held by the async fn, never moved into the blocking closure.
struct CancelOnDrop(Arc<std::sync::atomic::AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

pub(crate) struct DaemonService {
    pub daemon_id: String,
    pub sessions: Arc<tokio::sync::Mutex<HashMap<String, SessionEntry>>>,
    /// Volatile shared-layout authority. The daemon epoch is `daemon_id`; all
    /// entries are disposable and are re-resolved from live sessions.
    pub shared_layouts: Arc<Mutex<HashMap<String, LayoutSnapshot>>>,
    /// `(session, client)` -> authenticated pairing id. Client ids alone are
    /// not identities and never authorize a layout read or write.
    pub layout_owners: Arc<Mutex<HashMap<(String, String), String>>>,
    /// `(session, client)` -> the admission generation currently owning the
    /// layout row. A stale attach cleanup must not release a reconnect's row.
    pub layout_admissions: Arc<Mutex<HashMap<(String, String), u64>>>,
    /// Session actor receipts are retained and joined by graceful shutdown.
    pub actor_tasks: Arc<tokio::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    /// Serializes concurrent drain requests so every caller observes the same teardown.
    pub shutdown_serial: tokio::sync::Mutex<()>,
    /// Orders config refresh through launch admission independently of SQLite.
    pub launch_admission: tokio::sync::Mutex<()>,
    /// Prevents duplicate provider creation for the same launch target.
    pub launch_preparations: LaunchPreparationLocks,
    /// Once false, no new session may be admitted.
    pub accepting: std::sync::atomic::AtomicBool,
    /// Bumped each time a session is admitted to `sessions` (under the
    /// registration locks). Idle-exit compares it between samples, so a
    /// session that opens and closes between two samples still counts as use.
    pub session_opens: std::sync::atomic::AtomicU64,
    /// Recently-exited sessions, kept briefly so a supervisor that polls a
    /// moment late still gets the exit code and the final screen instead of a
    /// 404. Deliberately a *separate* map from `sessions`: the idle-exit check
    /// is `!sessions.is_empty()`, and corpses in that map would keep a daemon
    /// alive forever; the lease reaper looks sessions up to send `Kill`, and a
    /// corpse has nothing to kill.
    pub tombs: Arc<tokio::sync::Mutex<Graveyard<Tombstone>>>,
    /// Harness-native session ids assigned at launch, keyed by daemon session
    /// id. In-memory only: the durable, generation-fenced copy is
    /// `agent_dispatches.native_session_id`, written when the row is bound to
    /// the session (`persist_launch_identity`), so a daemon crash cannot lose
    /// it. Entries are removed at session exit.
    pub native_ids: Mutex<HashMap<String, String>>,
    /// Dispatch rows whose retry reservation is being opened in this daemon,
    /// with their live guard counts. Empty after a crash, so the reaper can
    /// distinguish active slow opens from reservations abandoned by the
    /// previous process.
    pub spawning_relaunches: SpawningRelaunches,
    /// Stage launch ids are replayable only for this daemon's lifetime (THE-272).
    pub launches: Mutex<super::stage_launch::LaunchRegistry>,
    pub events: broadcast::Sender<Arc<EventFrame>>,
    /// The view publisher (`views.subscribe`): runs nothing until a
    /// subscription holds a topic. See [`super::views`].
    pub views: super::views::ViewHub,
    pub db: SharedDb,
    /// `[daemon] lease_grace_secs`, in ms.
    pub grace_ms: i64,
    /// Actors report idle/busy transitions here; the daemon run loop's lease
    /// bookkeeping consumes it.
    pub idle_tx: mpsc::UnboundedSender<IdleTransition>,
    /// Signals the daemon run loop to exit gracefully.
    pub shutdown: tokio_util::sync::CancellationToken,
    /// Owns the daemon's one shared Seatbelt denial stream.
    pub seatbelt_log: super::seatbelt_log::SeatbeltLogSupervisor,
    /// The daemon's config. The merge verbs resolve `[merge_queue]` PER REPO
    /// from it (a daemon serves many repos, so a single `MergeQueueConfig`
    /// snapshot was already the wrong shape — it could not honor a
    /// `[workspace.<slug>]` refinement, or even a differing target branch).
    pub config: std::sync::Arc<thegn_core::config::Config>,
    /// Profile root containing the cross-process session-migration gates.
    pub profile_root: std::path::PathBuf,
    /// The control endpoint's stable string form (the socket path on unix),
    /// exported into every session's environment as `THEGN_CONTROL_SOCKET`
    /// so a program inside a pane can reach the daemon that owns it.
    ///
    /// EMPTY means "no bound endpoint": a session is then handed no
    /// `THEGN_CONTROL_SOCKET` at all rather than a path nothing listens on. A
    /// daemon sets it at construction (it is bound before sessions exist); an
    /// in-process host leaves it empty until its private socket is bound and
    /// clears it again when that socket goes ([`Self::set_endpoint`]).
    pub endpoint: std::sync::RwLock<String>,
    /// Agent-only cloud worker runtimes and Lead ownership (THE-2878).
    pub workers: super::workers::WorkerRegistry,
    /// Shares and forwards the service supervises, so they outlive every
    /// client (THE-3715).
    pub shares: super::share_service::ShareService,
    /// Why this daemon is stopping, for its lifecycle record (THE-4618).
    pub lifecycle: super::lifecycle_record::ExitNote,
}

impl DaemonService {
    /// The epoch this service writes on the dispatch runs it hosts: its
    /// per-boot random id (THE-4042). `None` for an in-process host, which has
    /// no registry row, so a daemon could not tell its live runs from orphans.
    pub(crate) fn dispatch_epoch(&self) -> Option<&str> {
        (!self
            .daemon_id
            .starts_with(super::in_process::IN_PROCESS_ID_PREFIX))
        .then_some(self.daemon_id.as_str())
    }

    fn layout_error(error: LayoutError) -> ControlError {
        match error {
            LayoutError::Invalid(reason) => ControlError::InvalidArgument(reason),
            LayoutError::NotOwner => ControlError::NoScope {
                need: thegn_core::control::Scope::Write,
            },
            LayoutError::Expired => ControlError::FailedPrecondition(
                "shared layout binding has expired; attach the live session again".into(),
            ),
            LayoutError::Stale => ControlError::Conflict(
                "shared layout update is stale; read the current epoch and sequence".into(),
            ),
        }
    }

    fn layout_admin(ctx: &thegn_svc::control::auth::AuthCtx) -> bool {
        ctx.is_local_owner()
            && ctx.label == "local unix-socket peer"
            && ctx.scopes.allows(thegn_core::control::Scope::Admin)
    }

    /// Resolve the workspace root and live pane roster without trusting paths
    /// supplied by a layout client. A daemon session's worktree/cwd must sit
    /// below a registered workspace row.
    async fn live_layout_context(
        &self,
        session: &str,
    ) -> ControlResult<(bool, Option<String>, BTreeMap<String, String>)> {
        let (target_path, sessions) = {
            let sessions = self.sessions.lock().await;
            let target = sessions.get(session).map(|entry| {
                entry
                    .meta
                    .worktree
                    .clone()
                    .or_else(|| entry.meta.cwd.clone())
            });
            let paths = sessions
                .values()
                .filter_map(|entry| {
                    entry
                        .meta
                        .worktree
                        .clone()
                        .or_else(|| entry.meta.cwd.clone())
                        .map(|path| (entry.meta.id.clone(), path))
                })
                .collect::<Vec<_>>();
            (target, paths)
        };
        // A live session with neither worktree nor cwd is still live: it simply
        // belongs to no registered workspace.
        let Some(target_path) = target_path else {
            return Ok((false, None, BTreeMap::new()));
        };
        let Some(target_path) = target_path else {
            return Ok((true, None, BTreeMap::new()));
        };
        let registered = self
            .with_db(move |db| {
                use thegn_core::store::WorkspaceStore;
                Ok(db
                    .workspaces()?
                    .into_iter()
                    .map(|row| row.repo_path)
                    .filter(|root| {
                        std::path::Path::new(&target_path).starts_with(std::path::Path::new(root))
                    })
                    .max_by_key(|root| root.len()))
            })
            .await?;
        let Some(root) = registered else {
            return Ok((true, None, BTreeMap::new()));
        };
        let roster = sessions
            .into_iter()
            .filter(|(_, path)| std::path::Path::new(path).starts_with(std::path::Path::new(&root)))
            .map(|(id, _)| (id, root.clone()))
            .collect();
        Ok((true, Some(root), roster))
    }

    /// Drop shared-layout authority for every session that has left the live
    /// table. Keep the session-table lock through both map sweeps so a new
    /// session cannot be admitted between the membership snapshot and retain.
    /// Return true when this call addressed an ended session that had layout
    /// state, allowing its caller to return the binding's expired response.
    async fn sweep_ended_layouts(&self, addressed: &str) -> bool {
        let sessions = self.sessions.lock().await;
        let addressed_live = sessions.contains_key(addressed);
        let addressed_had_state = !addressed_live
            && (self
                .shared_layouts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(addressed)
                || self
                    .layout_owners
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .keys()
                    .any(|(session, _)| session == addressed));
        let keep = |session: &str| sessions.contains_key(session);
        self.shared_layouts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|session, _| keep(session));
        self.layout_owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(session, _), _| keep(session));
        self.layout_admissions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(session, _), _| keep(session));
        addressed_had_state
    }

    fn layout_admitted(&self, ctx: &thegn_svc::control::auth::AuthCtx, session: &str) -> bool {
        Self::layout_admin(ctx)
            || self
                .layout_owners
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|((bound_session, _), owner)| {
                    bound_session == session && owner == &ctx.pairing_id
                })
    }

    fn layout_owner_error() -> ControlError {
        ControlError::NoScope {
            need: thegn_core::control::Scope::Write,
        }
    }

    fn check_initial_layout_update(update: &LayoutUpdate, epoch: &str) -> ControlResult<()> {
        if update.expected_epoch != epoch || update.expected_sequence != 0 {
            return Err(ControlError::Conflict(
                "shared layout update is stale; read the current epoch and sequence".into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn admit_layout(
        &self,
        ctx: &thegn_svc::control::auth::AuthCtx,
        client_id: &str,
        session: &str,
    ) -> ControlResult<u64> {
        ctx.require(thegn_core::control::Scope::Write)?;
        if self.sweep_ended_layouts(session).await {
            return Err(Self::layout_error(LayoutError::Expired));
        }
        let (live, _, _) = self.live_layout_context(session).await?;
        if !live {
            return Err(Self::not_found(session));
        }
        let mut owners = self
            .layout_owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (session.to_owned(), client_id.to_owned());
        if owners
            .get(&key)
            .is_some_and(|owner| owner != &ctx.pairing_id)
        {
            return Err(ControlError::Conflict(
                "client id is already admitted by another authenticated owner".into(),
            ));
        }
        owners.insert(key, ctx.pairing_id.clone());
        let admission_id =
            NEXT_LAYOUT_ADMISSION_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.layout_admissions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((session.to_owned(), client_id.to_owned()), admission_id);
        Ok(admission_id)
    }

    pub(crate) fn release_layout(
        &self,
        ctx: &thegn_svc::control::auth::AuthCtx,
        client_id: &str,
        session: &str,
        admission_id: u64,
    ) {
        let mut owners = self
            .layout_owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (session.to_owned(), client_id.to_owned());
        let mut admissions = self
            .layout_admissions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if owners
            .get(&key)
            .is_some_and(|owner| owner == &ctx.pairing_id)
            && admissions.get(&key) == Some(&admission_id)
        {
            owners.remove(&key);
            admissions.remove(&key);
        }
    }

    async fn shared_layout_read(
        &self,
        ctx: &thegn_svc::control::auth::AuthCtx,
        session: &str,
    ) -> ControlResult<LayoutSnapshot> {
        ctx.require(thegn_core::control::Scope::Read)?;
        if self.sweep_ended_layouts(session).await {
            return Err(Self::layout_error(LayoutError::Expired));
        }
        if !self.layout_admitted(ctx, session) {
            return Err(Self::layout_owner_error());
        }
        let (live, workspace, roster) = self.live_layout_context(session).await?;
        let mut layouts = self
            .shared_layouts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !layouts.contains_key(session) {
            let root = workspace.clone().ok_or_else(|| {
                if live {
                    ControlError::FailedPrecondition(
                        "session is not inside a registered workspace".into(),
                    )
                } else {
                    Self::not_found(session)
                }
            })?;
            let seed = LayoutSeed {
                session_id: session.to_owned(),
                workspace: root.clone(),
                panes: vec![session.to_owned()],
            };
            let snapshot =
                shared_layout::resolve(seed, &ctx.pairing_id, &self.daemon_id, &root, &roster)
                    .map_err(Self::layout_error)?;
            layouts.insert(session.to_owned(), snapshot);
        }
        let snapshot = layouts.get(session).ok_or_else(|| {
            ControlError::Internal(anyhow::anyhow!(
                "layout authority entry disappeared while locked"
            ))
        })?;
        shared_layout::read(
            snapshot,
            &ctx.pairing_id,
            Self::layout_admin(ctx),
            live,
            workspace.as_deref(),
        )
        .map_err(Self::layout_error)
    }

    async fn shared_layout_write(
        &self,
        ctx: &thegn_svc::control::auth::AuthCtx,
        update: LayoutUpdate,
    ) -> ControlResult<LayoutSnapshot> {
        ctx.require(thegn_core::control::Scope::Write)?;
        if self.sweep_ended_layouts(&update.session_id).await {
            return Err(Self::layout_error(LayoutError::Expired));
        }
        if !self.layout_admitted(ctx, &update.session_id) {
            return Err(Self::layout_owner_error());
        }
        let (live, workspace, roster) = self.live_layout_context(&update.session_id).await?;
        let mut layouts = self
            .shared_layouts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !layouts.contains_key(&update.session_id) {
            // Do not materialize a new snapshot for an update from an older
            // daemon epoch (or a nonzero sequence). A failed stale write must
            // leave the authority map unchanged.
            Self::check_initial_layout_update(&update, &self.daemon_id)?;
            let root = workspace.clone().ok_or_else(|| {
                if live {
                    ControlError::FailedPrecondition(
                        "session is not inside a registered workspace".into(),
                    )
                } else {
                    Self::not_found(&update.session_id)
                }
            })?;
            let seed = LayoutSeed {
                session_id: update.session_id.clone(),
                workspace: root.clone(),
                panes: vec![update.session_id.clone()],
            };
            let snapshot =
                shared_layout::resolve(seed, &ctx.pairing_id, &self.daemon_id, &root, &roster)
                    .map_err(Self::layout_error)?;
            layouts.insert(update.session_id.clone(), snapshot);
        }
        let snapshot = layouts.get(&update.session_id).cloned().ok_or_else(|| {
            ControlError::Internal(anyhow::anyhow!(
                "layout authority entry disappeared while locked"
            ))
        })?;
        let updated = shared_layout::apply(
            snapshot,
            update,
            &ctx.pairing_id,
            Self::layout_admin(ctx),
            live,
            workspace.as_deref(),
            &roster,
        )
        .map_err(Self::layout_error)?;
        layouts.insert(updated.binding.session_id.clone(), updated.clone());
        Ok(updated)
    }

    async fn wait_for_injected_input(&self, session: &str) {
        let held_since = std::time::Instant::now();
        let mut held = false;
        loop {
            let remaining = {
                let sessions = self.sessions.lock().await;
                sessions.get(session).and_then(|entry| {
                    entry.draft.hold_remaining(
                        held_since,
                        std::time::Instant::now(),
                        &input_hold_config(&self.config.daemon),
                    )
                })
            };
            let Some(wait) = remaining else {
                return;
            };
            if !held {
                tracing::info!(
                    target: "thegn::daemon",
                    session,
                    "held injected input while the user was typing a draft"
                );
                held = true;
            }
            tokio::time::sleep(wait).await;
        }
    }

    async fn send_input_unheld(&self, session: &str, bytes: Vec<u8>) -> ControlResult<()> {
        // User input to an adopted pane, or any other non-Lead caller, takes
        // the session over so a Lead may no longer type into it.
        if let Some(entry) = self.sessions.lock().await.get_mut(session)
            && entry.lead_opener.take().is_some()
        {
            tracing::info!(target: "thegn::daemon", session, "non-Lead input: Lead input to this session is now refused");
        }
        let tx = self.live_tx(session).await?;
        tx.send(SessionMsg::Stdin(bytes))
            .await
            .map_err(|_| Self::not_found(session))
    }

    /// The endpoint to export to sessions; empty when none is bound.
    pub(crate) fn endpoint(&self) -> String {
        self.endpoint
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Publish (or, with an empty string, withdraw) the endpoint sessions are
    /// told about.
    pub(crate) fn set_endpoint(&self, endpoint: String) {
        *self
            .endpoint
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = endpoint;
    }

    /// Protect a retry reservation from the stale-spawning reaper. Construct
    /// before changing the row to `spawning`; dropping the guard releases it
    /// on every success, failure, and early-return path.
    pub(crate) fn track_spawning_relaunch(&self, row_id: i64) -> SpawningRelaunchGuard {
        *self
            .spawning_relaunches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(row_id)
            .or_insert(0) += 1;
        SpawningRelaunchGuard {
            ids: self.spawning_relaunches.clone(),
            row_id,
        }
    }

    /// Stop admitting sessions, terminate the snapshot of all live actors and
    /// join their receipts. Safe to call from RPC and from daemon signal/idle
    /// shutdown paths; repeated calls are idempotent.
    pub(crate) async fn shutdown_sessions(&self) {
        self.shutdown_sessions_within(SHUTDOWN_DRAIN_DEADLINE).await;
    }

    async fn shutdown_sessions_within(&self, drain_deadline: std::time::Duration) {
        let _shutdown = self.shutdown_serial.lock().await;
        self.accepting
            .store(false, std::sync::atomic::Ordering::Release);
        self.seatbelt_log.shutdown().await;
        self.shares.shutdown(&self.db).await;
        // Registration holds this lock across session publication and task
        // insertion, so the shutdown snapshot cannot miss an in-flight actor.
        let mut registered_tasks = self.actor_tasks.lock().await;
        let sessions = self.sessions.lock().await;
        let ids = sessions.keys().cloned().collect::<Vec<_>>();
        let n = ids.len();
        self.lifecycle.sessions(n);
        tracing::info!(target: "thegn::daemon", live = n, ids = ?ids, "daemon stopping; these session ids become unknown to the next daemon");
        let senders = sessions
            .values()
            .map(|entry| entry.msg_tx.clone())
            .collect::<Vec<_>>();
        drop(sessions);
        let mut tasks = std::mem::take(&mut *registered_tasks);
        drop(registered_tasks);
        let deadline = tokio::time::Instant::now() + drain_deadline;
        let drain = tokio::time::timeout_at(deadline, async {
            for tx in senders {
                if let Err(error) = tx.send(SessionMsg::Kill).await {
                    tracing::debug!(%error, "could not send session shutdown message");
                }
            }
            // Actor receipts are the completion notification for session
            // teardown. Joining them avoids polling the session map while
            // preserving the drain deadline for actors that do not exit.
            while let Some(task) = tasks.last_mut() {
                if let Err(error) = task.await {
                    tracing::debug!(%error, "session actor task ended during shutdown");
                }
                tasks
                    .pop()
                    .expect("the awaited actor handle remains in the vector");
            }
        })
        .await;
        if drain.is_err() {
            let mut late_tasks = std::mem::take(&mut *self.actor_tasks.lock().await);
            tasks.append(&mut late_tasks);
            let session_ids = self
                .sessions
                .lock()
                .await
                .keys()
                .cloned()
                .collect::<Vec<_>>();
            tracing::warn!(
                ?session_ids,
                "session shutdown drain deadline expired; aborting remaining actors"
            );
            let owned = self
                .sessions
                .lock()
                .await
                .iter()
                .filter_map(|(id, entry)| entry.process.clone().map(|owner| (id.clone(), owner)))
                .collect::<Vec<_>>();
            let mut unreaped_ids = owned
                .iter()
                .map(|(id, _)| id.clone())
                .collect::<std::collections::HashSet<_>>();
            let reap = async {
                let mut tasks = tokio::task::JoinSet::new();
                for (id, owner) in owned {
                    tasks.spawn(async move {
                        let code = owner.terminate_and_reap_off_runtime().await;
                        (id, code)
                    });
                }
                while let Some(result) = tasks.join_next().await {
                    match result {
                        Ok((id, Some(_))) => {
                            unreaped_ids.remove(&id);
                        }
                        Ok((id, None)) => {
                            tracing::warn!(session_id = %id, "session process group was not reaped");
                        }
                        Err(error) => {
                            tracing::warn!(%error, "session process reap task failed");
                        }
                    }
                }
            };
            if tokio::time::timeout(SHUTDOWN_REAP_DEADLINE, reap)
                .await
                .is_err()
            {
                tracing::warn!(
                    session_ids = ?unreaped_ids,
                    "session process reap deadline expired"
                );
            }
            let task_ids = tasks
                .iter()
                .map(tokio::task::JoinHandle::id)
                .collect::<Vec<_>>();
            for task in &tasks {
                task.abort();
            }
            let abort_join_deadline = tokio::time::Instant::now() + SHUTDOWN_ABORT_JOIN_DEADLINE;
            let mut still_running = Vec::new();
            for index in 0..tasks.len() {
                match tokio::time::timeout_at(abort_join_deadline, &mut tasks[index]).await {
                    Ok(Err(error)) if error.is_cancelled() => {}
                    Ok(Err(error)) => {
                        tracing::debug!(%error, task_id = ?task_ids[index], "session actor task ended during abort join");
                    }
                    Ok(Ok(())) => {
                        tracing::debug!(task_id = ?task_ids[index], "session actor task completed during abort join");
                    }
                    Err(_) => {
                        still_running.extend(
                            tasks[index..]
                                .iter()
                                .filter(|task| !task.is_finished())
                                .map(tokio::task::JoinHandle::id),
                        );
                        break;
                    }
                }
            }
            if !still_running.is_empty() {
                tracing::warn!(
                    ?still_running,
                    "session actor tasks remained after abort-join deadline"
                );
            }
            self.sessions.lock().await.clear();
        }
        let (residual_ids, residual) = {
            let sessions = self.sessions.lock().await;
            (
                sessions.keys().cloned().collect::<Vec<_>>(),
                sessions
                    .iter()
                    .filter_map(|(id, entry)| {
                        entry.process.clone().map(|owner| (id.clone(), owner))
                    })
                    .collect::<Vec<_>>(),
            )
        };
        if !residual_ids.is_empty() {
            tracing::warn!(
                ?residual_ids,
                "session actors exited with live entries; reaping residual processes"
            );
            if !residual.is_empty() {
                let reap = async {
                    let mut tasks = tokio::task::JoinSet::new();
                    for (id, owner) in residual {
                        tasks.spawn(async move {
                            let code = owner.terminate_and_reap_off_runtime().await;
                            (id, code)
                        });
                    }
                    while let Some(result) = tasks.join_next().await {
                        match result {
                            Ok((id, Some(_))) => {
                                tracing::debug!(session_id = %id, "residual session process reaped")
                            }
                            Ok((id, None)) => {
                                tracing::warn!(session_id = %id, "residual session process was not reaped")
                            }
                            Err(error) => {
                                tracing::warn!(%error, "residual session process reap task failed")
                            }
                        }
                    }
                };
                if tokio::time::timeout(SHUTDOWN_REAP_DEADLINE, reap)
                    .await
                    .is_err()
                {
                    tracing::warn!("residual session process reap deadline expired");
                }
            }
            if !self.sessions.lock().await.is_empty() {
                tracing::warn!("clearing residual session entries after process reap");
                self.sessions.lock().await.clear();
            }
        }
    }
}

/// The injected-send hold delays from `[daemon]`, each clamped to its schema
/// maximum. The quiet period starts at the last key and may exceed the cap;
/// only the cap is measured from the send and bounds how long it waits.
fn input_hold_config(
    daemon: &thegn_core::config::DaemonConfig,
) -> thegn_core::input_hold::HoldConfig {
    thegn_core::input_hold::HoldConfig {
        quiet: std::time::Duration::from_secs(
            daemon
                .input_hold_quiet_secs
                .min(thegn_core::time_policy::MAX_DURATION_SECS),
        ),
        cap: std::time::Duration::from_secs(
            daemon
                .input_hold_cap_secs
                .min(thegn_core::input_hold::MAX_CAP_SECS),
        ),
    }
}

/// Dispatch rows with a retry reservation being opened in this daemon, each
/// with the number of live `SpawningRelaunchGuard`s protecting it. Two retry
/// tasks for one row (an old run whose fenced CAS will lose, and the newer run
/// that wins) can overlap; the row stays protected until the last guard drops.
pub(crate) type SpawningRelaunches = Arc<Mutex<HashMap<i64, usize>>>;

pub(crate) struct SpawningRelaunchGuard {
    ids: SpawningRelaunches,
    row_id: i64,
}

impl Drop for SpawningRelaunchGuard {
    fn drop(&mut self) {
        let mut ids = self
            .ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(count) = ids.get_mut(&self.row_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                ids.remove(&self.row_id);
            }
        }
    }
}

/// Turn [`OpenSpec::program`] into an ordinary raw launch the daemon chose.
///
/// `exe` is the daemon's own executable. Refused, never repaired: a spec that
/// names both a program and an `argv` or agent is ambiguous, and an
/// environment key outside [`thegn_svc::control::SESSION_PROGRAM_ENV_ALLOWLIST`]
/// is not the client's to set on a program it did not choose.
pub(crate) fn resolve_program(
    mut spec: OpenSpec,
    exe: Option<std::path::PathBuf>,
) -> ControlResult<OpenSpec> {
    use thegn_svc::control::{SESSION_PROGRAM_ENV_ALLOWLIST, SessionProgram};
    let Some(program) = spec.program.take() else {
        return Ok(spec);
    };
    if !spec.argv.is_empty() || spec.agent.is_some() {
        return Err(ControlError::InvalidArgument(
            "`program` is exclusive of `argv` and `agent`".into(),
        ));
    }
    if let Some((key, _)) = spec
        .env
        .iter()
        .find(|(key, _)| !SESSION_PROGRAM_ENV_ALLOWLIST.contains(&key.as_str()))
    {
        return Err(ControlError::InvalidArgument(format!(
            "environment variable {key} may not be set on a daemon-chosen program (allowed: {})",
            SESSION_PROGRAM_ENV_ALLOWLIST.join(", ")
        )));
    }
    match program {
        SessionProgram::Tui => {
            let exe = exe.ok_or_else(|| {
                ControlError::Unavailable("the daemon cannot locate its own executable".into())
            })?;
            spec.argv = vec![exe.to_string_lossy().into_owned()];
        }
    }
    Ok(spec)
}

/// The identity a daemon session exports to its child: its own session id
/// and the control endpoint — enough for an agent in the pane to address
/// itself (`thegn session snapshot --session $THEGN_SESSION_ID`) or its
/// siblings. Caller-supplied pairs win over these only for unrelated keys;
/// these two are the daemon's to set.
pub(crate) fn session_identity_env(
    id: &str,
    endpoint: &str,
    env: &[(String, String)],
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = env
        .iter()
        .filter(|(k, _)| {
            k != "THEGN_SESSION_ID"
                && k != "THEGN_CONTROL_SOCKET"
                && k != thegn_core::env_contract::CONTRACT_ENV
                && k != super::stage_launch::STAGE_LAUNCH_ENV
                && k != super::stage_launch::STAGE_RUN_GEN_ENV
                && k != thegn_core::pipeline_launch_digest::STAGE_CONFIG_DIGEST_ENV
        })
        .cloned()
        .collect();
    out.push(("THEGN_SESSION_ID".into(), id.to_string()));
    out.push((
        thegn_core::env_contract::CONTRACT_ENV.into(),
        thegn_core::env_contract::CONTRACT_VERSION.into(),
    ));
    // An unbound endpoint is not exported: a session must never be handed a
    // path nothing listens on (a `thegn` there would conclude the daemon is
    // gone and start a second one).
    if !endpoint.is_empty() {
        out.push(("THEGN_CONTROL_SOCKET".into(), endpoint.to_string()));
    }
    out
}

/// Registry confinement with an exact opaque-id fast path. Remote worktree ids
/// are meaningful only to their location adapter, so canonicalization is
/// reserved for aliases of rows explicitly marked local.
fn registered_worktree_matches<F>(
    rows: &[thegn_core::models::WorktreeRow],
    requested: &str,
    canonicalize: F,
) -> bool
where
    F: Fn(&str) -> std::path::PathBuf,
{
    if rows.iter().any(|row| row.worktree == requested) {
        return true;
    }
    let want = canonicalize(requested);
    rows.iter()
        .filter(|row| {
            let location = row.location.trim();
            location.is_empty() || location == "local"
        })
        .any(|row| canonicalize(&row.worktree) == want)
}

/// Resolve only a registered local worktree before a control-plane operation
/// invokes host Git. Exact remote identifiers remain opaque even if they happen
/// to name a path that exists on this host.
fn registered_local_worktree<F>(
    rows: &[thegn_core::models::WorktreeRow],
    requested: &str,
    canonicalize: F,
) -> Option<String>
where
    F: Fn(&str) -> std::path::PathBuf,
{
    if let Some(row) = rows.iter().find(|row| row.worktree == requested) {
        let location = row.location.trim();
        return (location.is_empty() || location == "local").then(|| row.worktree.clone());
    }
    let want = canonicalize(requested);
    rows.iter()
        .filter(|row| {
            let location = row.location.trim();
            location.is_empty() || location == "local"
        })
        .find(|row| canonicalize(&row.worktree) == want)
        .map(|row| row.worktree.clone())
}

/// Branches a `worktrees.create` has claimed but not finished creating. The
/// create no longer runs under the DB mutex, so this is what keeps two
/// concurrent creates of the same name apart: the second sees the first's
/// claim and dedupes to `-1`. Anything that slips past (a create from another
/// process) still fails cleanly in `git worktree add`, which refuses an
/// existing branch or destination without rolling back someone else's path.
static CREATES_IN_FLIGHT: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<(std::path::PathBuf, String)>>,
> = std::sync::LazyLock::new(Default::default);

/// RAII claim on a `(repo, branch)` pair; released on drop, so every error
/// path and a cancelled request frees it.
struct CreateReservation(std::path::PathBuf, String);

impl CreateReservation {
    fn claim(
        root: &std::path::Path,
        seed: &str,
        taken: &thegn_core::worktree::BranchSet,
    ) -> (String, Self) {
        // best-effort: a poisoned set only holds names, so keep using it
        let mut held = CREATES_IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
        // Same nesting rule as `BranchSet::taken` (`a` vs `a/x` conflict), applied
        // to this repo's in-flight claims.
        let in_flight = thegn_core::worktree::BranchSet::from_names(
            held.iter()
                .filter(|(r, _)| r == root)
                .map(|(_, b)| b.clone()),
        );
        let mut branch = seed.to_string();
        let mut n = 0;
        while taken.taken(&branch) || in_flight.taken(&branch) {
            n += 1;
            branch = format!("{seed}-{n}");
        }
        held.insert((root.to_path_buf(), branch.clone()));
        (branch.clone(), Self(root.to_path_buf(), branch))
    }
}

impl Drop for CreateReservation {
    fn drop(&mut self) {
        let mut held = CREATES_IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
        held.remove(&(std::mem::take(&mut self.0), std::mem::take(&mut self.1)));
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(d.as_millis()))
        .unwrap_or(0)
}

/// The wire word for an agent state — the same vocabulary `wait --until` takes
/// and `EventFrame::Activity` carries.
fn state_label(s: PaneAgentState) -> &'static str {
    match s {
        PaneAgentState::Blocked => "blocked",
        PaneAgentState::Working => "working",
        PaneAgentState::Done => "done",
        PaneAgentState::Idle => "idle",
    }
}

/// Whether an observed state satisfies a waited-for one.
///
/// `Idle` is deliberately loose — it means **"not working"**, so it is
/// satisfied by `done` as well, and it additionally requires that the session
/// has been busy at least once. Without that, `wait --until idle` on a
/// just-spawned agent would return instantly (a session that has never worked
/// is, literally, idle), which is never what a supervisor meant by "wait until
/// it finishes".
fn satisfied(p: &ProbeReply, want: PaneAgentState) -> bool {
    match want {
        PaneAgentState::Idle => {
            p.ever_busy && matches!(p.state, PaneAgentState::Idle | PaneAgentState::Done)
        }
        w => p.state == w,
    }
}

/// `satisfied` against a state word off the event feed. A *transition* into
/// `done`/`idle` can only be reached from `active`, so the "has been busy"
/// requirement is already implied here.
fn event_satisfies(observed: &str, want: PaneAgentState) -> bool {
    match want {
        PaneAgentState::Idle => matches!(observed, "idle" | "done"),
        w => observed == state_label(w),
    }
}

/// Ask a live actor what it is doing right now. `None` when the actor is gone.
async fn probe(tx: &mpsc::Sender<SessionMsg>) -> Option<ProbeReply> {
    let (reply_tx, reply_rx) = oneshot::channel();
    tx.send(SessionMsg::Probe { reply: reply_tx }).await.ok()?;
    reply_rx.await.ok()
}

/// Block on the event feed until `session` reaches `want` (or ends).
async fn await_state(
    svc: &DaemonService,
    rx: &mut broadcast::Receiver<Arc<EventFrame>>,
    session: &str,
    want: PaneAgentState,
    label: &'static str,
    exit_result: Option<Arc<std::sync::Mutex<Option<Option<i32>>>>>,
) -> WaitOutcome {
    let exited = |code: Option<i32>| WaitOutcome {
        matched: true,
        condition: "exited".into(),
        exit_code: code,
    };
    loop {
        match rx.recv().await {
            Ok(frame) => match &*frame {
                EventFrame::Activity { json } => {
                    if let Ok(ev) = serde_json::from_str::<SessionActivityEvent>(json)
                        && ev.session == session
                        && event_satisfies(&ev.state, want)
                    {
                        return WaitOutcome {
                            matched: true,
                            condition: label.into(),
                            exit_code: None,
                        };
                    }
                }
                // An agent that exits has stopped working, so every state wait
                // resolves — as `exited`, so the caller can tell the difference.
                EventFrame::SessionExit { session: s, code } if s == session => {
                    return exited(*code);
                }
                _ => {}
            },
            // A lagging receiver skipped frames, possibly including this
            // session's last transition or its exit. A corpse produces no
            // further frame, so re-run the level checks now rather than wait
            // for one (THE-3646).
            Err(broadcast::error::RecvError::Lagged(_)) => {
                if let Some(out) = exit_result
                    .as_deref()
                    .and_then(DaemonService::retained_exit)
                {
                    return out;
                }
                if let Some(out) = svc.exit_level_check(session).await {
                    return out;
                }
                if let Lookup::Live(tx) = svc.lookup(session).await
                    && let Some(p) = probe(&tx).await
                    && satisfied(&p, want)
                {
                    return WaitOutcome {
                        matched: true,
                        condition: label.into(),
                        exit_code: None,
                    };
                }
            }
            Err(broadcast::error::RecvError::Closed) => return exited(None),
        }
    }
}

/// Bound a wait on the caller's deadline. A negative or absent `timeout_ms`
/// waits forever, matching the `Exited` arm's long-standing behaviour.
async fn with_timeout(
    feed: impl std::future::Future<Output = WaitOutcome>,
    timeout_ms: Option<i64>,
    label: &'static str,
) -> WaitOutcome {
    match timeout_ms {
        Some(ms) if ms >= 0 => {
            tokio::time::timeout(std::time::Duration::from_millis(ms as u64), feed)
                .await
                .unwrap_or(WaitOutcome {
                    matched: false,
                    condition: label.into(),
                    exit_code: None,
                })
        }
        _ => feed.await,
    }
}

pub(crate) fn fresh_id() -> String {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).expect("csprng for session id");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Map a folder-assignment failure onto the control taxonomy by downcasting the
/// typed `crate::cmd::wt::FolderAssignError`; anything untyped is internal.
fn map_folder_assign_error(error: anyhow::Error) -> ControlError {
    use crate::cmd::wt::FolderAssignError;
    match error.downcast_ref::<FolderAssignError>() {
        Some(FolderAssignError::NotFound(m)) => ControlError::NotFound(m.clone()),
        Some(FolderAssignError::NotWorktree(m) | FolderAssignError::InvalidName(m)) => {
            ControlError::InvalidArgument(m.clone())
        }
        Some(FolderAssignError::RepoMismatch(m)) => ControlError::FailedPrecondition(m.clone()),
        Some(FolderAssignError::Conflict(m)) => ControlError::Conflict(m.clone()),
        None => {
            if error
                .downcast_ref::<thegn_core::store::WorkspaceTombstonedError>()
                .is_some()
            {
                ControlError::FailedPrecondition(error.to_string())
            } else {
                ControlError::Internal(error)
            }
        }
    }
}

#[derive(Debug)]
enum DispatchStatusError {
    NotFound(i64),
    UnknownStatus,
}

impl std::fmt::Display for DispatchStatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "no dispatch with id {id}"),
            Self::UnknownStatus => f.write_str("unknown is not a writable dispatch status"),
        }
    }
}

impl std::error::Error for DispatchStatusError {}

fn dispatch_set_status_with_proof(
    db: &Db,
    id: i64,
    status: thegn_core::issue::AgentDispatchStatus,
    proof: thegn_core::db::LeadProof<'_>,
) -> anyhow::Result<()> {
    use thegn_core::store::NotificationStore;

    // Snapshot the done gate's evidence before the row read and the gate, so
    // the final write can refuse a row that changed in between. A fence is
    // taken for every Done, even a row already Done or an illegal transition
    // where the gate never runs: the transition check still fires first and the
    // idempotent Done->Done write only gains a column compare. A missing row
    // refuses rather than falling through to an unfenced write.
    let fence = if status == thegn_core::issue::AgentDispatchStatus::Done {
        Some(
            db.done_fence(id)?
                .ok_or_else(|| anyhow::Error::new(DispatchStatusError::NotFound(id)))?,
        )
    } else {
        None
    };
    let row = db
        .get_dispatch(id)?
        .ok_or_else(|| anyhow::Error::new(DispatchStatusError::NotFound(id)))?;
    if status == thegn_core::issue::AgentDispatchStatus::Unknown {
        return Err(anyhow::Error::new(DispatchStatusError::UnknownStatus));
    }
    if status == thegn_core::issue::AgentDispatchStatus::Done
        && row.status != thegn_core::issue::AgentDispatchStatus::Done
        && thegn_core::db::set_status_transition_allowed(row.status, status)
    {
        db.check_dispatch_lead(id, proof)?;
        crate::cmd::dispatch::done_gate_bound(db, &row)?;
    }
    crate::cmd::dispatch::write_status(db, id, (row.status, status), fence.as_ref(), None, proof)
}

fn map_dispatch_status_error(error: anyhow::Error) -> ControlError {
    if let Some(status_error) = error.downcast_ref::<DispatchStatusError>() {
        return match status_error {
            DispatchStatusError::NotFound(id) => {
                ControlError::NotFound(format!("no dispatch with id {id}"))
            }
            DispatchStatusError::UnknownStatus => {
                ControlError::InvalidArgument(status_error.to_string())
            }
        };
    }
    if error
        .downcast_ref::<thegn_core::db::LeadLeaseConflict>()
        .is_some()
    {
        return ControlError::FailedPrecondition(error.to_string());
    }
    if error
        .downcast_ref::<thegn_core::db::LeaseInputError>()
        .is_some()
    {
        return ControlError::InvalidArgument(error.to_string());
    }
    if let Some(conflict) = error.downcast_ref::<thegn_core::db::DispatchTransitionConflict>() {
        return match conflict {
            thegn_core::db::DispatchTransitionConflict::Illegal { .. } => {
                ControlError::FailedPrecondition(error.to_string())
            }
            thegn_core::db::DispatchTransitionConflict::Stale { .. } => {
                ControlError::Conflict(error.to_string())
            }
        };
    }
    if error
        .downcast_ref::<thegn_core::db::DoneEvidenceChanged>()
        .is_some()
    {
        return ControlError::Conflict(error.to_string());
    }
    if let Some(refused) = error.downcast_ref::<crate::cmd::dispatch::DoneGateRefused>() {
        let id = refused.id;
        return ControlError::FailedPrecondition(format!(
            "missing_evidence: {error}\n(the control API has no force option; the override is CLI-only: `thegn dispatch set-status {id} done --force --why '<reason>'`)"
        ));
    }
    ControlError::Internal(error)
}

/// `with_db` errors with caller-actionable refusal kinds stay conflicts or
/// preconditions; other database details remain private internal failures.
fn map_with_db_error(error: anyhow::Error) -> ControlError {
    if error.downcast_ref::<MissingConfinedRoster>().is_some() {
        return ControlError::Conflict(error.to_string());
    }
    if error
        .downcast_ref::<thegn_core::db::ReportRunChanged>()
        .is_some()
    {
        return ControlError::FailedPrecondition(error.to_string());
    }
    ControlError::Internal(error)
}

/// Resolution errors can contain paths, SQL, or provider details. Keep the
/// public control error internal and expose a stable recovery hint only.
fn map_launch_resolution_error(error: anyhow::Error) -> ControlError {
    if let Some(name_error) = error.downcast_ref::<super::agent_open::AgentNameError>() {
        return ControlError::InvalidArgument(name_error.to_string());
    }
    ControlError::Internal(error.context("agent launch could not be resolved"))
}

/// Branch inventory for a creation door. Fails closed: when git cannot list
/// branches or worktrees, creating could pick a name that is already taken.
fn taken_or_refuse(root: &std::path::Path) -> Result<thegn_core::worktree::BranchSet, String> {
    thegn_core::worktree::BranchSet::load_checked(root)
}

/// The worker report door's DB work: verify the capability, then write the
/// report fenced to the run the token was minted for. `after_verify` runs
/// between those two steps so a test can republish inside the race window.
fn worker_report_in_db(
    db: &Db,
    id: i64,
    secret: &[u8; 32],
    text: &str,
    after_verify: &mut dyn FnMut(),
) -> anyhow::Result<Result<thegn_svc::control::DispatchReportReply, thegn_core::CapabilityRefusal>>
{
    let verified = db.verify_dispatch_capability(
        secret,
        id,
        thegn_core::CapabilityVerb::Report,
        thegn_core::util::now_ms(),
    )?;
    let grant = match verified {
        Ok(grant) => grant,
        Err(refusal) => return Ok(Err(refusal)),
    };
    after_verify();
    // Fence to the run the token was minted for, not whatever run is current
    // when the write happens.
    let Some(current) = db.dispatch_run_ref(id)? else {
        return Ok(Err(thegn_core::CapabilityRefusal::RowMissing));
    };
    let run = thegn_core::issue::DispatchRunRef {
        id,
        issue_id: current.issue_id,
        session_id: grant.session_id,
        run_gen: grant.run_gen,
    };
    let recorded = crate::cmd::dispatch::record_report_for_run(db, &run, text)?;
    Ok(Ok(thegn_svc::control::DispatchReportReply {
        id,
        bytes: recorded.validated.len(),
        pass_without_gate_evidence: recorded.ungated,
    }))
}

#[derive(Debug)]
struct DispatchIdentityRefused(String);

impl std::fmt::Display for DispatchIdentityRefused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for DispatchIdentityRefused {}

fn map_dispatch_put_error(error: anyhow::Error) -> ControlError {
    if error.downcast_ref::<DispatchIdentityRefused>().is_some() {
        return ControlError::InvalidArgument(error.to_string());
    }
    if error
        .downcast_ref::<thegn_core::db::ParentDispatchConflict>()
        .is_some()
    {
        return ControlError::FailedPrecondition(error.to_string());
    }
    if error
        .downcast_ref::<thegn_core::pipeline_report::DispatchTextRejected>()
        .is_some()
    {
        return ControlError::InvalidArgument(error.to_string());
    }
    if error
        .downcast_ref::<thegn_core::db::LeadLeaseConflict>()
        .is_some()
    {
        return ControlError::FailedPrecondition(error.to_string());
    }
    if error
        .downcast_ref::<thegn_core::db::LeaseInputError>()
        .is_some()
    {
        return ControlError::InvalidArgument(error.to_string());
    }
    ControlError::Internal(error)
}

enum BindAction {
    Proceed,
    Refuse(String),
}

fn bind_failure_action(row: i64, stage_launch: bool, outcome: Result<bool, String>) -> BindAction {
    match outcome {
        Ok(false) => BindAction::Proceed,
        Ok(true) => BindAction::Refuse(format!("dispatch row {row} is no longer launchable")),
        Err(error) if stage_launch => BindAction::Refuse(format!(
            "could not bind dispatch row {row} to the new worker: {error}"
        )),
        Err(_) => BindAction::Proceed,
    }
}

/// Record on dispatch row `row` what an exact resume of its current run needs:
/// the native session id, the backend name and the selected env name, never an
/// environment value. Best-effort: the worker is already running, and losing
/// this costs only the resume command after a daemon crash (THE-4640).
pub(super) fn persist_launch_identity(
    db: &Db,
    row: i64,
    native: Option<&str>,
    backend: Option<&str>,
) {
    let Some(native) = native else { return };
    let record = || -> anyhow::Result<()> {
        let (Some(run), Some(dispatch)) = (db.dispatch_run_ref(row)?, db.get_dispatch(row)?) else {
            return Ok(());
        };
        let worktree = &dispatch.worktree_path;
        let repo_root = db.repo_root_for(worktree)?.unwrap_or_default();
        let env = db.effective_env_checked(worktree, &repo_root)?;
        db.record_dispatch_launch(&run, native, backend, env.as_deref())?;
        Ok(())
    };
    if let Err(error) = record() {
        tracing::warn!(target: "thegn::dispatch", row, %error, "launch identity not recorded");
    }
}

fn dispatch_row_of(spec: &OpenSpec) -> Option<Result<i64, String>> {
    spec.env
        .iter()
        .find(|(key, _)| key == thegn_core::issue::DISPATCH_ROW_ENV)
        .map(|(_, value)| value.parse::<i64>().map_err(|error| error.to_string()))
}

/// Lead-confined native launches need a daemon-created dispatch row before
/// resolution or spawn. The row must own this agent/worktree pair. Initial
/// stage launches carry the triggering event as their origin and have not yet
/// recorded their automation rule; relaunches carry a `dispatch:` origin and
/// must agree with the rule already stored on the row.
fn validate_confined_agent_roster(db: &Db, spec: &OpenSpec) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let Some(agent) = spec.agent.as_ref() else {
        return Ok(());
    };
    let worktree =
        super::agent_open::spec_worktree(spec).context("confined native launch has no worktree")?;
    let origin = spec
        .automation_origin
        .as_ref()
        .context("confined native launch has no daemon roster binding")?;
    let env_row = dispatch_row_of(spec)
        .context("confined native launch has no daemon roster binding")?
        .map_err(|error| anyhow::anyhow!("invalid dispatch row: {error}"))?;
    anyhow::ensure!(
        thegn_core::lead_confine::is_lead_rule_id(&origin.rule_id),
        "confined native launch origin is not a Lead rule"
    );
    let dispatch = db.get_dispatch(env_row)?.ok_or(MissingConfinedRoster)?;
    anyhow::ensure!(
        dispatch.agent_name == agent.agent.trim() && dispatch.worktree_path == worktree,
        "confined native launch roster row does not own this agent and worktree"
    );
    let (_, automation_rule) = db.dispatch_automation(env_row)?;
    match automation_rule.as_deref() {
        Some(rule) => anyhow::ensure!(
            rule == origin.rule_id.as_str(),
            "confined native launch origin does not match its roster rule"
        ),
        None => anyhow::ensure!(
            dispatch.stage.is_some()
                && dispatch.status == thegn_core::issue::AgentDispatchStatus::Queued,
            "confined native launch roster row has no recorded automation rule"
        ),
    }
    Ok(())
}

#[derive(Debug)]
struct MissingConfinedRoster;

impl std::fmt::Display for MissingConfinedRoster {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("confined native launch roster row is unavailable")
    }
}

impl std::error::Error for MissingConfinedRoster {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundRowKind {
    Stage,
    Tracker,
    Missing,
    Unknown,
}

/// The daemon trusts the dispatch row over the client stage flag; an unreadable
/// row falls back to the client flag so tracker launches stay best-effort when
/// the database is down.
fn effective_stage_launch(client_stage: bool, kind: BoundRowKind) -> bool {
    client_stage || matches!(kind, BoundRowKind::Stage | BoundRowKind::Missing)
}

fn classify_bound_row(
    read: anyhow::Result<Option<thegn_core::issue::AgentDispatch>>,
) -> BoundRowKind {
    match read {
        Ok(Some(dispatch)) if dispatch.stage.is_some() => BoundRowKind::Stage,
        Ok(Some(_)) => BoundRowKind::Tracker,
        Ok(None) => BoundRowKind::Missing,
        Err(_) => BoundRowKind::Unknown,
    }
}

/// The refusal a Lead-confined spawn gets while automations are paused.
pub(crate) const PAUSED_SPAWN_REFUSAL: &str =
    "automations are paused; the Lead can read but not spawn";

impl DaemonService {
    /// `FailedPrecondition` while `automations.pause` is on (b155 6f): a
    /// Lead-confined `sessions.open` / `dispatches.put` is refused.
    pub(crate) async fn refuse_while_paused(&self) -> ControlResult<()> {
        let paused = self
            .with_db(|db| Ok(thegn_core::automation_control::paused_strict(db).unwrap_or(true)))
            .await?;
        if paused {
            Err(ControlError::FailedPrecondition(
                PAUSED_SPAWN_REFUSAL.into(),
            ))
        } else {
            Ok(())
        }
    }

    /// Run `f` against the shared DB on a blocking thread.
    pub(crate) async fn with_db<T, F>(&self, f: F) -> ControlResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Db) -> anyhow::Result<T> + Send + 'static,
    {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || {
            let db = db.lock().expect("daemon db lock");
            f(&db)
        })
        .await
        .map_err(|e| ControlError::Internal(anyhow::anyhow!("db task join: {e}")))?
        .map_err(map_with_db_error)
    }

    async fn entry_tx(&self, session: &str) -> ControlResult<mpsc::Sender<SessionMsg>> {
        self.sessions
            .lock()
            .await
            .get(session)
            .map(|e| e.msg_tx.clone())
            .ok_or_else(|| ControlError::NotFound(format!("session {session}")))
    }

    /// Resolve a session id to a live actor, a readable corpse, or nothing.
    ///
    /// Checks the live table first: the actor buries its tombstone *before* it
    /// removes itself from `sessions`, so during the handover a session is
    /// briefly in both maps and "live" is the fresher answer.
    pub(crate) async fn lookup(&self, session: &str) -> Lookup {
        if let Some(tx) = self
            .sessions
            .lock()
            .await
            .get(session)
            .map(|e| e.msg_tx.clone())
        {
            return Lookup::Live(tx);
        }
        match self.tombs.lock().await.get(session, now_ms()) {
            Some(t) => Lookup::Dead(Box::new(t.clone())),
            None => Lookup::Unknown,
        }
    }

    /// A dead session's tombstone, read under the tombs lock — the
    /// transport-retry observer's whole view of an exited session (final
    /// screen, geometry, and who was attached at death) in one lock-scope
    /// read. `None` while the session is live (nothing to retry), unknown, or
    /// reaped past the TTL.
    pub(crate) async fn tombstone(&self, id: &str) -> Option<Tombstone> {
        self.tombs.lock().await.get(id, now_ms()).cloned()
    }

    /// A sender retained across actor teardown can fail after the tombstone
    /// exists. Preserve the exited-session conflict that a fresh attach gets,
    /// falling back to not-found only after the tombstone expires.
    async fn closed_session_error(&self, session: &str) -> ControlError {
        self.tombstone(session)
            .await
            .map(|t| {
                ControlError::Conflict(format!("session {session} exited (code {:?})", t.exit_code))
            })
            .unwrap_or_else(|| Self::not_found(session))
    }

    pub(crate) fn not_found(session: &str) -> ControlError {
        ControlError::NotFound(format!("session {session}"))
    }

    /// The mailbox of a session that must be *alive* — writing to, resizing or
    /// attaching to a corpse is a conflict, not a 404: the id is real, the
    /// session simply ended, and saying so is more useful than "no such thing".
    async fn live_tx(&self, session: &str) -> ControlResult<mpsc::Sender<SessionMsg>> {
        match self.lookup(session).await {
            Lookup::Live(tx) => Ok(tx),
            Lookup::Dead(t) => Err(ControlError::Conflict(format!(
                "session {session} exited (code {:?})",
                t.exit_code
            ))),
            Lookup::Unknown => Err(Self::not_found(session)),
        }
    }

    /// The outcome every wait condition collapses to once the session is dead.
    /// Uniform on purpose: no condition ever hangs on a corpse, and the caller
    /// tells "the agent finished its turn" from "the agent died" by reading
    /// `condition`.
    fn exited_outcome(t: &Tombstone) -> WaitOutcome {
        WaitOutcome {
            matched: true,
            condition: "exited".into(),
            exit_code: t.exit_code,
        }
    }

    /// The `exited` outcome of a session that was live at a wait's lookup and
    /// has since gone: the actor buries its tombstone before it drops its
    /// mailbox or matchers, so the exit code is read from the graveyard.
    async fn exited_after_live(&self, session: &str) -> WaitOutcome {
        WaitOutcome {
            matched: true,
            condition: "exited".into(),
            exit_code: self
                .tombs
                .lock()
                .await
                .get(session, now_ms())
                .and_then(|t| t.exit_code),
        }
    }

    /// Wait for the exit frame after a live actor rejects or drops a request.
    /// The actor publishes this only after inserting its tombstone, so a
    /// mailbox handoff cannot resolve with a missing exit code.
    async fn exited_after_live_feed(
        &self,
        rx: &mut broadcast::Receiver<Arc<EventFrame>>,
        session: &str,
        exit_result: Option<Arc<std::sync::Mutex<Option<Option<i32>>>>>,
    ) -> WaitOutcome {
        loop {
            match rx.recv().await {
                Ok(frame) => {
                    if let EventFrame::SessionExit {
                        session: exited,
                        code,
                    } = &*frame
                        && exited == session
                    {
                        return WaitOutcome {
                            matched: true,
                            condition: "exited".into(),
                            exit_code: *code,
                        };
                    }
                }
                // A lag may have skipped this session's exit frame, and a
                // corpse sends no other. Check the retained result first so
                // an evicted tombstone does not lose the code, then
                // level-check (THE-3646).
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    if let Some(out) = exit_result.as_deref().and_then(Self::retained_exit) {
                        return out;
                    }
                    if let Some(out) = self.exit_level_check(session).await {
                        return out;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => {
                    return self.exited_after_live(session).await;
                }
            }
        }
    }

    /// Level check for "has `session` exited?", for a waiter whose event feed
    /// lagged and may have dropped the `SessionExit` edge (THE-3646).
    ///
    /// `Some` when the session is known to be over. The actor closes its
    /// mailbox, buries its tombstone, sends `SessionExit` and only then leaves
    /// the live table, so a dropped exit frame always has a tombstone behind
    /// it even while the entry still looks live: a closed mailbox plus a
    /// tombstone is a corpse. `None` means it is still running, or is tearing
    /// down but has not sent its exit frame yet, which the feed will deliver.
    async fn exit_level_check(&self, session: &str) -> Option<WaitOutcome> {
        match self.lookup(session).await {
            Lookup::Dead(t) => Some(Self::exited_outcome(&t)),
            Lookup::Live(tx) if tx.is_closed() => self
                .tombstone(session)
                .await
                .map(|t| Self::exited_outcome(&t)),
            Lookup::Live(_) => None,
            // Live when the wait began, now in neither map: the corpse already
            // outlived its TTL. Still over; the code is simply lost.
            Lookup::Unknown => Some(WaitOutcome {
                matched: true,
                condition: "exited".into(),
                exit_code: None,
            }),
        }
    }

    /// Retain the live entry's terminal result across feed lag and table
    /// removal. The actor fills this slot before publishing its exit frame.
    async fn exit_result_slot(
        &self,
        session: &str,
    ) -> Option<Arc<std::sync::Mutex<Option<Option<i32>>>>> {
        self.sessions
            .lock()
            .await
            .get(session)
            .map(|entry| Arc::clone(&entry.exit_result))
    }

    fn retained_exit(slot: &std::sync::Mutex<Option<Option<i32>>>) -> Option<WaitOutcome> {
        let code = *slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        code.map(Self::exited_outcome_from_code)
    }

    fn exited_outcome_from_code(code: Option<i32>) -> WaitOutcome {
        WaitOutcome {
            matched: true,
            condition: "exited".into(),
            exit_code: code,
        }
    }

    pub(crate) fn emit(&self, frame: EventFrame) {
        let _ = self.events.send(Arc::new(frame)); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
    }

    /// Open a relay lease for a now-idle session (the actor signaled the last
    /// subscriber left). Called from the daemon run loop's idle listener.
    /// `grace_ms == 0` opens an UNTIMED lease (`expires_at: None`) — the
    /// reaper's `plan_leases` skips those, so the session lives until it is
    /// explicitly killed or reattached (the never-reap default).
    pub(crate) async fn on_session_idle(&self, session: &str) {
        let daemon_id = self.daemon_id.clone();
        let sid = session.to_string();
        let expires = (self.grace_ms > 0).then(|| relay_expiry(now_ms(), self.grace_ms));
        let put = self
            .with_db(move |db| {
                // Replace any prior lease for this session (re-detach refreshes).
                db.release_session_leases(&sid)?;
                db.put_lease(&sid, &daemon_id, None, "relay", expires, now_ms())?;
                Ok(())
            })
            .await;
        if put.is_ok() {
            self.emit(EventFrame::Lease {
                session: session.to_string(),
                kind: LeaseEventKind::Opened,
                expires_at: expires,
            });
        }
    }

    /// Confine a control-plane git/merge verb to a thegn-REGISTERED worktree.
    /// The control plane must never run git against an arbitrary caller-supplied
    /// path — a token-holding remote `serve` client is not the daemon's uid — so
    /// reject anything absent from the worktree registry. Only local rows are
    /// canonicalized to tolerate trailing-slash / symlink variation: a remote
    /// row's path is an opaque host-canonical identifier and must never trigger
    /// host filesystem access. NotFound, not a hard error, so an unknown path
    /// reads the same as a gone session.
    pub(crate) async fn confine_worktree(&self, wt: &str) -> ControlResult<()> {
        let requested = wt.to_string();
        let known = self
            .with_db(move |db| {
                use thegn_core::store::WorkspaceStore;
                let rows = db.worktrees()?;
                Ok(registered_worktree_matches(&rows, &requested, |path| {
                    std::fs::canonicalize(path).unwrap_or_else(|_| std::path::PathBuf::from(path))
                }))
            })
            .await?;
        if known {
            Ok(())
        } else {
            Err(ControlError::NotFound(format!(
                "worktree not registered with thegn: {wt}"
            )))
        }
    }

    /// Resolve an accepted local worktree alias to its registered key. Remote
    /// identifiers stay opaque and are returned unchanged.
    pub(crate) async fn canonical_worktree(&self, wt: &str) -> ControlResult<String> {
        let requested = wt.to_owned();
        self.with_db(move |db| {
            use thegn_core::store::WorkspaceStore;
            let rows = db.worktrees()?;
            Ok(registered_local_worktree(&rows, &requested, |path| {
                std::fs::canonicalize(path).unwrap_or_else(|_| std::path::PathBuf::from(path))
            }))
        })
        .await
        .map(|resolved| resolved.unwrap_or_else(|| wt.to_owned()))
    }

    /// The tree id of `worktree`'s staged index, for the panel's git section
    /// (`GitStatusView::index_tree`): what a guarded commit must be handed to
    /// land on this index. `None` when git cannot say. The caller has already
    /// confined `worktree` (the panel built its file list from it).
    pub(crate) async fn git_index_tree(&self, worktree: &str) -> Option<String> {
        let wt = worktree.to_owned();
        match tokio::task::spawn_blocking(move || {
            crate::gitmut::index_tree(std::path::Path::new(&wt))
        })
        .await
        {
            Ok(tree) => tree,
            Err(error) => {
                tracing::debug!(target: "thegn::views", %error, "index tree task failed");
                None
            }
        }
    }

    /// Release a session's relay lease (a subscriber attached, or the session
    /// ended entirely).
    pub(crate) async fn on_session_busy(&self, session: &str) {
        let sid = session.to_string();
        let released = self
            .with_db(move |db| db.release_session_leases(&sid))
            .await;
        if released.is_ok() {
            self.emit(EventFrame::Lease {
                session: session.to_string(),
                kind: LeaseEventKind::Released,
                expires_at: None,
            });
        }
    }
}

/// Cap on a client-supplied path echoed back in an error.
const SHOWN_PATH_MAX: usize = 256;

fn shown_path(path: &str) -> String {
    path.chars().take(SHOWN_PATH_MAX).collect()
}

/// The uniform miss for an issues `repo` context: identical for a nonexistent
/// path, a non-repo and an unregistered repo (no existence oracle), and the
/// same variant/wording a confined read-verb returns for an unknown path.
fn issue_repo_unregistered(repo: &str) -> ControlError {
    ControlError::NotFound(format!(
        "worktree not registered with thegn: {}",
        shown_path(repo)
    ))
}

/// Where an issues `repo` context resolves to.
#[derive(Debug, PartialEq, Eq)]
enum IssueRoot {
    /// A registered local repo root whose overlay applies.
    Repo(std::path::PathBuf),
    /// Registered but non-local (remote/provider): never touch the host
    /// filesystem for it, so the global config applies.
    Global,
}

/// Resolve an issues `repo` context to a REGISTERED location. `requested` must
/// be a registered workspace root or a registered worktree path. No git is run;
/// the only filesystem access is `canonicalize` for the alias fallback (done
/// outside the DB lock), never on an exact match and never for remote rows —
/// an exact match to a remote row is registered but yields [`IssueRoot::Global`].
/// The root returned is the registry's own, never the caller's string.
fn registered_issue_root<F>(
    workspaces: &[thegn_core::models::WorkspaceRow],
    worktrees: &[thegn_core::models::WorktreeRow],
    requested: &str,
    canonicalize: F,
) -> Option<IssueRoot>
where
    F: Fn(&str) -> std::path::PathBuf,
{
    let is_local = |row: &thegn_core::models::WorktreeRow| {
        let location = row.location.trim();
        location.is_empty() || location == "local"
    };
    if let Some(w) = workspaces.iter().find(|w| w.repo_path == requested) {
        return Some(IssueRoot::Repo(std::path::PathBuf::from(&w.repo_path)));
    }
    if let Some(row) = worktrees.iter().find(|r| r.worktree == requested) {
        return Some(if is_local(row) {
            IssueRoot::Repo(std::path::PathBuf::from(&row.repo_root))
        } else {
            IssueRoot::Global
        });
    }
    let want = canonicalize(requested);
    if let Some(w) = workspaces
        .iter()
        .find(|w| canonicalize(&w.repo_path) == want)
    {
        return Some(IssueRoot::Repo(std::path::PathBuf::from(&w.repo_path)));
    }
    worktrees
        .iter()
        .filter(|row| is_local(row))
        .find(|row| canonicalize(&row.worktree) == want)
        .map(|row| IssueRoot::Repo(std::path::PathBuf::from(&row.repo_root)))
}

/// The registered repo root whose merge queue `merge.list` reads for
/// `requested`: a registered workspace root, or a registered worktree's
/// `repo_root` (remote rows included: the queue is keyed by the registry's
/// strings, so no host filesystem access is needed for them). Matching follows
/// `registered_issue_root` and runs no git. `None` when unregistered.
fn registered_merge_root<F>(
    workspaces: &[thegn_core::models::WorkspaceRow],
    worktrees: &[thegn_core::models::WorktreeRow],
    requested: &str,
    canonicalize: F,
) -> Option<std::path::PathBuf>
where
    F: Fn(&str) -> std::path::PathBuf,
{
    match registered_issue_root(workspaces, worktrees, requested, canonicalize)? {
        IssueRoot::Repo(root) => Some(root),
        // Only an exact match to a non-local row yields `Global`.
        IssueRoot::Global => worktrees
            .iter()
            .find(|row| row.worktree == requested)
            .map(|row| row.repo_root.trim())
            .filter(|root| !root.is_empty())
            .map(std::path::PathBuf::from),
    }
}

impl DaemonService {
    /// The `[issues]` config for an issues verb. `None` keeps the global
    /// config unchanged. An explicit `repo` is validated (non-empty, absolute)
    /// and CONFINED to the registry before any overlay file is read — a
    /// token-holding remote client must not make the daemon read an arbitrary
    /// path. Matching runs no git and canonicalizes only outside the DB lock.
    async fn issue_config_for_repo(
        &self,
        repo: Option<&str>,
    ) -> ControlResult<thegn_core::config::IssuesConfig> {
        let config = crate::daemon::view_config::current(self);
        let Some(repo) = repo else {
            return Ok(config.issues.clone());
        };
        if repo.is_empty() || !std::path::Path::new(repo).is_absolute() {
            return Err(ControlError::InvalidArgument(format!(
                "repo must be an absolute path: {}",
                shown_path(repo)
            )));
        }
        // Copy the candidate rows out under the lock; match without it.
        let (workspaces, worktrees) = self
            .with_db(|db| {
                use thegn_core::store::WorkspaceStore;
                Ok((db.workspaces()?, db.worktrees()?))
            })
            .await?;
        let requested = repo.to_string();
        let resolved = tokio::task::spawn_blocking(move || {
            registered_issue_root(&workspaces, &worktrees, &requested, |path| {
                std::fs::canonicalize(path).unwrap_or_else(|_| std::path::PathBuf::from(path))
            })
            .map(|root| match root {
                IssueRoot::Repo(root) => config.repo_issues(Some(&root)),
                IssueRoot::Global => config.issues.clone(),
            })
        })
        .await
        .map_err(|e| ControlError::Internal(anyhow::anyhow!("issues repo resolution: {e}")))?;
        resolved.ok_or_else(|| issue_repo_unregistered(repo))
    }
}

fn control_issue_ref(id: &str, account: &str) -> ControlResult<thegn_core::issue::IssueRef> {
    let shown_id: String = id.chars().take(256).collect();
    let provider = if let Some(plugin_id_and_key) = id.strip_prefix("plugin:") {
        let Some((plugin_id, _)) = plugin_id_and_key.split_once(':') else {
            return Err(ControlError::InvalidArgument(format!(
                "issues: an account-qualified issue id must be `<provider>:<key>`: {shown_id}"
            )));
        };
        format!("plugin:{plugin_id}")
    } else if let Some((provider, _)) = id.split_once(':') {
        provider.to_string()
    } else {
        return Err(ControlError::InvalidArgument(format!(
            "issues: an account-qualified issue id must be `<provider>:<key>`: {shown_id}"
        )));
    };
    thegn_core::issue::IssueRef::new(provider, account, id)
        .map_err(|error| ControlError::InvalidArgument(format!("issues: {error} for {shown_id}")))
}

fn plugin_issue_namespace(id: &str) -> Option<String> {
    let rest = id.strip_prefix("plugin:")?;
    let (plugin, _) = rest.split_once(':')?;
    Some(format!("plugin:{plugin}"))
}

fn unavailable_plugin_issue(id: &str) -> ControlError {
    let shown_id: String = id.chars().take(256).collect();
    ControlError::FailedPrecondition(format!(
        "issues: plugin issue provider is unavailable for {shown_id}"
    ))
}

fn require_live_plugin_issue(
    router: &thegn_svc::issue::IssueRouter,
    id: &str,
) -> ControlResult<()> {
    if let Some(namespace) = plugin_issue_namespace(id)
        && !router.provider_ids().contains(&namespace.as_str())
    {
        return Err(unavailable_plugin_issue(id));
    }
    Ok(())
}

/// Preserve typed client errors for router failures while keeping the
/// existing diagnostic text for internal failures.
fn issue_router_control_error(
    operation: &str,
    shown_id: &str,
    error: thegn_svc::issue::IssueError,
) -> ControlError {
    let message = format!("issues.{operation} {shown_id}: {error}");
    match error {
        thegn_svc::issue::IssueError::Api(diagnostic)
            if operation == "update" && safe_linear_update_diagnostic(&diagnostic) =>
        {
            ControlError::FailedPrecondition(format!("issues.update {shown_id}: {diagnostic}"))
        }
        thegn_svc::issue::IssueError::Unsupported(_)
        | thegn_svc::issue::IssueError::UnsupportedPatchFields(_)
        | thegn_svc::issue::IssueError::EmptyPatch
        | thegn_svc::issue::IssueError::Parse(_)
        | thegn_svc::issue::IssueError::UnknownAccount { .. } => {
            ControlError::InvalidArgument(message)
        }
        thegn_svc::issue::IssueError::Policy(_) => ControlError::FailedPrecondition(message),
        _ => ControlError::Internal(anyhow::anyhow!(message)),
    }
}

fn safe_linear_update_diagnostic(message: &str) -> bool {
    let Some(reason) = message.strip_prefix("Linear update failed: ") else {
        return false;
    };
    matches!(
        reason,
        "permission denied"
            | "rate limited"
            | "requested workflow state is unavailable"
            | "issue not found"
            | "issue has no team"
            | "rejected requested values"
            | "rejected by Linear"
            | "update returned no issue"
    ) || reason.strip_prefix("HTTP ").is_some_and(|status| {
        status
            .parse::<u16>()
            .is_ok_and(|status| (100..=599).contains(&status))
    })
}

/// One account's listing: (account label, provider id, result).
#[cfg(test)]
type AccountListing<'a> = (
    String,
    &'a str,
    Result<Vec<thegn_core::issue::Issue>, thegn_svc::issue::IssueError>,
);

const ISSUE_LIST_CURSOR_MAX_BYTES: usize = 16 * 1024;
const ISSUE_LIST_DEFAULT_LIMIT: usize = 200;
const ISSUE_LIST_ACCOUNT_PAGE_BUDGET: usize = 1_000;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct IssueListCursor {
    version: u8,
    workspace: Option<String>,
    accounts: Vec<(String, String)>,
    filters: serde_json::Value,
    config_digest: String,
    positions: Vec<IssueListAccountPosition>,
    incomplete: Vec<IssueListGap>,
    traversal_index: usize,
    buffered: Vec<thegn_core::issue::Issue>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct IssueListAccountPosition {
    provider_cursor: Option<String>,
    complete: bool,
    seen_cursors: Vec<String>,
    pages_read: usize,
}

const ISSUE_LIST_CURSOR_STATE_CAP: usize = 4096;

/// Live cursor states keyed by token, each with its issue sequence number so
/// the cap evicts the oldest token rather than an arbitrary one.
type IssueListCursorStates = HashMap<String, (u64, IssueListCursor)>;

static ISSUE_LIST_CURSOR_STATES: std::sync::OnceLock<Mutex<IssueListCursorStates>> =
    std::sync::OnceLock::new();
static ISSUE_LIST_CURSOR_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Insert `state` under `token`, first evicting the lowest-sequence (oldest)
/// entries until there is room under `cap`.
fn insert_issue_list_cursor_state<T>(
    states: &mut HashMap<String, (u64, T)>,
    token: String,
    seq: u64,
    state: T,
    cap: usize,
) {
    while !states.is_empty() && states.len() >= cap {
        let Some(oldest) = states
            .iter()
            .min_by_key(|(_, (seq, _))| *seq)
            .map(|(token, _)| token.clone())
        else {
            break;
        };
        states.remove(&oldest);
    }
    states.insert(token, (seq, state));
}

fn issue_list_cursor_encode(cursor: &IssueListCursor) -> ControlResult<String> {
    let mut random = [0_u8; 24];
    getrandom::fill(&mut random).map_err(|error| ControlError::Internal(anyhow::anyhow!(error)))?;
    let token = format!("issues-v1.{}", thegn_core::util::hex_lower(random));
    let states = ISSUE_LIST_CURSOR_STATES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut states = states
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let seq = ISSUE_LIST_CURSOR_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    insert_issue_list_cursor_state(
        &mut states,
        token.clone(),
        seq,
        cursor.clone(),
        ISSUE_LIST_CURSOR_STATE_CAP,
    );
    Ok(token)
}

fn issue_list_cursor_decode(token: &str) -> ControlResult<IssueListCursor> {
    let invalid = || ControlError::InvalidArgument("issues.list cursor is invalid".into());
    if token.len() > ISSUE_LIST_CURSOR_MAX_BYTES {
        return Err(ControlError::InvalidArgument(
            "issues.list cursor exceeds the size limit".into(),
        ));
    }
    let suffix = token.strip_prefix("issues-v1.").ok_or_else(invalid)?;
    if suffix.len() != 48 || !suffix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    let states = ISSUE_LIST_CURSOR_STATES.get_or_init(|| Mutex::new(HashMap::new()));
    states
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(token)
        .map(|(_, state)| state.clone())
        .ok_or_else(invalid)
}

/// Move at most `max` rows off the front of a cursor buffer. The rest stay
/// buffered, so the next page's cursor still carries them.
fn take_buffered_issues<T>(buffered: &mut Vec<T>, max: usize) -> Vec<T> {
    let take = max.min(buffered.len());
    buffered.drain(..take).collect()
}

fn normalized_issue_list_filters(
    filter: &thegn_core::issue::IssueFilter,
) -> ControlResult<serde_json::Value> {
    let mut normalized = filter.clone();
    normalized.cursor = None;
    normalized.limit = 0;
    normalized.statuses.sort_by_key(|status| status.as_str());
    normalized.statuses.dedup();
    normalized.labels.sort();
    normalized.labels.dedup();
    serde_json::to_value(normalized).map_err(|error| ControlError::Internal(anyhow::anyhow!(error)))
}

fn issue_list_cursor_scope_matches(
    state: &IssueListCursor,
    workspace: Option<&str>,
    accounts: &[(String, String)],
    filters: &serde_json::Value,
    config_digest: &str,
) -> bool {
    state.version == 1
        && state.workspace.as_deref() == workspace
        && state.accounts.as_slice() == accounts
        && &state.filters == filters
        && state.config_digest == config_digest
        && state.positions.len() == accounts.len()
}

#[cfg(test)]
fn merge_issue_accounts(
    per_provider: Vec<AccountListing<'_>>,
    limit: usize,
) -> ControlResult<IssueListing> {
    let total = per_provider.len();
    let mut failed = Vec::new();
    let mut issues = Vec::new();
    let mut incomplete = Vec::new();

    for (account, provider, result) in per_provider {
        match result {
            Ok(mut rows) => issues.append(&mut rows),
            Err(thegn_svc::issue::IssueError::PartialList {
                issues: rows,
                reason,
            }) => {
                tracing::warn!(account = %account, provider, reason, "issues.list account was partial");
                issues.extend(rows.into_iter().filter_map(|issue| {
                    match thegn_svc::issue::validate_issue_identity(&issue) {
                        Ok(()) => Some(issue),
                        Err(error) => {
                            tracing::warn!(
                                account = %account,
                                provider,
                                error = %error,
                                "partial issue identity rejected"
                            );
                            None
                        }
                    }
                }));
                incomplete.push(IssueListGap {
                    account,
                    provider: provider.to_string(),
                    kind: "partial".into(),
                    reason: reason.to_string(),
                });
            }
            Err(error) => {
                if matches!(
                    &error,
                    thegn_svc::issue::IssueError::Unsupported(_)
                        | thegn_svc::issue::IssueError::UnsupportedPatchFields(_)
                        | thegn_svc::issue::IssueError::EmptyPatch
                        | thegn_svc::issue::IssueError::Parse(_)
                        | thegn_svc::issue::IssueError::UnknownAccount { .. }
                ) {
                    return Err(issue_router_control_error("list", "filters", error));
                }
                let reason = error.to_string();
                tracing::warn!(account = %account, provider, error = %reason, "issues.list account failed");
                failed.push(format!("{provider}/{account}: {reason}"));
                incomplete.push(IssueListGap {
                    account,
                    provider: provider.to_string(),
                    kind: "failed".into(),
                    reason,
                });
            }
        }
    }
    if total > 0 && failed.len() == total {
        return Err(ControlError::Internal(anyhow::anyhow!(
            "issues.list: every configured account errored — {}",
            failed.join("; ")
        )));
    }
    if limit > 0 && issues.len() > limit {
        issues.truncate(limit);
        incomplete.push(IssueListGap {
            account: "aggregate".into(),
            provider: "thegn".into(),
            kind: "partial".into(),
            reason: format!(
                "merged issue listing was truncated to {limit} rows; cursor continuation is unsupported"
            ),
        });
    }
    Ok(IssueListing {
        complete: incomplete.is_empty(),
        issues,
        cursor: None,
        incomplete,
    })
}

/// A Lead-authored automation rule's open (`automation_origin.rule_id` is a
/// `lead:` id) is confined like a direct Lead call. A non-Lead caller naming
/// such a rule id only confines itself, the safe direction; a Lead transport
/// call carrying an origin was already refused at the transport.
fn lead_rule_caller(spec: &OpenSpec) -> Option<LeadCaller> {
    let origin = spec.automation_origin.as_ref()?;
    thegn_core::lead_confine::is_lead_rule_id(&origin.rule_id).then(|| LeadCaller {
        pairing_id: format!("automation-run:{}", origin.run_id),
        label: origin.rule_id.clone(),
    })
}

/// Audit a daemon-side Lead `sessions.open` refusal and turn it into the
/// caller's error.
fn lead_refusal(
    caller: &LeadCaller,
    worktree: &str,
    refusal: &thegn_core::lead_confine::ConfineRefusal,
) -> ControlError {
    lead_refusal_for(
        thegn_core::control::Verb::OpenSession,
        caller,
        worktree,
        refusal,
    )
}

/// Audit a daemon-side Lead refusal of `verb` against `target` (a worktree, or
/// a session id) and turn it into the caller's error. The audit record carries
/// the caller's pairing id and label and the target, never request content.
pub(super) fn lead_refusal_for(
    verb: thegn_core::control::Verb,
    caller: &LeadCaller,
    target: &str,
    refusal: &thegn_core::lead_confine::ConfineRefusal,
) -> ControlError {
    thegn_svc::control::http::audit_lead_refusal(&caller.pairing_id, &caller.label, verb, target);
    ControlError::FailedPrecondition(refusal.to_string())
}

/// The post-resolution half of the Lead `sessions.open` rule: the launch the
/// daemon resolved must sit behind a contained sandbox backend. `backend` is
/// `None` when nothing resolved through the agent path (a raw argv), which a
/// confined open never may be.
fn lead_open_postcheck(
    spec: &OpenSpec,
    backend: Option<&str>,
    caller: &LeadCaller,
) -> ControlResult<()> {
    use thegn_core::lead_confine::{ConfineRefusal, ResolvedOpen, check_resolved_open};
    let worktree = super::agent_open::spec_worktree(spec).unwrap_or_default();
    let Some(backend) = backend else {
        return Err(lead_refusal(caller, &worktree, &ConfineRefusal::NoAgent));
    };
    check_resolved_open(&ResolvedOpen {
        worktree: &worktree,
        registered: true,
        backend: Some(backend),
    })
    .map_err(|refusal| lead_refusal(caller, &worktree, &refusal))
}

/// Admit a Lead's manual `sessions.open` against the shared lane budget
/// (THE-2196, THE-4063) and start its audit row, returning the row's id. `row`
/// is the dispatch row the daemon bound to the open. When that lane already
/// ran a session the open is its next stage and draws no spawn; any other open
/// is a new lane. An unreadable usage refuses (fail closed). Call it inside one
/// DB critical section so two opens cannot both take the last slot.
fn admit_lead_open(
    db: &Db,
    budgets: &thegn_core::automation_budget::Budgets,
    row: Option<i64>,
    session: &str,
    now_ms: i64,
) -> anyhow::Result<Result<i64, thegn_core::automation_budget::BudgetRefusal>> {
    use thegn_core::automation_budget::SpawnKind;
    use thegn_core::store::AutomationStore;
    let next_stage = match row {
        Some(row) => db.dispatch_continues_lane(row)?,
        None => false,
    };
    let kind = if next_stage {
        SpawnKind::NextStage
    } else {
        SpawnKind::NewLane
    };
    if let Err(refusal) = crate::automation_budget::admit_at(db, budgets, now_ms, kind) {
        return Ok(Err(refusal));
    }
    let run = db.start_automation_run(&lead_manual_run(session, now_ms, next_stage))?;
    Ok(Ok(run))
}

/// The `automation_runs` row that audits a Lead's manual open. `spawns_24h`
/// counts it unless it opened an existing lane's next stage, which the budget
/// query recognises by its trigger kind.
fn lead_manual_run(
    session: &str,
    now_ms: i64,
    next_stage: bool,
) -> thegn_core::store::NewAutomationRun {
    let trigger_kind = if next_stage {
        "lead_next_stage"
    } else {
        "lead"
    };
    thegn_core::store::NewAutomationRun {
        rule_id: "lead:manual".into(),
        event_id: format!("session:{session}"),
        event_key: format!("session:{session}"),
        trigger_kind: trigger_kind.into(),
        event_summary: "Lead sessions.open".into(),
        action_cap: "sessions.open".into(),
        action_summary: "Lead manual open".into(),
        started_at: now_ms / 1000,
        autonomy: Some("review".into()),
    }
}

impl DaemonService {
    /// The pre-launch half of the Lead `sessions.open` rule: the request shape
    /// again (the automation path never crossed a transport check), then the
    /// worktree must be registered. Runs before any side effect.
    async fn lead_open_precheck(&self, spec: &OpenSpec, caller: &LeadCaller) -> ControlResult<()> {
        use thegn_core::lead_confine::{RequestShape, ResolvedOpen, check, check_resolved_open};
        let worktree = super::agent_open::spec_worktree(spec).unwrap_or_default();
        let mut shape = thegn_svc::control::lead_open_shape(spec);
        // A rule's ancestry is set by the daemon's own executor; a Lead
        // transport call carrying one was refused before reaching here.
        shape.automation_origin = false;
        if let Err(refusal) = check(
            thegn_core::control::Verb::OpenSession,
            &RequestShape::Open(shape),
        ) {
            return Err(lead_refusal(caller, &worktree, &refusal));
        }
        let requested = worktree.clone();
        let registered = self
            .with_db(move |db| {
                use thegn_core::store::WorkspaceStore;
                let rows = db.worktrees()?;
                Ok(rows.iter().any(|row| row.worktree == requested))
            })
            .await?;
        check_resolved_open(&ResolvedOpen {
            worktree: &worktree,
            registered,
            backend: None,
        })
        .map_err(|refusal| lead_refusal(caller, &worktree, &refusal))
    }

    /// A Lead may open a worker in a registered worktree, but it cannot mutate
    /// the daemon-owned worktree-to-agent binding as part of that open. Refuse
    /// before agent resolution, which is where `bind_worktree` is applied.
    fn lead_open_binding_precheck(spec: &OpenSpec, caller: &LeadCaller) -> ControlResult<()> {
        if spec
            .agent
            .as_ref()
            .is_some_and(|launch| launch.bind_worktree)
        {
            let worktree = super::agent_open::spec_worktree(spec).unwrap_or_default();
            return Err(lead_refusal(
                caller,
                &worktree,
                &thegn_core::lead_confine::ConfineRefusal::Field("bind_worktree"),
            ));
        }
        Ok(())
    }

    /// `sessions.open`, for every caller. `caller` is set for a Lead-confined
    /// transport call ([`ControlApi::open_confined`]); a Lead-authored
    /// automation rule's open is confined the same way, keyed off its
    /// `lead:` rule id ([`thegn_core::lead_confine::is_lead_rule_id`]).
    fn open_with(
        &self,
        spec: OpenSpec,
        caller: Option<LeadCaller>,
    ) -> BoxFuture<'_, ControlResult<SessionInfo>> {
        Box::pin(async move {
            if let Some(launch) = spec.agent.as_ref() {
                thegn_core::identity::validate_path_identity_name(
                    &launch.agent,
                    "agent name",
                    false,
                )
                .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
                thegn_core::identity::validate_path_identity_name(
                    launch.agent.trim(),
                    "agent name",
                    false,
                )
                .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
            }
            // Refuse an oversized geometry before any fence or registry work:
            // the emulator allocates rows x cols cells.
            check_pty_size(spec.rows, spec.cols)?;
            let requested_secret_env_file = match spec.secret_env_file_path.as_deref() {
                Some(path) => {
                    if spec.agent.is_some() {
                        return Err(ControlError::InvalidArgument(
                            "secret env-file path is only valid for a raw pane argv".into(),
                        ));
                    }
                    if !spec
                        .argv
                        .iter()
                        .any(|arg| arg.strip_prefix("EnvironmentFile=") == Some(path))
                    {
                        return Err(ControlError::InvalidArgument(
                            "secret env-file path does not match the requested argv".into(),
                        ));
                    }
                    Some(
                        thegn_core::sandbox::SecretEnvFile::adopt_private_path(
                            std::path::PathBuf::from(path),
                        )
                        .ok_or_else(|| {
                            ControlError::InvalidArgument(
                                "secret env-file path is not an owned private sandbox file".into(),
                            )
                        })?,
                    )
                }
                None => None,
            };
            if !self.accepting.load(std::sync::atomic::Ordering::Acquire) {
                return Err(ControlError::Conflict("daemon is shutting down".into()));
            }
            // The Lead confinement (`thegn_core::lead_confine`): a Lead
            // transport call, or a Lead-authored rule firing. Checked before
            // any fence, registry or launch work.
            // A Lead's own transport call (not a Lead rule firing, which the
            // automation runtime already budgets and audits): THE-2196 counts
            // it against the automation budgets.
            let lead_manual = caller.is_some();
            let confine = caller.clone().or_else(|| lead_rule_caller(&spec));
            if let Some(caller) = &confine {
                Self::lead_open_binding_precheck(&spec, caller)?;
                // b155 (6f): while paused the Lead can read but not spawn.
                self.refuse_while_paused().await?;
                self.lead_open_precheck(&spec, caller).await?;
            }
            // A daemon-chosen program becomes an ordinary raw launch of the
            // binary the DAEMON picked; the caller never names it. After the
            // Lead precheck on purpose: a confined caller is judged on the
            // request it sent, and the resolved raw launch still fails the
            // post-resolution backend check (`lead_open_postcheck`).
            let spec = resolve_program(spec, thegn_core::util::self_exe_path())?;
            // The opener's session id is a client claim, so it only groups the
            // new row under a parent that really is a live session.
            let parent_session = match spec.parent_session.as_deref() {
                Some(parent) if self.sessions.lock().await.contains_key(parent) => {
                    Some(parent.to_string())
                }
                _ => None,
            };
            // Hold the same per-worktree gate a migration owns exclusively.
            // Keep it through registry insertion: an open is therefore either
            // visible to migration's first listing or refused until cleanup is
            // complete, never launched in the gap between those two events.
            let fence_worktree = spec.worktree.as_deref().or(spec.cwd.as_deref());
            let _migration_guard = thegn_core::profile::acquire_session_open_guard_at(
                &self.profile_root,
                fence_worktree,
            )
            .map_err(|error| ControlError::Conflict(error.to_string()))?;

            // The in-memory launch registry handles a lost response only
            // while this daemon lives. Once the stage row has a published
            // session, its fenced run identity is durable and can recover a
            // retry after daemon restart without opening another worker.
            if spec
                .agent
                .as_ref()
                .is_some_and(|agent| agent.stage.is_some())
                && matches!(super::stage_launch::launch_id_of(&spec), Some(Ok(_)))
            {
                let row = match dispatch_row_of(&spec) {
                    Some(Ok(row)) => row,
                    Some(Err(error)) => {
                        return Err(ControlError::InvalidArgument(format!(
                            "invalid stage dispatch row: {error}"
                        )));
                    }
                    None => {
                        return Err(ControlError::Conflict(
                            "stage launch has no dispatch row identity".into(),
                        ));
                    }
                };
                let requested_worktree = spec.worktree.clone().unwrap_or_default();
                let requested_stage = spec
                    .agent
                    .as_ref()
                    .and_then(|agent| agent.stage.clone())
                    .unwrap_or_default();
                let requested_issuer = spec
                    .agent
                    .as_ref()
                    .map(|agent| agent.agent.clone())
                    .unwrap_or_default();
                let lookup_row = row;
                let row_stage = requested_stage.clone();
                let row_issuer = requested_issuer.clone();
                let row_worktree = requested_worktree.clone();
                let identity = self
                    .with_db(move |db| {
                        let Some(dispatch) = db.get_dispatch(lookup_row)? else {
                            anyhow::bail!("dispatch row {lookup_row} is missing");
                        };
                        let Some(run) = db.dispatch_run_ref(lookup_row)? else {
                            anyhow::bail!("dispatch run {lookup_row} is missing");
                        };
                        if dispatch.stage.as_deref() != Some(row_stage.as_str())
                            || dispatch.agent_name != row_issuer
                            || dispatch.worktree_path != row_worktree
                        {
                            anyhow::bail!(
                                "dispatch row {lookup_row} does not match stage issuer or worktree"
                            );
                        }
                        // The daemon binds the server session id to the row
                        // before returning from open; the client then publishes
                        // the running status. A crash in that gap still leaves
                        // a durable session association worth reconciling.
                        let reconcile = super::stage_launch::should_reconcile_existing_run(
                            dispatch.status,
                            &run.session_id,
                        );
                        Ok((run, dispatch.agent_name, dispatch.worktree_path, reconcile))
                    })
                    .await
                    .map_err(|error| {
                        ControlError::Conflict(format!(
                            "stage launch identity is ambiguous: {error:#}"
                        ))
                    })?;
                if identity.3 {
                    if identity.0.session_id.is_empty() {
                        return Err(ControlError::Conflict(format!(
                            "stage row {row} is no longer launchable without a session id"
                        )));
                    }
                    let durable = super::stage_launch::DurableLaunchIdentity {
                        row,
                        run_gen: identity.0.run_gen,
                        stage: requested_stage.clone(),
                        issuer: identity.1,
                        worktree: identity.2,
                        session_id: identity.0.session_id,
                    };
                    if !durable.matches_request(
                        row,
                        &requested_stage,
                        &requested_issuer,
                        &requested_worktree,
                    ) {
                        return Err(ControlError::Conflict(format!(
                            "stage launch {} does not match durable request {}",
                            durable.session_id,
                            durable.request_key()
                        )));
                    }
                    let sessions = ControlApi::list_sessions(self).await?;
                    if let Some(info) = sessions
                        .into_iter()
                        .find(|info| durable.matches_session(info))
                    {
                        return Ok(info);
                    }
                    return Err(ControlError::Conflict(format!(
                        "stage request {} cannot verify session {}; refusing another spawn",
                        durable.request_key(),
                        durable.session_id
                    )));
                }
            }

            let launch_guard = match super::stage_launch::launch_id_of(&spec) {
                Some(Err(reason)) => {
                    return Err(ControlError::InvalidArgument(format!(
                        "invalid stage launch id: {reason}"
                    )));
                }
                Some(Ok(id)) => {
                    let request_fingerprint =
                        super::stage_launch::request_fingerprint(&spec, caller.as_ref())
                            .map_err(|error| ControlError::Internal(error.into()))?;
                    let admit = self
                        .launches
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .begin(
                            &id,
                            dispatch_row_of(&spec).and_then(Result::ok),
                            spec.worktree.as_deref(),
                            request_fingerprint,
                            thegn_core::util::now_ms(),
                        );
                    match admit {
                        super::stage_launch::LaunchAdmit::Fresh => {
                            Some(super::stage_launch::LaunchGuard::new(&self.launches, &id))
                        }
                        super::stage_launch::LaunchAdmit::Replay(info) => {
                            if matches!(self.lookup(&info.id).await, Lookup::Unknown) {
                                let safe_session_id = info
                                    .id
                                    .chars()
                                    .filter(|character| !character.is_control())
                                    .collect::<String>();
                                tracing::info!(
                                    target: "thegn::daemon",
                                    launch = %id,
                                    session = %safe_session_id,
                                    "stage launch replay names a session this daemon no longer knows"
                                );
                                return Err(ControlError::Conflict(format!(
                                    "stage launch {id} already opened session {safe_session_id}, which this daemon no longer knows (it ended and was evicted, or the daemon restarted); dispatch again with a new launch id",
                                )));
                            }
                            return Ok(info);
                        }
                        super::stage_launch::LaunchAdmit::Refused(message) => {
                            return Err(ControlError::Conflict(message));
                        }
                        super::stage_launch::LaunchAdmit::StillOpening => {
                            return Err(ControlError::Conflict(format!(
                                "stage launch {id} is still opening"
                            )));
                        }
                        super::stage_launch::LaunchAdmit::Mismatch => {
                            return Err(ControlError::Conflict(
                                "stage launch id reused for a different request or authority"
                                    .into(),
                            ));
                        }
                    }
                }
                None => None,
            };

            // An agent launch resolves through the same pipeline the wizard
            // uses — sandbox, credentials, cap and all — so what runs here is
            // identical to what a TUI-launched agent runs. Blocking work
            // (SQLite and sandbox/provider preparation), so it goes off the
            // runtime's worker threads.
            // Keep only a memory-resident recipe for a later live fork. Raw
            // argv/env never enter a response, tombstone, or cache row. For an
            // agent, derive the recipe and launch from one effective config:
            // deriving the recipe from self.config can retain a provider that
            // was not the one actually launched.
            let (recipe, resolved, assigned) = match &spec.agent {
                Some(launch) => {
                    let snapshot = (*self.config).clone();
                    let mut launch = launch.clone();
                    let spec2 = spec.clone();
                    let require_roster = confine.is_some();
                    // Git can be remote and slow. Refresh only after this read
                    // so the launch sees the config current at admission time.
                    let branch =
                        super::agent_open::read_branch(super::agent_open::spec_worktree(&spec2))
                            .await;
                    if require_roster {
                        let roster_spec = spec2.clone();
                        // A roster refusal is a generic conflict, as it was
                        // before the check moved ahead of the peer connection.
                        self.with_db(move |db| validate_confined_agent_roster(db, &roster_spec))
                            .await
                            .map_err(|e| ControlError::Conflict(e.to_string()))?;
                    }
                    // One preparation per worktree at a time: two opens of the
                    // same target must not both create its sandbox/provider.
                    let target = super::agent_open::spec_worktree(&spec2).unwrap_or_default();
                    let preparation_guard = self.launch_preparations.enter(target).await;
                    #[cfg(test)]
                    if preparation_guard.abort_after_test_hook() {
                        return Err(ControlError::Conflict(
                            "test stopped at the agent preparation barrier".into(),
                        ));
                    }
                    let _preparation_guard = preparation_guard;
                    let shared_db = self.db.clone();
                    tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                        // Open a peer while holding the shared handle briefly,
                        // then release the mutex before config, Git and sandbox
                        // resolution can block.
                        let db = {
                            let db = shared_db
                                .lock()
                                .map_err(|_| anyhow::anyhow!("daemon db lock poisoned"))?;
                            db.open_peer()?
                        };
                        // Per-request config: a `[[agents]]` entry added or
                        // retuned since the daemon started is honoured now,
                        // not after a restart. The snapshot is the fallback
                        // when the file no longer loads. Both the retained
                        // recipe and the actual resolution use this same cfg.
                        let fresh = crate::config_source::fresh(&snapshot)
                            .map_err(|error| anyhow::anyhow!("configuration refused: {error}"))?;
                        let cfg = fresh.as_ref().unwrap_or(&snapshot);
                        super::agent_open::ensure_configured_agent(cfg, &launch.agent)?;
                        let effective_cfg = if let Some(backend) = launch.backend.as_deref() {
                            super::agent_open::config_with_backend(
                                cfg,
                                launch.agent.trim(),
                                backend,
                            )?
                        } else {
                            cfg.clone()
                        };
                        // Assign BEFORE the recipe so it records the minted id,
                        // never an untrusted caller value for an assignable
                        // harness. Resolve against the selected backend too:
                        // identity must describe the harness that will launch.
                        let assigned = super::agent_open::assign_native_session_id(
                            &effective_cfg,
                            &mut launch,
                            || {
                                let mut b = [0u8; 16];
                                // No entropy means no assigned id: the launch is
                                // cold-restartable, never given a guessable one.
                                getrandom::fill(&mut b).ok().map(|()| b)
                            },
                        );
                        let recipe = super::fork::agent_recipe(&effective_cfg, &launch, &spec2);
                        let resolved = super::agent_open::resolve(
                            cfg,
                            &db,
                            &spec2,
                            &launch,
                            branch,
                            assigned.as_deref(),
                        )?;
                        Ok((recipe, Some(resolved), assigned))
                    })
                    .await
                    .map_err(|_| {
                        ControlError::Internal(anyhow::anyhow!(
                            "agent launch resolution task failed"
                        ))
                    })?
                    .map_err(map_launch_resolution_error)?
                }
                None => (
                    Some(thegn_core::session_fork::DaemonRecipe::Raw(
                        thegn_core::session_fork::RawLaunchRecipe {
                            argv: spec.argv.clone(),
                            cwd: spec.cwd.clone(),
                            env: spec.env.clone(),
                            worktree: spec.worktree.clone(),
                        },
                    )),
                    None,
                    None,
                ),
            };
            // The `{prompt_file}` (if any) rides to the session, which holds it
            // for its whole life (THE-3302).
            let (mut resolved, prompt_file) = match resolved {
                Some(r) => (Some(r.spec), r.prompt_file),
                None => (None, None),
            };
            // A Lead worker must actually have entered a sandbox: judged on
            // the resolved launch (its argv-reconciled backend), never on the
            // configured intent. Nothing has been spawned yet.
            if let Some(caller) = &confine {
                lead_open_postcheck(&spec, resolved.as_ref().map(|r| r.backend.as_str()), caller)?;
            }

            // The resolved argv is already sandbox-wrapped AND CPU-capped by
            // `enter_argv`; a raw caller's argv is capped here, unless it says
            // it already did so itself (the compositor does).
            let (mut argv, cwd_s, env_pairs, worktree) = match &resolved {
                Some(r) => (
                    r.argv.clone(),
                    r.cwd.as_ref().map(|p| p.to_string_lossy().into_owned()),
                    r.env.clone(),
                    spec.worktree.clone().or_else(|| spec.cwd.clone()),
                ),
                None => (
                    spec.argv.clone(),
                    spec.cwd.clone(),
                    Vec::new(),
                    spec.worktree.clone(),
                ),
            };
            if argv.is_empty() {
                return Err(ControlError::Conflict("empty argv".into()));
            }

            let id = fresh_id();
            // THE-2196: a Lead's manual open draws on the shared lane budget
            // once its confinement passed and before the launch. The dispatch
            // row is daemon-set here: a Lead request carrying env is refused.
            // Admission and the `started` run row are one DB critical section,
            // so two concurrent Lead opens cannot both take the last slot.
            let lead_run = match (&confine, lead_manual) {
                (Some(caller), true) => {
                    let cfg = Arc::clone(&self.config);
                    let session = id.clone();
                    let row = dispatch_row_of(&spec).transpose().map_err(|error| {
                        ControlError::InvalidArgument(format!("invalid dispatch row: {error}"))
                    })?;
                    let admitted = self
                        .with_db(move |db| {
                            let budgets = thegn_core::automation_budget::Budgets::from_config(
                                &cfg.effective_automations(),
                            );
                            admit_lead_open(db, &budgets, row, &session, thegn_core::util::now_ms())
                        })
                        .await?;
                    match admitted {
                        Ok(run) => Some(run),
                        Err(refusal) => {
                            let worktree =
                                super::agent_open::spec_worktree(&spec).unwrap_or_default();
                            thegn_svc::control::http::audit_lead_refusal(
                                &caller.pairing_id,
                                &caller.label,
                                thegn_core::control::Verb::OpenSession,
                                &worktree,
                            );
                            return Err(ControlError::FailedPrecondition(refusal.to_string()));
                        }
                    }
                }
                _ => None,
            };
            if let Some(native) = assigned.clone() {
                self.native_ids
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(id.clone(), native);
            }
            // Redaction chokepoint: a pane argv can carry a token on the command
            // line (`--token …`, `FOO_TOKEN=…`). At DEBUG log only the program
            // name + argument count (never a value); the full argv is TRACE-only
            // and passes the redactor. See `thegn_core::log_redact`.
            tracing::debug!(
                target: "thegn::daemon",
                cmd = %thegn_core::log_redact::command_summary(&argv),
                cwd = ?cwd_s,
                "open session"
            );
            tracing::trace!(
                target: "thegn::daemon",
                argv = ?thegn_core::log_redact::redact_argv(&argv),
                "open session argv"
            );
            let rows = spec.rows.max(1);
            let cols = spec.cols.max(1);
            // Composition order, weakest first: what the launch resolved, then
            // the caller's explicit pairs, then the two keys that are the
            // daemon's alone.
            let mut env = env_pairs;
            env.extend(spec.env.iter().cloned());
            let env = session_identity_env(&id, &self.endpoint(), &env);
            if resolved.is_none() {
                let raw_argv = std::mem::take(&mut argv);
                let launch_env = env.clone();
                let already_capped = spec.already_capped;
                let (wrapped, _, _) = tokio::task::spawn_blocking(move || {
                    thegn_core::sandbox_cpucap::wrap_control_argv_reporting_for_env(
                        raw_argv,
                        already_capped,
                        &launch_env,
                    )
                })
                .await
                .map_err(|error| ControlError::Internal(anyhow::Error::new(error)))?;
                argv = wrapped;
            }
            let program = match &spec.agent {
                Some(a) => a.agent.clone(),
                None if !spec.argv.is_empty() => crate::pane::program_name(&spec.argv),
                None => crate::pane::program_name(&argv),
            };
            let resolved_secret_env_file = resolved
                .as_mut()
                .and_then(|launch| launch.secret_env_file.take());
            let secret_env_file = requested_secret_env_file
                .or(resolved_secret_env_file)
                .or_else(|| {
                    argv.iter().find_map(|arg| {
                        arg.strip_prefix("EnvironmentFile=").and_then(|path| {
                            thegn_core::sandbox::SecretEnvFile::adopt_private_path(
                                std::path::PathBuf::from(path),
                            )
                        })
                    })
                });
            let agent_launch = spec.agent.is_some();
            if let Some(origin) = &spec.automation_origin {
                crate::automation_runtime::register_session_origin(
                    &id,
                    thegn_core::automation::AutomationOrigin {
                        root_event_id: origin.root_event_id.clone(),
                        rule_id: origin.rule_id.clone(),
                        run_id: origin.run_id.clone(),
                    },
                );
            }
            if let Some(value) = spec.pane_request_id {
                crate::perf_timing::pane_request_phase(
                    crate::perf_timing::PaneRequestId::from_value(value),
                    "daemon_spawn_start",
                    None,
                );
            }
            let info = super::fork::spawn_session(
                self,
                super::fork::SpawnRequest {
                    id: id.clone(),
                    argv,
                    cwd: cwd_s,
                    env,
                    rows,
                    cols,
                    worktree: worktree.clone(),
                    program,
                    agent_launch,
                    recipe,
                    forked_from: None,
                    parent_session,
                    handoff: None,
                    prompt_file,
                    secret_env_file,
                },
            )
            .await
            .inspect(|_| {
                if let Some(value) = spec.pane_request_id {
                    crate::perf_timing::pane_request_phase(
                        crate::perf_timing::PaneRequestId::from_value(value),
                        "daemon_spawn_complete",
                        None,
                    );
                }
            })
            .inspect_err(|_| {
                crate::automation_runtime::clear_session_origin(&id);
                self.native_ids
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&id);
            });
            if let Some(run) = lead_run {
                // A failed spawn is recorded `failed`, which still counts:
                // the budget errs toward having spent the slot.
                let (outcome, error) = match &info {
                    Ok(_) => ("succeeded", None),
                    Err(error) => ("failed", Some(error.to_string())),
                };
                let finished = self
                    .with_db(move |db| {
                        use thegn_core::store::AutomationStore;
                        db.finish_automation_run(
                            run,
                            outcome,
                            None,
                            error.as_deref(),
                            thegn_core::util::now(),
                        )
                    })
                    .await;
                if let Err(error) = finished {
                    tracing::warn!(
                        target: "thegn::automation",
                        %error,
                        "could not finish the Lead manual-open run row"
                    );
                }
            }
            let mut info = info?;
            if resolved
                .as_ref()
                .is_some_and(|launch| launch.provider_sandbox)
            {
                info.provider_sandbox = Some(
                    "provider VM boundary owns command isolation; Codex command sandbox disabled"
                        .to_string(),
                );
            }
            info.honoured = spec
                .security_fields()
                .iter()
                .map(|field| field.as_str().to_owned())
                .collect();

            // THE-733: a tracker dispatch names the row it recorded before the
            // session existed; bind the fresh session id to it NOW, in the
            // daemon, so the row has an identity even when no UI is attached
            // at exit. One write per launch, off the runtime threads.
            let stage_launch = spec
                .agent
                .as_ref()
                .is_some_and(|agent| agent.stage.is_some());
            if let Some(row_result) = dispatch_row_of(&spec) {
                let row = match row_result {
                    Ok(row) => Some(row),
                    Err(_) if !stage_launch => {
                        // Tracker launches retain their historical silent skip for malformed ids.
                        None
                    }
                    Err(_) => {
                        let detail = match self.kill(&id).await {
                            Ok(()) => "stop requested for the unbound worker".to_string(),
                            Err(error) => {
                                format!("stopping the unbound worker failed: {error}")
                            }
                        };
                        return Err(ControlError::Conflict(format!(
                            "stage launch names an invalid dispatch row; {detail}"
                        )));
                    }
                };
                if let Some(row) = row {
                    let sid = id.clone();
                    let epoch = self.dispatch_epoch().map(str::to_owned);
                    let native = assigned;
                    let backend = spec.agent.as_ref().and_then(|agent| agent.backend.clone());
                    let (bind_result, row_kind) = match self
                        .with_db(move |db| {
                            match db.bind_dispatch_session_in_epoch(row, &sid, epoch.as_deref()) {
                                // The row kind is immaterial for a successful bind.
                                Ok(true) => {
                                    persist_launch_identity(
                                        db,
                                        row,
                                        native.as_deref(),
                                        backend.as_deref(),
                                    );
                                    Ok((Ok(false), BoundRowKind::Unknown))
                                }
                                Ok(false) => match db.get_dispatch(row) {
                                    Ok(stored) => {
                                        let kind = classify_bound_row(Ok(stored));
                                        let no_longer_launchable = matches!(
                                            kind,
                                            BoundRowKind::Stage | BoundRowKind::Missing
                                        );
                                        Ok((Ok(no_longer_launchable), kind))
                                    }
                                    Err(error) => {
                                        Ok((Err(error.to_string()), BoundRowKind::Unknown))
                                    }
                                },
                                Err(error) => {
                                    let kind = classify_bound_row(db.get_dispatch(row));
                                    Ok((Err(error.to_string()), kind))
                                }
                            }
                        })
                        .await
                    {
                        Ok(pair) => pair,
                        Err(error) => (Err(error.to_string()), BoundRowKind::Unknown),
                    };
                    let bind_error = bind_result.as_ref().err().cloned();
                    // The row's `session_id` is part of the pipeline body.
                    self.views.poke(&thegn_core::view::TopicId::Pipeline);
                    let action = bind_failure_action(
                        row,
                        effective_stage_launch(stage_launch, row_kind),
                        bind_result,
                    );
                    if let Some(error) = bind_error {
                        tracing::warn!(target: "thegn::dispatch", "bind dispatch row {row}: {error}");
                    }
                    match action {
                        BindAction::Refuse(message) => {
                            let detail = match self.kill(&id).await {
                                Ok(()) => "stop requested for the unbound worker".to_string(),
                                Err(error) => {
                                    format!("stopping the unbound worker failed: {error}")
                                }
                            };
                            return Err(ControlError::Conflict(format!("{message}; {detail}")));
                        }
                        BindAction::Proceed => {}
                    }
                }
            }

            // Ask a running compositor to graft this session into a real pane.
            // Best-effort by design: with no instance up, the session is simply
            // headless until someone attaches, which is a fine outcome — the
            // intent is a nudge, not a dependency.
            if spec.adopt {
                let payload = thegn_core::models::AdoptIntent {
                    session: id.clone(),
                    worktree,
                    focus: false,
                    tab: false,
                };
                if let Err(e) = self
                    .with_db(move |db| {
                        db.put_intent("adopt_session", &serde_json::to_string(&payload)?)?;
                        Ok(())
                    })
                    .await
                {
                    tracing::warn!(target: "thegn::daemon", "adopt intent for {id} failed: {e}");
                }
            }
            // Every Lead check passed and the worker is up: record who opened
            // it, the only provenance a Lead-confined `sessions.input` accepts
            // ([`DaemonService::lead_input_precheck`]).
            if let Some(caller) = &confine {
                self.mark_lead_opened(&info.id, &caller.label).await;
            }
            // The roster changed: a view subscriber re-reads it.
            self.emit(EventFrame::Sessions);
            if let Some(guard) = launch_guard {
                guard.commit(&info);
            }
            // The daemon-skew echo (WS00-P1-11, `thegn_svc::control::open_fields`):
            // Each security-relevant field is echoed only after its owner has
            // validated and applied it to this accepted spawn.
            debug_assert_eq!(
                info.honoured,
                spec.security_fields()
                    .iter()
                    .map(|field| field.as_str().to_owned())
                    .collect::<Vec<_>>()
            );
            Ok(info)
        })
    }

    /// Record `session` as opened by the Lead labelled `label`. A session that
    /// already exited stays unmarked (its tombstone is never inputtable).
    async fn mark_lead_opened(&self, session: &str, label: &str) {
        match self.sessions.lock().await.get_mut(session) {
            Some(entry) => entry.lead_opener = Some(label.to_string()),
            None => tracing::debug!(
                target: "thegn::daemon",
                session,
                "Lead-opened session exited before it was marked"
            ),
        }
    }

    /// The daemon half of a Lead-confined `sessions.input`, run before any
    /// byte reaches the PTY: the bytes again (plain text and Enter only,
    /// [`thegn_core::lead_input::check`]), then provenance: `session` must be
    /// a live entry marked Lead-opened by [`Self::mark_lead_opened`]. A
    /// tombstone, an unknown id, a session the user opened, and an id reused by
    /// a later launch are all refused alike, and audited. Any Lead may answer
    /// any Lead-opened worker (Lead tabs share one trust level); the allowed
    /// call is audited by the caller. Returns the live mailbox.
    async fn lead_input_precheck(
        &self,
        session: &str,
        bytes: &[u8],
        caller: &LeadCaller,
    ) -> ControlResult<mpsc::Sender<SessionMsg>> {
        use thegn_core::lead_confine::{ConfineRefusal, RequestShape, check};
        if let Err(refusal) = check(
            thegn_core::control::Verb::SendInput,
            &RequestShape::Input { bytes },
        ) {
            return Err(lead_refusal_for(
                thegn_core::control::Verb::SendInput,
                caller,
                session,
                &refusal,
            ));
        }
        let lead_worker = self
            .sessions
            .lock()
            .await
            .get(session)
            .filter(|entry| entry.lead_opener.is_some())
            .map(|entry| entry.msg_tx.clone());
        lead_worker.ok_or_else(|| {
            lead_refusal_for(
                thegn_core::control::Verb::SendInput,
                caller,
                session,
                &ConfineRefusal::NotLeadWorker(session.to_string()),
            )
        })
    }
}

impl DaemonService {
    /// Enqueue a pipeline lane using the exact Lead proof captured at claim
    /// time. The queue write validates it again under the enrollment
    /// transaction, after any remote Git lookup has completed.
    pub(crate) async fn merge_add_for_lead(
        &self,
        worktree: &str,
        issue_id: &str,
        lease_name: String,
        lease_owner: String,
        generation: i64,
    ) -> ControlResult<String> {
        let wt = worktree.to_owned();
        let issue = issue_id.to_owned();
        let cfg = self.config.clone();
        let lookup = wt.clone();
        let registered = self
            .with_db(move |db| crate::merge_ops::registered_remote_worktree(db, &lookup))
            .await?;
        if let Some(registered) = registered {
            let prepared = tokio::task::spawn_blocking({
                let cfg = cfg.clone();
                move || crate::merge_ops::prepare_remote_enqueue(&cfg, registered)
            })
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("merge task join: {e}")))?
            .map_err(|_| {
                ControlError::FailedPrecondition(
                    "remote merge enqueue was refused; verify the worktree and repository state, then retry"
                        .into(),
                )
            })?;
            let cfg = cfg.clone();
            return self
                .with_db(move |db| {
                    crate::merge_ops::commit_remote_enqueue_with_lead(
                        &cfg,
                        db,
                        &prepared,
                        &issue,
                        thegn_core::db::LeadProof::Fenced {
                            name: &lease_name,
                            owner: &lease_owner,
                            generation,
                        },
                    )
                })
                .await;
        }
        self.confine_worktree(worktree).await?;
        tokio::task::spawn_blocking(move || {
            let db = thegn_core::db::Db::open()?;
            crate::merge_ops::enqueue_worktree_with_lead(
                &cfg,
                &db,
                std::path::Path::new(&wt),
                &issue,
                thegn_core::db::LeadProof::Fenced {
                    name: &lease_name,
                    owner: &lease_owner,
                    generation,
                },
            )
        })
        .await
        .map_err(|e| ControlError::Internal(anyhow::anyhow!("merge task join: {e}")))?
        .map_err(merge_queue_control_error)
    }
}

impl ControlApi for DaemonService {
    fn split<'a>(
        &'a self,
        session: &'a str,
        _dir: thegn_svc::control::SplitDir,
        spec: OpenSpec,
    ) -> BoxFuture<'a, ControlResult<SessionInfo>> {
        Box::pin(async move {
            let target = self
                .list_sessions()
                .await?
                .into_iter()
                .find(|info| info.id == session && info.exited_at_ms.is_none())
                .ok_or_else(|| ControlError::NotFound(format!("session {session}")))?;
            let sibling = thegn_svc::control::split_spec(spec.clone(), target.clone());
            check_pty_size(sibling.rows, sibling.cols)?;
            if !self.accepting.load(std::sync::atomic::Ordering::Acquire) {
                return Err(ControlError::Conflict("daemon is shutting down".into()));
            }
            // Hold the migration fence before any config or placement resolution,
            // through `open`'s registration, so the target cannot migrate in the gap.
            let _migration_guard = thegn_core::profile::acquire_session_open_guard_at(
                &self.profile_root,
                sibling.worktree.as_deref().or(sibling.cwd.as_deref()),
            )
            .map_err(|error| ControlError::Conflict(error.to_string()))?;

            let Some(worktree) = sibling.worktree.as_deref() else {
                return self.open(local_split_shell(sibling)).await;
            };
            let worktree = worktree.to_string();
            let snapshot = self.config.clone();
            let shared_db = self.db.clone();
            let placement_worktree = worktree.clone();
            let placement = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                let db = {
                    let db = shared_db
                        .lock()
                        .map_err(|_| anyhow::anyhow!("daemon db lock poisoned"))?;
                    db.open_peer()?
                };
                let cfg = crate::config_source::fresh(&snapshot)
                    .map_err(anyhow::Error::msg)?
                    .unwrap_or_else(|| thegn_core::config::Config::clone(&snapshot));
                let (remote, target_workdir) = split_placement_is_remote(&cfg, &db, &placement_worktree)?;
                Ok((cfg, remote, target_workdir))
            })
            .await
            .map_err(|error| {
                tracing::warn!(target: "thegn::daemon", error = %error, "split placement task failed");
                map_launch_resolution_error(anyhow::anyhow!("split placement task failed"))
            })?
            .map_err(|error| {
                tracing::warn!(target: "thegn::daemon", error = %error, "split placement resolution failed");
                map_launch_resolution_error(error)
            })?;
            if !placement.1 {
                return self.open(local_split_shell(sibling)).await;
            }

            let command = (!spec.argv.is_empty()).then(|| {
                format!(
                    "exec {}",
                    spec.argv
                        .iter()
                        .map(|arg| thegn_core::util::sh_quote(arg))
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            });
            let identity = format!("thegn-split-{}", fresh_id());
            let launch_worktree = worktree.clone();
            let requested_cwd = spec.cwd.clone().or(placement.2);
            let requested_env = spec.env.clone();
            let launch = tokio::task::spawn_blocking(move || {
                resolve_split_launch(
                    command.as_deref(),
                    requested_cwd.as_deref(),
                    &requested_env,
                    &identity,
                    |extras| {
                        crate::agent::launch_spec_center_with(
                            &placement.0,
                            &launch_worktree,
                            None,
                            "shell",
                            extras,
                        )
                    },
                )
            })
            .await
            .map_err(|error| {
                tracing::warn!(target: "thegn::daemon", error = %error, "split launch task failed");
                map_launch_resolution_error(anyhow::anyhow!("split launch task failed"))
            })?
            .map_err(|error| {
                tracing::warn!(target: "thegn::daemon", error = %error, "split launch resolution failed");
                map_launch_resolution_error(error)
            })?;
            if !launch.remote {
                return Err(map_launch_resolution_error(anyhow::anyhow!(
                    "remote split placement resolved to a local launch"
                )));
            }
            self.open(remote_split_spec(sibling, launch)).await
        })
    }

    fn admit_layout<'a>(
        &'a self,
        ctx: &'a thegn_svc::control::auth::AuthCtx,
        client_id: &'a str,
        session: &'a str,
    ) -> BoxFuture<'a, ControlResult<u64>> {
        Box::pin(self.admit_layout(ctx, client_id, session))
    }

    fn release_layout<'a>(
        &'a self,
        ctx: &'a thegn_svc::control::auth::AuthCtx,
        client_id: &'a str,
        session: &'a str,
        admission_id: u64,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.release_layout(ctx, client_id, session, admission_id);
        Box::pin(async { Ok(()) })
    }

    fn shared_layout<'a>(
        &'a self,
        ctx: &'a thegn_svc::control::auth::AuthCtx,
        session: &'a str,
    ) -> BoxFuture<'a, ControlResult<LayoutSnapshot>> {
        Box::pin(self.shared_layout_read(ctx, session))
    }

    fn apply_shared_layout<'a>(
        &'a self,
        ctx: &'a thegn_svc::control::auth::AuthCtx,
        update: LayoutUpdate,
    ) -> BoxFuture<'a, ControlResult<LayoutSnapshot>> {
        Box::pin(self.shared_layout_write(ctx, update))
    }

    fn search_sessions<'a>(
        &'a self,
        query: &'a str,
        worktree: Option<&'a str>,
        regex: bool,
    ) -> BoxFuture<'a, ControlResult<SessionSearchReply>> {
        Box::pin(async move {
            let sessions = self.sessions.lock().await;
            let targets: Vec<(String, Option<String>, mpsc::Sender<SessionMsg>)> = sessions
                .values()
                .filter(|entry| {
                    session_search_scope_matches(worktree, entry.meta.worktree.as_deref())
                })
                .map(|entry| {
                    (
                        entry.meta.id.clone(),
                        entry.meta.worktree.clone(),
                        entry.msg_tx.clone(),
                    )
                })
                .collect();
            drop(sessions);

            let mut hits = Vec::new();
            let mut histories = Vec::new();
            // Every actor is asked at once, each under its own deadline, so one
            // wedged session costs at most one timeout and never the request.
            let replies = futures::future::join_all(targets.into_iter().map(
                |(session_id, worktree, tx)| async move {
                    let ask = async {
                        let (reply_tx, reply_rx) = oneshot::channel();
                        tx.send(SessionMsg::SearchHistory { reply: reply_tx })
                            .await
                            .ok()?;
                        reply_rx.await.ok()
                    };
                    let reply = tokio::time::timeout(SESSION_SEARCH_ACTOR_TIMEOUT, ask).await;
                    (session_id, worktree, reply)
                },
            ))
            .await;
            let mut missed_actor = false;
            for (session_id, worktree, reply) in replies {
                match reply {
                    Ok(Some(history)) => histories.push((session_id, worktree, history, None)),
                    // The actor ended mid-search: its tombstone tail below
                    // stands in for it.
                    Ok(None) => {}
                    Err(_) => {
                        tracing::warn!(
                            target: "thegn::daemon",
                            session = %session_id,
                            "sessions.search skipped an actor that did not answer in time"
                        );
                        missed_actor = true;
                    }
                }
            }
            // Tombstones already retain a small, bounded plain-text tail. Add
            // that existing memory to the same off-loop matcher; do not read
            // recordings or create any new persistent history here.
            let tombstones: Vec<_> = self
                .tombs
                .lock()
                .await
                .iter(now_ms())
                .filter(|(_, tomb)| {
                    session_search_scope_matches(worktree, tomb.meta.worktree.as_deref())
                })
                .map(|(_, tomb)| {
                    (
                        tomb.meta.id.clone(),
                        tomb.meta.worktree.clone(),
                        tomb.exited_at_ms,
                        tomb.history_tail.clone(),
                    )
                })
                .collect();
            let existing: std::collections::HashSet<String> =
                histories.iter().map(|(id, _, _, _)| id.clone()).collect();
            for (session_id, worktree, closed_at_ms, lines) in tombstones {
                if existing.contains(&session_id) {
                    continue;
                }
                let mut history = thegn_core::history::HistoryBuffer::new(lines.len().max(1));
                for line in lines {
                    // Tombstones do not retain per-line clocks. The result
                    // reports the exact close time separately and omits the
                    // unavailable capture time.
                    history.push_line_at(line, std::time::SystemTime::UNIX_EPOCH);
                }
                histories.push((session_id, worktree, history, Some(closed_at_ms)));
            }
            let query = query.to_string();
            let regex_mode = regex;
            let max_results = self
                .config
                .search
                .max_results
                .clamp(1, SESSION_SEARCH_MAX_RESULTS);
            tokio::task::spawn_blocking(move || {
                let mut bytes = 0usize;
                let mut metadata = Vec::with_capacity(histories.len());
                let mut owned_sources = Vec::with_capacity(histories.len());
                for (index, (session_id, worktree, history, closed_at_ms)) in
                    histories.into_iter().enumerate()
                {
                    let Ok(pane_id) = u32::try_from(index) else {
                        break;
                    };
                    let label = worktree.as_deref().unwrap_or("workspace").to_string();
                    metadata.push((session_id, worktree, closed_at_ms));
                    owned_sources.push((pane_id, label, history));
                }
                let sources: Vec<(u32, &str, &thegn_core::history::HistoryBuffer)> = owned_sources
                    .iter()
                    .map(|(id, label, history)| (*id, label.as_str(), history))
                    .collect();
                let mut engine = thegn_core::search::SearchEngine::new(
                    thegn_core::search::SearchScope::Workspace,
                    max_results,
                );
                if regex_mode {
                    engine.queue_mode(thegn_core::search::MatchMode::Regex);
                }
                engine.set_query(&query, &sources);
                if let Some(error) = engine.error() {
                    return Err(ControlError::InvalidArgument(error.to_string()));
                }
                let mut truncated = engine.truncated() || missed_actor;
                for matched in engine.matches() {
                    let Some((session_id, worktree, closed_at_ms)) =
                        metadata.get(matched.pane_id as usize)
                    else {
                        continue;
                    };
                    let captured_at_ms = closed_at_ms
                        .is_none()
                        .then(|| {
                            matched
                                .captured_at
                                .duration_since(std::time::UNIX_EPOCH)
                                .ok()
                                .map(|duration| {
                                    duration.as_millis().min(u128::from(u64::MAX)) as u64
                                })
                        })
                        .flatten();
                    let closed_at_ms = (*closed_at_ms).and_then(|ms| u64::try_from(ms).ok());
                    let hit = SessionSearchHit {
                        session_id: session_id.clone(),
                        worktree: worktree.clone(),
                        pane: session_id.clone(),
                        line: redact_session_search_line(&matched.line),
                        captured_at_ms,
                        closed_at_ms,
                    };
                    if !admit_session_search_hit(&mut hits, &mut bytes, hit)
                        .map_err(|error| ControlError::Internal(anyhow::anyhow!(error)))?
                    {
                        truncated = true;
                        break;
                    }
                }
                Ok(SessionSearchReply { hits, truncated })
            })
            .await
            .map_err(|error| ControlError::Internal(anyhow::anyhow!(error)))?
        })
    }

    fn search_tombstones<'a>(
        &'a self,
        query: &'a str,
        worktree: Option<&'a str>,
        regex: bool,
    ) -> BoxFuture<'a, ControlResult<TombstoneSearchReply>> {
        Box::pin(async move {
            if let Some(worktree) = worktree {
                self.confine_worktree(worktree).await?;
            }
            // A session actor buries its tombstone before removing its live
            // entry. Hold both maps while taking this snapshot so that overlap
            // is consistently treated as live and cannot produce an
            // immediately-unresolvable search result.
            let sessions = self.sessions.lock().await;
            let tombstones: Vec<_> = self
                .tombs
                .lock()
                .await
                .iter(now_ms())
                .filter(|(id, _)| !sessions.contains_key(*id))
                .filter(|(_, tomb)| {
                    session_search_scope_matches(worktree, tomb.meta.worktree.as_deref())
                })
                .filter_map(|(_, tomb)| {
                    let closed_at_ms = u64::try_from(tomb.exited_at_ms).ok()?;
                    Some((
                        tomb.meta.id.clone(),
                        tomb.meta.worktree.clone(),
                        tomb.meta.program.clone(),
                        closed_at_ms,
                        tomb.history_tail.clone(),
                    ))
                })
                .collect();
            drop(sessions);
            let query = query.to_string();
            let regex_mode = regex;
            let daemon_id = self.daemon_id.clone();
            let max_results = self
                .config
                .search
                .max_results
                .clamp(1, SESSION_SEARCH_MAX_RESULTS);
            tokio::task::spawn_blocking(move || {
                let mut metadata = Vec::with_capacity(tombstones.len());
                let mut owned_sources = Vec::with_capacity(tombstones.len());
                for (index, (session_id, worktree, label, closed_at_ms, lines)) in
                    tombstones.into_iter().enumerate()
                {
                    let Ok(pane_id) = u32::try_from(index) else {
                        break;
                    };
                    let mut history = thegn_core::history::HistoryBuffer::new(lines.len().max(1));
                    for line in lines {
                        history.push_line_at(line, std::time::SystemTime::UNIX_EPOCH);
                    }
                    metadata.push((session_id, worktree, label, closed_at_ms));
                    owned_sources.push((pane_id, history));
                }
                let sources: Vec<(u32, &str, &thegn_core::history::HistoryBuffer)> = owned_sources
                    .iter()
                    .enumerate()
                    .map(|(index, (id, history))| (*id, metadata[index].2.as_str(), history))
                    .collect();
                let mut engine = thegn_core::search::SearchEngine::new(
                    thegn_core::search::SearchScope::Workspace,
                    max_results,
                );
                if regex_mode {
                    engine.queue_mode(thegn_core::search::MatchMode::Regex);
                }
                engine.set_query(&query, &sources);
                if let Some(error) = engine.error() {
                    return Err(ControlError::InvalidArgument(error.to_string()));
                }
                let mut hits = Vec::new();
                let mut bytes = 0usize;
                let mut truncated = engine.truncated();
                for matched in engine.matches() {
                    let Some((session_id, worktree, label, closed_at_ms)) =
                        metadata.get(matched.pane_id as usize)
                    else {
                        continue;
                    };
                    let hit = TombstoneSearchHit {
                        session_id: session_id.clone(),
                        worktree: worktree.clone(),
                        pane: session_id.clone(),
                        label: label.clone(),
                        line: redact_session_search_line(&matched.line),
                        closed_at_ms: *closed_at_ms,
                        locator: TombstoneMatchLocator {
                            daemon_id: daemon_id.clone(),
                            session_id: session_id.clone(),
                            closed_at_ms: *closed_at_ms,
                            line_index: matched.line_idx,
                        },
                    };
                    if !admit_tombstone_search_hit(&mut hits, &mut bytes, hit)
                        .map_err(|error| ControlError::Internal(anyhow::anyhow!(error)))?
                    {
                        truncated = true;
                        break;
                    }
                }
                Ok(TombstoneSearchReply { hits, truncated })
            })
            .await
            .map_err(|error| ControlError::Internal(anyhow::anyhow!(error)))?
        })
    }

    fn tombstone_replay_tail(
        &self,
        locator: TombstoneMatchLocator,
    ) -> BoxFuture<'_, ControlResult<TombstoneReplayTail>> {
        Box::pin(async move {
            if locator.daemon_id != self.daemon_id {
                return Err(DaemonService::not_found(&locator.session_id));
            }
            let sessions = self.sessions.lock().await;
            if sessions.contains_key(&locator.session_id) {
                return Err(DaemonService::not_found(&locator.session_id));
            }
            let tombstones = self.tombs.lock().await;
            let Some(tombstone) = tombstones.get(&locator.session_id, now_ms()) else {
                return Err(DaemonService::not_found(&locator.session_id));
            };
            let closed_at_ms = u64::try_from(tombstone.exited_at_ms)
                .map_err(|_| DaemonService::not_found(&locator.session_id))?;
            if closed_at_ms != locator.closed_at_ms
                || locator.line_index >= tombstone.history_tail.len()
            {
                return Err(DaemonService::not_found(&locator.session_id));
            }
            Ok(TombstoneReplayTail {
                session_id: locator.session_id,
                closed_at_ms,
                lines: tombstone.history_tail.clone(),
                match_line_index: locator.line_index,
            })
        })
    }

    fn search_query(
        &self,
        req: thegn_svc::control::SearchQueryReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::SearchQueryReply>> {
        Box::pin(self.native_search_query(req))
    }

    fn search_replace(
        &self,
        req: thegn_svc::control::SearchReplaceReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::SearchReplaceReply>> {
        Box::pin(self.native_search_replace(req))
    }

    fn list_actions(&self) -> BoxFuture<'_, ControlResult<thegn_svc::control::ActionsListReply>> {
        Box::pin(async { super::native_actions::list() })
    }

    fn invoke_action(
        &self,
        req: thegn_svc::control::ActionInvokeReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::ActionInvokeReply>> {
        Box::pin(async move { super::native_actions::invoke(self, req).await })
    }

    fn launch_catalog(
        &self,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::LaunchCatalogReply>> {
        Box::pin(async move { self.native_launch_catalog().await })
    }

    fn launch_open(
        &self,
        req: thegn_svc::control::LaunchOpenReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::LaunchOpenReply>> {
        Box::pin(self.native_launch_open(req))
    }

    fn env_status<'a>(
        &'a self,
        worktree: &'a str,
    ) -> BoxFuture<'a, ControlResult<serde_json::Value>> {
        Box::pin(async move {
            self.confine_worktree(worktree).await?;
            let config = self.config.clone();
            let wt = worktree.to_string();
            tokio::task::spawn_blocking(move || {
                crate::cmd::env_status::control_report(&config, &wt)
            })
            .await
            .map_err(|error| {
                ControlError::Internal(anyhow::anyhow!("env status task failed: {error}"))
            })?
            .map_err(|error| ControlError::Unavailable(error.to_string()))
        })
    }

    fn fleet_list(&self) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        let config = self.config.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || crate::cmd::fleet::control_report(&config))
                .await
                .map_err(|error| {
                    ControlError::Internal(anyhow::anyhow!("fleet read task failed: {error}"))
                })?
                .map_err(|error| ControlError::Unavailable(error.to_string()))
        })
    }

    fn list_sessions(&self) -> BoxFuture<'_, ControlResult<Vec<SessionInfo>>> {
        Box::pin(async move {
            let daemon_id = self.daemon_id.clone();
            let leases: Vec<LeaseRow> = self
                .with_db(move |db| db.leases(&daemon_id))
                .await
                .unwrap_or_default();
            let sessions = self.sessions.lock().await;
            let mut out: Vec<SessionInfo> = sessions
                .values()
                .map(|e| {
                    let lease = leases
                        .iter()
                        .find(|l| l.session_id == e.meta.id && l.kind == "relay")
                        .and_then(|l| l.expires_at);
                    let live = e.live.lock().expect("live meta lock");
                    e.meta.info(&live, lease)
                })
                .collect();
            // The actor buries its tombstone before it leaves the live table,
            // so an id can briefly be in both maps; live is the fresher row.
            let live_ids: std::collections::HashSet<String> = sessions.keys().cloned().collect();
            drop(sessions);
            // Recently-finished sessions belong in the roster too: a supervisor
            // asking "which of my workers are done?" must not have to race the
            // moment of exit. They carry `exited_at_ms`, so a caller that wants
            // only live sessions filters on it (the split lookup below does).
            let now = now_ms();
            let mut tombs = self.tombs.lock().await;
            tombs.sweep(now);
            out.extend(
                tombs
                    .iter(now)
                    .filter(|(id, _)| !live_ids.contains(*id))
                    .map(|(_, t)| t.info()),
            );
            drop(tombs);
            out.sort_by_key(|s| s.created_at_ms);
            Ok(out)
        })
    }

    fn open(&self, spec: OpenSpec) -> BoxFuture<'_, ControlResult<SessionInfo>> {
        crate::daemon::producers::rearm_debounced();
        self.open_with(spec, None)
    }

    fn open_confined(
        &self,
        spec: OpenSpec,
        caller: LeadCaller,
    ) -> BoxFuture<'_, ControlResult<SessionInfo>> {
        self.open_with(spec, Some(caller))
    }

    fn fork(&self, spec: ForkSpec) -> BoxFuture<'_, ControlResult<SessionInfo>> {
        super::fork::run(self, spec)
    }

    fn attach<'a>(
        &'a self,
        client_id: &'a str,
        session: &'a str,
        kind: AttachKind,
        rows: u16,
        cols: u16,
        history: bool,
    ) -> BoxFuture<'a, ControlResult<AttachReply>> {
        // The un-principled entry is the local one (in-process host, tests).
        self.attach_as(
            LOCAL_PRINCIPAL,
            client_id,
            session,
            kind,
            rows,
            cols,
            history,
        )
    }

    fn attach_as<'a>(
        &'a self,
        principal: &'a str,
        client_id: &'a str,
        session: &'a str,
        kind: AttachKind,
        rows: u16,
        cols: u16,
        history: bool,
    ) -> BoxFuture<'a, ControlResult<AttachReply>> {
        Box::pin(async move {
            check_pty_size(rows, cols)?;
            let tx = self.live_tx(session).await?;
            let (reply_tx, reply_rx) = oneshot::channel();
            if tx
                .send(SessionMsg::Attach {
                    principal: principal.to_string(),
                    client_id: client_id.to_string(),
                    kind,
                    rows,
                    cols,
                    history,
                    reply: reply_tx,
                })
                .await
                .is_err()
            {
                return Err(self.closed_session_error(session).await);
            }
            let reply = match reply_rx.await {
                Ok(reply) => reply?,
                Err(_) => return Err(self.closed_session_error(session).await),
            };
            // Attaching cancels the relay grace period — but ONLY for an
            // interactive attach. An Observer never resizes the PTY and must not
            // hold the relay lease open (the AttachKind contract), so a watcher
            // attaching/detaching must not extend a detached session's life.
            if !matches!(kind, AttachKind::Observer) {
                self.on_session_busy(session).await;
            }
            Ok(reply)
        })
    }

    fn detach<'a>(
        &'a self,
        client_id: &'a str,
        session: &'a str,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.detach_subscription_as(LOCAL_PRINCIPAL, client_id, session, None)
    }

    fn detach_as<'a>(
        &'a self,
        principal: &'a str,
        client_id: &'a str,
        session: &'a str,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.detach_subscription_as(principal, client_id, session, None)
    }

    fn detach_subscription<'a>(
        &'a self,
        client_id: &'a str,
        session: &'a str,
        subscription: Option<u64>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.detach_subscription_as(LOCAL_PRINCIPAL, client_id, session, subscription)
    }

    fn detach_subscription_as<'a>(
        &'a self,
        principal: &'a str,
        client_id: &'a str,
        session: &'a str,
        subscription: Option<u64>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            let tx = self.entry_tx(session).await?;
            // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
            let _ = tx
                .send(SessionMsg::Detach {
                    principal: principal.to_string(),
                    client_id: client_id.to_string(),
                    subscription,
                })
                .await;
            Ok(())
        })
    }

    fn detach_attachment<'a>(
        &'a self,
        client_id: &'a str,
        session: &'a str,
        attachment_id: u64,
    ) -> BoxFuture<'a, ControlResult<()>> {
        self.detach_attachment_as(LOCAL_PRINCIPAL, client_id, session, attachment_id)
    }

    fn detach_attachment_as<'a>(
        &'a self,
        principal: &'a str,
        client_id: &'a str,
        session: &'a str,
        attachment_id: u64,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            let tx = self.entry_tx(session).await?;
            // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
            let _ = tx
                .send(SessionMsg::DetachAttachment {
                    principal: principal.to_string(),
                    client_id: client_id.to_string(),
                    attachment_id,
                })
                .await;
            Ok(())
        })
    }

    fn send_typed_input<'a>(
        &'a self,
        session: &'a str,
        bytes: Vec<u8>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            // The user's own keystrokes: record them so an injected send to
            // this pane waits out an unfinished draft (`thegn_core::input_hold`).
            let now = std::time::Instant::now();
            if let Some(entry) = self.sessions.lock().await.get_mut(session) {
                entry.draft.note_keys(&bytes, now);
            }
            self.send_input_unheld(session, bytes).await
        })
    }

    fn attach_admission(&self) -> Option<&thegn_svc::control::stream_guard::AttachAdmission> {
        // Process-global for the same reason as `ws_tickets`: one daemon
        // process serves exactly one `DaemonService`, and a field would touch
        // every construction site.
        static ADMISSION: std::sync::LazyLock<thegn_svc::control::stream_guard::AttachAdmission> =
            std::sync::LazyLock::new(Default::default);
        Some(&ADMISSION)
    }

    fn feed_admission(&self) -> Option<&thegn_svc::control::stream_guard::FeedAdmission> {
        static ADMISSION: std::sync::LazyLock<thegn_svc::control::stream_guard::FeedAdmission> =
            std::sync::LazyLock::new(thegn_svc::control::stream_guard::AttachAdmission::feeds);
        Some(&ADMISSION)
    }

    fn paste<'a>(&'a self, session: &'a str, text: String) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            if text.len() > thegn_svc::control::MAX_PASTE_BYTES {
                return Err(ControlError::ResourceExhausted(format!(
                    "paste exceeds {} bytes",
                    thegn_svc::control::MAX_PASTE_BYTES
                )));
            }
            // Same takeover rule as `send_input`: a paste is never a
            // Lead-confined input (the Lead cannot attach), so a human pasting
            // into a Lead-opened worker takes it over.
            if let Some(entry) = self.sessions.lock().await.get_mut(session)
                && entry.lead_opener.take().is_some()
            {
                tracing::info!(target: "thegn::daemon", session, "non-Lead input: Lead input to this session is now refused");
            }
            let tx = self.live_tx(session).await?;
            tx.send(SessionMsg::Paste { text })
                .await
                .map_err(|_| Self::not_found(session))
        })
    }

    fn send_input<'a>(
        &'a self,
        session: &'a str,
        bytes: Vec<u8>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            self.wait_for_injected_input(session).await;
            self.send_input_unheld(session, bytes).await
        })
    }

    fn lead_input_precheck<'a>(
        &'a self,
        session: &'a str,
        caller: LeadCaller,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            let _mailbox = self.lead_input_precheck(session, b"x\r", &caller).await?;
            thegn_svc::control::http::audit_lead_allowed(
                &caller.pairing_id,
                &caller.label,
                thegn_core::control::Verb::SendInput,
                session,
            );
            Ok(())
        })
    }

    fn send_input_confined<'a>(
        &'a self,
        session: &'a str,
        bytes: Vec<u8>,
        caller: LeadCaller,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            self.wait_for_injected_input(session).await;
            let tx = self.lead_input_precheck(session, &bytes, &caller).await?;
            thegn_svc::control::http::audit_lead_allowed(
                &caller.pairing_id,
                &caller.label,
                thegn_core::control::Verb::SendInput,
                session,
            );
            tx.send(SessionMsg::Stdin(bytes))
                .await
                .map_err(|_| Self::not_found(session))
        })
    }

    fn send_input_sequenced<'a>(
        &'a self,
        principal: &'a str,
        client_id: &'a str,
        session: &'a str,
        seq: u64,
        bytes: Vec<u8>,
    ) -> BoxFuture<'a, ControlResult<u64>> {
        Box::pin(async move {
            // Same takeover rule as `send_input`: a sequenced input is never a
            // Lead-confined one, so the user typing through an attach stream
            // takes the session over and the Lead may no longer type into it.
            if let Some(entry) = self.sessions.lock().await.get_mut(session)
                && entry.lead_opener.take().is_some()
            {
                tracing::info!(target: "thegn::daemon", session, "non-Lead input: Lead input to this session is now refused");
            }
            let tx = self.live_tx(session).await?;
            let (reply_tx, reply_rx) = oneshot::channel();
            tx.send(SessionMsg::SequencedStdin {
                principal: principal.to_owned(),
                client_id: client_id.to_owned(),
                seq,
                bytes,
                reply: reply_tx,
            })
            .await
            .map_err(|_| Self::not_found(session))?;
            reply_rx.await.map_err(|_| Self::not_found(session))
        })
    }
    fn resize<'a>(
        &'a self,
        session: &'a str,
        rows: u16,
        cols: u16,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            check_pty_size(rows, cols)?;
            let tx = self.live_tx(session).await?;
            tx.send(SessionMsg::Resize { rows, cols })
                .await
                .map_err(|_| Self::not_found(session))
        })
    }

    fn session_facts<'a>(&'a self, session: &'a str) -> BoxFuture<'a, ControlResult<SessionFacts>> {
        Box::pin(async move {
            // During teardown an id may briefly exist in both maps; the live
            // entry is the fresher answer.
            let live = self.sessions.lock().await.get(session).map(|entry| {
                let actor_identified = entry.live.lock().map(|live| live.agent).unwrap_or(false);
                (
                    entry.meta.worktree.clone(),
                    entry.meta.program.clone(),
                    entry.meta.agent_launch || actor_identified,
                )
            });
            let (worktree, program, agent_launch, live) = match live {
                Some((worktree, program, agent_launch)) => (worktree, program, agent_launch, true),
                None => {
                    let tombs = self.tombs.lock().await;
                    match tombs.get(session, now_ms()) {
                        Some(tomb) => (
                            tomb.meta.worktree.clone(),
                            tomb.meta.program.clone(),
                            tomb.meta.agent_launch,
                            false,
                        ),
                        None => return Err(Self::not_found(session)),
                    }
                }
            };
            let is_agent_pane =
                agent_launch || super::session::is_agent_program(&program, &self.config);
            Ok(SessionFacts {
                worktree,
                is_agent_pane,
                live,
            })
        })
    }

    fn snapshot<'a>(&'a self, session: &'a str) -> BoxFuture<'a, ControlResult<EventFrame>> {
        Box::pin(async move {
            let tx = match self.lookup(session).await {
                Lookup::Live(tx) => tx,
                // The whole point of a tombstone: reading an agent's last words
                // a moment after it exited is the common case, not an error.
                Lookup::Dead(t) => return Ok(t.final_screen.clone()),
                Lookup::Unknown => return Err(Self::not_found(session)),
            };
            let (reply_tx, reply_rx) = oneshot::channel();
            if tx
                .send(SessionMsg::Snapshot { reply: reply_tx })
                .await
                .is_err()
            {
                return self
                    .tombstone(session)
                    .await
                    .map(|t| t.final_screen)
                    .ok_or_else(|| Self::not_found(session));
            }
            match reply_rx.await {
                Ok(frame) => Ok(frame),
                Err(_) => self
                    .tombstone(session)
                    .await
                    .map(|t| t.final_screen)
                    .ok_or_else(|| Self::not_found(session)),
            }
        })
    }

    fn kill<'a>(&'a self, session: &'a str) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            match self.lookup(session).await {
                Lookup::Live(tx) => {
                    // best-effort: a closed mailbox means the actor is already
                    // tearing down, which is what Kill asked for.
                    let _ = tx.send(SessionMsg::Kill).await; // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                    self.on_session_busy(session).await; // drop any lease with it
                    // Closing a session closes the sessions it opened (a hosted
                    // TUI's panes), so they are not left running unowned. A
                    // parent that merely EXITS does not cascade: its children
                    // follow the ordinary detach / relay-lease rule, exactly as
                    // when a TUI quits normally.
                    let children: Vec<String> = self
                        .sessions
                        .lock()
                        .await
                        .iter()
                        .filter(|(_, entry)| entry.meta.parent_session.as_deref() == Some(session))
                        .map(|(id, _)| id.clone())
                        .collect();
                    for child in children {
                        if let Err(error) = self.kill(&child).await {
                            tracing::warn!(target: "thegn::daemon", parent = %session, %child, %error, "could not close a child session");
                        }
                    }
                    Ok(())
                }
                // Killing something already dead is what the caller wanted.
                Lookup::Dead(_) => Ok(()),
                Lookup::Unknown => Err(Self::not_found(session)),
            }
        })
    }

    fn record_session<'a>(
        &'a self,
        session: &'a str,
        spec: RecordSpec,
    ) -> BoxFuture<'a, ControlResult<RecordStatus>> {
        Box::pin(async move {
            let tx = match self.lookup(session).await {
                Lookup::Live(tx) => tx,
                // A finished session can't record, but its tombstone still knows
                // where the finalized `.cast` was written.
                Lookup::Dead(t) => {
                    return Ok(RecordStatus {
                        recording: false,
                        path: t
                            .recording
                            .as_ref()
                            .map(|p| p.to_string_lossy().into_owned()),
                        bytes: 0,
                        capped: false,
                        // A tombstone only knows where the file went; the live
                        // actor already logged/reported any finalize failure.
                        truncated: None,
                        dropped_bytes: 0,
                        stopping: false,
                    });
                }
                Lookup::Unknown => return Err(Self::not_found(session)),
            };
            let (reply_tx, reply_rx) = oneshot::channel();
            tx.send(SessionMsg::Record {
                spec,
                reply: reply_tx,
            })
            .await
            .map_err(|_| Self::not_found(session))?;
            reply_rx.await.map_err(|_| Self::not_found(session))?
        })
    }

    fn open_worktree<'a>(
        &'a self,
        repo: &'a str,
        branch: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            if let Some(branch) = branch {
                thegn_core::identity::validate_path_identity_name(branch, "branch name", true)
                    .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
                thegn_core::git_operand::branch_name(branch)
                    .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
            }
            // Same channel `thegn open` uses: the v37 intents mailbox, drained
            // by a running compositor (~1s). Branch selection is a compositor
            // concern; the intent carries the repo target.
            let repo = repo.to_string();
            self.with_db(move |db| {
                let payload = serde_json::to_string(&thegn_core::models::FocusIntent { repo })?;
                db.put_intent("focus_workspace", &payload)?;
                Ok(())
            })
            .await
        })
    }

    fn open_editor(&self, target: EditorTarget) -> BoxFuture<'_, ControlResult<()>> {
        Box::pin(async move {
            // The daemon only relays a validated target to the compositor. In
            // particular, provider selection and every executable detail stay
            // out of this mailbox and are resolved from trusted local config
            // when the compositor claims the intent.
            let worktree = target.worktree().to_string_lossy().into_owned();
            let path = target
                .relative_file()
                .map(|p| p.to_string_lossy().into_owned());
            let payload = serde_json::json!({
                "worktree": worktree,
                "path": path,
                "line": target.line(),
                "col": target.col(),
                "source": "control_api",
            });
            self.with_db(move |db| {
                db.put_intent("open_editor", &serde_json::to_string(&payload)?)?;
                Ok(())
            })
            .await
        })
    }

    fn preview_fetch(
        &self,
        request: PreviewFetchRequest,
    ) -> BoxFuture<'_, ControlResult<PreviewFetchReply>> {
        Box::pin(async move {
            let diagnostic = if request.include_console {
                request
                    .worktree
                    .as_deref()
                    .and_then(crate::preview::diagnostic_snapshot)
            } else {
                None
            };
            let config = self.config.preview.clone();
            tokio::task::spawn_blocking(move || {
                crate::preview_fetch::fetch(&config, request, diagnostic)
            })
            .await
            .map_err(|error| {
                ControlError::Internal(anyhow::anyhow!("preview fetch task join: {error}"))
            })?
            .map_err(|error| match error {
                crate::preview_fetch::FetchError::Invalid(message) => {
                    ControlError::InvalidArgument(message)
                }
                crate::preview_fetch::FetchError::Precondition(message) => {
                    ControlError::FailedPrecondition(message)
                }
                crate::preview_fetch::FetchError::Limit(message) => {
                    ControlError::ResourceExhausted(message)
                }
                crate::preview_fetch::FetchError::Timeout => {
                    ControlError::Unavailable("preview fetch timed out".into())
                }
                crate::preview_fetch::FetchError::Transport(message) => {
                    ControlError::Unavailable(message)
                }
            })
        })
    }

    fn wait<'a>(
        &'a self,
        session: &'a str,
        cond: WaitCondition,
        timeout_ms: Option<i64>,
    ) -> BoxFuture<'a, ControlResult<WaitOutcome>> {
        Box::pin(async move {
            // Subscribe FIRST, always. Everything below re-checks the world
            // afterwards, so a transition that lands during the check is still
            // waiting on the feed rather than lost in the gap.
            let mut rx = self.events.subscribe();
            let exit_result = self.exit_result_slot(session).await;

            // ONE lookup, and every branch below works off its answer. A second
            // lookup would race the actor's teardown: a session that buries its
            // tombstone and leaves the table in between would read as a 404 or a
            // conflict, though a closed session still answers. The live sender
            // stays valid for the whole call (a send to a gone actor simply
            // fails), and the feed was subscribed first, so a later exit is seen.
            //
            // A dead session answers every condition at once. No supervisor
            // should ever block on a corpse, and the exit code is the answer it
            // actually wanted.
            let tx = match self.lookup(session).await {
                Lookup::Live(tx) => tx,
                Lookup::Unknown => return Err(Self::not_found(session)),
                Lookup::Dead(t) => {
                    if let WaitCondition::OutputMatches { regex } = &cond {
                        // ...except a pattern that genuinely appears in the retained
                        // tail: it did match, and saying "exited" would be a lie.
                        let re = thegn_core::output_match::compile_wait_regex(regex)
                            .map_err(|e| ControlError::Conflict(e.to_string()))?;
                        if thegn_core::output_match::first_match_line(
                            &re,
                            t.history_tail.iter().map(String::as_str),
                        )
                        .is_some()
                        {
                            return Ok(WaitOutcome {
                                matched: true,
                                condition: "output_matches".into(),
                                exit_code: t.exit_code,
                            });
                        }
                    }
                    return Ok(Self::exited_outcome(&t));
                }
            };

            // The actor inserts its tombstone before broadcasting SessionExit.
            // If this request subscribed just after that broadcast but looked
            // up the still-present live entry before teardown removed it, the
            // feed cannot deliver the frame retroactively. Recheck only the
            // tombstone (never the session table) to close that handoff.
            if let Some(t) = self.tombstone(session).await {
                if let WaitCondition::OutputMatches { regex } = &cond {
                    let re = thegn_core::output_match::compile_wait_regex(regex)
                        .map_err(|e| ControlError::Conflict(e.to_string()))?;
                    if thegn_core::output_match::first_match_line(
                        &re,
                        t.history_tail.iter().map(String::as_str),
                    )
                    .is_some()
                    {
                        return Ok(WaitOutcome {
                            matched: true,
                            condition: "output_matches".into(),
                            exit_code: t.exit_code,
                        });
                    }
                }
                return Ok(Self::exited_outcome(&t));
            }

            match cond {
                // Event-driven, never polled: block on the feed until the
                // target session exits. The session was live at the lookup and
                // the feed predates it, so its exit frame is still ahead of us.
                WaitCondition::Exited => {
                    drop(tx);
                    let retained = exit_result.clone();
                    let feed = async {
                        loop {
                            match rx.recv().await {
                                Ok(frame) => {
                                    if let EventFrame::SessionExit { session: s, code } = &*frame
                                        && s == session
                                    {
                                        return WaitOutcome {
                                            matched: true,
                                            condition: "exited".into(),
                                            exit_code: *code,
                                        };
                                    }
                                }
                                // A lagging receiver skipped events, maybe this
                                // session's exit. A corpse sends nothing more, so
                                // level-check before going back to `recv`
                                // (THE-3646).
                                Err(broadcast::error::RecvError::Lagged(_)) => {
                                    if let Some(out) =
                                        retained.as_deref().and_then(Self::retained_exit)
                                    {
                                        return out;
                                    }
                                    if let Some(out) = self.exit_level_check(session).await {
                                        return out;
                                    }
                                }
                                Err(broadcast::error::RecvError::Closed) => {
                                    return WaitOutcome {
                                        matched: true,
                                        condition: "exited".into(),
                                        exit_code: None,
                                    };
                                }
                            }
                        }
                    };
                    match timeout_ms {
                        Some(ms) if ms >= 0 => {
                            let dur = std::time::Duration::from_millis(ms as u64);
                            Ok(tokio::time::timeout(dur, feed)
                                .await
                                .unwrap_or(WaitOutcome {
                                    matched: false,
                                    condition: "exited".into(),
                                    exit_code: None,
                                }))
                        }
                        _ => Ok(feed.await),
                    }
                }
                // The agent-state conditions, off the daemon's per-session
                // observer of the activity FSM.
                WaitCondition::Idle | WaitCondition::Blocked | WaitCondition::Done => {
                    let want = match cond {
                        WaitCondition::Idle => PaneAgentState::Idle,
                        WaitCondition::Blocked => PaneAgentState::Blocked,
                        _ => PaneAgentState::Done,
                    };
                    let label = state_label(want);

                    // Level check before blocking: a condition that is ALREADY
                    // true must resolve now, not wait for a transition that has
                    // already happened.
                    if let Some(p) = probe(&tx).await
                        && satisfied(&p, want)
                    {
                        return Ok(WaitOutcome {
                            matched: true,
                            condition: label.into(),
                            exit_code: None,
                        });
                    }

                    drop(tx);
                    let feed = await_state(self, &mut rx, session, want, label, exit_result);
                    Ok(with_timeout(feed, timeout_ms, label).await)
                }
                // Output matching lives in the actor: it owns the ANSI-stripped
                // scrollback, and the event feed carries no text.
                WaitCondition::OutputMatches { ref regex } => {
                    let re = thegn_core::output_match::compile_wait_regex(regex)
                        // Compiled here, not in the actor: a bad pattern is the
                        // caller's mistake and deserves a 4xx, not an internal
                        // error raised from a task nobody is awaiting.
                        .map_err(|e| ControlError::Conflict(e.to_string()))?;
                    let (reply_tx, reply_rx) = oneshot::channel();
                    let sent = tx
                        .send(SessionMsg::WatchOutput {
                            re: Box::new(re),
                            reply: reply_tx,
                        })
                        .await;
                    drop(tx);
                    if sent.is_err() {
                        // If the tombstone is not visible yet, wait for the
                        // actor's exit frame; publication follows the tombstone.
                        let feed =
                            self.exited_after_live_feed(&mut rx, session, exit_result.clone());
                        return Ok(with_timeout(feed, timeout_ms, "output_matches").await);
                    }

                    // The actor checks the retained scrollback on receipt, so a
                    // pattern that already scrolled past resolves immediately;
                    // otherwise this waits for a future line. A closed channel
                    // means the session ended first.
                    let feed = async {
                        match reply_rx.await {
                            Ok(_) => WaitOutcome {
                                matched: true,
                                condition: "output_matches".into(),
                                exit_code: None,
                            },
                            // The session ended before the pattern appeared.
                            // Its tombstone was buried before the exit became
                            // observable, so the outcome is knowable here — and
                            // a supervisor that waited on a line it never got
                            // still has to tell a clean finish from a crash.
                            // The actor buries the tombstone before dropping
                            // the matcher, so read it first; fall back to the
                            // exit frame only if it is not visible yet.
                            Err(_) => match self.tombstone(session).await {
                                Some(t) => Self::exited_outcome(&t),
                                None => {
                                    self.exited_after_live_feed(
                                        &mut rx,
                                        session,
                                        exit_result.clone(),
                                    )
                                    .await
                                }
                            },
                        }
                    };
                    Ok(with_timeout(feed, timeout_ms, "output_matches").await)
                }
            }
        })
    }

    fn list_worktrees(
        &self,
    ) -> BoxFuture<'_, ControlResult<Vec<thegn_svc::control::WorktreeInfo>>> {
        Box::pin(async move {
            // The DB is the resurrection cache for worktrees (git is the source
            // of truth for their *state*); listing registrations is a cache read,
            // off the runtime's worker threads like every other DB call here.
            let rows = self
                .with_db(move |db| {
                    use thegn_core::store::WorkspaceStore;
                    db.worktrees()
                })
                .await?;
            let worktrees = tokio::task::spawn_blocking(move || {
                let observations = crate::worktree_snapshot::observe_rows(
                    &*crate::git_handle::get(),
                    &rows,
                    // A control-API listing must not wake a suspended sandbox.
                    crate::worktree_snapshot::RemoteRead::BridgedOnly,
                );
                rows.into_iter()
                    .map(|r| thegn_svc::control::WorktreeInfo {
                        id: super::views::worktree_id(&r.worktree),
                        path: r.worktree.clone(),
                        branch: observations
                            .get(&r.worktree)
                            .map(|observation| observation.display_branch(&r.branch).unwrap_or(""))
                            .unwrap_or(&r.branch)
                            .to_string(),
                        repo_root: r.repo_root,
                        location: r.location,
                        created_at: r.created_at,
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .map_err(|e| {
                ControlError::Internal(anyhow::anyhow!("worktree snapshot task join: {e}"))
            })?;
            let roster = worktrees
                .iter()
                .map(|worktree| (worktree.id.clone(), worktree.path.clone()))
                .collect::<Vec<_>>();
            self.views.register_paths(&roster);
            Ok(worktrees)
        })
    }

    fn git_status<'a>(
        &'a self,
        worktree: &'a str,
    ) -> BoxFuture<'a, ControlResult<Vec<GitFileStatus>>> {
        Box::pin(async move {
            self.confine_worktree(worktree).await?;
            let wt = worktree.to_string();
            let location = self
                .with_db({
                    let wt = wt.clone();
                    move |db| {
                        use thegn_core::store::WorkspaceStore;
                        Ok(db
                            .worktrees()?
                            .into_iter()
                            .find(|row| row.worktree == wt)
                            .map(|row| row.location)
                            .unwrap_or_default())
                    }
                })
                .await?;
            tokio::task::spawn_blocking(move || {
                let loc = thegn_core::remote::GitLoc::from_db(&wt, Some(&location));
                if loc.is_remote() && thegn_svc::bridge::for_loc(&loc).is_none() {
                    anyhow::bail!("remote worktree is unavailable in bridged-only status mode");
                }
                let files = CliGit.status(&loc)?;
                // The discard blobs of the listed files, in one git call.
                let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
                let blobs =
                    super::cr1_rows::worktree_blobs(&loc, std::path::Path::new(&wt), &paths);
                Ok::<_, anyhow::Error>(
                    files
                        .iter()
                        .zip(blobs)
                        .map(|(f, blob)| GitFileStatus {
                            path: f.path.clone(),
                            code: format!("{}{}", f.staged, f.unstaged),
                            blob,
                        })
                        .collect(),
                )
            })
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("git task join: {e}")))?
            .map_err(ControlError::Internal)
        })
    }

    fn git_stage<'a>(
        &'a self,
        worktree: &'a str,
        paths: &'a [String],
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            // Staging takes the index lock: it must not overlap a commit, a
            // sync or any other mutation on this worktree.
            let reservation = super::native_rows::reserve_git_mutation(worktree)?;
            self.confine_worktree(worktree).await?;
            let wt = worktree.to_string();
            let paths = paths.to_vec();
            let done = super::native_rows::spawn_git_mutation(Some(reservation), {
                let wt = wt.clone();
                move || crate::gitmut::control_stage(std::path::Path::new(&wt), &paths)
            })
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("git task join: {e}")))?
            .map_err(ControlError::Internal);
            // The panel's git section changed.
            self.views.poke(&thegn_core::view::TopicId::Panel(wt));
            done
        })
    }

    fn git_commit<'a>(
        &'a self,
        worktree: &'a str,
        message: &'a str,
    ) -> BoxFuture<'a, ControlResult<String>> {
        self.git_commit_guarded(worktree, message, None)
    }

    fn git_commit_guarded<'a>(
        &'a self,
        worktree: &'a str,
        message: &'a str,
        expected_index_tree: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<String>> {
        Box::pin(async move {
            let _reservation = super::native_rows::reserve_git_mutation(worktree)?;
            self.confine_worktree(worktree).await?;
            let wt = worktree.to_string();
            let message = message.to_string();
            let expected = expected_index_tree.map(str::to_owned);
            let done = super::native_rows::spawn_git_mutation(Some(_reservation), {
                let wt = wt.clone();
                move || {
                    crate::gitmut::control_commit(
                        std::path::Path::new(&wt),
                        &message,
                        expected.as_deref(),
                    )
                }
            })
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("git task join: {e}")))?
            .map_err(|error| {
                match error.downcast_ref::<crate::gitmut::IndexChanged>() {
                    Some(changed) => ControlError::FailedPrecondition(changed.to_string()),
                    None => ControlError::Internal(error),
                }
            });
            // The panel's git section changed.
            self.views.poke(&thegn_core::view::TopicId::Panel(wt));
            done
        })
    }

    fn merge_add<'a>(&'a self, worktree: &'a str) -> BoxFuture<'a, ControlResult<String>> {
        Box::pin(async move {
            let wt = worktree.to_string();
            let cfg = self.config.clone();
            let lookup = wt.clone();
            let registered = self
                .with_db(move |db| crate::merge_ops::registered_remote_worktree(db, &lookup))
                .await?;
            if let Some(registered) = registered {
                // Resolve provider/SSH Git state without holding the daemon DB
                // mutex, then atomically re-check the registry facts before the
                // host-owned queue row is written.
                let prepared = tokio::task::spawn_blocking({
                    let cfg = cfg.clone();
                    move || crate::merge_ops::prepare_remote_enqueue(&cfg, registered)
                })
                .await
                .map_err(|e| ControlError::Internal(anyhow::anyhow!("merge task join: {e}")))?
                .map_err(|_| {
                    ControlError::FailedPrecondition(
                        "remote merge enqueue was refused; verify the worktree and repository state, then retry"
                            .into(),
                    )
                })?;
                return self
                    .with_db(move |db| crate::merge_ops::commit_remote_enqueue(&cfg, db, &prepared))
                    .await;
            }
            // Exact remote lookup deliberately precedes local confinement. A
            // local row (or local path alias) still goes through canonical
            // membership checking before any Git command is allowed.
            self.confine_worktree(worktree).await?;
            // Fresh DB handle (like the CLI) so we don't hold the daemon's shared
            // db lock across the local git subprocesses `enqueue_worktree` runs.
            tokio::task::spawn_blocking(move || {
                let db = thegn_core::db::Db::open()?;
                crate::merge_ops::enqueue_worktree(&cfg, &db, std::path::Path::new(&wt))
            })
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("merge task join: {e}")))?
            .map_err(merge_queue_control_error)
        })
    }

    fn merge_clear<'a>(&'a self, worktree: &'a str) -> BoxFuture<'a, ControlResult<usize>> {
        let cfg = self.config.clone();
        Box::pin(async move {
            // An exact remote id is registry-authorized for location adapters,
            // but merge.clear invokes local Git and must never treat that opaque
            // id as a host path. Resolve a registered local target first.
            let requested = worktree.to_string();
            let wt = self
                .with_db(move |db| {
                    use thegn_core::store::WorkspaceStore;
                    let rows = db.worktrees()?;
                    Ok(registered_local_worktree(&rows, &requested, |path| {
                        std::fs::canonicalize(path)
                            .unwrap_or_else(|_| std::path::PathBuf::from(path))
                    }))
                })
                .await?
                .ok_or_else(|| {
                    ControlError::NotFound(format!(
                        "worktree not registered with thegn: {worktree}"
                    ))
                })?;
            tokio::task::spawn_blocking(move || {
                let db = thegn_core::db::Db::open()?;
                let root = crate::merge_ops::repo_root_of(std::path::Path::new(&wt))
                    .ok_or_else(|| anyhow::anyhow!("{wt}: not inside a git repository"))?;
                crate::merge_ops::clear_repo(&cfg, &db, &root)
            })
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("merge task join: {e}")))?
            .map_err(merge_queue_control_error)
        })
    }

    fn merge_list<'a>(
        &'a self,
        worktree: &'a str,
    ) -> BoxFuture<'a, ControlResult<Vec<thegn_core::db::MergeQueueRow>>> {
        Box::pin(async move {
            // Confined like every control-plane git/merge verb: the repo root
            // comes from the registry, never from running git on the caller's
            // string. A path thegn does not know has no thegn queue, so it reads
            // as an empty queue (the MCP contract), identically for a real
            // unregistered repo, a non-repo and a missing path.
            let (workspaces, worktrees) = self
                .with_db(|db| {
                    use thegn_core::store::WorkspaceStore;
                    Ok((db.workspaces()?, db.worktrees()?))
                })
                .await?;
            let requested = worktree.to_string();
            tokio::task::spawn_blocking(move || {
                let Some(root) =
                    registered_merge_root(&workspaces, &worktrees, &requested, |path| {
                        std::fs::canonicalize(path)
                            .unwrap_or_else(|_| std::path::PathBuf::from(path))
                    })
                else {
                    return Ok(Vec::new());
                };
                let db = thegn_core::db::Db::open()?;
                crate::merge_driver::rows_for_registered_repo(&db, &root)
            })
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("merge task join: {e}")))?
            .map_err(ControlError::Internal)
        })
    }

    /// `pr.status`: a pure projection of the `pr_cache` table (the TTL'd
    /// read-through cache the sidebar/panel hydrate from) — one row per
    /// worktree whose cached `gh pr view` JSON still parses. The forge is the
    /// source of truth; `fetched_at` carries each row's staleness. Rows whose
    /// JSON no longer parses are skipped, not errors: a cache read must never
    /// fail on one stale entry.
    fn pr_status(&self) -> BoxFuture<'_, ControlResult<Vec<thegn_svc::control::PrStatusRow>>> {
        Box::pin(async move {
            let rows = self
                .with_db(|db| {
                    use thegn_core::store::CacheStore;
                    db.list_pr_cache()
                })
                .await?;
            Ok(rows
                .into_iter()
                .filter_map(|(worktree, json, fetched_at)| {
                    let st: thegn_core::forge::model::PrStatus =
                        serde_json::from_str(&json).ok()?;
                    Some(thegn_svc::control::PrStatusRow {
                        worktree,
                        branch: st.head_ref_name,
                        number: st.number,
                        title: st.title,
                        state: st.state,
                        url: st.url,
                        is_draft: st.is_draft,
                        fetched_at,
                    })
                })
                .collect())
        })
    }

    fn pr_queue_list<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, ControlResult<thegn_svc::control::PrQueueListReply>> {
        Box::pin(async move { self.native_pr_queue_list(repo).await })
    }

    fn pr_queue_add(
        &self,
        req: thegn_svc::control::PrQueueAddReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::PrQueueAddReply>> {
        Box::pin(async move { self.native_pr_queue_add(req).await })
    }

    fn pr_queue_refresh(
        &self,
        req: thegn_svc::control::PrQueueRefreshReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::PrQueueRefreshReply>> {
        Box::pin(async move { self.native_pr_queue_refresh(req).await })
    }

    fn info_get(
        &self,
        query: thegn_svc::control::InfoQuery,
        full: bool,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::InfoReply>> {
        Box::pin(async move { self.native_info_get(query, full).await })
    }

    fn placement_inspect(
        &self,
        query: thegn_svc::control::PlacementInspectQuery,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::PlacementInspectReply>> {
        Box::pin(async move { self.native_placement_inspect(query).await })
    }

    /// `ci.runs`: cache-first run history. A provider miss is deliberately
    /// isolated in `spawn_blocking`; control requests must never make the
    /// daemon's async runtime wait on `gh`/`glab`.
    fn ci_runs<'a>(
        &'a self,
        worktree: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, ControlResult<thegn_svc::control::CiRunsReply>> {
        Box::pin(async move {
            let requested = crate::ci_refresh::daemon_ci_runs_limit(limit, self.config.ci.max_runs)
                .map_err(ControlError::InvalidArgument)?;
            let path = if worktree.is_empty() {
                std::env::current_dir().map_err(|e| ControlError::Internal(e.into()))?
            } else {
                std::path::PathBuf::from(worktree)
            };
            let path_string = path.to_string_lossy().into_owned();
            self.confine_worktree(&path_string).await?;
            let location = self
                .with_db({
                    let path_string = path_string.clone();
                    move |db| {
                        use thegn_core::store::WorkspaceStore;
                        Ok(db
                            .worktrees()?
                            .into_iter()
                            .find(|row| row.worktree == path_string)
                            .map(|row| row.location)
                            .unwrap_or_default())
                    }
                })
                .await?;
            let registered_loc = thegn_core::remote::GitLoc::from_db(&path_string, Some(&location));
            if registered_loc.is_remote() && thegn_svc::bridge::for_loc(&registered_loc).is_none() {
                return Err(ControlError::Unavailable(
                    "remote CI status is unavailable while its sandbox is suspended".into(),
                ));
            }
            let worktree_key = thegn_core::remote::GitLoc::worktree_cache_key(&path);
            let branch_path = path.clone();
            let branch_location = location.clone();
            let branch_cfg = self.config.ci.clone();
            let (branch, context, repo_root, caps) = tokio::task::spawn_blocking(move || {
                let loc = thegn_core::remote::GitLoc::from_db(
                    &branch_path.to_string_lossy(),
                    Some(&branch_location),
                );
                if loc.is_remote() && thegn_svc::bridge::for_loc(&loc).is_none() {
                    return (
                        None,
                        None,
                        branch_path.clone(),
                        thegn_svc::control::CiControlCaps::default(),
                    );
                }
                let branch = loc
                    .git_out(&["rev-parse", "--abbrev-ref", "HEAD"])
                    // A detached HEAD reports the literal "HEAD": that is not a
                    // branch, so neither the provider filter nor the cache key
                    // may use it.
                    .filter(|branch| !branch.is_empty() && branch != "HEAD");
                let context = thegn_svc::ci::cache_context(&loc, &branch_cfg);
                let caps = thegn_svc::ci::provider_for(&loc, &branch_cfg)
                    .map(|provider| provider.caps())
                    .map(|caps| thegn_svc::control::CiControlCaps {
                        trigger: caps.trigger,
                        rerun_all: caps.rerun_all,
                        rerun_failed: caps.rerun_failed,
                        rerun_failed_or_canceled: caps.rerun_failed_or_canceled,
                        cancel: caps.cancel,
                    })
                    .unwrap_or_default();
                let repo_root = thegn_core::repo::main_worktree(&branch_path)
                    .unwrap_or_else(|| branch_path.clone());
                (branch, context, repo_root, caps)
            })
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("CI runs task join: {e}")))?;
            let key = branch
                .as_deref()
                .filter(|branch| !branch.is_empty() && *branch != "HEAD")
                .map(|branch| crate::ci_refresh::repo_branch_ci_cache_key(&repo_root, branch))
                .unwrap_or_else(|| worktree_key.clone());
            let cached = self
                .with_db({
                    let key = key.clone();
                    let worktree_key = worktree_key.clone();
                    move |db| {
                        use thegn_core::store::CacheStore;
                        match db.get_ci_cache_entry(&key)? {
                            Some(entry) => Ok(Some(entry)),
                            None if key != worktree_key => db.get_ci_cache_entry(&worktree_key),
                            None => Ok(None),
                        }
                    }
                })
                .await
                .ok()
                .flatten()
                .and_then(|(json, cached_branch, fetched_at)| {
                    thegn_core::ci::decode_run_cache(&json)
                        .map(|cache| (cache, cached_branch, fetched_at))
                });
            if let Some((mut cache, cached_branch, fetched_at)) = cached.clone()
                && crate::ci_refresh::daemon_ci_cache_usable(
                    &cached_branch,
                    branch.as_deref(),
                    fetched_at,
                    thegn_core::util::now(),
                    self.config.ci.ttl_secs,
                )
                && thegn_core::ci::cache_context_matches(&cache.context, context.as_deref())
            {
                let before = cache.runs.len();
                cache
                    .runs
                    .retain(|run| thegn_svc::ci::validate_ci_id(&run.id).is_ok());
                cache.discarded_rows += before - cache.runs.len();
                cache.runs.truncate(requested);
                return Ok(thegn_svc::control::CiRunsReply {
                    worktree: path_string.clone(),
                    runs: serde_json::to_value(cache.runs).unwrap_or_default(),
                    discarded_rows: cache.discarded_rows,
                    source: "cache".into(),
                    fetched_at,
                    stale_reason: None,
                    caps,
                });
            }

            let last_good = cached.and_then(|(cache, cached_branch, fetched_at)| {
                crate::ci_refresh::daemon_ci_cache_last_good(
                    &cached_branch,
                    branch.as_deref(),
                    &cache.context,
                    context.as_deref(),
                )
                .then_some(crate::ci_refresh::LastGoodRuns { cache, fetched_at })
            });

            let cfg = self.config.ci.clone();
            // The provider list is written through as the shared repo/branch
            // cache row the panel, sidebar and log ingestion read, so fetch the
            // configured history depth and truncate only this reply.
            let fetch_limit = crate::ci_refresh::daemon_ci_provider_limit(requested, cfg.max_runs);
            let provider_path = path.clone();
            let provider_location = location.clone();
            let provider_branch = branch.clone();
            let runs_permit =
                acquire_fetch_permit(&CI_RUNS_FETCH_PERMITS, CI_RUNS_FETCH_PERMIT_WAIT)
                    .await
                    .map_err(|CiLogFetchBusy| runs_busy_error())?;
            let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let _cancel_on_drop = CancelOnDrop(cancel.clone());
            let fetched = tokio::task::spawn_blocking(move || {
                let _runs_permit = runs_permit;
                let loc = thegn_core::remote::GitLoc::from_db(
                    &provider_path.to_string_lossy(),
                    Some(&provider_location),
                );
                match thegn_svc::ci::provider_and_context_for_cancellable(&loc, &cfg, cancel) {
                    Some((client, context)) => (
                        Some(
                            client
                                .runs(&loc, provider_branch.as_deref(), fetch_limit)
                                .map_err(|error| anyhow::anyhow!("CI provider: {error}"))
                                .map_err(|error| format!("{error:#}")),
                        ),
                        context,
                    ),
                    None => (None, None),
                }
            })
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("CI runs task join: {e}")))?;
            let (fetched, provider_context) = fetched;
            let reply = crate::ci_refresh::daemon_runs_outcome(
                fetched,
                last_good,
                thegn_core::util::now(),
                requested,
            )?;
            if reply.write_cache
                && let Ok(json) = serde_json::to_string(&thegn_core::ci::CiRunCache {
                    runs: reply.runs.clone(),
                    discarded_rows: reply.discarded_rows,
                    context: provider_context.clone().unwrap_or_default(),
                })
            {
                let path_for_write = path.clone();
                let branch_for_write = branch.clone();
                let context_for_write = provider_context.clone();
                let _ = self
                    .with_db(move |db| {
                        crate::ci_refresh::put_ci_cache_write_through(
                            db,
                            &path_for_write,
                            branch_for_write
                                .as_deref()
                                .filter(|branch| !branch.is_empty() && *branch != "HEAD")
                                .unwrap_or(""),
                            &json,
                            context_for_write.as_deref(),
                        )
                    })
                    .await;
            }
            if let Some(reason) = reply.stale_reason.as_deref() {
                tracing::warn!(target: "thegn::ci", reason = %reason, "ci.runs served the last good cached list");
            }
            let mut runs = reply.runs;
            runs.truncate(requested);
            Ok(thegn_svc::control::CiRunsReply {
                worktree: path_string,
                runs: serde_json::to_value(runs).unwrap_or_default(),
                discarded_rows: reply.discarded_rows,
                source: reply.source.into(),
                fetched_at: reply.fetched_at,
                stale_reason: reply.stale_reason,
                caps,
            })
        })
    }

    /// `ci.logs`: cache-first bounded log read. On a miss the provider call,
    /// including its job-detail lookup, lives in the blocking lane and the
    /// redacted/tail-capped entry is written only as a best-effort cache side
    /// effect.
    fn ci_logs<'a>(
        &'a self,
        worktree: &'a str,
        run_id: &'a str,
        job_id: &'a str,
        tail_lines: Option<usize>,
    ) -> BoxFuture<'a, ControlResult<thegn_svc::control::CiLogsReply>> {
        Box::pin(async move {
            thegn_svc::ci::validate_ci_id(run_id)
                .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
            thegn_svc::ci::validate_ci_id(job_id)
                .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
            if tail_lines == Some(0) {
                return Err(ControlError::InvalidArgument(
                    "tail_lines must be at least 1".into(),
                ));
            }
            let path = if worktree.is_empty() {
                std::env::current_dir().map_err(|e| ControlError::Internal(e.into()))?
            } else {
                std::path::PathBuf::from(worktree)
            };
            let path_string = path.to_string_lossy().into_owned();
            self.confine_worktree(&path_string).await?;
            let key = thegn_core::remote::GitLoc::worktree_cache_key(&path);
            let run_id_owned = run_id.to_string();
            let job_id_owned = job_id.to_string();
            let flight = CI_LOG_FLIGHTS
                .enter(
                    (key.clone(), run_id_owned.clone(), job_id_owned.clone()),
                    crate::ci_refresh::MAX_LOG_INGEST_WALL,
                )
                .await
                .map_err(|CiLogFlightBusy| {
                    ControlError::Unavailable(format!(
                        "another ci.logs request for run {run_id_owned} job {job_id_owned} is still fetching; retry shortly"
                    ))
                })?;
            let _permit = acquire_fetch_permit(&CI_LOG_FETCH_PERMITS, CI_LOG_FETCH_PERMIT_WAIT)
                .await
                .map_err(|CiLogFetchBusy| {
                    ControlError::Unavailable(format!(
                        "{MAX_CONCURRENT_CI_LOG_FETCHES} CI log fetches are already running; retry ci.logs for run {run_id_owned} job {job_id_owned} shortly"
                    ))
                })?;
            let cfg = self.config.ci.clone();
            let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let _cancel_on_drop = CancelOnDrop(cancel.clone());
            let identity_path = path.clone();
            let identity_run = run_id_owned.clone();
            let identity_job = job_id_owned.clone();
            let detail_cancel = cancel.clone();
            let (client, current_context, identity) = tokio::task::spawn_blocking(move || {
                let deadline = std::time::Instant::now() + CI_LOGS_OPERATION_DEADLINE;
                let loc = thegn_core::remote::GitLoc::for_worktree(&identity_path);
                let (client, context) = thegn_svc::ci::provider_and_context_for_deadline(
                    &loc,
                    &cfg,
                    detail_cancel,
                    Some(deadline),
                )?;
                let detail = client
                    .run_detail(&loc, &identity_run)
                    .map_err(|error| error.to_string());
                let identity =
                    crate::ci_refresh::log_fill_identity(&detail, &identity_run, &identity_job);
                Some((client, context, identity))
            })
            .await
            .map_err(|e| {
                ControlError::Internal(anyhow::anyhow!("CI logs identity task join: {e}"))
            })?
            .ok_or_else(crate::ci_refresh::daemon_no_provider_error)?;
            let identity_resolved = identity.resolved;
            let cached = if self.config.ci.log_cache_runs > 0 && identity_resolved {
                self.with_db({
                    let key = key.clone();
                    let run_id = run_id_owned.clone();
                    let job_id = job_id_owned.clone();
                    let attempt = identity.attempt;
                    move |db| {
                        use thegn_core::store::CacheStore;
                        db.get_ci_log_for_attempt(&key, &run_id, &job_id, attempt)
                    }
                })
                .await
                .ok()
                .flatten()
            } else {
                None
            };
            let cached = cached.filter(|entry| {
                crate::ci_refresh::served_log_cache_hit(
                    entry,
                    &run_id_owned,
                    &job_id_owned,
                    current_context.as_deref(),
                )
            });
            if let Some(mut entry) = cached {
                let (text, truncated) = thegn_core::ci_log::served_window(
                    &entry.text,
                    tail_lines,
                    self.config.ci.log_tail_lines,
                    self.config.ci.log_max_bytes,
                );
                entry.text = text;
                entry.redacted = true;
                entry.truncated |= truncated;
                let fetched_at = entry.fetched_at;
                let truncated = entry.truncated;
                let redacted = entry.redacted;
                let redaction_changed = entry.redaction_changed;
                return Ok(thegn_svc::control::CiLogsReply {
                    worktree: path_string.clone(),
                    run_id: run_id_owned,
                    job_id: job_id_owned,
                    logs: vec![serde_json::to_value(entry).unwrap_or_default()],
                    source: "cache".into(),
                    fetched_at,
                    truncated,
                    redacted,
                    redaction_changed,
                    warnings: Vec::new(),
                });
            }

            let context = current_context;
            let provider_path = path.clone();
            let run_for_provider = run_id_owned.clone();
            let job_for_provider = job_id_owned.clone();
            let flight_for_provider = flight;
            let log_tail_lines = self.config.ci.log_tail_lines;
            let log_max_bytes = self.config.ci.log_max_bytes;
            let (mut entry, warnings, _flight) = tokio::task::spawn_blocking(move || {
                let flight = flight_for_provider;
                let loc = thegn_core::remote::GitLoc::for_worktree(&provider_path);
                let raw = client
                    .logs(&loc, &run_for_provider, &job_for_provider)
                    .map_err(|error| anyhow::anyhow!("CI provider: {error}"))?;
                let raw_truncated = raw.truncated;
                let mut entry = thegn_core::ci_log::CiLogEntry::new(
                    thegn_core::remote::GitLoc::worktree_cache_key(&provider_path),
                    run_for_provider,
                    job_for_provider,
                    identity.job_name,
                    &raw.text,
                    log_tail_lines.min(thegn_core::ci_log::HARD_MAX_LOG_LINES),
                    log_max_bytes.min(thegn_core::ci_log::HARD_MAX_LOG_BYTES),
                    thegn_core::util::now(),
                );
                entry.truncated |= raw_truncated;
                entry.head_sha = identity.head_sha;
                entry.attempt = identity.attempt;
                entry.context = context.unwrap_or_default();
                let warnings = identity
                    .warnings
                    .iter()
                    .map(|warning| thegn_svc::lsp::sanitize_for_terminal(warning))
                    .collect();
                Ok::<_, anyhow::Error>((entry, warnings, flight))
            })
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("CI logs task join: {e}")))?
            .map_err(ControlError::Internal)?;

            if self.config.ci.log_cache_runs > 0
                && identity_resolved
                && thegn_core::ci_log::cacheable_log_entry(&entry)
            {
                let entry_for_write = entry.clone();
                let _ = self
                    .with_db(move |db| {
                        use thegn_core::store::CacheStore;
                        db.put_ci_log(&entry_for_write)
                    })
                    .await;
            }
            let (text, truncated) = thegn_core::ci_log::served_window(
                &entry.text,
                tail_lines,
                self.config.ci.log_tail_lines,
                self.config.ci.log_max_bytes,
            );
            entry.text = text;
            entry.redacted = true;
            entry.truncated |= truncated;
            let fetched_at = entry.fetched_at;
            let truncated = entry.truncated;
            let redacted = entry.redacted;
            let redaction_changed = entry.redaction_changed;
            Ok(thegn_svc::control::CiLogsReply {
                worktree: path_string,
                run_id: run_id_owned,
                job_id: job_id_owned,
                logs: vec![serde_json::to_value(entry).unwrap_or_default()],
                source: "provider".into(),
                fetched_at,
                truncated,
                redacted,
                redaction_changed,
                warnings,
            })
        })
    }

    fn ci_rerun(
        &self,
        req: thegn_svc::control::CiRerunReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::CiRerunReply>> {
        Box::pin(self.native_ci_rerun(req))
    }

    fn ci_cancel(
        &self,
        req: thegn_svc::control::CiCancelReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::CiCancelReply>> {
        Box::pin(self.native_ci_cancel(req))
    }

    fn ci_trigger(
        &self,
        req: thegn_svc::control::CiTriggerReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::CiTriggerReply>> {
        Box::pin(self.native_ci_trigger(req))
    }

    /// `calendar.events`: the recurrence-expanded occurrences in `[from, to]`
    /// as a flat, start-sorted list, with `skipped_rows` and `incomplete`
    /// reporting cache rows that could not be decoded or expanded. The
    /// inclusive window is limited to 366 days.
    ///
    /// This serves thegn's calendar *cache*, which is populated by hydration
    /// and sync. A daemon with no UI hydration (or one whose accounts have not
    /// synced) may therefore return a stale or empty window; nothing here
    /// fetches from a provider.
    fn calendar_events<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> BoxFuture<'a, ControlResult<thegn_svc::control::CalendarEventsReply>> {
        Box::pin(async move {
            let accounts = self.config.calendar.active_accounts();
            if accounts.is_empty() {
                return Err(ControlError::Unimplemented("calendar is not configured"));
            }
            let (from, to) = super::calendar_api::parse_window(from, to)?;
            let home = super::calendar_api::home_zone(&self.config.calendar);
            let account_names: Vec<String> = accounts.into_iter().map(|a| a.name).collect();
            let window =
                thegn_core::calendar::CalendarWindow::new(from, to, home).ok_or_else(|| {
                    ControlError::InvalidArgument(
                        "the requested calendar window is not representable".into(),
                    )
                })?;
            let rows = self
                .with_db(move |db| {
                    use thegn_core::store::CalendarStore;

                    db.get_calendar_events(window.start_ms, window.end_exclusive_ms, &account_names)
                        .map_err(|e| e.context("read calendar cache"))
                })
                .await?;
            tokio::task::spawn_blocking(move || {
                super::calendar_api::events_from_rows(rows, from, to, home)
            })
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("calendar expansion task: {e}")))?
        })
    }

    /// `calendar.clocks`: the home row plus configured world clocks, now.
    fn calendar_clocks(&self) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async move {
            Ok(super::calendar_api::clocks_json(
                &self.config.calendar,
                chrono::Utc::now(),
            ))
        })
    }

    /// `notify.push`: append a tray notification, exactly like the other
    /// producers (`thegn notify push`, the hydration diff engines) — via
    /// [`thegn_core::store::NotificationStore::put_notification`]. Urgency
    /// maps onto the built-in kinds so API pushes participate in the badge
    /// machinery: `alert`/`critical` → `agent_attention` (the red ⚑ tier),
    /// anything else → `agent_done` (the CLI default's notice tier).
    fn notify_push(
        &self,
        note: thegn_svc::control::PushedNote,
    ) -> BoxFuture<'_, ControlResult<i64>> {
        Box::pin(async move {
            let id = self
                .with_db(move |db| {
                    let kind = if note.automation_origin.is_some() {
                        "automation"
                    } else if let Some(kind) = note.kind.as_deref() {
                        kind
                    } else {
                        match note.urgency.as_deref() {
                            Some("alert") | Some("critical") => "agent_attention",
                            _ => "agent_done",
                        }
                    };
                    let source = note.source.as_deref().unwrap_or("api");
                    // Legacy agent-hook notes encode their worktree in the
                    // source; explicit worktree fields take precedence.
                    let worktree = note
                        .worktree
                        .as_deref()
                        .or_else(|| thegn_svc::control::agent_hook_worktree(source))
                        .map(str::to_string)
                        .unwrap_or_default();
                    let message = if note.body.is_empty() {
                        note.title.clone()
                    } else {
                        format!("{} — {}", note.title, note.body)
                    };
                    crate::automation_events::emit_with_facts(
                        db,
                        kind,
                        source,
                        &message,
                        &worktree,
                        crate::automation_events::EventFacts {
                            origin: note.automation_origin.map(|origin| {
                                thegn_core::automation::AutomationOrigin {
                                    root_event_id: origin.root_event_id,
                                    rule_id: origin.rule_id,
                                    run_id: origin.run_id,
                                }
                            }),
                            ..Default::default()
                        },
                    )
                })
                .await?;
            super::lead_caps::feed::notification(&self.events, id);
            self.views.poke(&thegn_core::view::TopicId::Notifications);
            Ok(id)
        })
    }

    fn automations_list(
        &self,
    ) -> BoxFuture<'_, ControlResult<Vec<thegn_svc::control::AutomationRuleInfo>>> {
        let cfg = Arc::clone(&self.config);
        Box::pin(async move {
            let effective = cfg.effective_automations();
            let rules = effective
                .compiled_rules()
                .map_err(|errors| ControlError::Conflict(errors.join("\n")))?;
            let profile = cfg.active_profile().is_some();
            let mut rows = self
                .with_db(move |db| {
                    use thegn_core::store::AutomationStore;
                    Ok(rules
                        .into_iter()
                        .map(|rule| thegn_svc::control::AutomationRuleInfo {
                            recent_outcome: db
                                .automation_runs(Some(&rule.id), 1)
                                .ok()
                                .and_then(|rows| rows.into_iter().next())
                                .map(|row| row.outcome),
                            name: rule.id,
                            enabled: rule.enabled,
                            trusted_layer: if profile { "global+profile" } else { "global" }.into(),
                            event: rule.event.as_str().into(),
                            action: rule.action.cap,
                            inert_reason: if !effective.enabled {
                                Some("automations disabled".into())
                            } else if !rule.enabled {
                                Some("rule disabled".into())
                            } else {
                                None
                            },
                        })
                        .collect::<Vec<_>>())
                })
                .await?;
            rows.extend(super::lead_caps::automations::list_lead_rules(self).await?);
            // THE-2196: autopilot, visible as a read-only rule per repo.
            rows.extend(super::lead_caps::automations::list_autopilot_rules(self).await?);
            Ok(rows)
        })
    }

    fn automations_test(
        &self,
        request: thegn_svc::control::AutomationTestRequest,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::AutomationTestReply>> {
        let cfg = Arc::clone(&self.config);
        Box::pin(async move {
            let event: thegn_core::automation::AutomationEvent =
                serde_json::from_value(request.event).map_err(|error| {
                    ControlError::Conflict(format!("invalid event fixture: {error}"))
                })?;
            event.validate_required_facts().map_err(|error| {
                ControlError::Conflict(format!("invalid event fixture: {error}"))
            })?;
            let rules = cfg
                .effective_automations()
                .compiled_rules()
                .map_err(|errors| ControlError::Conflict(errors.join("\n")))?;
            let rule = match rules.into_iter().find(|rule| rule.id == request.rule) {
                Some(rule) => rule,
                None => super::lead_caps::automations::find_rule(self, &request.rule)
                    .await?
                    .ok_or_else(|| {
                        ControlError::NotFound(format!("automation rule {}", request.rule))
                    })?,
            };
            let decisions = thegn_core::automation::evaluate(
                std::slice::from_ref(&rule),
                &event,
                &thegn_core::automation::EvaluationState::new(),
                request.at.unwrap_or(event.occurred_at),
            );
            Ok(thegn_svc::control::AutomationTestReply {
                rule: rule.id,
                decisions: serde_json::to_value(decisions).map_err(anyhow::Error::from)?,
                executed: false,
            })
        })
    }

    fn tools_run(&self, request: ToolRunRequest) -> BoxFuture<'_, ControlResult<SessionInfo>> {
        Box::pin(async move {
            let worktree = request
                .worktree
                .clone()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| ControlError::Conflict("tools.run requires worktree".into()))?;
            let snapshot = (*self.config).clone();
            let name = request.name.clone();
            let admission_name = name.clone();
            let worktree_for_resolve = worktree.clone();
            let branch = super::agent_open::read_branch(Some(worktree.clone())).await;
            let _admission_guard = self.launch_admission.lock().await;
            let cfg = super::agent_open::resolve_off_db_lock(move || {
                let fresh = crate::config_source::fresh(&snapshot)
                    .map_err(|error| anyhow::anyhow!("configuration refused: {error}"))?;
                let cfg = fresh.unwrap_or(snapshot);
                super::agent_open::ensure_configured_tool(&cfg, &admission_name)?;
                Ok(cfg)
            })
            .await
            .map_err(|error| ControlError::Conflict(error.to_string()))?;
            drop(_admission_guard);
            let _preparation_guard = self.launch_preparations.enter(worktree.clone()).await;
            let launch = super::agent_open::resolve_off_db_lock(move || {
                super::agent_open::resolve_tool(&cfg, &worktree_for_resolve, &name, branch)
            })
            .await
            .map_err(|error| ControlError::Conflict(error.to_string()))?;
            let source = if request.automation_origin.is_some() {
                thegn_core::command_authority::Source::Automation
            } else {
                thegn_core::command_authority::Source::Mcp
            };
            let receipt = super::agent_open::admit_tool_launch(&worktree, &launch, source)
                .map_err(|error| {
                    ControlError::Conflict(format!("command admission refused: {error}"))
                })?;
            tracing::debug!(command_receipt = %receipt.key, "admitted configured tool launch");
            self.open(OpenSpec {
                argv: launch.argv,
                cwd: launch.cwd.map(|path| path.to_string_lossy().into_owned()),
                env: launch.env,
                rows: 24,
                cols: 80,
                worktree: Some(worktree),
                already_capped: true,
                automation_origin: request.automation_origin,
                program: None,
                parent_session: None,
                ..Default::default()
            })
            .await
        })
    }

    // --- Lead tool surface (THE-2172): behaviour lives in daemon/lead_caps ---

    fn overview_get(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(super::lead_caps::overview::get(self, req))
    }

    // b163 (THE-2214): producer arming, leases and inbox account state.
    fn producers_status(
        &self,
        _req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(async {
            let reply = tokio::task::spawn_blocking(crate::daemon::producers::status_reply)
                .await
                .map_err(|e| {
                    ControlError::Internal(anyhow::anyhow!("producers.status task: {e}"))
                })?;
            serde_json::to_value(reply).map_err(|e| ControlError::Internal(anyhow::anyhow!(e)))
        })
    }

    fn notifications_list(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(super::lead_caps::notifications::list(self, req))
    }

    fn notifications_ack(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(super::lead_caps::notifications::ack(self, req))
    }

    fn automations_put(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(super::lead_caps::automations::put(self, req))
    }

    fn workers_call(
        &self,
        verb: thegn_core::control::Verb,
        req: serde_json::Value,
        caller: Option<LeadCaller>,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(self.workers_dispatch(verb, req, caller))
    }

    fn automations_rm(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(super::lead_caps::automations::rm(self, req))
    }

    fn automations_enable(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(super::lead_caps::automations::enable(self, req))
    }

    fn automations_runs(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(super::lead_caps::automations::runs(self, req))
    }

    fn approvals_list(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(super::lead_caps::approvals::list(self, req))
    }

    fn approvals_request(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(super::lead_caps::approvals::request(self, req))
    }

    fn approvals_resolve(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(super::lead_caps::approvals::resolve(self, req))
    }

    fn approvals_answer(
        &self,
        req: serde_json::Value,
        approver: String,
        allowed_worktrees: Vec<String>,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(super::lead_caps::approvals::answer(
            self,
            req,
            approver,
            allowed_worktrees,
        ))
    }

    fn merge_drain(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(super::lead_caps::merge_drain::drain(self, req))
    }

    fn automations_pause(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(super::lead_caps::automations_pause::pause(self, req))
    }

    fn automations_resume(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(super::lead_caps::automations_pause::resume(self, req))
    }

    fn approvals_redeem(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(super::lead_caps::approvals_redeem::redeem(self, req))
    }

    fn automations_halt(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(super::lead_caps::halt::halt(self, req))
    }

    fn mcp_proxy_profile_env(
        &self,
        req: serde_json::Value,
        caller: thegn_svc::control::ProfileEnvCaller,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(super::lead_caps::proxy_env::profile_env(self, req, caller))
    }

    fn issues_update_confined<'a>(
        &'a self,
        id: &'a str,
        patch: &'a thegn_core::issue::IssuePatch,
        repo: Option<&'a str>,
        account: Option<&'a str>,
        caller: LeadCaller,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::Issue>> {
        Box::pin(async move {
            let body = serde_json::json!({
                "patch": patch,
                "repo": repo,
                "account": account,
            });
            super::lead_caps::outward::gate(self, "issues.update", id, body, &caller).await?;
            self.issues_update(id, patch, repo, account).await
        })
    }

    fn issues_create_confined<'a>(
        &'a self,
        draft: &'a thegn_core::issue::IssueDraft,
        repo: Option<&'a str>,
        account: Option<&'a str>,
        caller: LeadCaller,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::Issue>> {
        Box::pin(async move {
            let body = serde_json::json!({ "draft": draft, "repo": repo, "account": account });
            super::lead_caps::outward::gate(self, "issues.create", "tracker", body, &caller)
                .await?;
            self.issues_create(draft, repo, account).await
        })
    }

    fn issues_comment_confined<'a>(
        &'a self,
        id: &'a str,
        body: &'a str,
        repo: Option<&'a str>,
        account: Option<&'a str>,
        caller: LeadCaller,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            let canonical = serde_json::json!({
                "body": body,
                "repo": repo,
                "account": account,
            });
            super::lead_caps::outward::gate(self, "issues.comment", id, canonical, &caller).await?;
            self.issues_comment(id, body, repo, account).await
        })
    }

    fn lease_status(&self) -> BoxFuture<'_, ControlResult<Vec<LeaseRow>>> {
        Box::pin(async move {
            let daemon_id = self.daemon_id.clone();
            self.with_db(move |db| db.leases(&daemon_id)).await
        })
    }

    fn mcp_proxy_status(&self) -> BoxFuture<'_, ControlResult<thegn_svc::control::McpProxyStatus>> {
        Box::pin(async move { Ok(crate::mcp_proxy::daemon_status(&self.config)) })
    }

    fn mcp_proxy_reload(
        &self,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::McpProxyReloadReport>> {
        let baseline = std::sync::Arc::clone(&self.config);
        Box::pin(async move {
            // Re-read config off the runtime; diff the global-scope effective
            // set against the daemon's boot snapshot.
            let report =
                tokio::task::spawn_blocking(move || crate::mcp_proxy::daemon_reload(&baseline))
                    .await
                    .map_err(|e| ControlError::Internal(anyhow::anyhow!(e)))?;
            Ok(report)
        })
    }

    fn plugins_status(
        &self,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::PluginsStatusReply>> {
        Box::pin(async move {
            tokio::task::spawn_blocking(|| {
                super::plugins_status::read_status(&super::plugins_status::production_state_dir())
            })
            .await
            .map_err(|error| ControlError::Internal(anyhow::anyhow!(error)))
        })
    }

    // --- agent orchestration (THE-57) ---------------------------------------
    // Issue verbs route through `IssueRouter` (the same provider seam the panel
    // hydrates from), built per-call from `[issues]` config — the reqwest calls
    // are async and this is already on the daemon runtime. The dispatch verbs
    // and `worktree_create` are local DB / git, on `spawn_blocking` like the
    // merge verbs.

    fn issues_list<'a>(
        &'a self,
        filter: &'a thegn_core::issue::IssueFilter,
        repo: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<IssueListing>> {
        Box::pin(async move {
            if filter.assignee_me || filter.repo.is_some() {
                return Err(ControlError::InvalidArgument(
                    "issues.list does not support assignee_me or the IssueFilter repository field; use the separate repo argument for configuration scope".into(),
                ));
            }
            if filter.cursor.as_deref() == Some("") {
                return Err(ControlError::InvalidArgument(
                    "issues.list cursor must not be empty".into(),
                ));
            }
            let issues_cfg = self.issue_config_for_repo(repo).await?;
            let router = crate::plugin_providers::daemon_issue_router(&issues_cfg);
            let has_linear_filter = filter.team.is_some() || !filter.labels.is_empty();
            let accounts: Vec<_> = router
                .list_accounts()
                .into_iter()
                .filter(|account| !has_linear_filter || account.provider == "linear")
                .collect();
            let account_keys: Vec<_> = accounts
                .iter()
                .map(|account| (account.provider.clone(), account.account.clone()))
                .collect();
            let filters = normalized_issue_list_filters(filter)?;
            let config_bytes = serde_json::to_vec(&issues_cfg)
                .map_err(|error| ControlError::Internal(anyhow::anyhow!(error)))?;
            use sha2::Digest as _;
            let config_digest = thegn_core::util::hex_lower(sha2::Sha256::digest(config_bytes));
            let cursor_state = match filter.cursor.as_deref() {
                Some(token) => {
                    let state = issue_list_cursor_decode(token)?;
                    if !issue_list_cursor_scope_matches(
                        &state,
                        repo,
                        &account_keys,
                        &filters,
                        &config_digest,
                    ) {
                        return Err(ControlError::InvalidArgument(
                            "issues.list cursor scope changed".into(),
                        ));
                    }
                    Some(state)
                }
                None => None,
            };
            if accounts.is_empty() {
                if cursor_state.is_some() {
                    return Err(ControlError::InvalidArgument(
                        "issues.list cursor scope changed".into(),
                    ));
                }
                if has_linear_filter {
                    return Err(issue_router_control_error(
                        "list",
                        "filters",
                        thegn_svc::issue::IssueError::unsupported(
                            "no configured Linear account permits the requested team pin",
                        ),
                    ));
                }
                return Err(ControlError::Unimplemented("no issue tracker configured"));
            }
            let mut state = match filter.cursor.as_deref() {
                Some(_) => cursor_state.ok_or_else(|| {
                    ControlError::InvalidArgument("issues.list cursor is invalid".into())
                })?,
                None => IssueListCursor {
                    version: 1,
                    workspace: repo.map(str::to_owned),
                    accounts: account_keys,
                    filters,
                    config_digest,
                    positions: (0..accounts.len())
                        .map(|_| IssueListAccountPosition {
                            provider_cursor: None,
                            complete: false,
                            seen_cursors: Vec::new(),
                            pages_read: 0,
                        })
                        .collect(),
                    incomplete: Vec::new(),
                    traversal_index: 0,
                    buffered: Vec::new(),
                },
            };

            let limit = if filter.limit == 0 {
                ISSUE_LIST_DEFAULT_LIMIT
            } else {
                filter.limit
            };
            let mut issues = take_buffered_issues(&mut state.buffered, limit);
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
            let mut provider_reads = 0usize;
            let mut unsupported_accounts = 0usize;
            while issues.len() < limit && provider_reads < 4 {
                while state.traversal_index < accounts.len()
                    && state.positions[state.traversal_index].complete
                {
                    state.traversal_index += 1;
                }
                if state.traversal_index >= accounts.len() {
                    break;
                }
                let index = state.traversal_index;
                let account = &accounts[index];
                let position = &mut state.positions[index];
                let continuation = position.provider_cursor.as_deref();
                provider_reads += 1;
                let page_result = tokio::time::timeout_at(
                    deadline,
                    router.list_account_page(account, filter, limit.clamp(1, 200), continuation),
                )
                .await;
                match page_result {
                    Ok(Ok(page)) => {
                        position.pages_read += 1;
                        state.buffered.extend(page.issues.into_iter().filter_map(|issue| {
                            match thegn_svc::issue::validate_issue_identity(&issue) {
                                Ok(()) => Some(issue),
                                Err(error) => {
                                    tracing::warn!(account = %account.display_account, error = %error, "issues.list page identity rejected");
                                    None
                                }
                            }
                        }));
                        if let Some(next) = page.next_cursor {
                            let cursor_fingerprint =
                                thegn_core::util::hex_lower(sha2::Sha256::digest(next.as_bytes()));
                            if position.seen_cursors.contains(&cursor_fingerprint)
                                || position.pages_read >= ISSUE_LIST_ACCOUNT_PAGE_BUDGET
                            {
                                state.incomplete.push(IssueListGap {
                                    account: account.display_account.clone(),
                                    provider: account.provider.clone(),
                                    kind: "partial".into(),
                                    reason: if position.pages_read >= ISSUE_LIST_ACCOUNT_PAGE_BUDGET
                                    {
                                        "provider account page budget exhausted".into()
                                    } else {
                                        "provider continuation cycled".into()
                                    },
                                });
                                position.complete = true;
                                position.provider_cursor = None;
                                state.traversal_index += 1;
                            } else {
                                position.seen_cursors.push(cursor_fingerprint);
                                position.provider_cursor = Some(next);
                            }
                        } else {
                            position.complete = true;
                            state.traversal_index += 1;
                        }
                    }
                    Ok(Err(thegn_svc::issue::IssueError::PartialList {
                        issues: rows,
                        reason,
                    })) => {
                        state.buffered.extend(rows.into_iter().filter_map(|issue| {
                            thegn_svc::issue::validate_issue_identity(&issue)
                                .ok()
                                .map(|_| issue)
                        }));
                        state.incomplete.push(IssueListGap {
                            account: account.display_account.clone(),
                            provider: account.provider.clone(),
                            kind: "partial".into(),
                            reason: reason.to_string(),
                        });
                        position.complete = true;
                        position.provider_cursor = None;
                        state.traversal_index += 1;
                    }
                    Ok(Err(error @ thegn_svc::issue::IssueError::Unsupported(_))) => {
                        unsupported_accounts += 1;
                        let reason = error.to_string();
                        state.incomplete.push(IssueListGap {
                            account: account.display_account.clone(),
                            provider: account.provider.clone(),
                            kind: "failed".into(),
                            reason,
                        });
                        position.complete = true;
                        state.traversal_index += 1;
                    }
                    Ok(Err(error)) => {
                        let reason = error.to_string();
                        state.incomplete.push(IssueListGap {
                            account: account.display_account.clone(),
                            provider: account.provider.clone(),
                            kind: "failed".into(),
                            reason,
                        });
                        position.complete = true;
                        state.traversal_index += 1;
                    }
                    Err(_) => {
                        state.incomplete.push(IssueListGap {
                            account: account.display_account.clone(),
                            provider: account.provider.clone(),
                            kind: "failed".into(),
                            reason: "issues.list request deadline exceeded".into(),
                        });
                        position.complete = true;
                        state.traversal_index += 1;
                    }
                }
                let remaining = limit.saturating_sub(issues.len());
                issues.extend(take_buffered_issues(&mut state.buffered, remaining));
            }
            if has_linear_filter && issues.is_empty() && unsupported_accounts == accounts.len() {
                return Err(issue_router_control_error(
                    "list",
                    "filters",
                    thegn_svc::issue::IssueError::unsupported(
                        "no configured Linear account permits the requested team or labels",
                    ),
                ));
            }
            if state.positions.iter().all(|position| position.complete)
                && issues.is_empty()
                && state.incomplete.len() == accounts.len()
                && state.incomplete.iter().all(|gap| gap.kind == "failed")
            {
                return Err(ControlError::Internal(anyhow::anyhow!(
                    "issues.list: every configured account errored"
                )));
            }
            let cursor = (state.positions.iter().any(|position| !position.complete)
                || !state.buffered.is_empty())
            .then(|| issue_list_cursor_encode(&state))
            .transpose()?;
            Ok(IssueListing {
                issues,
                complete: cursor.is_none() && state.incomplete.is_empty(),
                cursor,
                incomplete: state.incomplete,
            })
        })
    }

    fn issues_get<'a>(
        &'a self,
        id: &'a str,
        repo: Option<&'a str>,
        account: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::IssueDetail>> {
        Box::pin(async move {
            let shown_id: String = id.chars().take(256).collect();
            let issues_cfg = self.issue_config_for_repo(repo).await?;
            let router = crate::plugin_providers::daemon_issue_router(&issues_cfg);
            require_live_plugin_issue(&router, id)?;
            let result = match account {
                Some(account) => {
                    let issue_ref = control_issue_ref(id, account)?;
                    router.get_issue_ref(&issue_ref).await
                }
                None => router.get_issue(id).await,
            };
            result.map_err(|e| issue_router_control_error("get", &shown_id, e))
        })
    }

    fn issues_update<'a>(
        &'a self,
        id: &'a str,
        patch: &'a thegn_core::issue::IssuePatch,
        repo: Option<&'a str>,
        account: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::Issue>> {
        Box::pin(async move {
            let shown_id: String = id.chars().take(256).collect();
            let issues_cfg = self.issue_config_for_repo(repo).await?;
            if plugin_issue_namespace(id).is_some() {
                return Err(ControlError::FailedPrecondition(
                    "issues.update is not enabled for plugin providers".into(),
                ));
            }
            let router = crate::plugin_providers::daemon_issue_router(&issues_cfg);
            match account {
                Some(account) => {
                    let issue_ref = control_issue_ref(id, account)?;
                    router.update_issue_ref(&issue_ref, patch).await
                }
                None => router.update_issue(id, patch).await,
            }
            .map_err(|e| issue_router_control_error("update", &shown_id, e))
        })
    }

    fn issues_create<'a>(
        &'a self,
        draft: &'a thegn_core::issue::IssueDraft,
        repo: Option<&'a str>,
        account: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::Issue>> {
        Box::pin(async move {
            let issues_cfg = self.issue_config_for_repo(repo).await?;
            let (router, target) =
                thegn_svc::issue::IssueRouter::for_create(&issues_cfg, None, "linear", account)
                    .map_err(|error| issue_router_control_error("create", "tracker", error))?;
            router
                .create_issue_on(&target, draft)
                .await
                .map_err(|error| issue_router_control_error("create", "tracker", error))
        })
    }

    fn issues_comment<'a>(
        &'a self,
        id: &'a str,
        body: &'a str,
        repo: Option<&'a str>,
        account: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            let shown_id: String = id.chars().take(256).collect();
            let issues_cfg = self.issue_config_for_repo(repo).await?;
            if plugin_issue_namespace(id).is_some() {
                return Err(ControlError::FailedPrecondition(
                    "issues.comment is not enabled for plugin providers".into(),
                ));
            }
            let router = crate::plugin_providers::daemon_issue_router(&issues_cfg);
            match account {
                Some(account) => {
                    let issue_ref = control_issue_ref(id, account)?;
                    router.add_comment_ref(&issue_ref, body).await
                }
                None => router.add_comment(id, body).await,
            }
            .map_err(|e| issue_router_control_error("comment", &shown_id, e))
        })
    }

    fn dispatches_list(
        &self,
        before: Option<i64>,
        limit: usize,
    ) -> BoxFuture<'_, ControlResult<DispatchPage>> {
        Box::pin(async move {
            if limit == 0 || limit > Db::ROSTER_ACTIVE_LIMIT {
                return Err(ControlError::InvalidArgument(format!(
                    "limit must be between 1 and {}",
                    Db::ROSTER_ACTIVE_LIMIT
                )));
            }
            let cursor_label = before.map_or_else(|| "unknown".to_string(), |id| id.to_string());
            self.with_db(move |db| {
                use thegn_core::store::NotificationStore;
                if let Some(id) = before
                    && db.get_dispatch(id)?.is_none()
                {
                    return Ok(None);
                }
                let (dispatches, truncated) = db.dispatch_history_page(before, limit)?;
                let next_before = if truncated {
                    dispatches.last().map(|row| row.id)
                } else {
                    None
                };
                Ok(Some(DispatchPage {
                    dispatches,
                    truncated,
                    next_before,
                }))
            })
            .await?
            .ok_or_else(|| {
                ControlError::NotFound(format!("dispatch {cursor_label} (the before cursor)"))
            })
        })
    }

    fn dispatch_put(
        &self,
        req: thegn_svc::control::DispatchPutReq,
    ) -> BoxFuture<'_, ControlResult<thegn_core::issue::AgentDispatch>> {
        Box::pin(async move {
            thegn_core::identity::validate_path_identity_name(&req.agent_name, "agent name", false)
                .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
            thegn_core::identity::validate_path_identity_name(
                req.agent_name.trim(),
                "agent name",
                false,
            )
            .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
            if let Err(error) =
                thegn_core::pipeline_report::dispatch_text_field("issue_id", &req.issue_id)
            {
                return Err(ControlError::InvalidArgument(error.to_string()));
            }
            if let Err(error) = thegn_core::pipeline_report::dispatch_text_field(
                "worktree_path",
                &req.worktree_path,
            ) {
                return Err(ControlError::InvalidArgument(error.to_string()));
            }
            let raw_issue = req.issue_id.clone();
            let raw_worktree = req.worktree_path.clone();
            let (issue_id, worktree_path) = match tokio::task::spawn_blocking(move || {
                crate::cmd::dispatch::dispatch_identity(&raw_issue, &raw_worktree)
            })
            .await
            {
                Ok(Ok(identity)) => identity,
                Ok(Err(error)) => {
                    return Err(map_dispatch_put_error(anyhow::Error::new(
                        DispatchIdentityRefused(format!("{error:#}")),
                    )));
                }
                Err(join) => {
                    return Err(ControlError::Internal(anyhow::anyhow!(
                        "dispatch identity task join: {join}"
                    )));
                }
            };
            let stage_order = self.config.pipeline.stage_names();
            let dispatch = self
                .with_db(move |db| {
                    use thegn_core::store::NotificationStore;
                    if let Some(parent_id) = req.parent_id
                        && let Some(parent) = db.get_dispatch(parent_id)?
                        && let Err(conflict) = thegn_core::db::check_parent_stage(
                            &stage_order,
                            parent.stage.as_deref(),
                            req.stage.as_deref(),
                        )
                    {
                        return Err(anyhow::Error::new(thegn_core::db::ParentDispatchConflict {
                            parent_id,
                            reason: conflict.reason,
                        }));
                    }
                    let id = db.put_dispatch_with_parent_check_led(
                        thegn_core::issue::NewDispatch {
                            issue_id: &issue_id,
                            worktree_path: &worktree_path,
                            agent_name: &req.agent_name,
                            stage: req.stage.as_deref(),
                            parent_id: req.parent_id,
                            session_id: req.session_id.as_deref(),
                            artifact_path: req.artifact_path.as_deref(),
                            chunk_path: None,
                        },
                        req.lead
                            .as_ref()
                            .map_or(thegn_core::db::LeadProof::Unbound, |lead| lead.proof()),
                    )?;
                    db.get_dispatch(id)?
                        .ok_or_else(|| anyhow::anyhow!("dispatch {id} vanished after insert"))
                })
                .await
                .map_err(|error| match error {
                    ControlError::Internal(error) => map_dispatch_put_error(error),
                    other => other,
                })?;
            super::lead_caps::feed::dispatch_status(&self.events, dispatch.id);
            self.views.poke(&thegn_core::view::TopicId::Pipeline);
            Ok(dispatch)
        })
    }

    fn dispatch_set_status(
        &self,
        id: i64,
        status: thegn_core::issue::AgentDispatchStatus,
    ) -> BoxFuture<'_, ControlResult<()>> {
        Box::pin(async move {
            self.with_db(move |db| {
                dispatch_set_status_with_proof(db, id, status, thegn_core::db::LeadProof::Unbound)
            })
            .await
            .map_err(|error| match error {
                ControlError::Internal(error) => map_dispatch_status_error(error),
                other => other,
            })?;
            super::lead_caps::feed::dispatch_status(&self.events, id);
            self.views.poke(&thegn_core::view::TopicId::Pipeline);
            if status == thegn_core::issue::AgentDispatchStatus::Done {
                super::stage_executor::kick_row(id);
            }
            Ok(())
        })
    }

    fn dispatch_put_confined(
        &self,
        req: thegn_svc::control::DispatchPutReq,
        _caller: LeadCaller,
    ) -> BoxFuture<'_, ControlResult<thegn_core::issue::AgentDispatch>> {
        Box::pin(async move {
            // b155 (6f): while paused the Lead can read but not spawn.
            self.refuse_while_paused().await?;
            self.dispatch_put(req).await
        })
    }

    fn dispatch_set_status_led(
        &self,
        id: i64,
        status: thegn_core::issue::AgentDispatchStatus,
        lead: thegn_svc::control::DispatchLeadReq,
    ) -> BoxFuture<'_, ControlResult<()>> {
        Box::pin(async move {
            self.with_db(move |db| dispatch_set_status_with_proof(db, id, status, lead.proof()))
                .await
                .map_err(|error| match error {
                    ControlError::Internal(error) => map_dispatch_status_error(error),
                    other => other,
                })?;
            super::lead_caps::feed::dispatch_status(&self.events, id);
            self.views.poke(&thegn_core::view::TopicId::Pipeline);
            if status == thegn_core::issue::AgentDispatchStatus::Done {
                super::stage_executor::kick_row(id);
            }
            Ok(())
        })
    }

    fn dispatch_report(
        &self,
        id: i64,
        req: thegn_svc::control::DispatchWorkerWriteReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::DispatchReportReply>> {
        let secret = match thegn_core::parse_capability_token(&req.token) {
            Ok(secret) => secret,
            Err(refusal) => {
                tracing::warn!(target: "thegn::dispatch", dispatch_id = id, refusal = refusal.kind(), "worker dispatch capability refused");
                return Box::pin(async move {
                    Err(ControlError::FailedPrecondition(format!(
                        "dispatch capability refused: {}",
                        refusal.kind()
                    )))
                });
            }
        };
        if let Err(error) = thegn_core::pipeline_report::report_text(&req.text) {
            return Box::pin(async move { Err(ControlError::InvalidArgument(error.to_string())) });
        }
        Box::pin(async move {
            let outcome = self
                .with_db(move |db| worker_report_in_db(db, id, &secret, &req.text, &mut || {}))
                .await?;
            if outcome.is_ok() {
                super::stage_executor::kick_row(id);
            }
            outcome.map_err(|refusal| {
                tracing::warn!(target: "thegn::dispatch", dispatch_id = id, refusal = refusal.kind(), "worker dispatch capability refused");
                if refusal == thegn_core::CapabilityRefusal::RowMissing {
                    ControlError::NotFound(format!("dispatch {id} does not exist"))
                } else {
                    ControlError::FailedPrecondition(format!("dispatch capability refused: {}", refusal.kind()))
                }
            })
        })
    }

    fn dispatch_note(
        &self,
        id: i64,
        req: thegn_svc::control::DispatchWorkerWriteReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::DispatchNoteReply>> {
        let secret = match thegn_core::parse_capability_token(&req.token) {
            Ok(secret) => secret,
            Err(refusal) => {
                tracing::warn!(target: "thegn::dispatch", dispatch_id = id, refusal = refusal.kind(), "worker dispatch capability refused");
                return Box::pin(async move {
                    Err(ControlError::FailedPrecondition(format!(
                        "dispatch capability refused: {}",
                        refusal.kind()
                    )))
                });
            }
        };
        if let Err(error) = thegn_core::pipeline_report::note_text(&req.text) {
            return Box::pin(async move { Err(ControlError::InvalidArgument(error.to_string())) });
        }
        Box::pin(async move {
            let outcome = self
                .with_db(move |db| {
                    let verified = db.verify_dispatch_capability(
                        &secret,
                        id,
                        thegn_core::CapabilityVerb::Note,
                        thegn_core::util::now_ms(),
                    )?;
                    match verified {
                        Err(refusal) => Ok(Err(refusal)),
                        Ok(_grant) => match db.append_dispatch_note_record(id, &req.text) {
                            Ok(note) => Ok(Ok(Ok(thegn_svc::control::DispatchNoteReply {
                                id,
                                note_id: note.id,
                                created_at_ms: note.created_at_ms,
                            }))),
                            Err(error)
                                if error
                                    .downcast_ref::<thegn_core::db::DispatchNoteQuotaExceeded>()
                                    .is_some() =>
                            {
                                Ok(Ok(Err(error.to_string())))
                            }
                            Err(error) => Err(error),
                        },
                    }
                })
                .await?;
            outcome.map_err(|refusal| {
                tracing::warn!(target: "thegn::dispatch", dispatch_id = id, refusal = refusal.kind(), "worker dispatch capability refused");
                if refusal == thegn_core::CapabilityRefusal::RowMissing {
                    ControlError::NotFound(format!("dispatch {id} does not exist"))
                } else {
                    ControlError::FailedPrecondition(format!("dispatch capability refused: {}", refusal.kind()))
                }
            })?
            .map_err(ControlError::ResourceExhausted)
        })
    }

    fn worktree_create(
        &self,
        req: thegn_svc::control::WorktreeCreateReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::WorktreeInfo>> {
        let cfg = self.config.clone();
        Box::pin(async move {
            if let Some(branch) = req.branch.as_deref() {
                thegn_core::identity::validate_path_identity_name(branch, "branch name", true)
                    .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
                thegn_core::git_operand::branch_name(branch)
                    .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
            }
            if let Some(env_name) = req.env_name.as_deref() {
                thegn_core::identity::validate_path_identity_name(
                    env_name,
                    "execution env name",
                    false,
                )
                .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
            }
            if let Some(env_name) = req.env_name.as_deref()
                && !cfg.env.contains_key(env_name)
            {
                return Err(ControlError::InvalidArgument(format!(
                    "unknown execution env `{env_name}`"
                )));
            }
            // Resolve the branch to link/create up front: an issue id needs the
            // provider's `branch_hint`, which is an async router read, so it
            // cannot happen inside `spawn_blocking`.
            let issue = req.issue.clone().filter(|s| !s.is_empty());
            let seed = match (&req.branch, &issue) {
                (Some(b), _) => b.to_string(),
                (_, Some(id)) => {
                    // Repo-resolved issues, so the repo overlay's restrictions
                    // and pins (account filter, team id) apply. The overlay can
                    // only narrow, never add accounts. (Git + file reads, so
                    // off the async runtime thread.)
                    let (cfg2, hint) = (cfg.clone(), req.repo.clone());
                    let issues_cfg = tokio::task::spawn_blocking(move || {
                        let root = hint
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .and_then(|p| thegn_core::repo::main_worktree(std::path::Path::new(p)))
                            .or_else(|| {
                                std::env::current_dir()
                                    .ok()
                                    .and_then(|c| thegn_core::repo::main_worktree(&c))
                            });
                        cfg2.repo_issues(root.as_deref())
                    })
                    .await
                    .map_err(|e| {
                        ControlError::Internal(anyhow::anyhow!("worktrees.create: {e}"))
                    })?;
                    let router = crate::plugin_providers::daemon_issue_router(&issues_cfg);
                    require_live_plugin_issue(&router, id)?;
                    let detail = router.get_issue(id).await.map_err(|e| match e {
                        thegn_svc::issue::IssueError::NotConfigured => unavailable_plugin_issue(id),
                        error => ControlError::Internal(anyhow::anyhow!(
                            "worktrees.create {id}: {error}"
                        )),
                    })?;
                    thegn_core::issue::issue_branch_seed(
                        detail.issue.branch_hint.as_deref(),
                        &detail.issue.number,
                    )
                    .map_err(|error| ControlError::InvalidArgument(error.to_string()))?
                }
                _ => {
                    return Err(ControlError::Conflict(
                        "worktrees.create needs a branch or an issue id".into(),
                    ));
                }
            };
            thegn_core::git_operand::branch_name(&seed)
                .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
            let repo_hint = req.repo.clone();
            // The caller's `base`, else its template's: an unknown template is
            // refused before anything runs, and the ref is verified against the
            // repository inside the plan phase below.
            let explicit_base = super::native_rows::requested_base(
                &cfg,
                req.base.as_deref(),
                req.template.as_deref(),
            )?;
            let join = |e: tokio::task::JoinError| {
                ControlError::Internal(anyhow::anyhow!("worktrees.create: task join: {e}"))
            };

            // Phase 1 (no DB lock): repo, base, branch and path through git, and
            // reserve the branch so a concurrent create of the same name picks a
            // different one instead of racing `git worktree add`.
            let (cfg1, seed1) = (cfg.clone(), seed.clone());
            let plan = tokio::task::spawn_blocking(move || {
                use thegn_core::{repo, worktree as wt};
                let root = repo_hint
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .and_then(|p| repo::main_worktree(std::path::Path::new(p)))
                    .or_else(|| {
                        std::env::current_dir()
                            .ok()
                            .and_then(|c| repo::main_worktree(&c))
                    })
                    .ok_or_else(|| {
                        anyhow::anyhow!("worktrees.create: no git repo (pass `repo`)")
                    })?;
                let base = match &explicit_base {
                    Some(base) => super::native_rows::verified_base(&root, base)?,
                    None => wt::resolve_base(&root, &cfg1),
                };
                let taken =
                    taken_or_refuse(&root).map_err(|e| anyhow::anyhow!("worktrees.create: {e}"))?;
                let (branch, reservation) = CreateReservation::claim(&root, &seed1, &taken);
                // THE-516: fallible identities, never a basename/slug alias.
                let path = wt::allocate_worktree_path(&root, &branch, &cfg1)
                    .map_err(|e| anyhow::anyhow!("worktrees.create: {e}"))?;
                Ok::<_, anyhow::Error>((root, base, branch, path, reservation))
            })
            .await
            .map_err(join)?
            .map_err(super::native_rows::map_create_plan_error)?;
            let (root, base, branch, path, _reservation) = plan;

            // Phase 2 (short DB lock): the workspace slug and the trust approvals
            // the hooks resolve against.
            let root2 = root.clone();
            let (slug, approvals) = self
                .with_db(move |db| {
                    let slug =
                        thegn_core::repo::repo_slug_with_checked(db, &root2).map_err(|e| {
                            anyhow::anyhow!("worktrees.create: workspace identity unavailable: {e}")
                        })?;
                    let approvals = crate::worktree_lifecycle::approvals_from_db(&root2, Some(db));
                    Ok((slug, approvals))
                })
                .await?;

            // Phases 3 and 4 are ONE `spawn_blocking` unit, so they complete even
            // if the caller drops this request (Ctrl-C, client timeout) halfway
            // through a long hook: a worktree that was added is always
            // registered, never orphaned. The reservation lives inside it too.
            //
            // Phase 3 (no DB lock): PreCreate hooks, `git worktree add`, submodule
            // init and a blocking (`wait`) PostCreate hook. Nothing is registered
            // yet, so a failure rolls the worktree back and leaves no DB row to
            // undo. Blocking hooks therefore run BEFORE registration; background
            // PostCreate hooks are started only after it.
            //
            // Phase 4 (short DB lock): the registry writes only, filed last so a
            // rolled-back create never leaves a worktree, folder or workspace row
            // behind (THE-723).
            let (cfg3, root3, path3, branch3) =
                (cfg.clone(), root.clone(), path.clone(), branch.clone());
            let db = self.db.clone();
            let wt_str = path.to_string_lossy().into_owned();
            let root_s = root.to_string_lossy().into_owned();
            let (wt_w, root_w) = (wt_str.clone(), root_s.clone());
            tokio::task::spawn_blocking(move || {
                use thegn_core::store::{WorkspaceStore, WorktreeAuxStore};
                use thegn_core::worktree as wt;
                let _reservation = _reservation;
                let (cfg, root, path, branch) = (&cfg3, &root3, &path3, &branch3);
                let pre = crate::worktree_lifecycle::run_event_with_approvals(
                    cfg,
                    root,
                    path,
                    branch,
                    &slug,
                    thegn_core::hooks::HookEvent::PreCreate,
                    thegn_core::hooks::HookExecutionMode::User,
                    approvals,
                );
                if pre.blocked() {
                    anyhow::bail!("worktrees.create: {}", pre.message());
                }
                wt::add_checked_with_state(root, branch, &base, path, cfg).map_err(|e| {
                    anyhow::anyhow!(crate::worktree_lifecycle::create_failure_after_add(
                        e.message.clone(),
                        cfg,
                        root,
                        path,
                        branch,
                        &e,
                    ))
                })?;
                if let Err(e) = crate::git_worktree::initialize(cfg, root, path, None) {
                    tracing::warn!(target: "thegn::worktree_create", error = %e, "submodule initialization failed");
                }
                // Re-read the trust approvals after the slow add: one revoked in the
                // meantime must not still run PostCreate. Deny-all on any failure.
                let approvals = match db.lock() {
                    Ok(db) => crate::worktree_lifecycle::approvals_from_db(root, Some(&db)),
                    Err(_) => thegn_core::config_resolve::Approvals::deny_all(),
                };
                let background_post_create =
                    match crate::worktree_lifecycle::post_create_blocking_phase(
                        cfg, root, path, branch, &slug, approvals,
                    ) {
                        Ok(ran) => !ran,
                        Err(report) => {
                            let message = crate::worktree_lifecycle::create_failure_with_rollback(
                                format!("post_create: {}", report.message()),
                                cfg,
                                root,
                                path,
                                branch,
                            );
                            anyhow::bail!("worktrees.create: {message}");
                        }
                    };
                // The registration itself is NOT best-effort: a created worktree
                // is always registered, so a failed `put_worktree` rolls the
                // worktree back (after the DB lock is released: the rollback runs
                // git) and reports the path, instead of handing the caller an
                // error for a worktree that exists on disk but not in the registry.
                let registered = {
                    let db = db.lock().expect("daemon db lock");
                    let tab = thegn_core::repo::branch_tab(&slug, branch);
                    db.put_worktree(&tab, &root_w, &wt_w, branch, None, None)
                        .map(|_| {
                            if let Some(id) = &issue {
                                let _ = db.link_issue(&wt_w, id); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                            }
                            if let Some(warning) = crate::cmd::wt::file_configured_default(
                                &db,
                                cfg.default_folder.as_deref(),
                                &root_w,
                                &wt_w,
                            ) {
                                tracing::warn!(target: "thegn::worktree_create", "{warning}");
                            }
                        })
                };
                if registered.is_err() {
                    let rollback_failed = crate::worktree_lifecycle::rollback_remove(
                        cfg, root, path, branch,
                    )
                    .is_err();
                    return Err(anyhow::Error::new(WorktreeCreateRegistrationFailure {
                        path: wt_w,
                        rollback_failed,
                    }));
                }
                if background_post_create
                    && let Err(e) = crate::worktree_lifecycle::spawn_event(
                        (**cfg).clone(),
                        root.clone(),
                        path.clone(),
                        branch.clone(),
                        slug,
                        thegn_core::hooks::HookEvent::PostCreate,
                        thegn_core::hooks::HookExecutionMode::User,
                        None,
                    )
                {
                    tracing::warn!(target: "thegn::worktree_create", error = %e, "post_create hook not scheduled");
                }
                Ok(())
            })
            .await
            .map_err(join)?
            .map_err(worktree_create_control_error)?;
            if let Some(env_name) = req.env_name.as_deref() {
                let path = wt_str.clone();
                let env_name = env_name.to_string();
                self.with_db(move |db| {
                    use thegn_core::store::WorkspaceStore;
                    db.set_worktree_env(&path, &env_name)?;
                    Ok(())
                })
                .await?;
            }
            // A new worktree changes what `worktrees` lists and which panel
            // ids exist, whether or not anyone follows `worktrees`.
            self.views.roster_changed();
            Ok(thegn_svc::control::WorktreeInfo {
                id: super::views::worktree_id(&wt_str),
                path: wt_str,
                branch,
                repo_root: root_s,
                location: String::new(),
                created_at: now_ms() / 1000,
            })
        })
    }

    fn folder_assign(
        &self,
        req: thegn_svc::control::FolderAssignReq,
    ) -> BoxFuture<'_, ControlResult<()>> {
        Box::pin(async move {
            use crate::cmd::wt::{self, FolderAssignError};
            use thegn_svc::control::FolderAction;

            if req.worktree.trim().is_empty() {
                return Err(ControlError::InvalidArgument(
                    "folders.assign requires a worktree path".into(),
                ));
            }
            if !std::path::Path::new(&req.worktree).is_absolute() {
                return Err(ControlError::InvalidArgument(
                    "folders.assign worktree path must be absolute".into(),
                ));
            }
            // Cheap, DB-free validation first, so a bad request never pays for
            // (or is slowed by) the git resolution below.
            let action = FolderAction::of(&req)?;
            let folder = match action {
                FolderAction::Assign(name) => {
                    Some(wt::validate_folder_name(name).map_err(map_folder_assign_error)?)
                }
                FolderAction::Clear => None,
            };
            // Resolve the worktree through git on its own blocking task — the
            // daemon DB mutex must never be held across a git subprocess.
            enum Resolved {
                Assign(wt::FolderTarget, String),
                Clear(std::path::PathBuf),
            }
            let worktree = req.worktree.clone();
            let resolved = tokio::task::spawn_blocking(move || {
                let path = std::path::Path::new(&worktree);
                match folder {
                    Some(name) => {
                        wt::resolve_folder_target(path).map(|target| Resolved::Assign(target, name))
                    }
                    None => wt::resolve_worktree_root(path).map(Resolved::Clear),
                }
            })
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("git task join: {e}")))?
            .map_err(map_folder_assign_error)?;
            self.with_db(move |db| match resolved {
                Resolved::Assign(target, name) => {
                    wt::file_folder_target(db, &target, &name).map(drop)
                }
                Resolved::Clear(root) => {
                    let worktree = root.to_string_lossy().into_owned();
                    if wt::clear_folder_if_registered(db, &worktree)? {
                        Ok(())
                    } else {
                        Err(anyhow::Error::new(FolderAssignError::NotFound(format!(
                            "worktree is not registered: {worktree}"
                        ))))
                    }
                }
            })
            .await
            .map_err(|error| match error {
                ControlError::Internal(e) => map_folder_assign_error(e),
                other => other,
            })
        })
    }

    fn worktree_sandbox_profile(
        &self,
        query: thegn_svc::control::SandboxProfileQuery,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::SandboxProfileReply>> {
        Box::pin(async move {
            if !std::path::Path::new(&query.worktree).is_absolute() {
                return Err(ControlError::InvalidArgument(
                    "worktrees.sandbox_profile worktree path must be absolute".into(),
                ));
            }
            self.with_db(move |db| {
                use thegn_core::store::WorkspaceStore;
                // Fail closed: an unregistered path must not read as "inherits".
                if db
                    .repo_root_for(&query.worktree)?
                    .is_none_or(|root| root.is_empty())
                {
                    return Ok(Err(ControlError::NotFound(format!(
                        "{} is not a registered worktree",
                        query.worktree
                    ))));
                }
                let profile = db.worktree_sandbox_profile(&query.worktree)?;
                Ok(Ok(thegn_svc::control::SandboxProfileReply {
                    worktree: query.worktree,
                    profile: profile.map(|p| p.as_str().to_string()),
                }))
            })
            .await?
        })
    }

    fn set_worktree_sandbox_profile(
        &self,
        req: thegn_svc::control::SandboxProfileSetReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::SandboxProfileReply>> {
        Box::pin(async move {
            if !std::path::Path::new(&req.worktree).is_absolute() {
                return Err(ControlError::InvalidArgument(
                    "worktrees.sandbox_profile_set worktree path must be absolute".into(),
                ));
            }
            // Validate the requested pin before touching the DB.
            let pin = match req.action()? {
                Some(value) => Some(
                    thegn_core::sandbox_pin::parse_pin(value)
                        .map_err(|e| ControlError::InvalidArgument(e.to_string()))?,
                ),
                None => None,
            };
            self.with_db(move |db| {
                use thegn_core::store::WorkspaceStore;
                // The store setter upserts, so an unregistered path would
                // gain a stray worktree row: require registration first,
                // exactly like `thegn sandbox profile set`.
                if db
                    .repo_root_for(&req.worktree)?
                    .is_none_or(|root| root.is_empty())
                {
                    return Ok(Err(ControlError::NotFound(format!(
                        "{} is not a registered worktree",
                        req.worktree
                    ))));
                }
                db.set_worktree_sandbox_profile(&req.worktree, pin)?;
                let profile = db.worktree_sandbox_profile(&req.worktree)?;
                Ok(Ok(thegn_svc::control::SandboxProfileReply {
                    worktree: req.worktree,
                    profile: profile.map(|p| p.as_str().to_string()),
                }))
            })
            .await?
        })
    }

    fn zone_list(
        &self,
        req: thegn_svc::control::ZoneListReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::ZoneListReply>> {
        Box::pin(async move {
            let repo = match req.repo {
                Some(repo) => {
                    let path = std::path::PathBuf::from(&repo);
                    if !path.is_absolute() {
                        return Err(ControlError::InvalidArgument(
                            "zones.list repo path must be absolute".into(),
                        ));
                    }
                    Some(
                        tokio::task::spawn_blocking(move || thegn_core::repo::main_worktree(&path))
                            .await
                            .map_err(|error| {
                                ControlError::Internal(anyhow::anyhow!("zones.list: {error}"))
                            })?
                            .ok_or_else(|| {
                                ControlError::NotFound("repo is not a git repository".into())
                            })?
                            .to_string_lossy()
                            .into_owned(),
                    )
                }
                None => None,
            };
            self.with_db(move |db| {
                use thegn_core::store::ZoneStore;
                let zones = db.list_zones()?.into_iter().map(|row| row.name).collect();
                let current = repo
                    .as_deref()
                    .map(|repo| {
                        db.zone_of_workspace(repo)
                            .map(|row| row.map(|row| row.name))
                    })
                    .transpose()?
                    .flatten();
                Ok(thegn_svc::control::ZoneListReply { zones, current })
            })
            .await
        })
    }

    fn zone_assign(
        &self,
        req: thegn_svc::control::ZoneAssignReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::ZoneAssignReply>> {
        Box::pin(async move {
            let zone = req.action()?.map(str::to_owned);
            let path = std::path::PathBuf::from(&req.repo);
            if !path.is_absolute() {
                return Err(ControlError::InvalidArgument(
                    "zones.assign repo path must be absolute".into(),
                ));
            }
            let repo = tokio::task::spawn_blocking(move || thegn_core::repo::main_worktree(&path))
                .await
                .map_err(|error| ControlError::Internal(anyhow::anyhow!("zones.assign: {error}")))?
                .ok_or_else(|| ControlError::NotFound("repo is not a git repository".into()))?
                .to_string_lossy()
                .into_owned();
            let label = std::path::Path::new(&repo)
                .file_name()
                .map(|part| part.to_string_lossy().into_owned())
                .unwrap_or_else(|| repo.clone());
            let reply_repo = repo.clone();
            let zone_for_write = zone.clone();
            self.with_db(move |db| {
                use thegn_core::store::{WorkspaceStore, ZoneStore};
                db.transaction_immediate(|db| {
                    let current = db.zone_of_workspace(&repo)?.map(|row| row.name);
                    let plan =
                        crate::zone_ui::assign_plan(current.as_deref(), zone_for_write.as_deref());
                    if plan == crate::zone_ui::AssignPlan::MayWiden && !req.confirm_widen {
                        anyhow::bail!("zone change may widen policy; confirm_widen must be true");
                    }
                    let zone_id = match zone_for_write.as_deref() {
                        Some(zone) => Some(
                            db.list_zones()?
                                .into_iter()
                                .find(|row| row.name == zone)
                                .map(|row| row.zone_id)
                                .ok_or_else(|| anyhow::anyhow!("zone {zone} no longer exists"))?,
                        ),
                        None => None,
                    };
                    if zone_id.is_some()
                        && !db.workspaces()?.iter().any(|row| row.repo_path == repo)
                    {
                        db.put_workspace(&repo, &label, "repo")?;
                    }
                    db.assign_workspace_zone(&repo, zone_id)
                })
            })
            .await
            .map_err(|error| match error {
                ControlError::Internal(inner) if inner.to_string().contains("confirm_widen") => {
                    ControlError::FailedPrecondition(inner.to_string())
                }
                ControlError::Internal(inner) if inner.to_string().contains("no longer exists") => {
                    ControlError::NotFound(inner.to_string())
                }
                other => other,
            })?;
            Ok(thegn_svc::control::ZoneAssignReply {
                repo: reply_repo,
                zone,
            })
        })
    }

    // The rows behind the TUI's own actions live in `native_rows` (one inherent
    // method per row); these are the trait's side of each.
    fn git_sync(
        &self,
        req: thegn_svc::control::GitSyncReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::GitSyncReply>> {
        Box::pin(self.native_git_sync(req))
    }

    fn git_diff(
        &self,
        query: thegn_svc::control::GitDiffQuery,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::GitDiffReply>> {
        Box::pin(self.native_git_diff(query))
    }

    fn git_unstage(
        &self,
        req: thegn_svc::control::GitUnstageReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::GitUnstageReply>> {
        Box::pin(self.native_git_unstage(req))
    }

    fn git_discard(
        &self,
        req: thegn_svc::control::GitDiscardReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::GitDiscardReply>> {
        Box::pin(self.native_git_discard(req))
    }

    fn git_stage_lines(
        &self,
        req: thegn_svc::control::GitStageLinesReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::GitStageLinesReply>> {
        Box::pin(self.native_git_stage_lines(req))
    }

    fn bindings_list(
        &self,
        query: thegn_svc::control::BindingsQuery,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::BindingsReply>> {
        Box::pin(self.native_bindings_list(query))
    }

    fn bindings_set(
        &self,
        req: thegn_svc::control::BindingSetReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::BindingsReply>> {
        Box::pin(self.native_bindings_set(req))
    }

    fn connections_act(
        &self,
        req: thegn_svc::control::ConnectionActionReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::BindingsReply>> {
        Box::pin(self.native_connections_act(req))
    }

    fn workspaces_list(
        &self,
    ) -> BoxFuture<'_, ControlResult<Vec<thegn_svc::control::WorkspaceInfo>>> {
        Box::pin(self.native_workspaces_list())
    }

    fn workspace_add(
        &self,
        req: thegn_svc::control::WorkspaceAddReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::WorkspaceInfo>> {
        Box::pin(self.native_workspace_add(req))
    }

    fn workspace_remove(
        &self,
        req: thegn_svc::control::WorkspaceRemoveReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::WorkspaceRemoveReply>> {
        Box::pin(self.native_workspace_remove(req))
    }

    fn worktree_remove(
        &self,
        req: thegn_svc::control::WorktreeRemoveReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::WorktreeRemoveReply>> {
        Box::pin(self.native_worktree_remove(req))
    }

    fn worktree_rename(
        &self,
        req: thegn_svc::control::WorktreeRenameReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::WorktreeInfo>> {
        Box::pin(self.native_worktree_rename(req))
    }

    fn sidebar_reorder(
        &self,
        req: thegn_svc::control::SidebarReorderReq,
    ) -> BoxFuture<'_, ControlResult<()>> {
        Box::pin(self.native_sidebar_reorder(req))
    }

    fn pool_target_adjust(
        &self,
        req: thegn_svc::control::PoolTargetReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::PoolTargetReply>> {
        Box::pin(self.native_pool_target_adjust(req))
    }

    fn shares_start(
        &self,
        req: thegn_svc::control::ShareStartReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::ShareStartReply>> {
        Box::pin(self.native_shares_start(req))
    }

    fn shares_stop(
        &self,
        req: thegn_svc::control::ShareStopReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::ShareStopReply>> {
        Box::pin(self.native_shares_stop(req))
    }

    fn forwards_add(
        &self,
        req: thegn_svc::control::ForwardAddReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::ForwardAddReply>> {
        Box::pin(self.native_forwards_add(req))
    }

    fn forwards_remove(
        &self,
        req: thegn_svc::control::ForwardRemoveReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::ForwardRemoveReply>> {
        Box::pin(self.native_forwards_remove(req))
    }

    fn notify_mark_read(
        &self,
        req: thegn_svc::control::NotifyMarkReadReq,
    ) -> BoxFuture<'_, ControlResult<()>> {
        Box::pin(async move {
            self.native_notify_mark_read(req).await?;
            self.views.poke(&thegn_core::view::TopicId::Notifications);
            Ok(())
        })
    }

    fn notify_mark_all_read(
        &self,
        req: thegn_svc::control::NotifyMarkAllReadReq,
    ) -> BoxFuture<'_, ControlResult<()>> {
        Box::pin(async move {
            self.native_notify_mark_all_read(req).await?;
            self.views.poke(&thegn_core::view::TopicId::Notifications);
            Ok(())
        })
    }

    /// `agent.sessions`: a bounded filesystem scan of each harness's local
    /// session store. Off the runtime's worker threads (`spawn_blocking`) — it
    /// reads potentially many transcript heads. The DB supplies the tracked
    /// worktree set only for the `unlinked` flag; a DB miss degrades to "all
    /// unlinked", never an error.
    fn agent_sessions<'a>(
        &'a self,
        worktree: Option<&'a str>,
        harness: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<Vec<thegn_core::harness::SessionRecord>>> {
        Box::pin(async move {
            let cfg = self.config.clone();
            let worktree = worktree.map(str::to_string);
            let harness = harness.map(str::to_string);
            let known: std::collections::HashSet<String> = self
                .with_db(|db| {
                    use thegn_core::store::WorkspaceStore;
                    db.worktrees()
                })
                .await
                .map(|rows| rows.into_iter().map(|r| r.worktree).collect())
                .unwrap_or_default();
            tokio::task::spawn_blocking(move || {
                let filter = thegn_svc::sessions::SessionFilter {
                    worktree: worktree.as_deref(),
                    harness: harness.as_deref(),
                };
                thegn_svc::sessions::discover(&cfg, &filter, &known)
            })
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("session scan join: {e}")))
        })
    }

    fn list_skills(&self) -> BoxFuture<'_, ControlResult<thegn_svc::control::SkillsList>> {
        Box::pin(async move {
            let cfg = self.config.clone();
            tokio::task::spawn_blocking(move || {
                let loaded = crate::skill_seed::load_registry(&cfg);
                thegn_svc::control::SkillsList {
                    skills: loaded
                        .registry
                        .iter()
                        .map(|(_, skill)| crate::skill_seed::metadata(skill))
                        .collect(),
                    diagnostics: loaded.diagnostics,
                }
            })
            .await
            .map_err(|error| {
                ControlError::Internal(anyhow::anyhow!("skill registry join: {error}"))
            })
        })
    }

    fn publish_pairing(&self, pairing_id: &str, label: &str, scope: &str, state: PairingState) {
        self.emit(EventFrame::Pairing {
            pairing_id: pairing_id.to_string(),
            label: label.to_string(),
            scope: scope.to_string(),
            state,
        });
    }

    fn ws_tickets(&self) -> Option<&thegn_svc::control::ws_ticket::WsTicketStore> {
        // One table per daemon process, shared by every listener (a ticket
        // minted over the unix socket also opens a TCP WebSocket). Memory
        // only: never persisted, gone on restart. Process-global rather than a
        // `DaemonService` field so the struct's construction sites stay as
        // they are; a daemon process serves exactly one `DaemonService`.
        static WS_TICKETS: std::sync::LazyLock<thegn_svc::control::ws_ticket::WsTicketStore> =
            std::sync::LazyLock::new(Default::default);
        Some(&WS_TICKETS)
    }

    fn subscribe_views(
        &self,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::ViewSubscription>> {
        Box::pin(async move { Ok(self.views.connect()) })
    }

    fn view_get<'a>(
        &'a self,
        topic: &'a thegn_core::view::TopicId,
    ) -> BoxFuture<'a, ControlResult<thegn_core::view::ViewReply>> {
        Box::pin(async move { self.views.get(topic).await })
    }

    fn view_topic_user_level(&self, topic: &thegn_core::view::TopicId) -> bool {
        super::views::spec_for(topic).is_some_and(|spec| spec.user_level)
    }

    fn features(&self) -> Vec<String> {
        use thegn_core::features as feature;

        let mut features = super::views::features();
        // `paste` message on the attach upstream (bracketed + sanitised by the
        // daemon per the session's mode), and the typed `pending_approval`
        // error code for a token awaiting operator approval.
        features.push(feature::FEATURE_ATTACH_PASTE.to_owned());
        // `resize=keep` on the attach query: a reconnect never resizes the
        // shared PTY, and a re-attach of a held subscription never does either.
        features.push(feature::FEATURE_ATTACH_KEEP_SIZE.to_owned());
        features.push(feature::FEATURE_ERROR_PENDING_APPROVAL.to_owned());
        // `OpenSpec.program = "tui"` and the `parent_session` marker.
        features.push(feature::FEATURE_SESSION_PROGRAM_TUI.to_owned());
        features.push(feature::FEATURE_SESSION_PARENT.to_owned());
        features.push(feature::FEATURE_GIT_INDEX_V1.to_owned());
        features.push(feature::FEATURE_GIT_DISCARD_V1.to_owned());
        features.push(feature::FEATURE_CI_CONTROL_V1.to_owned());
        features.push(feature::FEATURE_SEARCH_V1.to_owned());
        features.push(feature::FEATURE_LAUNCH_V1.to_owned());
        features
    }

    fn subscribe(&self) -> broadcast::Receiver<Arc<EventFrame>> {
        self.events.subscribe()
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.lifecycle.cause(super::lifecycle_record::Reason::Rpc);
            self.shutdown_sessions().await;
            // Blocking file writes: not on the runtime's worker threads.
            let views = self.views.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || views.flush_snapshots()).await {
                tracing::debug!(target: "thegn::views", %error, "snapshot flush task failed");
            }
            self.shutdown.cancel();
        })
    }
}

fn merge_queue_control_error(error: anyhow::Error) -> ControlError {
    let partial_clear = error
        .downcast_ref::<crate::merge_ops::ClearPartialFailure>()
        .filter(|partial| !partial.kept.is_empty());
    if error
        .chain()
        .any(|cause| cause.is::<thegn_core::store::MergeClaimActive>())
        || error
            .downcast_ref::<crate::merge_ops::ClearKeptClaimed>()
            .is_some()
        || partial_clear.is_some()
    {
        if let Some(partial) = partial_clear {
            ControlError::Conflict(format!(
                "queue clear removed {} row(s), kept {} claimed row(s), then a later queue operation failed",
                partial.removed,
                partial.kept.len()
            ))
        } else {
            ControlError::Conflict(format!("{error:#}"))
        }
    } else {
        ControlError::Internal(error)
    }
}

fn redact_session_search_line(line: &str) -> String {
    thegn_core::log_redact::redact_text_line(line)
}

#[cfg(test)]
#[path = "service_tests/tests.rs"]
pub(crate) mod tests;

#[cfg(test)]
#[path = "service_tests/head_lane_tests.rs"]
mod head_lane_tests;

#[cfg(test)]
#[path = "service_tests/identity_env_tests.rs"]
mod identity_env_tests;

#[cfg(test)]
#[path = "service_tests/merge_claim_conflict_tests.rs"]
mod merge_claim_conflict_tests;
