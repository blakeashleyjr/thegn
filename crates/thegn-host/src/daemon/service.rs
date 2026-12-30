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
    /// `agent_dispatches.native_session_id`, written by the retry observer once
    /// the row's run identity is known. Entries are removed at session exit.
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
pub(super) fn validate_confined_agent_roster(db: &Db, spec: &OpenSpec) -> anyhow::Result<()> {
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

/// The env a stage dispatch binds its launch with (`stage_dispatch_env`).
const STAGE_BINDING_ENV: [&str; 4] = [
    thegn_core::issue::DISPATCH_ROW_ENV,
    super::stage_launch::STAGE_LAUNCH_ENV,
    super::stage_launch::STAGE_RUN_GEN_ENV,
    thegn_core::pipeline_launch_digest::STAGE_CONFIG_DIGEST_ENV,
];

/// The shape a confined open is judged by in the daemon.
///
/// An automation origin is set by the daemon's own executor; a Lead transport
/// call carrying one was refused before reaching here. A stage launch with an
/// origin also carries its roster binding in env, which is not an override:
/// `validate_confined_agent_roster` and the stage launch registry check it.
/// Its prompt is the owner's stage prompt plus the completion contract, and a
/// Lead's own addition was capped by `check_agent_run`, so the cap on a
/// Lead-written prompt does not apply to the whole. Any other variable still
/// counts as an override.
pub(super) fn confined_open_shape(spec: &OpenSpec) -> thegn_core::lead_confine::OpenShape<'_> {
    let mut shape = thegn_svc::control::lead_open_shape(spec);
    let stage_launch = spec.automation_origin.is_some()
        && spec.agent.as_ref().is_some_and(|a| a.stage.is_some())
        && matches!(dispatch_row_of(spec), Some(Ok(_)));
    if stage_launch {
        shape.env_len = spec
            .env
            .iter()
            .filter(|(key, _)| !STAGE_BINDING_ENV.contains(&key.as_str()))
            .count();
        if let Some(agent) = shape.agent.as_mut() {
            agent.prompt_len = 0;
        }
    }
    shape.automation_origin = false;
    shape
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
        let shape = confined_open_shape(spec);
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
            if let Some(native) = assigned {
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
                    let (bind_result, row_kind) = match self
                        .with_db(move |db| {
                            match db.bind_dispatch_session_in_epoch(row, &sid, epoch.as_deref()) {
                                // The row kind is immaterial for a successful bind.
                                Ok(true) => Ok((Ok(false), BoundRowKind::Unknown)),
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

    fn agents_run(
        &self,
        req: serde_json::Value,
        caller: Option<LeadCaller>,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(super::lead_run::agents_run(self, req, caller))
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
mod integration_tests {
    use super::*;

    #[test]
    fn remote_split_spec_keeps_transport_environment_and_remote_metadata() {
        let sibling = thegn_svc::control::split_spec(
            OpenSpec::default(),
            SessionInfo {
                id: "target".into(),
                worktree: Some("/remote/worktree".into()),
                cwd: Some("/home/build/worktree".into()),
                rows: 40,
                cols: 120,
                ..Default::default()
            },
        );
        let launch = crate::agent::LaunchSpec {
            secret_env_file: None,
            argv: vec!["ssh".into(), "remote-shell-command".into()],
            cwd: None,
            env: vec![("REMOTE_ENV".into(), "yes".into())],
            backend: "host".into(),
            warnings: Vec::new(),
            degraded: false,
            remote: true,
            provider_sandbox: false,
        };

        let split = remote_split_spec(sibling, launch);

        assert_eq!(
            split.argv,
            vec!["ssh".to_string(), "remote-shell-command".to_string()]
        );
        assert_eq!(split.cwd, None);
        assert_eq!(split.worktree.as_deref(), Some("/remote/worktree"));
        assert_eq!((split.rows, split.cols), (40, 120));
        assert_eq!(split.env, vec![("REMOTE_ENV".into(), "yes".into())]);
        assert!(split.already_capped);
    }

    #[test]
    fn split_launch_seam_preserves_bare_shell_overrides_and_fresh_remote_identity() {
        let requested = OpenSpec {
            argv: vec!["bash".into()],
            cwd: Some("/remote/worktree/subdir".into()),
            env: vec![("SPLIT_TEST".into(), "1".into())],
            ..Default::default()
        };
        let command = Some(format!("exec {}", thegn_core::util::sh_quote("bash")));
        let requested_cwd = requested.cwd.clone();
        let requested_env = requested.env.clone();
        let launch_for = |identity: &str| {
            resolve_split_launch(
                command.as_deref(),
                requested_cwd.as_deref(),
                &requested_env,
                identity,
                |extras| {
                    assert_eq!(extras.cmd_override, command.as_deref());
                    assert_eq!(extras.working_directory, requested_cwd.as_deref());
                    assert_eq!(extras.env, requested_env.as_slice());
                    assert_eq!(extras.interactive_session_identity, Some(identity));
                    Ok(crate::agent::LaunchSpec {
                        secret_env_file: None,
                        argv: vec!["ssh".into(), format!("dtach:{identity}")],
                        cwd: None,
                        env: vec![("TRANSPORT".into(), "set".into())],
                        backend: "host".into(),
                        warnings: Vec::new(),
                        degraded: false,
                        remote: true,
                        provider_sandbox: false,
                    })
                },
            )
            .expect("fake remote launch resolves")
        };
        let target = SessionInfo {
            id: "parent".into(),
            worktree: Some("/remote/worktree".into()),
            cwd: Some("/remote/worktree".into()),
            rows: 24,
            cols: 80,
            ..Default::default()
        };
        let first = remote_split_spec(
            thegn_svc::control::split_spec(requested.clone(), target.clone()),
            launch_for("fresh-one"),
        );
        let second = remote_split_spec(
            thegn_svc::control::split_spec(requested, target),
            launch_for("fresh-two"),
        );

        assert_eq!(
            first.argv,
            vec!["ssh".to_string(), "dtach:fresh-one".to_string()]
        );
        assert_eq!(
            second.argv,
            vec!["ssh".to_string(), "dtach:fresh-two".to_string()]
        );
        assert_eq!(first.cwd, None, "remote cwd stays in target-side command");
        assert_eq!(first.env, vec![("TRANSPORT".into(), "set".into())]);

        let bare = resolve_split_launch(None, None, &[], "bare-one", |extras| {
            assert_eq!(extras.cmd_override, None);
            assert_eq!(extras.working_directory, None);
            assert!(extras.env.is_empty());
            assert_eq!(extras.interactive_session_identity, Some("bare-one"));
            Ok(crate::agent::LaunchSpec {
                secret_env_file: None,
                argv: vec!["ssh".into(), "resolved-target-shell".into()],
                cwd: None,
                env: Vec::new(),
                backend: "host".into(),
                warnings: Vec::new(),
                degraded: false,
                remote: true,
                provider_sandbox: false,
            })
        })
        .expect("bare split leaves shell selection to placement resolver");
        assert_eq!(
            bare.argv,
            vec!["ssh".to_string(), "resolved-target-shell".to_string()]
        );
    }

    const FORK_WRITER_MARKER: &str = "the-3410-controlled-handoff";

    struct ForkWriterGate {
        started: tokio::sync::oneshot::Sender<std::path::PathBuf>,
        release: std::sync::mpsc::Receiver<()>,
    }

    static FORK_WRITER_GATE: std::sync::Mutex<Option<ForkWriterGate>> = std::sync::Mutex::new(None);
    static FORK_WRITER_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn controlled_fork_handoff(child: &str, text: &str) -> anyhow::Result<std::path::PathBuf> {
        let path = super::super::fork::write_handoff(child, text)?;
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
            super::super::fork::set_test_handoff_writer(None);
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

    #[test]
    fn launch_resolution_errors_are_internal_and_redacted() {
        let error = map_launch_resolution_error(anyhow::anyhow!(
            "could not open /private/state/thegn.db: SQL detail"
        ));
        assert_eq!(error.code(), thegn_svc::control::ControlErrorCode::Internal);
        assert!(matches!(error, ControlError::Internal(_)));
        assert!(!error.to_string().contains("/private/state/thegn.db"));
        assert!(!error.to_string().contains("SQL detail"));
        assert!(
            error
                .to_string()
                .contains("check daemon health with `thegn doctor` and retry")
        );
    }

    #[test]
    fn configured_tool_name_is_a_typed_agent_launch_refusal() {
        let error = map_launch_resolution_error(anyhow::Error::new(
            crate::daemon::agent_open::AgentNameError::ConfiguredTool("lazygit".into()),
        ));
        assert_eq!(
            error.code(),
            thegn_svc::control::ControlErrorCode::BadRequest
        );
        assert!(matches!(error, ControlError::InvalidArgument(_)));
        assert!(error.to_string().contains("configured as a tool"));
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn daemon_agent_open_reads_the_service_database() {
        let _state = crate::daemon::support::IsolatedState::new();
        let worktree = tempfile::tempdir().expect("isolated worktree");
        let mut config = thegn_core::config::Config::default();
        config.sandbox.enabled = false;
        config.agents.push(thegn_core::config::NamedCommand {
            backends: Vec::new(),
            drawer_scope: Default::default(),
            drawer_cwd: Default::default(),
            name: "worker".into(),
            command: "sh".into(),
            hints: Vec::new(),
            provider: None,
            harness: None,
            resume: false,
            route_via_proxy: false,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
        });
        let (svc, _events) = service_with_config(0, config);
        let path = worktree.path().to_string_lossy().into_owned();
        svc.with_db(move |db| {
            thegn_core::store::WorkspaceStore::set_ui_state(db, "parity_degraded", &path, "x")?;
            Ok(())
        })
        .await
        .expect("mark service store degraded");

        let opened = svc
            .open(OpenSpec {
                cwd: Some(worktree.path().to_string_lossy().into_owned()),
                worktree: Some(worktree.path().to_string_lossy().into_owned()),
                rows: 24,
                cols: 80,
                agent: Some(thegn_svc::control::AgentLaunch {
                    agent: "worker".into(),
                    backend: None,
                    prompt: "do it".into(),
                    headless: Some(true),
                    bind_worktree: false,
                    resume: None,
                    continue_last: false,
                    stage: None,
                    permissions: Vec::new(),
                    widen_permissions: false,
                    fork: false,
                    native_session_id: None,
                }),
                ..Default::default()
            })
            .await;
        match opened {
            Err(error) => {
                assert_eq!(error.code(), thegn_svc::control::ControlErrorCode::Internal);
                assert!(
                    !error
                        .to_string()
                        .contains(&worktree.path().display().to_string())
                );
            }
            Ok(session) => {
                let _ = svc.kill(&session.id).await;
                panic!("service-store parity marker must refuse autonomous launch");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sessions_open_agent_preparation_does_not_hold_shared_db_lock() {
        struct ReleaseOnDrop(Option<std::sync::mpsc::Sender<()>>);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                if let Some(sender) = self.0.take() {
                    let _ = sender.send(()); // best-effort: test release: the preparation hook may already have returned
                }
            }
        }

        let (svc, _) = service(0);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = std::sync::Mutex::new(release_rx);
        svc.launch_preparations
            .set_preparation_hook(Arc::new(move || {
                entered_tx
                    .send(())
                    .expect("signal actual agent preparation");
                release_rx
                    .lock()
                    .expect("preparation release mutex")
                    .recv()
                    .expect("release actual agent preparation");
                true
            }));
        let release = ReleaseOnDrop(Some(release_tx));
        let svc = Arc::new(svc);
        let opening_service = Arc::clone(&svc);
        let opening = tokio::spawn(async move {
            opening_service
                .open_with(
                    OpenSpec {
                        worktree: Some("/tmp/thegn-agent-open-preparation-test".into()),
                        agent: Some(thegn_svc::control::AgentLaunch {
                            agent: "codex".into(),
                            backend: None,
                            prompt: String::new(),
                            headless: Some(false),
                            bind_worktree: false,
                            resume: None,
                            continue_last: false,
                            stage: None,
                            permissions: Vec::new(),
                            widen_permissions: false,
                            fork: false,
                            native_session_id: None,
                        }),
                        ..OpenSpec::default()
                    },
                    None,
                )
                .await
        });

        tokio::task::spawn_blocking(move || {
            entered_rx.recv_timeout(std::time::Duration::from_secs(5))
        })
        .await
        .expect("preparation barrier waiter")
        .expect("sessions.open reached actual agent preparation");
        tokio::time::timeout(
            std::time::Duration::from_millis(500),
            svc.with_db(|_| Ok(())),
        )
        .await
        .expect("shared DB call finishes while real agent preparation is held")
        .expect("shared DB call succeeds");
        drop(release);
        assert!(
            opening
                .await
                .expect("sessions.open joins")
                .expect_err("test hook stops before launching a child")
                .to_string()
                .contains("preparation barrier")
        );
    }

    #[tokio::test]
    async fn launch_preparation_locks_serialize_same_target_and_allow_distinct_targets() {
        let locks = LaunchPreparationLocks::new();
        let first = locks.enter("same-worktree".into()).await;
        let distinct = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            locks.enter("other-worktree".into()),
        )
        .await
        .expect("a separate target can prepare concurrently");
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(50),
                locks.enter("same-worktree".into()),
            )
            .await
            .is_err()
        );
        drop((first, distinct));
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(50),
                locks.enter("same-worktree".into()),
            )
            .await
            .is_ok()
        );
    }

    #[test]
    fn stale_initial_layout_update_is_rejected_before_snapshot_creation() {
        let stale_epoch = LayoutUpdate {
            session_id: "session".into(),
            expected_epoch: "previous-daemon".into(),
            expected_sequence: 0,
            panes: vec!["session".into()],
        };
        assert!(matches!(
            DaemonService::check_initial_layout_update(&stale_epoch, "current-daemon"),
            Err(ControlError::Conflict(_))
        ));

        let stale_sequence = LayoutUpdate {
            expected_epoch: "current-daemon".into(),
            expected_sequence: 1,
            ..stale_epoch.clone()
        };
        assert!(matches!(
            DaemonService::check_initial_layout_update(&stale_sequence, "current-daemon"),
            Err(ControlError::Conflict(_))
        ));

        let initial = LayoutUpdate {
            expected_epoch: "current-daemon".into(),
            expected_sequence: 0,
            ..stale_epoch
        };
        assert!(DaemonService::check_initial_layout_update(&initial, "current-daemon").is_ok());
    }

    #[test]
    fn session_search_scope_filters_worktree() {
        assert!(session_search_scope_matches(None, Some("/one")));
        assert!(session_search_scope_matches(Some("/one"), Some("/one")));
        assert!(session_search_scope_matches(
            Some("/one"),
            Some("/one/subdir")
        ));
        assert!(!session_search_scope_matches(Some("/two"), Some("/one")));
        assert!(!session_search_scope_matches(
            Some("/one"),
            Some("/one-other")
        ));
        assert!(!session_search_scope_matches(Some("/one"), None));
    }

    #[tokio::test]
    async fn session_search_includes_recent_tombstone_history() {
        let (svc, _) = service(0);
        let mut tomb = super::super::tombstone::tests::tomb("closed-pane", Some(0));
        tomb.exited_at_ms = now_ms();
        tomb.history_tail = vec!["unique-marker-123".into()];
        svc.tombs
            .lock()
            .await
            .insert("closed-pane".into(), tomb, now_ms());

        let reply = svc
            .search_sessions("unique-marker-123", None, false)
            .await
            .expect("tombstone history search");

        assert_eq!(reply.hits.len(), 1);
        assert_eq!(reply.hits[0].session_id, "closed-pane");
        assert_eq!(reply.hits[0].line, "unique-marker-123");
        assert_eq!(reply.hits[0].captured_at_ms, None);
        assert!(reply.hits[0].closed_at_ms.is_some());

        let other_worktree = svc
            .search_sessions("unique-marker-123", Some("/wt/other"), false)
            .await
            .expect("worktree-scoped tombstone search");
        assert!(other_worktree.hits.is_empty());
    }

    /// One wedged actor must not hang `sessions.search` (THE-3426): it is
    /// skipped after a bounded wait, the reply says it is truncated, and the
    /// sessions that did answer are still searched.
    #[tokio::test(start_paused = true)]
    async fn session_search_skips_a_wedged_actor_and_reports_truncation() {
        let (svc, _) = service(0);
        // Accepts the request into its mailbox and never answers.
        let (wedged_tx, _wedged_rx) = mpsc::channel(1);
        svc.sessions
            .lock()
            .await
            .insert("wedged".into(), shutdown_test_entry(wedged_tx));
        let (live_tx, mut live_rx) = mpsc::channel(1);
        let mut answering = shutdown_test_entry(live_tx);
        answering.meta.id = "answering".into();
        svc.sessions
            .lock()
            .await
            .insert("answering".into(), answering);
        tokio::spawn(async move {
            while let Some(msg) = live_rx.recv().await {
                if let SessionMsg::SearchHistory { reply } = msg {
                    let mut history = thegn_core::history::HistoryBuffer::new(4);
                    history.push_line_at("needle-42", std::time::SystemTime::now());
                    let _ = reply.send(history);
                }
            }
        });

        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            svc.search_sessions("needle-42", None, false),
        )
        .await
        .expect("a wedged actor must not hang the search")
        .expect("search");
        assert!(reply.truncated, "a skipped actor marks the reply truncated");
        assert_eq!(reply.hits.len(), 1, "{:?}", reply.hits);
        assert_eq!(reply.hits[0].session_id, "answering");
    }

    #[tokio::test]
    async fn tombstone_search_returns_a_locator_that_replays_at_the_match() {
        let _state = crate::daemon::support::IsolatedState::new();
        let (svc, _) = service(0);
        let session = svc
            .open(OpenSpec {
                argv: vec![
                    "sh".into(),
                    "-c".into(),
                    "printf 'before marker\\nunique-marker-123\\nafter\\n'; exit 0".into(),
                ],
                rows: 24,
                cols: 80,
                ..Default::default()
            })
            .await
            .expect("open marker pane");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let closed_at_ms = loop {
            let closed_at_ms = {
                let tombs = svc.tombs.lock().await;
                tombs
                    .get(&session.id, now_ms())
                    .map(|tomb| u64::try_from(tomb.exited_at_ms).expect("positive close timestamp"))
            };
            if let Some(closed_at_ms) = closed_at_ms {
                break closed_at_ms;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "pane exits and is retained"
            );
            tokio::task::yield_now().await;
        };

        let reply = svc
            .search_tombstones("unique-marker-123", None, false)
            .await
            .expect("tombstone history search");

        assert_eq!(reply.hits.len(), 1);
        let hit = &reply.hits[0];
        assert_eq!(hit.session_id, session.id);
        assert_eq!(hit.pane, session.id);
        assert_eq!(hit.label, session.program);
        assert_eq!(hit.line, "unique-marker-123");
        assert_eq!(hit.closed_at_ms, closed_at_ms);
        assert_eq!(hit.locator.closed_at_ms, hit.closed_at_ms);
        let replay = svc
            .tombstone_replay_tail(hit.locator.clone())
            .await
            .expect("retained replay tail");
        assert_eq!(replay.lines[replay.match_line_index], hit.line);
    }

    #[tokio::test]
    async fn tombstone_search_hides_live_overlap_then_resolves_after_removal() {
        let (svc, _) = service(0);
        let now = now_ms();
        let mut tomb = super::super::tombstone::tests::tomb("closed-pane", Some(0));
        tomb.exited_at_ms = now;
        tomb.history_tail = vec!["overlap-marker".into()];
        svc.tombs
            .lock()
            .await
            .insert("closed-pane".into(), tomb, now);
        let (msg_tx, _msg_rx) = mpsc::channel(1);
        let mut live = shutdown_test_entry(msg_tx);
        live.meta.id = "closed-pane".into();
        svc.sessions.lock().await.insert("closed-pane".into(), live);
        let locator = TombstoneMatchLocator {
            daemon_id: svc.daemon_id.clone(),
            session_id: "closed-pane".into(),
            closed_at_ms: u64::try_from(now).expect("positive close timestamp"),
            line_index: 0,
        };

        let overlap = svc
            .search_tombstones("overlap-marker", None, false)
            .await
            .expect("search during the staged overlap");
        assert!(overlap.hits.is_empty());
        assert!(matches!(
            svc.tombstone_replay_tail(locator).await,
            Err(ControlError::NotFound(_))
        ));

        svc.sessions.lock().await.remove("closed-pane");
        let closed = svc
            .search_tombstones("overlap-marker", None, false)
            .await
            .expect("search after live removal");
        let hit = closed.hits.first().expect("closed hit becomes visible");
        let replay = svc
            .tombstone_replay_tail(hit.locator.clone())
            .await
            .expect("returned locator resolves after live removal");
        assert_eq!(replay.lines[replay.match_line_index], "overlap-marker");
    }

    #[tokio::test]
    async fn tombstone_search_and_lookup_stay_inside_the_active_profile() {
        let (mut profile_a, _) = service(0);
        let (mut profile_b, _) = service(0);
        profile_a.daemon_id = "daemon-a".into();
        profile_b.daemon_id = "daemon-b".into();
        let now = now_ms();
        let closed_at_ms = u64::try_from(now).expect("positive wall clock");
        let mut tomb_a = super::super::tombstone::tests::tomb("shared-pane", Some(0));
        tomb_a.exited_at_ms = now;
        tomb_a.history_tail = vec!["profile-a-marker".into()];
        let mut tomb_b = super::super::tombstone::tests::tomb("shared-pane", Some(0));
        tomb_b.exited_at_ms = now;
        tomb_b.history_tail = vec!["profile-b-marker".into()];
        profile_a
            .tombs
            .lock()
            .await
            .insert("shared-pane".into(), tomb_a, now);
        profile_b
            .tombs
            .lock()
            .await
            .insert("shared-pane".into(), tomb_b, now);

        let profile_a_hit = profile_a
            .search_tombstones("profile-a-marker", None, false)
            .await
            .expect("search in profile A");
        let profile_b_hit = profile_b
            .search_tombstones("profile-b-marker", None, false)
            .await
            .expect("search in profile B");
        assert_eq!(profile_a_hit.hits[0].closed_at_ms, closed_at_ms);
        assert_eq!(profile_b_hit.hits[0].closed_at_ms, closed_at_ms);
        assert_eq!(
            profile_a_hit.hits[0].session_id,
            profile_b_hit.hits[0].session_id
        );
        assert_eq!(
            profile_a_hit.hits[0].locator.line_index,
            profile_b_hit.hits[0].locator.line_index
        );
        assert_eq!(profile_b_hit.hits[0].line, "profile-b-marker");
        let own_replay = profile_b
            .tombstone_replay_tail(profile_b_hit.hits[0].locator.clone())
            .await
            .expect("profile B accepts its own locator");
        assert_eq!(own_replay.lines[0], "profile-b-marker");
        assert!(matches!(
            profile_b
                .tombstone_replay_tail(profile_a_hit.hits[0].locator.clone())
                .await,
            Err(ControlError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn tombstone_replay_lookup_refuses_expired_and_mismatched_locators() {
        let (svc, _) = service(0);
        let now = now_ms();
        let mut tomb = super::super::tombstone::tests::tomb("expired-pane", Some(0));
        tomb.exited_at_ms = now;
        tomb.history_tail = vec!["expired-distinctive-marker".into()];
        svc.tombs.lock().await.insert(
            "expired-pane".into(),
            tomb,
            now - super::super::tombstone::TOMBSTONE_TTL_MS - 1,
        );
        let expired = TombstoneMatchLocator {
            daemon_id: svc.daemon_id.clone(),
            session_id: "expired-pane".into(),
            closed_at_ms: u64::try_from(now).expect("positive wall clock"),
            line_index: 0,
        };
        assert!(matches!(
            svc.tombstone_replay_tail(expired).await,
            Err(ControlError::NotFound(_))
        ));
        let expired_search = svc
            .search_tombstones("expired-distinctive-marker", None, false)
            .await
            .expect("expired tombstones are omitted from search");
        assert!(expired_search.hits.is_empty());

        let mut tomb = super::super::tombstone::tests::tomb("changed-pane", Some(0));
        tomb.exited_at_ms = now;
        tomb.history_tail = vec!["retained line".into()];
        svc.tombs
            .lock()
            .await
            .insert("changed-pane".into(), tomb, now);
        let mismatched = TombstoneMatchLocator {
            daemon_id: svc.daemon_id.clone(),
            session_id: "changed-pane".into(),
            closed_at_ms: u64::try_from(now - 1).expect("positive wall clock"),
            line_index: 0,
        };
        assert!(matches!(
            svc.tombstone_replay_tail(mismatched).await,
            Err(ControlError::NotFound(_))
        ));
    }

    #[test]
    fn session_search_redacts_secret_shaped_text() {
        let line = redact_session_search_line("Authorization: Bearer ghp_123456789012345678901234");
        assert!(line.contains(thegn_core::log_redact::REDACTED));
        assert!(!line.contains("ghp_123456789012345678901234"));
    }

    #[test]
    fn session_search_output_is_bounded_and_reports_truncation() {
        let mut hits = Vec::new();
        let mut bytes = 0;
        let mut truncated = false;
        for index in 0..SESSION_SEARCH_MAX_RESULTS + 1 {
            let hit = SessionSearchHit {
                session_id: "s".into(),
                worktree: None,
                pane: "s".into(),
                line: format!("line {index}"),
                captured_at_ms: Some(1),
                closed_at_ms: None,
            };
            if !admit_session_search_hit(&mut hits, &mut bytes, hit).unwrap() {
                truncated = true;
                assert_eq!(hits.len(), SESSION_SEARCH_MAX_RESULTS);
                break;
            }
        }
        assert_eq!(hits.len(), SESSION_SEARCH_MAX_RESULTS);
        assert!(bytes <= SESSION_SEARCH_MAX_BYTES);
        assert!(truncated);
        let reply = SessionSearchReply {
            hits: hits.clone(),
            truncated,
        };
        let json = serde_json::to_value(reply).unwrap();
        assert_eq!(json["truncated"], true);
        assert_eq!(json["hits"][0]["session_id"], "s");
        assert!(json["hits"][0].get("worktree").is_some());
        assert!(json["hits"][0].get("pane").is_some());
        assert!(json["hits"][0].get("line").is_some());
        assert!(json["hits"][0].get("captured_at_ms").is_some());

        assert!(
            !admit_session_search_hit(
                &mut hits,
                &mut bytes,
                SessionSearchHit {
                    session_id: "s".into(),
                    worktree: None,
                    pane: "s".into(),
                    line: "overflow".into(),
                    captured_at_ms: None,
                    closed_at_ms: None,
                },
            )
            .unwrap()
        );
    }

    #[test]
    fn session_search_byte_limit_cuts_a_large_line() {
        let mut hits = Vec::new();
        let mut bytes = 0;
        let admitted = admit_session_search_hit(
            &mut hits,
            &mut bytes,
            SessionSearchHit {
                session_id: "s".into(),
                worktree: None,
                pane: "s".into(),
                line: "x".repeat(SESSION_SEARCH_MAX_BYTES),
                captured_at_ms: None,
                closed_at_ms: None,
            },
        )
        .unwrap();
        assert!(!admitted);
        assert!(hits.is_empty());
        assert_eq!(bytes, 0);
    }

    #[test]
    fn taken_or_refuse_errors_on_non_repo() {
        let dir = tempfile::tempdir().unwrap();
        assert!(taken_or_refuse(dir.path()).is_err());
    }

    fn shutdown_test_entry(msg_tx: mpsc::Sender<SessionMsg>) -> SessionEntry {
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

    #[tokio::test]
    async fn typed_attach_input_opens_and_enter_clears_the_daemon_draft() {
        let (svc, _rx) = service(0);
        let (msg_tx, _msg_rx) = mpsc::channel(4);
        svc.sessions
            .lock()
            .await
            .insert("s1".into(), shutdown_test_entry(msg_tx));

        svc.send_typed_input("s1", b"draft".to_vec()).await.unwrap();
        assert!(svc.sessions.lock().await["s1"].draft.draft_open());

        svc.send_typed_input("s1", b"\r".to_vec()).await.unwrap();
        assert!(!svc.sessions.lock().await["s1"].draft.draft_open());
    }

    #[tokio::test]
    async fn direct_injected_send_waits_for_draft_quiet() {
        let mut config = thegn_core::config::Config::default();
        config.daemon.input_hold_quiet_secs = 1;
        let (svc, _rx) = service_with_config(0, config);
        let (msg_tx, mut msg_rx) = mpsc::channel(4);
        svc.sessions
            .lock()
            .await
            .insert("s1".into(), shutdown_test_entry(msg_tx));

        svc.send_typed_input("s1", b"draft".to_vec()).await.unwrap();
        assert!(matches!(msg_rx.recv().await, Some(SessionMsg::Stdin(bytes)) if bytes == b"draft"));

        let send = tokio::spawn(async move { svc.send_input("s1", b"injected".to_vec()).await });
        assert!(matches!(
            msg_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(2), msg_rx.recv())
                .await
                .unwrap(),
            Some(SessionMsg::Stdin(bytes)) if bytes == b"injected"
        ));
        send.await.unwrap().unwrap();
    }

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
        let janitor = tokio::spawn(super::super::idle_exit_loop(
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
            Some(super::super::lifecycle_record::Reason::Idle)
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
            tokio::spawn(async move { super::super::close_admission_if_idle(&svc, sampled).await })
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
        assert!(super::super::close_admission_if_idle(&svc, sampled).await);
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
            let lease = tokio::spawn(super::super::lease_loop(Arc::clone(&svc), idle_rx, true));
            let (progress_tx, progress_rx) = tokio::sync::oneshot::channel();
            let progress = tokio::spawn(async move {
                tokio::task::yield_now().await;
                let _ = progress_tx.send(());
            });
            watchdog_tx.send(()).expect("start bounded watchdog");
            let acknowledged =
                tokio::time::timeout(std::time::Duration::from_millis(250), progress_rx)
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
        let bound = super::super::BoundSocketFile::capture(&sock);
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

        let result = super::super::with_daemon_teardown(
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
        use super::super::lifecycle_record::{self, Event, Reason};

        let _state = crate::testenv::IsolatedState::new();
        let (svc, _rx) = service(0);
        svc.lifecycle.start(&svc.daemon_id, 7, "test", now_ms());
        let dir = tempfile::tempdir().expect("tempdir");
        let bound = super::super::BoundSocketFile::capture(&dir.path().join("control.sock"));

        svc.shutdown().await;
        super::super::with_daemon_teardown(async { Ok(()) }, &svc, bound)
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
        let bound = super::super::BoundSocketFile::capture(&sock);
        std::fs::remove_file(&sock).expect("unlink old path");
        let replacement =
            std::os::unix::net::UnixListener::bind(&sock).expect("replacement socket");

        super::super::with_daemon_teardown(async { Ok(()) }, &svc, bound)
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

        let _state = crate::testenv::IsolatedState::new();
        let (svc, _rx) = service(0);
        let svc = Arc::new(svc);
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("control.sock");
        let listener = thegn_svc::ipc::IpcListener::Unix(
            tokio::net::UnixListener::bind(&sock).expect("bound socket"),
        );
        let bound = super::super::BoundSocketFile::capture(&sock);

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
        let daemon = super::super::with_daemon_teardown(body, &svc, bound);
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

    #[test]
    fn concurrent_creates_of_one_name_get_distinct_branches_and_release_on_drop() {
        let root = std::path::Path::new("/repo/reservation-test");
        let taken = thegn_core::worktree::BranchSet::from_names(["main".to_string()]);
        let (a, ra) = CreateReservation::claim(root, "feat", &taken);
        let (b, rb) = CreateReservation::claim(root, "feat", &taken);
        assert_eq!((a.as_str(), b.as_str()), ("feat", "feat-1"));
        // Another repo is independent.
        let other = std::path::Path::new("/repo/reservation-other");
        let (c, rc) = CreateReservation::claim(other, "feat", &taken);
        assert_eq!(c, "feat");
        drop(ra);
        let (d, rd) = CreateReservation::claim(root, "feat", &taken);
        assert_eq!(d, "feat", "a finished or failed create frees its claim");
        drop((rb, rc, rd));
        assert!(
            !CREATES_IN_FLIGHT
                .lock()
                .unwrap()
                .iter()
                .any(|(r, _)| r.starts_with("/repo/reservation"))
        );
    }

    #[test]
    fn tombstoned_workspace_maps_to_failed_precondition_and_untyped_stays_internal() {
        let typed = anyhow::Error::new(thegn_core::store::WorkspaceTombstonedError {
            repo_path: "/gone".into(),
        });
        match map_folder_assign_error(typed) {
            ControlError::FailedPrecondition(m) => {
                assert!(m.contains("/gone") && m.contains("was removed"), "{m}");
            }
            other => panic!("expected FailedPrecondition, got {other:?}"),
        }
        // A look-alike message without the typed error is NOT classified by text.
        let lookalike = anyhow::anyhow!("workspace /x was removed");
        assert!(matches!(
            map_folder_assign_error(lookalike),
            ControlError::Internal(_)
        ));
    }

    /// A service whose registry holds `repo` as a workspace root and `wt` as a
    /// registered worktree of it.
    async fn service_with_registered(
        repo: &std::path::Path,
        wt: &std::path::Path,
    ) -> DaemonService {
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

    fn lead_caller() -> LeadCaller {
        LeadCaller {
            pairing_id: "p1".into(),
            label: "lead:g/0".into(),
        }
    }

    fn lead_agent_spec(worktree: &str) -> OpenSpec {
        OpenSpec {
            rows: 24,
            cols: 80,
            worktree: Some(worktree.into()),
            agent: Some(thegn_svc::control::AgentLaunch {
                agent: "coder".into(),
                backend: None,
                prompt: "review".into(),
                headless: None,
                bind_worktree: false,
                resume: None,
                continue_last: false,
                stage: None,
                permissions: Vec::new(),
                widen_permissions: false,
                fork: false,
                native_session_id: None,
            }),
            ..OpenSpec::default()
        }
    }

    fn expect_lead_refusal(result: ControlResult<SessionInfo>, needle: &str) {
        match result {
            Err(ControlError::FailedPrecondition(m)) => {
                assert!(
                    m.starts_with(thegn_core::lead_confine::REFUSAL_PREFIX) && m.contains(needle),
                    "{m}"
                );
            }
            other => panic!("expected a Lead refusal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn lead_confined_open_refuses_an_unregistered_worktree_before_any_launch() {
        let (svc, _rx) = service(0);
        expect_lead_refusal(
            svc.open_confined(lead_agent_spec("/not/registered"), lead_caller())
                .await,
            "/not/registered",
        );
        assert!(svc.list_sessions().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn lead_confined_dispatch_cannot_rebind_a_synthetic_worktree() {
        use thegn_core::store::WorkspaceStore;

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let worktree = repo.join("feature");
        let svc = service_with_registered(&repo, &worktree).await;
        let worktree = worktree.to_string_lossy().into_owned();
        svc.with_db({
            let worktree = worktree.clone();
            move |db| db.set_worktree_agent(&worktree, "existing-owner")
        })
        .await
        .unwrap();

        let mut dispatch = lead_agent_spec(&worktree);
        dispatch.agent.as_mut().unwrap().bind_worktree = true;
        expect_lead_refusal(
            svc.open_confined(dispatch, lead_caller()).await,
            "bind_worktree",
        );

        assert!(svc.list_sessions().await.unwrap().is_empty());
        let bound = svc
            .with_db(move |db| db.worktree_agent(&worktree))
            .await
            .unwrap();
        assert_eq!(bound.as_deref(), Some("existing-owner"));
    }

    #[tokio::test]
    async fn lead_confined_open_rechecks_the_shape_in_the_daemon() {
        let (svc, _rx) = service(0);
        let mut raw = lead_agent_spec("/w");
        raw.argv = vec!["/bin/sh".into()];
        expect_lead_refusal(svc.open_confined(raw, lead_caller()).await, "raw argv");
        let mut env = lead_agent_spec("/w");
        env.env = vec![("K".into(), "V".into())];
        expect_lead_refusal(svc.open_confined(env, lead_caller()).await, "env");
        assert!(svc.list_sessions().await.unwrap().is_empty());
    }

    /// b155 (6f): while automations are paused the Lead can read but not
    /// spawn: a confined open and a confined `dispatches.put` are refused
    /// before any registry or launch work.
    #[tokio::test]
    async fn lead_confined_spawns_are_refused_while_paused() {
        let (svc, _rx) = service(0);
        svc.with_db(|db| thegn_core::automation_control::set_paused(db, true))
            .await
            .unwrap();
        match svc
            .open_confined(lead_agent_spec("/not/registered"), lead_caller())
            .await
        {
            Err(ControlError::FailedPrecondition(m)) => assert_eq!(m, PAUSED_SPAWN_REFUSAL),
            other => panic!("expected the paused refusal, got {other:?}"),
        }
        let put = thegn_svc::control::DispatchPutReq {
            issue_id: "linear:THE-1".into(),
            worktree_path: "/w".into(),
            agent_name: "coder".into(),
            ..Default::default()
        };
        match svc.dispatch_put_confined(put, lead_caller()).await {
            Err(ControlError::FailedPrecondition(m)) => assert_eq!(m, PAUSED_SPAWN_REFUSAL),
            other => panic!("expected the paused refusal, got {other:?}"),
        }
        assert!(svc.list_sessions().await.unwrap().is_empty());
        // Resumed, the confined open reaches its ordinary Lead checks again.
        svc.with_db(|db| thegn_core::automation_control::set_paused(db, false))
            .await
            .unwrap();
        expect_lead_refusal(
            svc.open_confined(lead_agent_spec("/not/registered"), lead_caller())
                .await,
            "/not/registered",
        );
    }

    /// A live-looking session whose stub actor records every byte written to
    /// it, so a test can prove input did (or did not) reach the PTY.
    async fn insert_input_probe(svc: &DaemonService, id: &str) -> Arc<Mutex<Vec<u8>>> {
        let (msg_tx, mut msg_rx) = mpsc::channel(8);
        let written = Arc::new(Mutex::new(Vec::new()));
        let sink = written.clone();
        svc.sessions
            .lock()
            .await
            .insert(id.to_string(), shutdown_test_entry(msg_tx));
        tokio::spawn(async move {
            while let Some(msg) = msg_rx.recv().await {
                if let SessionMsg::Stdin(bytes) = msg {
                    sink.lock().expect("probe lock").extend_from_slice(&bytes);
                }
            }
        });
        written
    }

    /// Let the probe actor drain its mailbox.
    async fn settle() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    mod lead_audit_capture {
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex};
        use tracing::field::{Field, Visit};
        use tracing::span;
        use tracing::{Event, Metadata, Subscriber};

        #[derive(Default, Clone)]
        pub(super) struct Captured(Arc<Mutex<Vec<BTreeMap<String, String>>>>);

        impl Captured {
            pub(super) fn records(&self) -> Vec<BTreeMap<String, String>> {
                self.0.lock().expect("capture lock").clone()
            }
        }

        struct FieldVisitor(BTreeMap<String, String>);
        impl Visit for FieldVisitor {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                self.0
                    .insert(field.name().to_string(), format!("{value:?}"));
            }
            fn record_str(&mut self, field: &Field, value: &str) {
                self.0.insert(field.name().to_string(), value.to_string());
            }
        }

        pub(super) struct AuditSubscriber(pub(super) Captured);
        impl Subscriber for AuditSubscriber {
            fn enabled(&self, meta: &Metadata<'_>) -> bool {
                meta.target() == "thegn::control::audit"
            }
            fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
                span::Id::from_u64(1)
            }
            fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
            fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
            fn event(&self, event: &Event<'_>) {
                if event.metadata().target() != "thegn::control::audit" {
                    return;
                }
                let mut v = FieldVisitor(BTreeMap::new());
                event.record(&mut v);
                self.0.0.lock().expect("capture lock").push(v.0);
            }
            fn enter(&self, _: &span::Id) {}
            fn exit(&self, _: &span::Id) {}
        }
    }

    fn input_audits(
        captured: &lead_audit_capture::Captured,
    ) -> Vec<std::collections::BTreeMap<String, String>> {
        captured
            .records()
            .into_iter()
            .filter(|m| m.get("capability").map(String::as_str) == Some("sessions.input"))
            .collect()
    }

    fn expect_input_refusal(result: ControlResult<()>, needle: &str) {
        match result {
            Err(ControlError::FailedPrecondition(m)) => {
                assert!(
                    m.starts_with(thegn_core::lead_confine::REFUSAL_PREFIX) && m.contains(needle),
                    "{m}"
                );
            }
            other => panic!("expected a Lead input refusal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn lead_input_reaches_a_session_the_lead_opened_and_is_audited() {
        let captured = lead_audit_capture::Captured::default();
        let _guard =
            tracing::subscriber::set_default(lead_audit_capture::AuditSubscriber(captured.clone()));
        let (svc, _rx) = service(0);
        let written = insert_input_probe(&svc, "w1").await;
        svc.mark_lead_opened("w1", "lead:g/0").await;
        svc.send_input_confined("w1", b"use option 2\r".to_vec(), lead_caller())
            .await
            .expect("a Lead may answer its own worker");
        settle().await;
        assert_eq!(*written.lock().unwrap(), b"use option 2\r".to_vec());
        let recs = input_audits(&captured);
        assert_eq!(recs.len(), 1, "{recs:?}");
        assert_eq!(recs[0].get("outcome").map(String::as_str), Some("ok"));
        assert_eq!(recs[0].get("label").map(String::as_str), Some("lead:g/0"));
        assert_eq!(recs[0].get("resource").map(String::as_str), Some("w1"));
        assert!(
            recs[0].values().all(|v| !v.contains("option 2")),
            "the audit never carries the input: {recs:?}"
        );
    }

    #[tokio::test]
    async fn lead_input_precheck_authorizes_and_audits_without_writing() {
        let captured = lead_audit_capture::Captured::default();
        let _guard =
            tracing::subscriber::set_default(lead_audit_capture::AuditSubscriber(captured.clone()));
        let (svc, _rx) = service(0);
        let written = insert_input_probe(&svc, "w1").await;
        svc.mark_lead_opened("w1", "lead:g/0").await;
        ControlApi::lead_input_precheck(&svc, "w1", lead_caller())
            .await
            .expect("a Lead may validate its own worker");
        settle().await;
        assert!(written.lock().unwrap().is_empty());
        let recs = input_audits(&captured);
        assert_eq!(recs.len(), 1, "{recs:?}");
        assert_eq!(recs[0].get("outcome").map(String::as_str), Some("ok"));
        assert_eq!(recs[0].get("label").map(String::as_str), Some("lead:g/0"));
        assert_eq!(recs[0].get("resource").map(String::as_str), Some("w1"));
    }

    #[tokio::test]
    async fn lead_input_to_a_session_the_user_opened_is_refused_and_audited() {
        let captured = lead_audit_capture::Captured::default();
        let _guard =
            tracing::subscriber::set_default(lead_audit_capture::AuditSubscriber(captured.clone()));
        let (svc, _rx) = service(0);
        let written = insert_input_probe(&svc, "mine").await;
        expect_input_refusal(
            svc.send_input_confined("mine", b"rm -rf ~\r".to_vec(), lead_caller())
                .await,
            "opened itself",
        );
        settle().await;
        assert!(
            written.lock().unwrap().is_empty(),
            "no byte reached the PTY"
        );
        let recs = input_audits(&captured);
        assert_eq!(recs.len(), 1, "{recs:?}");
        assert_eq!(
            recs[0].get("outcome").map(String::as_str),
            Some("lead_confined")
        );
        assert_eq!(recs[0].get("label").map(String::as_str), Some("lead:g/0"));
        assert_eq!(recs[0].get("resource").map(String::as_str), Some("mine"));
        assert!(recs[0].values().all(|v| !v.contains("rm -rf")), "{recs:?}");
    }

    #[tokio::test]
    async fn lead_input_to_an_unknown_or_tombstoned_session_is_refused() {
        let (svc, _rx) = service(0);
        expect_input_refusal(
            svc.send_input_confined("ghost", b"hi".to_vec(), lead_caller())
                .await,
            "ghost",
        );
        // A Lead worker that exited: its tombstone is readable but never
        // inputtable.
        svc.tombs.lock().await.insert(
            "dead".into(),
            super::super::tombstone::tests::tomb("dead", Some(0)),
            now_ms(),
        );
        expect_input_refusal(
            svc.send_input_confined("dead", b"hi".to_vec(), lead_caller())
                .await,
            "dead",
        );
    }

    #[tokio::test]
    async fn a_reused_session_id_is_not_lead_opened() {
        let (svc, _rx) = service(0);
        insert_input_probe(&svc, "w2").await;
        svc.mark_lead_opened("w2", "lead:g/0").await;
        // The worker ends and a later, user-opened launch lands on the same id.
        svc.sessions.lock().await.remove("w2");
        let written = insert_input_probe(&svc, "w2").await;
        expect_input_refusal(
            svc.send_input_confined("w2", b"hi".to_vec(), lead_caller())
                .await,
            "opened itself",
        );
        settle().await;
        assert!(written.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn lead_input_rechecks_the_bytes_in_the_daemon() {
        let (svc, _rx) = service(0);
        let written = insert_input_probe(&svc, "w3").await;
        svc.mark_lead_opened("w3", "lead:g/0").await;
        for bytes in [&b"\x1b[201~"[..], b"\x03", b"\x1b]52;c;eA==\x07", b"a\0"] {
            expect_input_refusal(
                svc.send_input_confined("w3", bytes.to_vec(), lead_caller())
                    .await,
                "sessions.input",
            );
        }
        settle().await;
        assert!(written.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn plain_send_input_ignores_lead_provenance() {
        let (svc, _rx) = service(0);
        let written = insert_input_probe(&svc, "u1").await;
        svc.send_input("u1", b"\x1b[A\x03".to_vec())
            .await
            .expect("a non-Lead caller is unaffected");
        settle().await;
        assert_eq!(*written.lock().unwrap(), b"\x1b[A\x03".to_vec());
    }

    #[tokio::test]
    async fn user_input_ends_the_leads_input_right() {
        let (svc, _rx) = service(0);
        let written = insert_input_probe(&svc, "w4").await;
        svc.mark_lead_opened("w4", "lead:g/0").await;
        svc.send_input("w4", b"x".to_vec()).await.unwrap();
        expect_input_refusal(
            svc.send_input_confined("w4", b"hi".to_vec(), lead_caller())
                .await,
            "opened itself",
        );
        settle().await;
        assert_eq!(*written.lock().unwrap(), b"x".to_vec());
    }

    #[tokio::test]
    async fn lead_authored_rule_opens_are_confined_on_the_plain_path() {
        let (svc, _rx) = service(0);
        let mut spec = lead_agent_spec("/not/registered");
        spec.automation_origin = Some(thegn_svc::control::AutomationOrigin {
            root_event_id: "e1".into(),
            rule_id: "lead:nightly".into(),
            run_id: "7".into(),
        });
        expect_lead_refusal(svc.open(spec).await, "/not/registered");
        assert!(svc.list_sessions().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn lead_authored_native_open_without_roster_is_refused_before_spawn() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let worktree = repo.join("feature");
        let svc = service_with_registered(&repo, &worktree).await;
        let worktree = worktree.to_string_lossy().into_owned();
        let mut spec = lead_agent_spec(&worktree);
        spec.automation_origin = Some(thegn_svc::control::AutomationOrigin {
            root_event_id: "event-1".into(),
            rule_id: "lead:nightly".into(),
            run_id: "run-1".into(),
        });

        let error = svc.open(spec).await.expect_err("roster is mandatory");
        assert!(matches!(&error, ControlError::Conflict(_)), "{error:?}");
        // The public conflict response is deliberately generic; the typed
        // conflict plus the empty session list proves refusal happened before
        // spawn without exposing roster/database details.
        assert!(format!("{error:#}").contains("could not complete"));
        assert!(svc.list_sessions().await.unwrap().is_empty());
    }

    #[test]
    fn lead_rule_caller_keys_off_the_lead_rule_prefix_only() {
        let mut spec = lead_agent_spec("/w");
        assert!(lead_rule_caller(&spec).is_none());
        spec.automation_origin = Some(thegn_svc::control::AutomationOrigin {
            root_event_id: "e1".into(),
            rule_id: "nightly".into(),
            run_id: "7".into(),
        });
        assert!(lead_rule_caller(&spec).is_none());
        if let Some(origin) = spec.automation_origin.as_mut() {
            origin.rule_id = "lead:nightly".into();
        }
        let caller = lead_rule_caller(&spec).expect("a Lead rule is confined");
        assert_eq!(caller.label, "lead:nightly");
    }

    #[test]
    fn lead_postcheck_refuses_an_unsandboxed_resolution_naming_the_worktree() {
        let spec = lead_agent_spec("/w/feature");
        match lead_open_postcheck(&spec, Some("host"), &lead_caller()) {
            Err(ControlError::FailedPrecondition(m)) => {
                assert!(m.contains("/w/feature") && m.contains("`host`"), "{m}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert!(lead_open_postcheck(&spec, None, &lead_caller()).is_err());
        assert!(lead_open_postcheck(&spec, Some("bwrap"), &lead_caller()).is_ok());
    }

    #[test]
    fn a_leads_review_and_fix_opens_draw_no_daily_spawn() {
        use thegn_core::automation_budget::{BudgetRefusal, Budgets};
        use thegn_core::issue::{AgentDispatchStatus, NewDispatch};
        use thegn_core::store::AutomationStore;
        let db = Db::open_memory().unwrap();
        let now_ms = thegn_core::util::now_ms();
        let budgets = Budgets {
            max_concurrent_lanes: 1,
            max_spawns_per_day: 1,
        };
        let put = |issue: &str, worktree: &str| {
            db.put_agent_dispatch(NewDispatch::new(issue, worktree, "coder"))
                .unwrap()
        };
        // One Lead open: recorded, admitted, spawned, bound, finished.
        let run_stage = |session: &str| {
            let row = put("linear:THE-1", "/wt/1");
            let run = admit_lead_open(&db, &budgets, Some(row), session, now_ms)
                .unwrap()
                .unwrap_or_else(|refusal| panic!("{session}: {refusal}"));
            db.finish_automation_run(run, "succeeded", None, None, now_ms / 1000)
                .unwrap();
            assert!(db.bind_dispatch_session(row, session).unwrap());
            row
        };
        for session in ["coder", "review", "fix"] {
            let row = run_stage(session);
            assert_eq!(db.automation_budget_usage(now_ms).unwrap().spawns_24h, 1);
            db.update_dispatch_status(row, AgentDispatchStatus::Done)
                .unwrap();
        }
        // The lane is finished, so only the daily limit refuses a second one.
        let other = put("linear:THE-2", "/wt/2");
        assert_eq!(
            admit_lead_open(&db, &budgets, Some(other), "other", now_ms).unwrap(),
            Err(BudgetRefusal::SpawnsPerDay { limit: 1, used: 1 })
        );
    }

    #[test]
    fn a_leads_new_lane_shares_the_cap_with_manual_launches() {
        use thegn_core::automation_budget::{BudgetRefusal, Budgets};
        use thegn_core::issue::{AgentDispatchStatus, NewDispatch};
        let db = Db::open_memory().unwrap();
        let now_ms = thegn_core::util::now_ms();
        let manual = db
            .put_agent_dispatch(NewDispatch::new("linear:THE-1", "/wt/1", "coder"))
            .unwrap();
        db.update_dispatch_status(manual, AgentDispatchStatus::Running)
            .unwrap();
        let budgets = Budgets {
            max_concurrent_lanes: 1,
            max_spawns_per_day: 9,
        };
        let refusal = admit_lead_open(&db, &budgets, None, "s", now_ms)
            .unwrap()
            .unwrap_err();
        assert_eq!(
            refusal,
            BudgetRefusal::ConcurrentLanes {
                limit: 1,
                active: 1
            }
        );
        assert!(refusal.to_string().contains("max_concurrent_lanes"));
    }

    #[test]
    fn lead_manual_open_is_budgeted_after_the_postcheck_and_before_the_launch() {
        let source = include_str!("service.rs");
        // Split at the test module: test-only impls sit above it.
        let production = source
            .split_once(
                "\n#[cfg(test)]\n#[path = \"service_tests/tests.rs\"]\npub(crate) mod tests;",
            )
            .unwrap()
            .0;
        let start = production.find("    fn open_with(").unwrap();
        let body = &production[start..];
        let body = &body[..body.find("\n    }\n").unwrap()];
        let postcheck = body.find("lead_open_postcheck(&spec").unwrap();
        let budget = body.find("admit_lead_open(").unwrap();
        let launch = body.find("spawn_session(").unwrap();
        assert!(postcheck < budget && budget < launch);
        // Only a Lead's own transport call is counted here; a Lead rule's
        // open was budgeted by the automation runtime.
        assert!(body.contains("(Some(caller), true) =>"));
    }

    #[test]
    fn lead_manual_open_row_is_counted_by_spawns_24h() {
        use thegn_core::store::AutomationStore;
        let db = thegn_core::db::Db::open_memory().unwrap();
        let now_ms = thegn_core::util::now_ms();
        let run = lead_manual_run("s-1", now_ms, false);
        assert_eq!(run.rule_id, "lead:manual");
        assert_eq!(run.trigger_kind, "lead");
        assert_eq!(run.action_cap, "sessions.open");
        assert_eq!(run.autonomy.as_deref(), Some("review"));
        let id = db.start_automation_run(&run).unwrap();
        db.finish_automation_run(id, "succeeded", None, None, now_ms / 1000)
            .unwrap();
        assert_eq!(db.automation_budget_usage(now_ms).unwrap().spawns_24h, 1);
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

    /// `merge.list` resolves its repo root from the registry alone: a remote
    /// row's registered root is used as-is, an unregistered path is `None`.
    #[test]
    fn registered_merge_root_matching_rules() {
        use std::path::PathBuf;
        let workspaces = [ws("/r")];
        let rows = [
            wt_row("/r-wt", "/r", "local"),
            wt_row("/prov/wt", "/r", r#"{"kind":"provider"}"#),
        ];
        let canon = |p: &str| PathBuf::from(p);
        let root = |p: &str| registered_merge_root(&workspaces, &rows, p, canon);
        assert_eq!(root("/r"), Some(PathBuf::from("/r")));
        assert_eq!(root("/r-wt"), Some(PathBuf::from("/r")));
        assert_eq!(root("/prov/wt"), Some(PathBuf::from("/r")));
        assert_eq!(root("/r/sub"), None, "a subpath is not registered");
        assert_eq!(root("/elsewhere"), None);
    }

    /// `merge.list` never runs git on an unregistered caller path (THE-3426):
    /// a real git repo with queued rows that thegn's registry does not know
    /// reads as an empty queue, while the same repo once registered lists them.
    #[tokio::test]
    async fn merge_list_reads_only_registered_repos() {
        let _state = crate::daemon::support::IsolatedState::new();
        let (_dir, root) = claimed_queue_repo(false);
        let root_s = root.to_string_lossy().to_string();
        let nested = root.join("unregistered-queue-row");
        std::fs::create_dir(&nested).unwrap();
        let nested_s = nested.to_string_lossy().into_owned();
        use thegn_core::store::WorktreeAuxStore;
        thegn_core::db::Db::open()
            .unwrap()
            .enqueue_merge(&nested_s, "orphan", "main")
            .unwrap();

        let (unregistered, _rx) = service(0);
        assert!(
            unregistered.merge_list(&root_s).await.unwrap().is_empty(),
            "an unregistered repo is never resolved through git"
        );

        let registered = service_with_registered(&root, &root).await;
        let rows = registered.merge_list(&root_s).await.unwrap();
        assert_eq!(
            rows.len(),
            1,
            "unregistered queue paths are ignored: {rows:?}"
        );
        assert_eq!(rows[0].worktree, root_s);
    }

    #[test]
    fn registered_issue_root_matching_rules() {
        use std::path::PathBuf;
        let workspaces = [ws("/r")];
        let local = wt_row("/r-wt", "/r", "local");
        let remote = wt_row("/prov/wt", "/r", r#"{"kind":"provider"}"#);
        let rows = [local, remote];
        let panics =
            |_: &str| -> PathBuf { panic!("canonicalizer must not run on an exact match") };
        // exact workspace + exact local worktree: registry root, no canonicalize
        assert_eq!(
            registered_issue_root(&workspaces, &rows, "/r", panics),
            Some(IssueRoot::Repo("/r".into()))
        );
        assert_eq!(
            registered_issue_root(&workspaces, &rows, "/r-wt", panics),
            Some(IssueRoot::Repo("/r".into()))
        );
        // exact remote match: registered, global, no canonicalize
        assert_eq!(
            registered_issue_root(&workspaces, &rows, "/prov/wt", panics),
            Some(IssueRoot::Global)
        );
        // alias of a local worktree matches and returns the registry root
        let alias = |p: &str| PathBuf::from(p.replace("/alias", "/r-wt"));
        assert_eq!(
            registered_issue_root(&workspaces, &rows, "/alias", alias),
            Some(IssueRoot::Repo("/r".into()))
        );
        // a path that canonicalizes equal to a REMOTE row is not alias-matched
        let to_remote = |p: &str| PathBuf::from(p.replace("/alias", "/prov/wt"));
        assert_eq!(
            registered_issue_root(&workspaces, &rows, "/alias", to_remote),
            None
        );
    }

    #[tokio::test]
    async fn issue_repo_context_applies_overlay_for_registered_root_and_worktree() {
        use crate::repo_issues::test_support::{overlay_repo, two_account_config};
        let repo = overlay_repo();
        let wt = tempfile::tempdir().unwrap();
        let (svc, _rx) = service_with_config(0, two_account_config());
        let (r, w) = (
            repo.path().display().to_string(),
            wt.path().display().to_string(),
        );
        svc.with_db(move |db| {
            use thegn_core::store::WorkspaceStore;
            db.put_workspace(&r, "repo", "repo")?;
            db.put_worktree("repo/feature", &r, &w, "feature", None, None)?;
            Ok(())
        })
        .await
        .unwrap();

        for path in [repo.path(), wt.path()] {
            let scoped = svc
                .issue_config_for_repo(Some(&path.display().to_string()))
                .await
                .unwrap();
            assert_eq!(scoped.issue_accounts.len(), 1, "{path:?}");
            assert_eq!(scoped.linear.team_id, "TEAM-PIN");
            assert_eq!(scoped.kaneo.project_id, "PROJECT-PIN");
        }
        let global = svc.issue_config_for_repo(None).await.unwrap();
        assert_eq!(global.issue_accounts.len(), 2);
        assert_eq!(global.linear.team_id, svc.config.issues.linear.team_id);
    }

    #[tokio::test]
    async fn issue_repo_context_uses_reloaded_issue_credentials() {
        use std::sync::Arc;

        let (mut svc, _rx) = service(0);
        svc.daemon_id = "the4588-live-issue-config".into();
        let mut reloaded = (*svc.config).clone();
        reloaded
            .issues
            .issue_accounts
            .push(thegn_core::config::IssueAccount {
                name: "linear-live".into(),
                provider: thegn_core::config::IssueProviderKind::Linear,
                enabled: true,
                token: "keyring:linear-blakeashleyjr".into(),
                ..Default::default()
            });

        crate::daemon::view_config::apply(&svc, Arc::new(reloaded));

        let issues = svc.issue_config_for_repo(None).await.unwrap();
        let token = issues
            .issue_accounts
            .iter()
            .find(|account| account.name == "linear-live")
            .map(|account| account.token.as_str());
        assert_eq!(token, Some("keyring:linear-blakeashleyjr"));

        let repo = tempfile::tempdir().unwrap();
        let repo_path = repo.path().display().to_string();
        let registered_path = repo_path.clone();
        svc.with_db(move |db| {
            use thegn_core::store::WorkspaceStore;
            db.put_workspace(&registered_path, "repo", "repo")?;
            Ok(())
        })
        .await
        .unwrap();

        let scoped = svc.issue_config_for_repo(Some(&repo_path)).await.unwrap();
        let scoped_token = scoped
            .issue_accounts
            .iter()
            .find(|account| account.name == "linear-live")
            .map(|account| account.token.as_str());
        assert_eq!(scoped_token, Some("keyring:linear-blakeashleyjr"));
    }

    #[tokio::test]
    async fn issue_repo_context_miss_is_uniform() {
        use crate::repo_issues::test_support::overlay_repo;
        let registered = overlay_repo();
        let svc = service_with_registered(registered.path(), registered.path()).await;
        // A real, perfectly good git repo that is NOT registered.
        let unregistered = overlay_repo();
        // An existing non-repo directory and a path that does not exist.
        let non_repo = tempfile::tempdir().unwrap();
        let missing = non_repo.path().join("does-not-exist");
        let mut errors = Vec::new();
        for p in [unregistered.path(), non_repo.path(), missing.as_path()] {
            let shown = p.display().to_string();
            let e = svc.issue_config_for_repo(Some(&shown)).await.unwrap_err();
            assert_uniform_miss(&e, &shown);
            errors.push(e.to_string().replace(&shown, "<p>"));
        }
        assert!(
            errors.windows(2).all(|w| w[0] == w[1]),
            "miss errors must be identical modulo the echoed path: {errors:?}"
        );
    }

    #[tokio::test]
    async fn merge_add_refuses_unregistered_targets_before_any_mutation() {
        use thegn_core::store::WorktreeAuxStore;

        let registered = tempfile::tempdir().unwrap();
        let svc = service_with_registered(registered.path(), registered.path()).await;
        // A real directory that is not registered, a path that does not exist, and a sibling-name alias of the registered path.
        let unregistered = tempfile::tempdir().unwrap();
        let targets = [
            unregistered.path().display().to_string(),
            unregistered
                .path()
                .join("does-not-exist")
                .display()
                .to_string(),
            format!("{}-sibling", registered.path().display()),
        ];
        for target in &targets {
            let error = svc.merge_add(target).await.unwrap_err();
            assert_uniform_miss(&error, target);
        }
        // The same refusals hold when the calls race (no ambient/focus state is consulted).
        let (a, b, c) = tokio::join!(
            svc.merge_add(&targets[0]),
            svc.merge_add(&targets[1]),
            svc.merge_add(&targets[2])
        );
        for (result, target) in [a, b, c].into_iter().zip(&targets) {
            assert_uniform_miss(&result.unwrap_err(), target);
        }
        assert!(
            svc.db
                .lock()
                .unwrap()
                .list_merge_queue()
                .unwrap()
                .is_empty()
        );
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "deterministic real-Git fixture, test only"
    )]
    fn claimed_queue_repo(claim: bool) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let git_steps: [&[&str]; 3] = [
            &["init", "-q", "-b", "main"],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.test",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
            &["checkout", "-q", "-b", "feature"],
        ];
        for args in git_steps {
            let output = thegn_core::util::git_cmd(&root)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        use thegn_core::store::{MergeClaimRequest, WorkspaceStore, WorktreeAuxStore};
        let db = thegn_core::db::Db::open().unwrap();
        let root_s = root.to_string_lossy().to_string();
        db.put_worktree("feature", &root_s, &root_s, "feature", None, None)
            .unwrap();
        db.enqueue_merge(&root_s, "feature", "main").unwrap();
        if claim {
            db.admit_merge_claim(&MergeClaimRequest {
                worktree: root_s.clone(),
                branch: "feature".into(),
                repo_root: root_s.clone(),
                target_branch: "main".into(),
                location: String::new(),
                expected_status: "queued".into(),
                lease_until_ms: thegn_core::util::now_ms() + 60_000,
                owner_hint: Some("worker-a".into()),
            })
            .unwrap()
            .unwrap();
        }
        (dir, root)
    }

    #[tokio::test]
    async fn merge_control_door_clear_answers_conflict_for_a_live_claim() {
        use thegn_core::store::WorktreeAuxStore;
        use thegn_svc::control::ControlErrorCode;

        let _state = crate::daemon::support::IsolatedState::new();
        let (_dir, root) = claimed_queue_repo(true);
        let svc = service_with_registered(&root, &root).await;
        let root_s = root.to_string_lossy().to_string();
        let error = svc.merge_clear(&root_s).await.unwrap_err();
        assert!(matches!(&error, ControlError::Conflict(_)));
        assert_eq!(error.code(), ControlErrorCode::Conflict);
        assert!(error.to_string().contains("claimed by an active drain"));
        assert!(error.to_string().contains(&root_s));

        let db = thegn_core::db::Db::open().unwrap();
        let rows = db.list_merge_queue().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].worktree, root_s);
        assert_eq!(rows[0].status, "queued");
        assert_ne!(
            db.observe_merge_claim(&root_s).unwrap().unwrap().phase,
            "unclaimed"
        );
    }

    #[tokio::test]
    async fn merge_control_door_add_answers_conflict_for_a_live_claim() {
        use thegn_core::store::WorktreeAuxStore;
        use thegn_svc::control::ControlErrorCode;

        let _state = crate::daemon::support::IsolatedState::new();
        let (_dir, root) = claimed_queue_repo(true);
        let svc = service_with_registered(&root, &root).await;
        let root_s = root.to_string_lossy().to_string();
        let error = svc.merge_add(&root_s).await.unwrap_err();
        assert!(matches!(&error, ControlError::Conflict(_)));
        assert_eq!(error.code(), ControlErrorCode::Conflict);

        let db = thegn_core::db::Db::open().unwrap();
        let rows = db.list_merge_queue().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].worktree, root_s);
        assert_eq!(rows[0].branch, "feature");
        assert_eq!(rows[0].status, "queued");
        assert_ne!(
            db.observe_merge_claim(&root_s).unwrap().unwrap().phase,
            "unclaimed"
        );
    }

    #[tokio::test]
    async fn merge_control_door_clear_removes_an_unclaimed_row() {
        use thegn_core::store::WorktreeAuxStore;

        let _state = crate::daemon::support::IsolatedState::new();
        let (_dir, root) = claimed_queue_repo(false);
        let svc = service_with_registered(&root, &root).await;

        assert_eq!(svc.merge_clear(&root.to_string_lossy()).await.unwrap(), 1);
        let db = thegn_core::db::Db::open().unwrap();
        assert!(db.list_merge_queue().unwrap().is_empty());
    }

    #[tokio::test]
    async fn merge_clear_refuses_remote_id_that_collides_with_local_checkout() {
        use thegn_core::store::{WorkspaceStore, WorktreeAuxStore};

        let _state = crate::daemon::support::IsolatedState::new();
        let (_dir, root) = claimed_queue_repo(false);
        let root_s = root.to_string_lossy().to_string();
        let (svc, _rx) = service(0);
        svc.with_db({
            let root_s = root_s.clone();
            move |db| {
                db.put_worktree(
                    "remote/feature",
                    "/remote/repo",
                    &root_s,
                    "feature",
                    Some(r#"{"kind":"ssh","host":"build-host-1"}"#),
                    None,
                )?;
                Ok(())
            }
        })
        .await
        .unwrap();

        let error = svc.merge_clear(&root_s).await.unwrap_err();
        assert_uniform_miss(&error, &root_s);
        let db = thegn_core::db::Db::open().unwrap();
        let rows = db.list_merge_queue().unwrap();
        assert_eq!(rows.len(), 1, "remote id cleared the colliding local queue");
        assert_eq!(rows[0].worktree, root_s);
    }

    /// Regression: `merge.clear` ran `git worktree list --porcelain -z` against,
    /// and deleted the queue rows of, any caller-supplied path. It must be
    /// confined to the worktree registry like `merge.add`, before any git or
    /// queue access.
    #[tokio::test]
    async fn merge_control_door_clear_refuses_an_unregistered_worktree() {
        use thegn_core::store::WorktreeAuxStore;

        let _state = crate::daemon::support::IsolatedState::new();
        let (_dir, root) = claimed_queue_repo(false);
        // The queue row exists, but this service's registry does not know it.
        let (svc, _rx) = service(0);
        let root_s = root.to_string_lossy().to_string();
        let error = svc.merge_clear(&root_s).await.unwrap_err();
        assert_uniform_miss(&error, &root_s);

        let db = thegn_core::db::Db::open().unwrap();
        let rows = db.list_merge_queue().unwrap();
        assert_eq!(rows.len(), 1, "an unconfined clear removed the queue row");
        assert_eq!(rows[0].worktree, root_s);
    }

    /// Regression: the hold config preserves the quiet setting's own schema
    /// range while bounding the send-relative cap to its documented maximum.
    #[test]
    fn input_hold_config_clamps_each_setting_to_its_schema_maximum() {
        let cap_max = std::time::Duration::from_secs(thegn_core::input_hold::MAX_CAP_SECS);
        let quiet_max = std::time::Duration::from_secs(thegn_core::time_policy::MAX_DURATION_SECS);
        let mut daemon = thegn_core::config::DaemonConfig {
            input_hold_quiet_secs: u64::MAX,
            input_hold_cap_secs: u64::MAX,
            ..Default::default()
        };
        let hold = input_hold_config(&daemon);
        assert_eq!(hold.cap, cap_max);
        assert_eq!(hold.quiet, quiet_max);

        let mut draft = thegn_core::input_hold::DraftTracker::default();
        let now = std::time::Instant::now();
        draft.note_keys(b"unfinished", now);
        let wait = draft
            .hold_remaining(now, now, &hold)
            .expect("an open draft holds the send");
        assert!(wait <= cap_max, "held {wait:?}, past the documented cap");

        // In-range values are untouched.
        daemon.input_hold_quiet_secs = 3;
        daemon.input_hold_cap_secs = 60;
        let hold = input_hold_config(&daemon);
        assert_eq!(hold.quiet, std::time::Duration::from_secs(3));
        assert_eq!(hold.cap, std::time::Duration::from_secs(60));
    }

    #[tokio::test]
    async fn send_input_preserves_aged_draft_quiet_and_bounds_oversized_settings() {
        let mut config = thegn_core::config::Config::default();
        config.daemon.input_hold_quiet_secs = 600;
        config.daemon.input_hold_cap_secs = 60;
        let (svc, _rx) = service_with_config(0, config);
        let (msg_tx, mut msg_rx) = mpsc::channel(4);
        let mut entry = shutdown_test_entry(msg_tx);
        entry.draft.note_keys(
            b"unfinished",
            std::time::Instant::now() - std::time::Duration::from_secs(300),
        );
        svc.sessions.lock().await.insert("s1".into(), entry);

        let mut send =
            tokio::spawn(async move { svc.send_input("s1", b"injected".to_vec()).await });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut send)
                .await
                .is_err()
        );
        assert!(matches!(
            msg_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        send.abort();

        let mut config = thegn_core::config::Config::default();
        config.daemon.input_hold_quiet_secs = u64::MAX;
        config.daemon.input_hold_cap_secs = u64::MAX;
        let (svc, _rx) = service_with_config(0, config);
        let (msg_tx, mut msg_rx) = mpsc::channel(4);
        let mut entry = shutdown_test_entry(msg_tx);
        entry
            .draft
            .note_keys(b"unfinished", std::time::Instant::now());
        svc.sessions.lock().await.insert("s1".into(), entry);

        let mut send =
            tokio::spawn(async move { svc.send_input("s1", b"injected".to_vec()).await });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut send)
                .await
                .is_err()
        );
        assert!(matches!(
            msg_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        send.abort();
    }

    /// Regression: two retry tasks can guard one row at once (an old run whose
    /// fenced CAS loses, and the newer run that wins). The guards shared one
    /// set entry, so the loser's drop removed the winner's protection and the
    /// stale-spawning reaper could park a row that was still being opened.
    #[test]
    fn spawning_relaunch_guard_protects_a_row_until_its_last_guard_drops() {
        let (svc, _rx) = service(0);
        let winner = svc.track_spawning_relaunch(7);
        let loser = svc.track_spawning_relaunch(7);
        let other = svc.track_spawning_relaunch(8);
        drop(loser);
        assert_eq!(
            svc.spawning_relaunches.lock().unwrap().len(),
            2,
            "both distinct rows must remain protected"
        );
        drop(winner);
        assert_eq!(svc.spawning_relaunches.lock().unwrap().len(), 1);
        drop(other);
        assert!(svc.spawning_relaunches.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn issue_repo_context_rejects_empty_and_relative_before_anything_else() {
        let (svc, _rx) = service(0);
        for bad in ["", ".", "foo"] {
            let e = svc.issue_config_for_repo(Some(bad)).await.unwrap_err();
            assert!(
                matches!(e, ControlError::InvalidArgument(_)),
                "{bad:?}: {e:?}"
            );
        }
    }

    #[tokio::test]
    async fn issue_repo_context_truncates_echoed_path() {
        let (svc, _rx) = service(0);
        let long = format!("/{}", "a".repeat(5000));
        let e = svc.issue_config_for_repo(Some(&long)).await.unwrap_err();
        assert!(e.to_string().len() < 400, "{}", e.to_string().len());
        let rel = "b".repeat(5000);
        let e = svc.issue_config_for_repo(Some(&rel)).await.unwrap_err();
        assert!(e.to_string().len() < 400);
    }

    /// Each of the four `issues_*` methods threads `Some(repo)` through the
    /// confinement: an unregistered repo is refused before any tracker call.
    #[tokio::test]
    async fn every_issues_method_confines_an_explicit_repo() {
        let (svc, _rx) = service(0);
        let repo = Some("/not/registered");
        let filter = thegn_core::issue::IssueFilter::default();
        let patch = thegn_core::issue::IssuePatch::default();
        let results = [
            svc.issues_list(&filter, repo).await.map(|_| ()),
            svc.issues_get("linear:T-1", repo, None).await.map(|_| ()),
            svc.issues_update("linear:T-1", &patch, repo, None)
                .await
                .map(|_| ()),
            svc.issues_comment("linear:T-1", "hi", repo, None).await,
        ];
        for r in results {
            assert_uniform_miss(&r.unwrap_err(), "/not/registered");
        }
    }

    #[test]
    fn issues_list_keeps_partial_rows_and_reports_the_gap() {
        use thegn_svc::issue::IssueError;

        let a1 = thegn_core::issue::Issue {
            provider: "linear".into(),
            id: "linear:A-1".into(),
            number: "A-1".into(),
            ..Default::default()
        };
        let b1 = thegn_core::issue::Issue {
            provider: "jira".into(),
            id: "jira:B-1".into(),
            number: "B-1".into(),
            ..Default::default()
        };
        let listing = merge_issue_accounts(
            vec![
                (
                    "work".into(),
                    "linear",
                    Err(IssueError::PartialList {
                        issues: vec![a1.clone()],
                        reason: "page cap",
                    }),
                ),
                ("home".into(), "jira", Ok(vec![b1.clone()])),
            ],
            0,
        )
        .unwrap();

        assert!(listing.issues.contains(&a1));
        assert!(listing.issues.contains(&b1));
        assert!(!listing.complete);
        assert_eq!(listing.incomplete.len(), 1);
        assert_eq!(
            listing.incomplete[0],
            IssueListGap {
                account: "work".into(),
                provider: "linear".into(),
                kind: "partial".into(),
                reason: "page cap".into(),
            }
        );
    }

    #[test]
    fn issues_list_partial_rows_with_a_bad_identity_are_dropped() {
        use thegn_svc::issue::IssueError;

        let valid = thegn_core::issue::Issue {
            provider: "linear".into(),
            id: "linear:A-1".into(),
            number: "A-1".into(),
            ..Default::default()
        };
        let mismatched = thegn_core::issue::Issue {
            provider: "linear".into(),
            id: "jira:B-1".into(),
            number: "B-1".into(),
            ..Default::default()
        };
        let listing = merge_issue_accounts(
            vec![(
                "work".into(),
                "linear",
                Err(IssueError::PartialList {
                    issues: vec![valid.clone(), mismatched],
                    reason: "page cap",
                }),
            )],
            0,
        )
        .unwrap();

        assert_eq!(listing.issues, vec![valid]);
        assert!(!listing.complete);
        assert_eq!(listing.incomplete.len(), 1);
        assert_eq!(listing.incomplete[0].kind, "partial");
    }

    #[test]
    fn issues_list_single_partial_account_is_not_an_error() {
        use thegn_svc::issue::IssueError;

        let issue = thegn_core::issue::Issue {
            provider: "linear".into(),
            id: "linear:A-1".into(),
            number: "A-1".into(),
            ..Default::default()
        };
        let listing = merge_issue_accounts(
            vec![(
                "work".into(),
                "linear",
                Err(IssueError::PartialList {
                    issues: vec![issue.clone()],
                    reason: "page cap",
                }),
            )],
            0,
        )
        .unwrap();

        assert_eq!(listing.issues, vec![issue]);
        assert!(!listing.complete);
    }

    #[test]
    fn issues_list_failed_account_is_reported_not_silent() {
        use thegn_svc::issue::IssueError;

        let issue = thegn_core::issue::Issue {
            id: "linear:A-1".into(),
            ..Default::default()
        };
        let listing = merge_issue_accounts(
            vec![
                ("work".into(), "linear", Ok(vec![issue.clone()])),
                ("home".into(), "jira", Err(IssueError::Api("401".into()))),
            ],
            0,
        )
        .unwrap();

        assert_eq!(listing.issues, vec![issue]);
        assert!(!listing.complete);
        assert_eq!(listing.incomplete.len(), 1);
        assert_eq!(listing.incomplete[0].kind, "failed");
        assert!(listing.incomplete[0].reason.contains("401"));
    }

    #[test]
    fn issues_list_all_failed_accounts_still_error() {
        use thegn_svc::issue::IssueError;

        let result = merge_issue_accounts(
            vec![
                ("work".into(), "linear", Err(IssueError::Api("401".into()))),
                ("home".into(), "jira", Err(IssueError::Api("403".into()))),
            ],
            0,
        );

        match result {
            Err(ControlError::Internal(error)) => {
                assert!(
                    error
                        .to_string()
                        .contains("every configured account errored")
                );
            }
            other => panic!("expected all-failed internal error, got {other:?}"),
        }
    }

    #[test]
    fn issues_list_aggregate_limit_is_reported_as_incomplete() {
        let the_rows = (1..=120)
            .map(|index| thegn_core::issue::Issue {
                provider: "linear".into(),
                id: format!("linear:THE-{index}"),
                number: format!("THE-{index}"),
                ..Default::default()
            })
            .collect();
        let age_rows = (1..=40)
            .map(|index| thegn_core::issue::Issue {
                provider: "linear".into(),
                id: format!("linear:AGE-{index}"),
                number: format!("AGE-{index}"),
                ..Default::default()
            })
            .collect();
        let listing = merge_issue_accounts(
            vec![
                ("the".into(), "linear", Ok(the_rows)),
                ("age".into(), "linear", Ok(age_rows)),
            ],
            150,
        )
        .unwrap();

        assert_eq!(listing.issues.len(), 150);
        assert!(!listing.complete);
        assert_eq!(listing.incomplete.len(), 1);
        assert_eq!(listing.incomplete[0].account, "aggregate");
        assert!(
            listing.incomplete[0]
                .reason
                .contains("truncated to 150 rows")
        );
    }

    #[tokio::test]
    async fn issues_account_unknown_is_invalid_argument_without_a_backend_call() {
        let (svc, _rx) = service(0);
        let patch = thegn_core::issue::IssuePatch::default();
        for result in [
            svc.issues_get("linear:T-1", None, Some("work"))
                .await
                .map(|_| ()),
            svc.issues_update("linear:T-1", &patch, None, Some("work"))
                .await
                .map(|_| ()),
            svc.issues_comment("linear:T-1", "hi", None, Some("work"))
                .await,
        ] {
            match result {
                Err(ControlError::InvalidArgument(message)) => assert!(
                    message.contains("no configured linear issue account named work"),
                    "{message}"
                ),
                Err(error) => panic!("expected InvalidArgument, got {error:?}"),
                Ok(()) => panic!("unknown account unexpectedly routed"),
            }
        }
    }

    #[tokio::test]
    async fn issues_account_requires_a_namespaced_id_and_a_valid_account() {
        let (svc, _rx) = service(0);
        let unnamespaced = svc.issues_get("T-1", None, Some("work")).await;
        assert!(
            matches!(unnamespaced, Err(ControlError::InvalidArgument(message)) if message.contains("`<provider>:<key>`"))
        );

        for account in ["", "has space"] {
            let result = svc.issues_get("linear:T-1", None, Some(account)).await;
            assert!(
                matches!(result, Err(ControlError::InvalidArgument(message)) if message.contains("invalid issue ref account"))
            );
        }
    }

    #[test]
    fn control_issue_ref_preserves_plugin_provider_namespace() {
        let issue_ref = control_issue_ref("plugin:demo:issue-1", "plugin-demo").unwrap();
        assert_eq!(issue_ref.provider, "plugin:demo");
        assert_eq!(issue_ref.account, "plugin-demo");
        assert_eq!(issue_ref.id, "plugin:demo:issue-1");
    }

    #[test]
    fn unavailable_plugin_issue_keeps_default_precondition_error() {
        assert!(matches!(
            unavailable_plugin_issue("plugin:missing:issue-1"),
            ControlError::FailedPrecondition(message)
                if message.contains("plugin issue provider is unavailable")
        ));
    }

    #[tokio::test]
    async fn issues_account_keeps_repo_confinement_first() {
        let (svc, _rx) = service(0);
        let result = svc
            .issues_get("linear:T-1", Some("/not/registered"), Some("work"))
            .await;
        match result {
            Err(error) => assert_uniform_miss(&error, "/not/registered"),
            Ok(_) => panic!("unregistered repo unexpectedly routed"),
        }
    }

    #[tokio::test]
    async fn worktree_create_rejects_option_like_branch_before_repository_work() {
        let (svc, _rx) = service(0);
        let result = svc
            .worktree_create(thegn_svc::control::WorktreeCreateReq {
                branch: Some("--help".into()),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(&result, Err(ControlError::InvalidArgument(message)) if message.contains("branch name")),
            "option-like branch reached repository lookup: {result:?}"
        );
    }

    #[tokio::test]
    async fn worktree_create_rejects_raw_malformed_branch_and_configured_unsafe_env() {
        let mut config = thegn_core::config::Config::default();
        config.env.insert("../build".into(), Default::default());
        let (svc, _rx) = service_with_config(0, config);
        for req in [
            thegn_svc::control::WorktreeCreateReq {
                branch: Some("\n".into()),
                issue: Some("linear:THE-1".into()),
                ..Default::default()
            },
            thegn_svc::control::WorktreeCreateReq {
                env_name: Some("../build".into()),
                ..Default::default()
            },
        ] {
            assert!(matches!(
                svc.worktree_create(req).await,
                Err(ControlError::InvalidArgument(_))
            ));
        }
    }

    #[tokio::test]
    async fn worktree_open_rejects_option_like_branch_before_writing_intent() {
        let (svc, _rx) = service(0);
        let result = svc.open_worktree("/repo", Some("-branch")).await;
        assert!(
            matches!(result, Err(ControlError::InvalidArgument(message)) if message.contains("branch name"))
        );
    }

    #[tokio::test]
    async fn dispatch_put_rejects_unsafe_agent_name_before_storage() {
        let (svc, _rx) = service(0);
        for agent_name in ["../agent", " -agent"] {
            let result = svc
                .dispatch_put(thegn_svc::control::DispatchPutReq {
                    agent_name: agent_name.into(),
                    ..Default::default()
                })
                .await;
            assert!(
                matches!(result, Err(ControlError::InvalidArgument(message)) if message.contains("agent name"))
            );
        }
    }

    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "test fixture git command")]
    async fn worktree_create_persists_the_selected_execution_env() {
        use thegn_core::store::WorkspaceStore;

        let _state = crate::daemon::support::IsolatedState::new();
        let repo = tempfile::tempdir().unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "init",
            ][..],
        ] {
            let output = thegn_core::util::git_cmd(repo.path())
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let mut config = thegn_core::config::Config::default();
        config.env.insert("build".into(), Default::default());
        let (svc, _rx) = service_with_config(0, config);
        let info = svc
            .worktree_create(thegn_svc::control::WorktreeCreateReq {
                repo: Some(repo.path().to_string_lossy().into_owned()),
                branch: Some("env-selection-test".into()),
                env_name: Some("build".into()),
                ..Default::default()
            })
            .await
            .expect("create worktree");

        assert_eq!(
            svc.db.lock().unwrap().worktree_env(&info.path).unwrap(),
            Some("build".into())
        );
    }

    /// A created worktree is always registered (THE-3426): when the registry
    /// write fails, `worktrees.create` rolls the worktree back and reports the
    /// failure, rather than answering success for an unregistered worktree.
    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "test fixture git command")]
    async fn worktree_create_rolls_back_when_registration_fails() {
        let _state = crate::daemon::support::IsolatedState::new();
        let repo = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = thegn_core::util::git_cmd(repo.path())
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ]);

        let state = tempfile::tempdir().unwrap();
        let db_path = state.path().join("daemon.db");
        let (mut svc, _rx) = service(0);
        svc.db = Arc::new(Mutex::new(Db::open_at(&db_path).unwrap()));
        let expected_path = thegn_core::worktree::allocate_worktree_path(
            repo.path(),
            "registration-fails",
            &thegn_core::config::Config::default(),
        )
        .unwrap()
        .display()
        .to_string();
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER refuse_worktree_rows BEFORE INSERT ON worktrees
                 BEGIN SELECT RAISE(ABORT, 'registry write refused'); END;",
            )
            .unwrap();

        let result = svc
            .worktree_create(thegn_svc::control::WorktreeCreateReq {
                repo: Some(repo.path().to_string_lossy().into_owned()),
                branch: Some("registration-fails".into()),
                ..Default::default()
            })
            .await;
        match &result {
            Err(ControlError::FailedPrecondition(message)) => {
                assert!(message.contains("could not register"), "{message}");
                assert!(message.contains("rollback completed"), "{message}");
                assert!(
                    message.contains(&expected_path),
                    "the caller can locate the checkout: {message}"
                );
                assert!(
                    !message.contains("registry write refused"),
                    "database details stay private: {message}"
                );
            }
            other => panic!("an unregistered worktree must not be reported created: {other:?}"),
        }
        let listed = git(&["worktree", "list", "--porcelain"]);
        assert_eq!(
            listed.matches("worktree ").count(),
            1,
            "the created worktree is rolled back: {listed}"
        );

        let rollback_failure =
            worktree_create_control_error(anyhow::Error::new(WorktreeCreateRegistrationFailure {
                path: "/safe/recovery/path".into(),
                rollback_failed: true,
            }));
        match rollback_failure {
            ControlError::FailedPrecondition(message) => {
                assert!(message.contains("rollback failed"), "{message}");
                assert!(message.contains("/safe/recovery/path"), "{message}");
                assert!(message.contains("may remain"), "{message}");
            }
            other => panic!("rollback failure must reach the caller safely: {other:?}"),
        }
    }

    #[test]
    fn issue_router_errors_keep_typed_control_statuses() {
        use thegn_svc::issue::IssueError;

        match issue_router_control_error(
            "update",
            "linear:T-1",
            IssueError::Api("Linear update failed: permission denied".into()),
        ) {
            ControlError::FailedPrecondition(message) => {
                assert!(message.contains("permission denied"), "{message}");
            }
            other => panic!("expected a public update diagnostic, got {other:?}"),
        }
        assert!(matches!(
            issue_router_control_error(
                "update",
                "linear:T-1",
                IssueError::Api(
                    "Linear update failed: requested workflow state is unavailable".into()
                )
            ),
            ControlError::FailedPrecondition(_)
        ));
        assert!(matches!(
            issue_router_control_error(
                "update",
                "linear:T-1",
                IssueError::Api("provider supplied arbitrary text".into())
            ),
            ControlError::Internal(_)
        ));
        assert!(matches!(
            issue_router_control_error("get", "linear:T-1", IssueError::Unsupported("get")),
            ControlError::InvalidArgument(_)
        ));
        assert!(matches!(
            issue_router_control_error(
                "update",
                "linear:T-1",
                IssueError::UnsupportedPatchFields(vec!["priority"])
            ),
            ControlError::InvalidArgument(_)
        ));
        assert!(matches!(
            issue_router_control_error("update", "linear:T-1", IssueError::EmptyPatch),
            ControlError::InvalidArgument(_)
        ));
        assert!(matches!(
            issue_router_control_error("get", "linear:T-1", IssueError::Parse("bad id".into())),
            ControlError::InvalidArgument(_)
        ));
        assert!(matches!(
            issue_router_control_error("get", "linear:T-1", IssueError::Policy("blocked")),
            ControlError::FailedPrecondition(_)
        ));
        assert!(matches!(
            issue_router_control_error("get", "linear:T-1", IssueError::NotConfigured),
            ControlError::Internal(_)
        ));
    }

    /// With a registered repo whose overlay yields NO tracker, every method
    /// gets past confinement and reaches the router (so `Some(repo)` is
    /// actually consumed, not just validated).
    #[tokio::test]
    async fn every_issues_method_applies_a_registered_repo_context() {
        let repo = crate::repo_issues::test_support::git_repo();
        let svc = service_with_registered(repo.path(), repo.path()).await;
        let r = Some(repo.path().to_str().unwrap());
        let filter = thegn_core::issue::IssueFilter::default();
        let patch = thegn_core::issue::IssuePatch::default();
        // The default config configures no tracker.
        assert!(matches!(
            svc.issues_list(&filter, r).await,
            Err(ControlError::Unimplemented(_))
        ));
        for e in [
            svc.issues_get("linear:T-1", r, None)
                .await
                .map(|_| ())
                .unwrap_err(),
            svc.issues_update("linear:T-1", &patch, r, None)
                .await
                .map(|_| ())
                .unwrap_err(),
            svc.issues_comment("linear:T-1", "hi", r, None)
                .await
                .unwrap_err(),
        ] {
            assert!(
                !matches!(e, ControlError::NotFound(ref m) if m.contains("not registered")),
                "registered repo must pass confinement: {e:?}"
            );
        }
    }

    #[test]
    fn issues_list_cursor_is_opaque_bounded_and_scope_data_round_trips() {
        let state = IssueListCursor {
            version: 1,
            workspace: Some("/work/build-host-1/project".into()),
            accounts: vec![("linear".into(), "work".into())],
            filters: serde_json::json!({"statuses":["todo"],"query":"sandbox"}),
            config_digest: "digest".into(),
            positions: vec![IssueListAccountPosition {
                provider_cursor: Some("provider-next".into()),
                complete: false,
                seen_cursors: vec!["cursor-fingerprint".into()],
                pages_read: 1,
            }],
            incomplete: vec![],
            traversal_index: 0,
            buffered: Vec::new(),
        };
        let encoded = issue_list_cursor_encode(&state).unwrap();
        assert!(!encoded.contains("provider-next"));
        assert!(encoded.len() <= ISSUE_LIST_CURSOR_MAX_BYTES);
        let decoded = issue_list_cursor_decode(&encoded).unwrap();
        assert_eq!(decoded.accounts, state.accounts);
        assert_eq!(decoded.positions, state.positions);
        let mut tampered = encoded.clone();
        tampered.pop();
        tampered.push(if encoded.ends_with('0') { '1' } else { '0' });
        assert!(matches!(
            issue_list_cursor_decode(&tampered),
            Err(ControlError::InvalidArgument(_))
        ));
        assert!(issue_list_cursor_decode("issues-v1.!").is_err());
        assert!(issue_list_cursor_decode(&"x".repeat(ISSUE_LIST_CURSOR_MAX_BYTES + 1)).is_err());
    }

    /// The cursor cap used to evict `HashMap::keys().next()`, an arbitrary
    /// entry, so a token issued a moment ago could vanish while older ones
    /// survived. It must evict the oldest.
    #[test]
    fn issue_list_cursor_cap_evicts_the_oldest_token() {
        let mut states: HashMap<String, (u64, &str)> = HashMap::new();
        for seq in 0..64_u64 {
            insert_issue_list_cursor_state(&mut states, format!("token-{seq}"), seq, "state", 8);
            assert!(states.len() <= 8);
        }
        let mut kept: Vec<u64> = states.values().map(|(seq, _)| *seq).collect();
        kept.sort_unstable();
        assert_eq!(kept, (56..64).collect::<Vec<_>>());
        assert!(states.contains_key("token-63"));
        assert!(!states.contains_key("token-55"));
    }

    /// A provider page larger than the room left in this reply used to be
    /// drained whole with only `remaining` rows kept, so the excess vanished
    /// instead of riding the cursor to the next page.
    #[test]
    fn take_buffered_issues_keeps_rows_past_the_limit_buffered() {
        let mut buffered = vec![1, 2, 3, 4, 5];
        assert_eq!(take_buffered_issues(&mut buffered, 2), vec![1, 2]);
        assert_eq!(buffered, vec![3, 4, 5]);
        assert_eq!(take_buffered_issues(&mut buffered, 0), Vec::<i32>::new());
        assert_eq!(buffered, vec![3, 4, 5]);
        assert_eq!(take_buffered_issues(&mut buffered, 10), vec![3, 4, 5]);
        assert!(buffered.is_empty());
    }

    #[test]
    fn issues_list_cursor_filters_ignore_order_and_limit_but_keep_filter_values() {
        let first = thegn_core::issue::IssueFilter {
            statuses: vec![
                thegn_core::issue::IssueStatus::Todo,
                thegn_core::issue::IssueStatus::Backlog,
            ],
            labels: vec!["zebra".into(), "alpha".into()],
            limit: 5,
            ..Default::default()
        };
        let second = thegn_core::issue::IssueFilter {
            statuses: vec![
                thegn_core::issue::IssueStatus::Backlog,
                thegn_core::issue::IssueStatus::Todo,
            ],
            labels: vec!["alpha".into(), "zebra".into()],
            limit: 100,
            ..Default::default()
        };
        assert_eq!(
            normalized_issue_list_filters(&first).unwrap(),
            normalized_issue_list_filters(&second).unwrap()
        );
        let changed = thegn_core::issue::IssueFilter {
            query: Some("different".into()),
            ..second
        };
        assert_ne!(
            normalized_issue_list_filters(&first).unwrap(),
            normalized_issue_list_filters(&changed).unwrap()
        );
    }

    #[test]
    fn issues_list_cursor_rejects_changed_workspace_accounts_and_filters() {
        let state = IssueListCursor {
            version: 1,
            workspace: Some("/work/project".into()),
            accounts: vec![
                ("linear".into(), "work".into()),
                ("jira".into(), "home".into()),
            ],
            filters: serde_json::json!({"query":"sandbox"}),
            config_digest: "digest".into(),
            positions: vec![
                IssueListAccountPosition {
                    provider_cursor: None,
                    complete: false,
                    seen_cursors: Vec::new(),
                    pages_read: 0,
                },
                IssueListAccountPosition {
                    provider_cursor: None,
                    complete: false,
                    seen_cursors: Vec::new(),
                    pages_read: 0,
                },
            ],
            incomplete: Vec::new(),
            traversal_index: 0,
            buffered: Vec::new(),
        };
        let accounts = vec![
            ("linear".into(), "work".into()),
            ("jira".into(), "home".into()),
        ];
        let filters = serde_json::json!({"query":"sandbox"});
        assert!(issue_list_cursor_scope_matches(
            &state,
            Some("/work/project"),
            &accounts,
            &filters,
            "digest"
        ));
        assert!(!issue_list_cursor_scope_matches(
            &state,
            Some("/work/other"),
            &accounts,
            &filters,
            "digest"
        ));
        assert!(!issue_list_cursor_scope_matches(
            &state,
            Some("/work/project"),
            &[
                ("linear".into(), "other".into()),
                ("jira".into(), "home".into()),
            ],
            &filters,
            "digest"
        ));
        assert!(!issue_list_cursor_scope_matches(
            &state,
            Some("/work/project"),
            &[
                ("jira".into(), "home".into()),
                ("linear".into(), "work".into()),
            ],
            &filters,
            "digest"
        ));
        assert!(!issue_list_cursor_scope_matches(
            &state,
            Some("/work/project"),
            &accounts,
            &serde_json::json!({"query":"different"}),
            "digest"
        ));
        assert!(!issue_list_cursor_scope_matches(
            &state,
            Some("/work/project"),
            &accounts,
            &filters,
            "changed-defaults"
        ));
        assert!(!issue_list_cursor_scope_matches(
            &state,
            Some("/work/project"),
            &[],
            &filters,
            "digest"
        ));
    }

    #[test]
    fn ci_logs_operation_deadline_is_ninety_seconds() {
        assert_eq!(
            CI_LOGS_OPERATION_DEADLINE,
            std::time::Duration::from_secs(90)
        );
    }

    #[tokio::test]
    async fn ci_logs_rejects_malformed_ids_before_cache_or_provider_access() {
        let (service, _) = service(0);
        for (run_id, job_id) in [
            ("--help", "1"),
            ("01", "1"),
            ("1", "1e5"),
            ("1%2f2", "2"),
            ("1", "1#fragment"),
        ] {
            let result = service
                .ci_logs("/does/not/need/to/exist", run_id, job_id, None)
                .await;
            assert!(matches!(result, Err(ControlError::InvalidArgument(_))));
        }
    }

    #[tokio::test]
    async fn ci_logs_rejects_zero_tail_lines_before_cache_or_provider_access() {
        let (service, _) = service(0);

        let result = service
            .ci_logs("/does/not/need/to/exist", "1", "2", Some(0))
            .await;

        assert!(matches!(result, Err(ControlError::InvalidArgument(_))));
    }

    #[tokio::test]
    async fn ci_logs_reply_reports_whether_the_redactor_changed_the_cached_text() {
        let worktree = github_origin_worktree();
        let gh_bin = tempfile::tempdir().unwrap();
        let _gh = thegn_core::testenv::EnvGuard::fake_gh_account(gh_bin.path(), "41");
        write_ci_log_detail_fixture(gh_bin.path());
        let (service, _) = service(0);
        let repo_path = worktree.path().display().to_string();
        let worktree_path = repo_path.clone();
        service
            .with_db(move |db| {
                use thegn_core::store::WorkspaceStore;
                db.put_workspace(&repo_path, "repo", "repo")?;
                db.put_worktree(
                    "repo/feature",
                    &repo_path,
                    &worktree_path,
                    "feature",
                    None,
                    None,
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let cache_key = thegn_core::remote::GitLoc::worktree_cache_key(worktree.path());
        let mut changed = thegn_core::ci_log::CiLogEntry::new(
            cache_key.clone(),
            "1",
            "2",
            "job",
            "token=SYNTHETIC_TOKEN\nordinary\n",
            8,
            4096,
            10,
        );
        changed.head_sha = "known-head".into();
        changed.context = TEST_CI_CONTEXT.into();
        let mut unchanged = thegn_core::ci_log::CiLogEntry::new(
            cache_key.clone(),
            "1",
            "3",
            "job",
            "ordinary\n",
            8,
            4096,
            10,
        );
        unchanged.head_sha = "known-head".into();
        unchanged.context = TEST_CI_CONTEXT.into();
        service
            .with_db(move |db| {
                use thegn_core::store::CacheStore;
                db.put_ci_log(&changed)?;
                db.put_ci_log(&unchanged)
            })
            .await
            .unwrap();

        let reply = service
            .ci_logs(worktree.path().to_str().unwrap(), "1", "2", None)
            .await
            .unwrap();
        assert_eq!(reply.source, "cache");
        assert_eq!(reply.redaction_changed, Some(true));
        assert_eq!(reply.logs[0]["redaction_changed"], serde_json::json!(true));

        let reply = service
            .ci_logs(worktree.path().to_str().unwrap(), "1", "3", None)
            .await
            .unwrap();
        assert_eq!(reply.source, "cache");
        assert_eq!(reply.redaction_changed, Some(false));
        assert_eq!(reply.logs[0]["redaction_changed"], serde_json::json!(false));

        let mut legacy = thegn_core::ci_log::CiLogEntry::new(
            cache_key,
            "1",
            "3",
            "job",
            "ordinary\n",
            8,
            4096,
            10,
        );
        legacy.head_sha = "known-head".into();
        legacy.context = TEST_CI_CONTEXT.into();
        legacy.redaction_changed = None;
        service
            .with_db(move |db| {
                use thegn_core::store::CacheStore;
                db.put_ci_log(&legacy)
            })
            .await
            .unwrap();

        let reply = service
            .ci_logs(worktree.path().to_str().unwrap(), "1", "3", None)
            .await
            .unwrap();
        assert_eq!(reply.source, "cache");
        assert_eq!(reply.redaction_changed, None);
        assert!(reply.logs[0]["redaction_changed"].is_null());
    }

    #[tokio::test]
    async fn ci_logs_cache_hit_does_not_widen_past_configured_line_policy() {
        let worktree = github_origin_worktree();
        let gh_bin = tempfile::tempdir().unwrap();
        let _gh = thegn_core::testenv::EnvGuard::fake_gh_account(gh_bin.path(), "41");
        write_ci_log_detail_fixture(gh_bin.path());
        let config = thegn_core::config::Config {
            ci: thegn_core::config_ci::CiConfig {
                log_tail_lines: 3,
                ..Default::default()
            },
            ..Default::default()
        };
        let (service, _) = service_with_config(0, config);
        let repo_path = worktree.path().display().to_string();
        let worktree_path = repo_path.clone();
        service
            .with_db(move |db| {
                use thegn_core::store::WorkspaceStore;
                db.put_workspace(&repo_path, "repo", "repo")?;
                db.put_worktree(
                    "repo/feature",
                    &repo_path,
                    &worktree_path,
                    "feature",
                    None,
                    None,
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let cache_key = thegn_core::remote::GitLoc::worktree_cache_key(worktree.path());
        let text = (0..8)
            .map(|line| format!("line {line}\n"))
            .collect::<String>();
        let mut entry =
            thegn_core::ci_log::CiLogEntry::new(cache_key, "1", "2", "job", &text, 8, 4096, 10);
        entry.head_sha = "known-head".into();
        entry.context = TEST_CI_CONTEXT.into();
        service
            .with_db(move |db| {
                use thegn_core::store::CacheStore;
                db.put_ci_log(&entry)
            })
            .await
            .unwrap();

        let reply = service
            .ci_logs(worktree.path().to_str().unwrap(), "1", "2", Some(20))
            .await
            .unwrap();
        assert_eq!(reply.source, "cache");
        assert_eq!(reply.logs.len(), 1);
        let served = reply.logs[0]["text"].as_str().unwrap();

        assert!(
            served.lines().count() <= 3,
            "a cache hit must honor log_tail_lines even when tail_lines requests more"
        );
    }

    #[tokio::test]
    async fn ci_logs_miss_writes_and_reads_each_observed_attempt() {
        let worktree = github_origin_worktree();
        let gh_bin = tempfile::tempdir().unwrap();
        let _gh = thegn_core::testenv::EnvGuard::fake_gh_account(gh_bin.path(), "41");
        let attempt_file = gh_bin.path().join("attempt");
        std::fs::write(&attempt_file, "1").unwrap();
        write_attempt_ci_log_fixture(gh_bin.path(), &attempt_file);
        let (service, _) = service(0);
        let repo_path = worktree.path().display().to_string();
        let worktree_path = repo_path.clone();
        service
            .with_db(move |db| {
                use thegn_core::store::WorkspaceStore;
                db.put_workspace(&repo_path, "repo", "repo")?;
                db.put_worktree(
                    "repo/feature",
                    &repo_path,
                    &worktree_path,
                    "feature",
                    None,
                    None,
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let key = thegn_core::remote::GitLoc::worktree_cache_key(worktree.path());
        for (attempt, expected) in [(1_u64, "attempt-1-log\n"), (2, "attempt-2-log\n")] {
            std::fs::write(&attempt_file, attempt.to_string()).unwrap();
            let reply = service
                .ci_logs(worktree.path().to_str().unwrap(), "1", "2", None)
                .await
                .unwrap();
            assert_eq!(reply.source, "provider");
            let cached = service
                .with_db({
                    let key = key.clone();
                    move |db| {
                        use thegn_core::store::CacheStore;
                        db.get_ci_log_for_attempt(&key, "1", "2", Some(attempt))
                    }
                })
                .await
                .unwrap()
                .unwrap();
            assert_eq!(cached.attempt, Some(attempt));
            assert_eq!(cached.text, expected);
        }

        let entries = service
            .with_db(move |db| {
                use thegn_core::store::CacheStore;
                db.list_ci_logs(&key)
            })
            .await
            .unwrap();
        assert_eq!(entries.len(), 2);
    }

    #[tokio::test]
    async fn ci_logs_detail_failure_does_not_read_unknown_attempt_row() {
        let worktree = github_origin_worktree();
        let gh_bin = tempfile::tempdir().unwrap();
        let _gh = thegn_core::testenv::EnvGuard::fake_gh_account(gh_bin.path(), "41");
        let marker = gh_bin.path().join("logs-called");
        let gh = gh_bin.path().join("gh");
        std::fs::write(
            &gh,
            format!(
                "#!/bin/sh\ncase \" $* \" in\n  *\" api user \"*) printf '41\\n' ;;\n  *\"run view --json\"*) printf '[]\\n' ;;\n  *\"run view --job\"*) touch '{}'; printf 'fresh provider log\\n' ;;\n  *) printf '[]\\n' ;;\nesac\n",
                marker.display()
            ),
        )
        .unwrap();
        let (service, _) = service(0);
        let repo_path = worktree.path().display().to_string();
        let worktree_path = repo_path.clone();
        service
            .with_db(move |db| {
                use thegn_core::store::WorkspaceStore;
                db.put_workspace(&repo_path, "repo", "repo")?;
                db.put_worktree(
                    "repo/feature",
                    &repo_path,
                    &worktree_path,
                    "feature",
                    None,
                    None,
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let mut unknown = thegn_core::ci_log::CiLogEntry::new(
            thegn_core::remote::GitLoc::worktree_cache_key(worktree.path()),
            "1",
            "2",
            "job",
            "old unknown log\n",
            8,
            4096,
            1,
        );
        unknown.head_sha = "known-head".into();
        unknown.context = TEST_CI_CONTEXT.into();
        service
            .with_db(move |db| {
                use thegn_core::store::CacheStore;
                db.put_ci_log(&unknown)
            })
            .await
            .unwrap();

        let reply = service
            .ci_logs(worktree.path().to_str().unwrap(), "1", "2", None)
            .await
            .unwrap();
        assert_eq!(reply.source, "provider");
        assert!(
            marker.exists(),
            "a failed identity lookup must miss the cache"
        );
    }

    #[tokio::test]
    async fn ci_log_fetch_permits_cap_concurrency() {
        static TEST_SEM: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        let wait = std::time::Duration::from_millis(50);
        let a = acquire_fetch_permit(&TEST_SEM, wait).await.expect("first");
        let _b = acquire_fetch_permit(&TEST_SEM, wait).await.expect("second");
        assert_eq!(
            acquire_fetch_permit(&TEST_SEM, wait).await.err(),
            Some(CiLogFetchBusy)
        );
        drop(a);
        assert!(acquire_fetch_permit(&TEST_SEM, wait).await.is_ok());
    }

    #[test]
    fn cancel_on_drop_sets_the_flag() {
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let guard = CancelOnDrop(flag.clone());
        assert!(!flag.load(std::sync::atomic::Ordering::Acquire));
        drop(guard);
        assert!(flag.load(std::sync::atomic::Ordering::Acquire));
    }

    #[tokio::test]
    async fn ci_runs_dropped_request_cancels_the_provider() {
        // Mirrors the ci_runs wiring: guard held by the async fn, flag shared with the blocking closure.
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = cancel.clone();
        let request = async move {
            let _cancel_on_drop = CancelOnDrop(cancel);
            std::future::pending::<()>().await;
        };
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), request)
                .await
                .is_err()
        );
        assert!(seen.load(std::sync::atomic::Ordering::Acquire));
    }

    #[tokio::test]
    async fn ci_runs_provider_fetch_concurrency_is_capped() {
        static TEST_SEM: tokio::sync::Semaphore =
            tokio::sync::Semaphore::const_new(MAX_CONCURRENT_CI_RUNS_FETCHES);
        let wait = std::time::Duration::from_millis(50);
        let _a = acquire_fetch_permit(&TEST_SEM, wait).await.expect("first");
        let _b = acquire_fetch_permit(&TEST_SEM, wait).await.expect("second");
        let busy = acquire_fetch_permit(&TEST_SEM, wait)
            .await
            .map_err(|CiLogFetchBusy| runs_busy_error());
        match busy {
            Err(ControlError::Unavailable(message)) => assert!(
                message.contains("2 CI run listings are already running"),
                "{message}"
            ),
            other => panic!("expected Unavailable, got {:?}", other.map(|_| ())),
        }
    }

    #[tokio::test]
    async fn ci_log_fetch_permit_waits_then_proceeds() {
        static TEST_SEM: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        let a = acquire_fetch_permit(&TEST_SEM, std::time::Duration::from_secs(2))
            .await
            .expect("first");
        let _b = acquire_fetch_permit(&TEST_SEM, std::time::Duration::from_secs(2))
            .await
            .expect("second");
        let waiter = acquire_fetch_permit(&TEST_SEM, std::time::Duration::from_secs(2));
        let release = async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            drop(a);
        };
        let (got, ()) = tokio::join!(waiter, release);
        assert!(got.is_ok());
    }

    #[tokio::test]
    async fn ci_log_flights_second_entry_waits_for_the_first_to_finish() {
        let flights = CiLogFlights::new();
        let key = ("wt".to_string(), "1".to_string(), "2".to_string());
        let first = flights
            .enter(key.clone(), std::time::Duration::from_secs(60))
            .await
            .expect("first");
        let waiter = flights.enter(key.clone(), std::time::Duration::from_secs(60));
        tokio::pin!(waiter);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut waiter)
                .await
                .is_err(),
            "the second entry stays parked while the first owns the key"
        );
        drop(first);
        assert!(waiter.await.is_ok());
    }

    #[tokio::test]
    async fn ci_log_flights_busy_after_the_wait_is_typed() {
        let flights = CiLogFlights::new();
        let key = ("wt".to_string(), "1".to_string(), "2".to_string());
        let first = flights
            .enter(key.clone(), std::time::Duration::from_secs(60))
            .await
            .expect("first");
        let busy = flights
            .enter(key.clone(), std::time::Duration::from_millis(30))
            .await;
        assert_eq!(busy.err(), Some(CiLogFlightBusy));
        drop(first);
        assert!(
            flights
                .enter(key, std::time::Duration::from_secs(60))
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn ci_log_flights_distinct_jobs_do_not_wait_for_each_other() {
        let flights = CiLogFlights::new();
        let first = flights
            .enter(
                ("wt".to_string(), "1".to_string(), "2".to_string()),
                std::time::Duration::from_secs(60),
            )
            .await
            .expect("first");
        assert!(
            flights
                .enter(
                    ("wt".to_string(), "1".to_string(), "3".to_string()),
                    std::time::Duration::from_secs(60),
                )
                .await
                .is_ok()
        );
        assert!(
            flights
                .enter(
                    ("other".to_string(), "1".to_string(), "2".to_string()),
                    std::time::Duration::from_secs(60),
                )
                .await
                .is_ok()
        );
        drop(first);
    }

    #[tokio::test]
    async fn ci_log_flights_forget_released_slots() {
        let flights = CiLogFlights::new();
        let first = flights
            .enter(
                ("wt".to_string(), "1".to_string(), "2".to_string()),
                std::time::Duration::from_secs(60),
            )
            .await
            .expect("first");
        drop(first);
        let second = flights
            .enter(
                ("wt".to_string(), "1".to_string(), "3".to_string()),
                std::time::Duration::from_secs(60),
            )
            .await
            .expect("second");
        assert_eq!(flights.slot_count(), 1);
        drop(second);
    }

    #[tokio::test]
    async fn ci_logs_waits_for_an_inflight_fetch_then_serves_the_cache() {
        let worktree = github_origin_worktree();
        let gh_bin = tempfile::tempdir().unwrap();
        let _gh = thegn_core::testenv::EnvGuard::fake_gh_account(gh_bin.path(), "41");
        write_ci_log_detail_fixture(gh_bin.path());
        let config = thegn_core::config::Config {
            ci: thegn_core::config_ci::CiConfig {
                log_tail_lines: 3,
                ..Default::default()
            },
            ..Default::default()
        };
        let (service, _) = service_with_config(0, config);
        let repo_path = worktree.path().display().to_string();
        let worktree_path = repo_path.clone();
        service
            .with_db(move |db| {
                use thegn_core::store::WorkspaceStore;
                db.put_workspace(&repo_path, "repo", "repo")?;
                db.put_worktree(
                    "repo/feature",
                    &repo_path,
                    &worktree_path,
                    "feature",
                    None,
                    None,
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let cache_key = thegn_core::remote::GitLoc::worktree_cache_key(worktree.path());
        let held = CI_LOG_FLIGHTS
            .enter(
                (cache_key.clone(), "1".into(), "2".into()),
                std::time::Duration::from_secs(60),
            )
            .await
            .expect("flight");
        let text = (0..8)
            .map(|line| format!("line {line}\n"))
            .collect::<String>();
        let mut entry =
            thegn_core::ci_log::CiLogEntry::new(cache_key, "1", "2", "job", &text, 8, 4096, 10);
        entry.head_sha = "known-head".into();
        entry.context = TEST_CI_CONTEXT.into();
        let call = service.ci_logs(worktree.path().to_str().unwrap(), "1", "2", Some(20));
        tokio::pin!(call);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut call)
                .await
                .is_err(),
            "ci.logs must remain pending while another request owns this job's flight"
        );
        service
            .with_db(move |db| {
                use thegn_core::store::CacheStore;
                db.put_ci_log(&entry)
            })
            .await
            .unwrap();
        drop(held);
        let reply = call.await.unwrap();
        assert_eq!(reply.source, "cache");
        assert_eq!(reply.logs.len(), 1);
        let served = reply.logs[0]["text"].as_str().unwrap();
        assert!(
            served.lines().count() <= 3,
            "a cache hit after waiting must honor log_tail_lines"
        );
    }

    /// Provider context of the fixture origin below. Cached CI rows are served
    /// only when the worktree's current provider context is known and equal.
    const TEST_CI_CONTEXT: &str = "github:github.com/o/b#account:41";

    /// A GitHub-origin worktree with one commit on `feature`, so
    /// `rev-parse --abbrev-ref HEAD` resolves; `detach` leaves HEAD detached.
    #[expect(clippy::disallowed_methods)] // deterministic real-Git fixture, test only
    fn github_origin_worktree_with_commit(detach: bool) -> tempfile::TempDir {
        let dir = github_origin_worktree();
        let commit = [
            "-c",
            "user.name=Thegn Test",
            "-c",
            "user.email=thegn@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ];
        let detach_args = ["checkout", "-q", "--detach"];
        let steps: &[&[&str]] = if detach {
            &[&commit, &detach_args]
        } else {
            &[&commit]
        };
        for args in steps {
            let status = thegn_core::util::git_cmd(dir.path())
                .args(*args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }
        dir
    }

    /// Fake `gh` that appends each argv to `log` and, like the real CLI,
    /// lists at most `--limit` of its `runs` runs.
    fn fake_gh_run_list(bin_dir: &std::path::Path, log: &std::path::Path, runs: usize) -> bool {
        let row = |id: usize| {
            serde_json::json!({
                "databaseId": id,
                "name": "ci",
                "workflowName": "ci",
                "displayTitle": "ci",
                "headBranch": "feature",
                "headSha": "abc",
                "event": "push",
                "status": "completed",
                "conclusion": "success",
                "number": id,
                "createdAt": "2026-01-01T00:00:00Z",
                "updatedAt": "2026-01-01T00:01:00Z",
                "url": "https://github.com/o/b/actions/runs/1",
            })
        };
        for count in 1..=runs {
            let rows: Vec<serde_json::Value> = (1..=count).map(row).collect();
            std::fs::write(
                bin_dir.join(format!("runs-{count}.json")),
                serde_json::to_string(&rows).unwrap(),
            )
            .unwrap();
        }
        let script = format!(
            concat!(
                "#!/bin/sh\n",
                "printf '%s\\n' \"$*\" >> '{log}'\n",
                "case \" $* \" in\n",
                "  *\" api user \"*|*\" api \"*\"/user \"*) printf '41\\n' ;;\n",
                "  *\" run list \"*)\n",
                "    n={runs}\n",
                "    while [ \"$#\" -gt 0 ]; do\n",
                "      if [ \"$1\" = --limit ]; then n=$2; fi\n",
                "      shift\n",
                "    done\n",
                "    if [ \"$n\" -gt {runs} ]; then n={runs}; fi\n",
                "    cat '{dir}/runs-'\"$n\"'.json' ;;\n",
                "  *) printf '[]\\n' ;;\n",
                "esac\n",
            ),
            log = log.display(),
            runs = runs,
            dir = bin_dir.display(),
        );
        let gh = bin_dir.join("gh");
        std::fs::write(&gh, script).unwrap();
        thegn_core::fsperm::make_executable_for_test(&gh).is_ok()
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test runs an isolated child test process"
    )]
    fn run_fake_gh_test_in_subprocess(test_filter: &str) {
        let status = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .arg(test_filter)
            .arg("--nocapture")
            .env("THEGN_FAKE_GH_TEST_CHILD", "1")
            .status()
            .expect("spawn isolated fake-gh test process");
        assert!(status.success(), "fake-gh test subprocess failed");
    }

    async fn register_ci_worktree(service: &DaemonService, worktree: &std::path::Path) {
        let repo_path = worktree.display().to_string();
        let worktree_path = repo_path.clone();
        service
            .with_db(move |db| {
                use thegn_core::store::WorkspaceStore;
                db.put_workspace(&repo_path, "repo", "repo")?;
                db.put_worktree(
                    "repo/feature",
                    &repo_path,
                    &worktree_path,
                    "feature",
                    None,
                    None,
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn ci_runs_on_a_detached_head_does_not_ask_the_provider_for_branch_head() {
        if std::env::var_os("THEGN_FAKE_GH_TEST_CHILD").is_none() {
            run_fake_gh_test_in_subprocess(
                "ci_runs_on_a_detached_head_does_not_ask_the_provider_for_branch_head",
            );
            return;
        }
        let worktree = github_origin_worktree_with_commit(true);
        let gh_bin = tempfile::tempdir().unwrap();
        let log = gh_bin.path().join("gh.log");
        if !fake_gh_run_list(gh_bin.path(), &log, 3) {
            return;
        }
        let path = format!(
            "{}:{}",
            gh_bin.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _gh = thegn_core::testenv::EnvGuard::mutate_pairs(&[("PATH", Some(&path))]);
        let (service, _) = service(0);
        register_ci_worktree(&service, worktree.path()).await;

        let reply = service
            .ci_runs(worktree.path().to_str().unwrap(), 0)
            .await
            .unwrap();

        assert_eq!(reply.source, "provider");
        let calls = std::fs::read_to_string(&log).unwrap();
        let run_list = calls
            .lines()
            .find(|line| line.contains("run list"))
            .expect("provider run list call");
        assert!(
            !run_list.contains("--branch"),
            "detached HEAD must not filter by a branch: {run_list}"
        );
    }

    #[tokio::test]
    async fn ci_runs_with_a_small_limit_keeps_the_full_shared_cache_row() {
        if std::env::var_os("THEGN_FAKE_GH_TEST_CHILD").is_none() {
            run_fake_gh_test_in_subprocess(
                "ci_runs_with_a_small_limit_keeps_the_full_shared_cache_row",
            );
            return;
        }
        let worktree = github_origin_worktree_with_commit(false);
        let gh_bin = tempfile::tempdir().unwrap();
        let log = gh_bin.path().join("gh.log");
        if !fake_gh_run_list(gh_bin.path(), &log, 5) {
            return;
        }
        let path = format!(
            "{}:{}",
            gh_bin.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _gh = thegn_core::testenv::EnvGuard::mutate_pairs(&[("PATH", Some(&path))]);
        let config = thegn_core::config::Config {
            ci: thegn_core::config_ci::CiConfig {
                max_runs: 5,
                ..Default::default()
            },
            ..Default::default()
        };
        let (service, _) = service_with_config(0, config);
        register_ci_worktree(&service, worktree.path()).await;

        let reply = service
            .ci_runs(worktree.path().to_str().unwrap(), 1)
            .await
            .unwrap();
        assert_eq!(reply.source, "provider");
        assert_eq!(reply.runs.as_array().unwrap().len(), 1);

        let host_path = worktree.path().to_path_buf();
        let cached = service
            .with_db(move |db| {
                Ok(crate::ci_refresh::get_ci_cache_entry_for_branch(
                    db, &host_path, "feature",
                ))
            })
            .await
            .unwrap()
            .expect("provider list written through");
        let cache = thegn_core::ci::decode_run_cache(&cached.0).unwrap();
        assert_eq!(
            cache.runs.len(),
            5,
            "ci.runs limit=1 must not shrink the shared cache row"
        );
    }

    fn write_ci_log_detail_fixture(bin_dir: &std::path::Path) {
        let gh = bin_dir.join("gh");
        std::fs::write(
            &gh,
            r#"#!/bin/sh
case " $* " in
  *" api user "*|*" api "*"/user "*) printf '41\n' ;;
  *"run view --json"*) printf '%s\n' '{"databaseId":1,"name":"build","status":"completed","conclusion":"failure","headSha":"known-head","jobs":[{"databaseId":2,"name":"job","status":"completed","conclusion":"failure","steps":[]},{"databaseId":3,"name":"job","status":"completed","conclusion":"failure","steps":[]}]}' ;;
  *"run view --job"*) printf 'provider log\n' ;;
  *) printf '[]\n' ;;
esac
"#,
        )
        .unwrap();
    }

    fn write_attempt_ci_log_fixture(bin_dir: &std::path::Path, attempt_file: &std::path::Path) {
        let gh = bin_dir.join("gh");
        let script = format!(
            r#"#!/bin/sh
case " $* " in
  *" api user "*|*" api "*"/user "*) printf '41\n' ;;
  *"run view --json"*) attempt=$(cat '{}'); printf '%s\n' "{{\"databaseId\":1,\"name\":\"build\",\"status\":\"completed\",\"conclusion\":\"failure\",\"headSha\":\"known-head\",\"attempt\":$attempt,\"jobs\":[{{\"databaseId\":2,\"name\":\"job\",\"status\":\"completed\",\"conclusion\":\"failure\",\"steps\":[]}}]}}" ;;
  *"run view --job"*) attempt=$(cat '{}'); printf 'attempt-%s-log\n' "$attempt" ;;
  *) printf '[]\n' ;;
esac
"#,
            attempt_file.display(),
            attempt_file.display(),
        );
        std::fs::write(gh, script).unwrap();
    }

    /// A real git worktree whose `origin` is a GitHub URL, so the daemon can
    /// resolve a provider context for it.
    #[expect(clippy::disallowed_methods)] // deterministic real-Git fixture, test only
    fn github_origin_worktree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for args in [
            &["init", "-q", "-b", "feature"][..],
            &["remote", "add", "origin", "https://github.com/o/b.git"][..],
        ] {
            let status = thegn_core::util::git_cmd(dir.path())
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }
        dir
    }

    /// Build a service with an in-memory DB and no live sessions — enough to
    /// exercise the lease bookkeeping glue (`on_session_idle` / `on_session_busy`)
    /// in isolation from the PTY actors, which is exactly the untested seam.
    fn service(grace_ms: i64) -> (DaemonService, broadcast::Receiver<Arc<EventFrame>>) {
        service_with_config(grace_ms, thegn_core::config::Config::default())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_pty_owns_secret_through_child_exit_and_pre_exec_failure() {
        use std::os::unix::fs::PermissionsExt;

        let state = crate::daemon::support::IsolatedState::new();
        let secret_dir = state.state_home().join("thegn/run/sandbox-env");
        std::fs::create_dir_all(&secret_dir).expect("create secret directory");
        std::fs::set_permissions(&secret_dir, std::fs::Permissions::from_mode(0o700))
            .expect("restrict secret directory");
        let secret_file = |name: &str, value: &str| {
            let path = secret_dir.join(name);
            std::fs::write(&path, format!("API_KEY={value}\n")).expect("write sentinel");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .expect("restrict sentinel");
            path
        };
        let path = secret_file("daemon-success.env", "daemon-child-sentinel");
        let observed = state.root().join("observed-secret.txt");
        let argv = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            format!("cat '{}' > '{}'", path.display(), observed.display()),
            format!("EnvironmentFile={}", path.display()),
        ];
        assert!(
            argv.iter()
                .all(|arg| !arg.contains("daemon-child-sentinel"))
        );
        let (svc, _events) = service(0);
        let opened = svc
            .open(OpenSpec {
                argv,
                rows: 24,
                cols: 80,
                secret_env_file_path: Some(path.to_string_lossy().into_owned()),
                already_capped: true,
                ..Default::default()
            })
            .await
            .expect("spawn daemon-backed child");
        assert_eq!(opened.honoured, vec!["secret_env_file_path"]);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        // The shell creates the file for `>` before `cat` writes into it, so
        // wait for the whole line rather than for the file to exist.
        while !std::fs::read_to_string(&observed).is_ok_and(|text| text.ends_with('\n'))
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            std::fs::read_to_string(&observed).expect("child read secret input"),
            "API_KEY=daemon-child-sentinel\n"
        );
        while path.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(!path.exists(), "daemon child exit releases secret input");

        let failed_path = secret_file("daemon-failed.env", "daemon-failed-sentinel");
        let error = svc
            .open(OpenSpec {
                argv: vec![
                    "/no/such/thegn-test-program".into(),
                    format!("EnvironmentFile={}", failed_path.display()),
                ],
                rows: 24,
                cols: 80,
                secret_env_file_path: Some(failed_path.to_string_lossy().into_owned()),
                already_capped: true,
                ..Default::default()
            })
            .await
            .expect_err("missing executable fails before exec");
        assert!(!error.to_string().contains("daemon-failed-sentinel"));
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while failed_path.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            !failed_path.exists(),
            "failed daemon spawn releases secret input"
        );
        svc.shutdown_sessions().await;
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
            lifecycle: Default::default(),
        };
        (svc, rx)
    }

    fn dispatch_open_spec(row: i64) -> OpenSpec {
        let sh = thegn_core::util::which_path("sh").unwrap_or_else(|| "/bin/sh".into());
        OpenSpec {
            argv: vec![sh, "-c".into(), "sleep 30".into()],
            env: vec![(thegn_core::issue::DISPATCH_ROW_ENV.into(), row.to_string())],
            worktree: None,
            rows: 24,
            cols: 80,
            ..Default::default()
        }
    }

    fn isolated_state() -> crate::daemon::support::IsolatedState {
        crate::daemon::support::IsolatedState::new()
    }

    fn staged_dispatch(db: &Db, stage: Option<&str>) -> i64 {
        db.put_agent_dispatch(thegn_core::issue::NewDispatch {
            stage,
            ..thegn_core::issue::NewDispatch::new(
                "linear:THE-272",
                "/tmp/thegn-stage-launch-idem",
                "sh",
            )
        })
        .expect("insert dispatch")
    }

    #[test]
    fn dispatch_bind_failure_action_table() {
        for (stage_launch, outcome, expected) in [
            (false, Ok(false), None),
            (
                false,
                Ok(true),
                Some("dispatch row 12 is no longer launchable"),
            ),
            (false, Err("db unavailable".to_string()), None),
            (true, Ok(false), None),
            (
                true,
                Ok(true),
                Some("dispatch row 12 is no longer launchable"),
            ),
            (
                true,
                Err("db unavailable".to_string()),
                Some("could not bind dispatch row 12 to the new worker: db unavailable"),
            ),
        ] {
            match (bind_failure_action(12, stage_launch, outcome), expected) {
                (BindAction::Proceed, None) => {}
                (BindAction::Refuse(actual), Some(expected)) => assert_eq!(actual, expected),
                (BindAction::Proceed, Some(expected)) => {
                    panic!("expected refusal {expected:?}, got Proceed")
                }
                (BindAction::Refuse(actual), None) => {
                    panic!("expected Proceed, got refusal {actual:?}")
                }
            }
        }
    }

    #[test]
    fn dispatch_bind_row_env_parsing() {
        let make_spec = |env: Vec<(String, String)>| OpenSpec {
            env,
            ..Default::default()
        };
        let absent = make_spec(Vec::new());
        assert_eq!(dispatch_row_of(&absent), None);

        let valid = make_spec(vec![(
            thegn_core::issue::DISPATCH_ROW_ENV.into(),
            "12".into(),
        )]);
        assert_eq!(dispatch_row_of(&valid), Some(Ok(12)));

        let invalid = make_spec(vec![(
            thegn_core::issue::DISPATCH_ROW_ENV.into(),
            "x".into(),
        )]);
        assert!(matches!(dispatch_row_of(&invalid), Some(Err(_))));
    }

    #[test]
    fn a_confined_stage_launch_may_carry_only_its_roster_binding_env() {
        use thegn_core::lead_confine::{ConfineRefusal, RequestShape, check};
        let judge = |spec: &OpenSpec| {
            check(
                thegn_core::control::Verb::OpenSession,
                &RequestShape::Open(confined_open_shape(spec)),
            )
        };
        let mut spec = lead_agent_spec("/w");
        spec.env = STAGE_BINDING_ENV
            .iter()
            .map(|key| (key.to_string(), "1".to_string()))
            .collect();
        spec.agent.as_mut().unwrap().stage = Some("code".into());
        // Without the executor's origin the same env is a caller's override.
        assert_eq!(judge(&spec), Err(ConfineRefusal::EnvOverride));
        spec.automation_origin = Some(thegn_svc::control::AutomationOrigin {
            root_event_id: "lead-run:1".into(),
            rule_id: "lead:agents.run".into(),
            run_id: "lead-run:1".into(),
        });
        assert_eq!(judge(&spec), Ok(()));
        spec.env.push(("PATH".into(), "/tmp".into()));
        assert_eq!(judge(&spec), Err(ConfineRefusal::EnvOverride));
        spec.env.pop();
        // A launch that is not a stage's gets no exemption.
        spec.agent.as_mut().unwrap().stage = None;
        assert_eq!(judge(&spec), Err(ConfineRefusal::EnvOverride));
    }

    #[test]
    fn confined_native_launch_requires_a_matching_roster_owner() {
        let db = Db::open_memory().unwrap();
        let row = db
            .put_agent_dispatch(thegn_core::issue::NewDispatch {
                stage: Some("build"),
                ..thegn_core::issue::NewDispatch::new(
                    "linear:THE-2584",
                    "/tmp/confined-roster",
                    "coder",
                )
            })
            .unwrap();
        let mut spec = OpenSpec {
            worktree: Some("/tmp/confined-roster".into()),
            env: vec![(thegn_core::issue::DISPATCH_ROW_ENV.into(), row.to_string())],
            agent: Some(thegn_svc::control::AgentLaunch {
                agent: "coder".into(),
                backend: None,
                prompt: "task".into(),
                headless: None,
                bind_worktree: false,
                resume: None,
                continue_last: false,
                stage: None,
                permissions: Vec::new(),
                widen_permissions: false,
                fork: false,
                native_session_id: None,
            }),
            ..OpenSpec::default()
        };
        spec.automation_origin = Some(thegn_svc::control::AutomationOrigin {
            // Initial Lead pipeline stages retain the triggering event as
            // their origin until a later retry/relaunch uses dispatch:<row>.
            root_event_id: "event-1".into(),
            rule_id: "lead:nightly".into(),
            run_id: "run-1".into(),
        });
        validate_confined_agent_roster(&db, &spec).expect("matching daemon roster row");

        spec.agent.as_mut().unwrap().agent = "other-agent".into();
        assert!(
            validate_confined_agent_roster(&db, &spec)
                .unwrap_err()
                .to_string()
                .contains("does not own this agent and worktree")
        );
        spec.agent.as_mut().unwrap().agent = "coder".into();
        db.set_dispatch_automation(row, "review", "lead:other")
            .unwrap();
        assert!(
            validate_confined_agent_roster(&db, &spec)
                .unwrap_err()
                .to_string()
                .contains("does not match its roster rule")
        );
        spec.env.clear();
        assert!(
            validate_confined_agent_roster(&db, &spec)
                .unwrap_err()
                .to_string()
                .contains("no daemon roster binding")
        );
    }

    #[test]
    fn dispatch_bind_row_kind_effective_stage_table() {
        for (client_stage, kind, expected) in [
            (false, BoundRowKind::Stage, true),
            (false, BoundRowKind::Missing, true),
            (false, BoundRowKind::Tracker, false),
            (false, BoundRowKind::Unknown, false),
            (true, BoundRowKind::Stage, true),
            (true, BoundRowKind::Missing, true),
            (true, BoundRowKind::Tracker, true),
            (true, BoundRowKind::Unknown, true),
        ] {
            assert_eq!(
                effective_stage_launch(client_stage, kind),
                expected,
                "client_stage={client_stage}, kind={kind:?}"
            );
        }
    }

    #[test]
    fn dispatch_bind_row_kind_classifies_rows() {
        let db = Db::open_memory().unwrap();
        let stage_id = staged_dispatch(&db, Some("code"));
        let tracker_id = staged_dispatch(&db, None);

        assert_eq!(
            classify_bound_row(db.get_dispatch(stage_id)),
            BoundRowKind::Stage
        );
        assert_eq!(
            classify_bound_row(db.get_dispatch(tracker_id)),
            BoundRowKind::Tracker
        );
        assert_eq!(classify_bound_row(Ok(None)), BoundRowKind::Missing);
        assert_eq!(
            classify_bound_row(Err(anyhow::anyhow!("db down"))),
            BoundRowKind::Unknown
        );
    }

    async fn wait_for_live_sessions(
        svc: &DaemonService,
        expected: impl Fn(&[SessionInfo]) -> bool,
    ) -> Vec<SessionInfo> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let sessions = svc.list_sessions().await.expect("list sessions");
            let live: Vec<_> = sessions
                .into_iter()
                .filter(|session| session.exited_at_ms.is_none())
                .collect();
            if expected(&live) {
                return live;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "live session set did not reach the expected state: {:?}",
                live.iter().map(|session| &session.id).collect::<Vec<_>>()
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn terminal_pipeline_row_refuses_and_stops_a_late_open() {
        let _state = isolated_state();
        let (svc, _) = service(0);
        let row = svc
            .with_db(move |db| {
                let row = staged_dispatch(db, Some("code"));
                db.update_dispatch_status(row, thegn_core::issue::AgentDispatchStatus::Failed)?;
                Ok(row)
            })
            .await
            .expect("prepare terminal pipeline row");

        let error = svc
            .open(dispatch_open_spec(row))
            .await
            .expect_err("terminal pipeline row must refuse launch");
        assert!(matches!(&error, ControlError::Conflict(_)), "{error}");
        let live = wait_for_live_sessions(&svc, |sessions| sessions.is_empty()).await;
        assert!(live.is_empty(), "the refused worker has stopped");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn already_bound_pipeline_row_refuses_a_second_live_worker() {
        let _state = isolated_state();
        let (svc, _) = service(0);
        let row = svc
            .with_db(|db| Ok(staged_dispatch(db, Some("code"))))
            .await
            .expect("prepare pipeline row");
        let first = svc
            .open(dispatch_open_spec(row))
            .await
            .expect("first launch");

        let error = svc
            .open(dispatch_open_spec(row))
            .await
            .expect_err("duplicate row launch must refuse");
        assert!(matches!(&error, ControlError::Conflict(_)), "{error}");
        let sessions = wait_for_live_sessions(&svc, |sessions| {
            sessions.len() == 1 && sessions[0].id == first.id
        })
        .await;
        assert_eq!(sessions.len(), 1, "only the original worker remains live");
        let epoch = svc
            .with_db(move |db| db.dispatch_daemon_epoch(row))
            .await
            .expect("read the recorded epoch");
        assert_eq!(
            epoch.as_deref(),
            Some(svc.daemon_id.as_str()),
            "the hosting daemon signs the run it binds (THE-4042)"
        );
        assert_eq!(sessions[0].id, first.id);
        svc.kill(&first.id).await.expect("stop first worker");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tracked_open_publication_records_epoch_before_any_reap_pass() {
        let _state = isolated_state();
        let (svc, _) = service(0);
        let row = svc
            .with_db(|db| {
                let row = staged_dispatch(db, None);
                db.set_dispatch_status_checked(
                    row,
                    thegn_core::issue::AgentDispatchStatus::Queued,
                    thegn_core::issue::AgentDispatchStatus::Spawning,
                    None,
                )?;
                Ok(row)
            })
            .await
            .expect("reserve tracked row");
        let opened = svc
            .open(dispatch_open_spec(row))
            .await
            .expect("daemon publishes the tracked session");
        let epoch = svc
            .with_db(move |db| db.dispatch_daemon_epoch(row))
            .await
            .expect("read the epoch before the periodic reaper");
        assert_eq!(epoch.as_deref(), Some(svc.daemon_id.as_str()));

        svc.kill(&opened.id)
            .await
            .expect("stop worker before restart");
        let old_epoch = svc.daemon_id.clone();
        let result = svc
            .with_db(move |db| {
                use thegn_core::store::ControlStore as _;

                db.set_dispatch_status_checked(
                    row,
                    thegn_core::issue::AgentDispatchStatus::Spawning,
                    thegn_core::issue::AgentDispatchStatus::Running,
                    None,
                )?;
                db.del_daemon(&old_epoch)?;
                db.reconcile_dispatch_epochs(
                    "next-daemon",
                    &std::collections::HashSet::new(),
                    &std::collections::HashSet::new(),
                )
            })
            .await
            .expect("reconcile after daemon loss");
        assert_eq!(result.orphaned, vec![row]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn terminal_tracker_row_keeps_its_best_effort_open_behavior() {
        let _state = isolated_state();
        let (svc, _) = service(0);
        let row = svc
            .with_db(move |db| {
                let row = staged_dispatch(db, None);
                db.update_dispatch_status(row, thegn_core::issue::AgentDispatchStatus::Failed)?;
                Ok(row)
            })
            .await
            .expect("prepare terminal tracker row");

        let opened = svc
            .open(dispatch_open_spec(row))
            .await
            .expect("tracker row retains best-effort open behavior");
        assert_eq!(svc.list_sessions().await.expect("list sessions").len(), 1);
        svc.kill(&opened.id).await.expect("stop tracker worker");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stage_launch_retry_after_lost_response_returns_the_same_session() {
        let _state = isolated_state();
        let (svc, _) = service(0);
        let row = svc
            .with_db(|db| Ok(staged_dispatch(db, Some("code"))))
            .await
            .expect("prepare pipeline row");
        let mut spec = dispatch_open_spec(row);
        spec.env.push((
            super::super::stage_launch::STAGE_LAUNCH_ENV.into(),
            "a".repeat(32),
        ));

        let first = svc.open(spec.clone()).await.expect("first launch");
        let first_id = first.id.clone();
        drop(first);
        let retry = svc.open(spec).await.expect("idempotent retry");
        assert_eq!(retry.id, first_id);
        let live = wait_for_live_sessions(&svc, |sessions| sessions.len() == 1).await;
        assert_eq!(live[0].id, first_id);
        svc.kill(&first_id).await.expect("stop worker");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stage_launch_refusal_is_replayed_without_a_second_spawn() {
        let _state = isolated_state();
        let (svc, _) = service(0);
        let row = svc
            .with_db(move |db| {
                let row = staged_dispatch(db, Some("code"));
                db.update_dispatch_status(row, thegn_core::issue::AgentDispatchStatus::Failed)?;
                Ok(row)
            })
            .await
            .expect("prepare failed stage row");
        let mut spec = dispatch_open_spec(row);
        spec.env.push((
            super::super::stage_launch::STAGE_LAUNCH_ENV.into(),
            "b".repeat(32),
        ));

        for _ in 0..2 {
            assert!(matches!(
                svc.open(spec.clone()).await,
                Err(ControlError::Conflict(_))
            ));
        }
        let sessions = svc.list_sessions().await.expect("list sessions");
        assert_eq!(
            sessions.len(),
            1,
            "the refusal replay must not spawn a second worker"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stage_launch_id_reused_for_another_row_is_refused() {
        let _state = isolated_state();
        let (svc, _) = service(0);
        let (first_row, second_row) = svc
            .with_db(|db| {
                Ok((
                    staged_dispatch(db, Some("code")),
                    staged_dispatch(db, Some("code")),
                ))
            })
            .await
            .expect("prepare pipeline rows");
        let mut first_spec = dispatch_open_spec(first_row);
        first_spec.env.push((
            super::super::stage_launch::STAGE_LAUNCH_ENV.into(),
            "c".repeat(32),
        ));
        let first = svc.open(first_spec).await.expect("first launch");
        let mut second_spec = dispatch_open_spec(second_row);
        second_spec.env.push((
            super::super::stage_launch::STAGE_LAUNCH_ENV.into(),
            "c".repeat(32),
        ));
        assert!(matches!(
            svc.open(second_spec).await,
            Err(ControlError::Conflict(_))
        ));
        assert_eq!(
            svc.list_sessions().await.expect("list sessions").len(),
            1,
            "reused launch id must not spawn another worker"
        );
        svc.kill(&first.id).await.expect("stop worker");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stage_launch_replay_of_a_vanished_session_is_refused() {
        let _state = isolated_state();
        let (svc, _) = service(0);
        let row = svc
            .with_db(|db| Ok(staged_dispatch(db, Some("code"))))
            .await
            .expect("prepare pipeline row");
        let mut spec = dispatch_open_spec(row);
        spec.env.push((
            super::super::stage_launch::STAGE_LAUNCH_ENV.into(),
            "d".repeat(32),
        ));

        let first = svc.open(spec.clone()).await.expect("first launch");
        svc.kill(&first.id).await.expect("stop worker");
        for _ in 0..200 {
            if matches!(svc.lookup(&first.id).await, Lookup::Dead(_)) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            matches!(svc.lookup(&first.id).await, Lookup::Dead(_)),
            "killed session must reach the graveyard before eviction"
        );

        for i in 0..super::super::tombstone::MAX_TOMBSTONES {
            let id = format!("fresh-{i}");
            svc.tombs.lock().await.insert(
                id.clone(),
                super::super::tombstone::tests::tomb(&id, Some(0)),
                now_ms(),
            );
        }
        assert!(
            matches!(svc.lookup(&first.id).await, Lookup::Unknown),
            "the original tombstone must be evicted"
        );

        let error = svc
            .open(spec)
            .await
            .expect_err("a replay of an unknown session must be refused");
        match error {
            ControlError::Conflict(message) => assert!(message.contains("no longer knows")),
            other => panic!("expected a conflict, got {other:?}"),
        }
        assert!(
            svc.list_sessions()
                .await
                .expect("list sessions")
                .iter()
                .all(|session| session.exited_at_ms.is_some()),
            "a vanished replay must not create a live session"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stage_launch_replay_of_a_graveyard_session_succeeds() {
        let _state = isolated_state();
        let (svc, _) = service(0);
        let row = svc
            .with_db(|db| Ok(staged_dispatch(db, Some("code"))))
            .await
            .expect("prepare pipeline row");
        let mut spec = dispatch_open_spec(row);
        spec.env.push((
            super::super::stage_launch::STAGE_LAUNCH_ENV.into(),
            "e".repeat(32),
        ));

        let first = svc.open(spec.clone()).await.expect("first launch");
        svc.kill(&first.id).await.expect("stop worker");
        for _ in 0..200 {
            if matches!(svc.lookup(&first.id).await, Lookup::Dead(_)) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            matches!(svc.lookup(&first.id).await, Lookup::Dead(_)),
            "killed session must remain in the graveyard"
        );

        let replay = svc.open(spec).await.expect("graveyard replay");
        assert_eq!(replay.id, first.id);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stage_launch_malformed_id_is_refused_before_spawn() {
        let _state = isolated_state();
        let (svc, _) = service(0);
        let row = svc
            .with_db(|db| Ok(staged_dispatch(db, Some("code"))))
            .await
            .expect("prepare pipeline row");
        let mut spec = dispatch_open_spec(row);
        spec.env.push((
            super::super::stage_launch::STAGE_LAUNCH_ENV.into(),
            "not-hex".into(),
        ));

        assert!(matches!(
            svc.open(spec).await,
            Err(ControlError::InvalidArgument(_))
        ));
        assert!(svc.list_sessions().await.expect("list sessions").is_empty());
    }

    fn folder_req(
        worktree: &std::path::Path,
        folder: Option<&str>,
        clear: bool,
    ) -> thegn_svc::control::FolderAssignReq {
        thegn_svc::control::FolderAssignReq {
            worktree: worktree.to_string_lossy().into_owned(),
            folder: folder.map(str::to_string),
            clear,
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

    #[tokio::test]
    async fn approval_request_ignores_missing_checkout_when_a_lane_head_matches() {
        use thegn_core::issue::NewDispatch;
        use thegn_core::store::NotificationStore;

        #[expect(clippy::disallowed_methods)] // deterministic real-Git fixture, test only
        fn git(dir: &std::path::Path, args: &[&str]) -> Vec<u8> {
            let output = thegn_core::util::git_cmd(dir).args(args).output().unwrap();
            assert!(
                output.status.success(),
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr)
            );
            output.stdout
        }

        let _state = isolated_state();
        let (svc, _) = service(0);
        let (_dir, path) = git_worktree();
        git(&path, &["config", "user.name", "Thegn Test"]);
        git(&path, &["config", "user.email", "thegn@example.invalid"]);
        std::fs::write(path.join("base.txt"), "base\n").unwrap();
        git(&path, &["add", "-A"]);
        git(&path, &["commit", "-q", "-m", "base"]);
        let head = String::from_utf8(git(&path, &["rev-parse", "HEAD"]))
            .unwrap()
            .trim()
            .to_owned();

        {
            let db = svc.db.lock().unwrap();
            db.put_agent_dispatch(NewDispatch {
                stage: Some("code"),
                ..NewDispatch::new("linear:THE-1", "/missing/checkout", "old-worker")
            })
            .unwrap();
            db.put_agent_dispatch(NewDispatch {
                stage: Some("code"),
                ..NewDispatch::new(
                    "linear:THE-1",
                    path.to_str().expect("UTF-8 temp path"),
                    "worker",
                )
            })
            .unwrap();
        }

        let result = svc
            .approvals_request(serde_json::json!({
                "issue_id": "linear:THE-1",
                "stage": "code",
                "commit_sha": head,
                "worktree": path.to_string_lossy(),
                "reason": "ready"
            }))
            .await;
        assert!(
            result.is_ok(),
            "matching readable lane should accept request: {result:?}"
        );
    }

    #[tokio::test]
    async fn overview_get_uses_configured_zero_approval_ttl() {
        use thegn_core::pipeline_approval::Approval;
        use thegn_core::store::NotificationStore;

        let _state = isolated_state();
        let mut config = thegn_core::config::Config::default();
        config.pipeline.supervisor.approval_ttl_secs = 0;
        let (svc, _) = service_with_config(0, config);
        let now_ms = thegn_core::util::now_ms();
        let sha = "4babb0901f2c3d4e5f60718293a4b5c6d7e8f901";
        svc.with_db(move |db| {
            db.put_notification(
                "agent_attention",
                &thegn_core::approval_request::source_ref("linear:THE-1", "code", sha),
                "Approval requested",
                "",
            )?;
            db.grant_approval(&Approval {
                issue_id: "linear:THE-1".into(),
                stage: "code".into(),
                commit_sha: sha.into(),
                approver: "owner".into(),
                note: None,
                granted_at_ms: now_ms - 2 * 86_400_000,
                expires_at_ms: None,
                revoked_at_ms: None,
            })?;
            Ok(())
        })
        .await
        .unwrap();

        let reply = svc.overview_get(serde_json::json!({})).await.unwrap();
        assert!(reply["approvals_pending"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn folder_assign_clear_on_unregistered_worktree_is_not_found() {
        let (service, _) = service(0);
        let (_dir, path) = git_worktree();
        let error = service
            .folder_assign(folder_req(&path, None, true))
            .await
            .unwrap_err();
        assert!(matches!(error, ControlError::NotFound(_)), "{error:?}");
    }

    #[tokio::test]
    async fn folder_assign_blank_name_is_invalid_and_registers_nothing() {
        use thegn_core::store::WorkspaceStore;
        let (service, _) = service(0);
        let (_dir, path) = git_worktree();
        for bad in ["   ", "a\nb", &"x".repeat(65)] {
            let error = service
                .folder_assign(folder_req(&path, Some(bad), false))
                .await
                .unwrap_err();
            assert!(
                matches!(error, ControlError::InvalidArgument(_)),
                "{error:?}"
            );
        }
        assert!(service.db.lock().unwrap().worktrees().unwrap().is_empty());
    }

    #[tokio::test]
    async fn folder_assign_accepts_an_existing_overlong_folder_but_not_a_new_one() {
        use thegn_core::store::WorkspaceStore;
        let (service, _) = service(0);
        let (_dir, path) = git_worktree();
        let key = path.to_string_lossy().into_owned();
        let long = "L".repeat(80);
        {
            let db = service.db.lock().unwrap();
            db.put_workspace(&key, "repo", "repo").unwrap();
            db.ensure_folder(&key, &long, "repo", "repo").unwrap();
        }
        service
            .folder_assign(folder_req(&path, Some(&long), false))
            .await
            .unwrap();
        let error = service
            .folder_assign(folder_req(&path, Some(&"N".repeat(80)), false))
            .await
            .unwrap_err();
        assert!(
            matches!(error, ControlError::InvalidArgument(_)),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn folder_assign_requires_exactly_one_of_folder_or_clear() {
        let (service, _) = service(0);
        let (_dir, path) = git_worktree();
        for (folder, clear) in [(None, false), (Some("A"), true)] {
            let error = service
                .folder_assign(folder_req(&path, folder, clear))
                .await
                .unwrap_err();
            assert!(
                matches!(error, ControlError::InvalidArgument(_)),
                "{error:?}"
            );
        }
    }

    #[tokio::test]
    async fn folder_assign_then_clear_keeps_the_folder() {
        use thegn_core::store::WorkspaceStore;
        let (service, _) = service(0);
        let (_dir, path) = git_worktree();
        service
            .folder_assign(folder_req(&path, Some("  Agents "), false))
            .await
            .unwrap();
        let key = path.to_string_lossy().into_owned();
        {
            let db = service.db.lock().unwrap();
            assert!(
                db.worktree_record(&key)
                    .unwrap()
                    .unwrap()
                    .folder_id
                    .is_some()
            );
        }
        service
            .folder_assign(folder_req(&path, None, true))
            .await
            .unwrap();
        let db = service.db.lock().unwrap();
        assert_eq!(db.worktree_record(&key).unwrap().unwrap().folder_id, None);
        assert_eq!(db.folders_for_workspace(&key).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn folder_assign_repo_mismatch_is_a_failed_precondition_and_writes_nothing() {
        use thegn_core::store::WorkspaceStore;
        let (service, _) = service(0);
        let (_dir, path) = git_worktree();
        let key = path.to_string_lossy().into_owned();
        // A row for this worktree already exists under a FOREIGN repo: the
        // assignment is refused before any write.
        service
            .db
            .lock()
            .unwrap()
            .put_worktree("other/main", "/some/other/repo", &key, "main", None, None)
            .unwrap();
        let error = service
            .folder_assign(folder_req(&path, Some("Agents"), false))
            .await
            .unwrap_err();
        assert!(
            matches!(error, ControlError::FailedPrecondition(_)),
            "{error:?}"
        );
        let db = service.db.lock().unwrap();
        assert_eq!(db.worktrees().unwrap().len(), 1, "no new worktree row");
        assert!(db.folders_for_workspace(&key).unwrap().is_empty());
        assert!(db.workspaces().unwrap().is_empty(), "no workspace row");
    }

    #[tokio::test]
    async fn folder_assign_non_worktree_is_invalid() {
        let (service, _) = service(0);
        let dir = tempfile::tempdir().unwrap();
        let error = service
            .folder_assign(folder_req(
                &dir.path().canonicalize().unwrap(),
                Some("A"),
                false,
            ))
            .await
            .unwrap_err();
        assert!(
            matches!(error, ControlError::InvalidArgument(_)),
            "{error:?}"
        );
    }

    #[test]
    fn exact_remote_registry_id_is_accepted_without_host_path_resolution() {
        use thegn_core::store::WorkspaceStore;

        let db = Db::open_memory().unwrap();
        let remote_id = "/provider-only/worktree-that-is-absent-on-host";
        db.put_worktree(
            "repo/feature",
            "/host/repo",
            remote_id,
            "feature",
            Some(r#"{"kind":"provider","control":["provider-exec"],"path":"/workspace"}"#),
            None,
        )
        .unwrap();
        let rows = db.worktrees().unwrap();
        assert!(registered_worktree_matches(&rows, remote_id, |_| {
            panic!("exact remote ids must bypass host canonicalization")
        }));
    }

    #[test]
    fn explicit_local_registry_rows_accept_canonical_aliases() {
        use thegn_core::store::WorkspaceStore;

        let db = Db::open_memory().unwrap();
        db.put_worktree(
            "repo/feature",
            "/host/repo",
            "/host/repo-feature",
            "feature",
            Some("local"),
            None,
        )
        .unwrap();
        let rows = db.worktrees().unwrap();
        assert!(registered_worktree_matches(
            &rows,
            "/host/repo-feature/",
            |path| std::path::PathBuf::from(path.trim_end_matches('/')),
        ));
    }

    /// A real route-to-host request crosses the TCP HTTP client, router, and
    /// daemon-service boundary used by a provisioned environment.
    /// The caller's checkout and DB remain distinct: only the host DB owns the
    /// queue row. Automatic drain holds the unverified provider source before
    /// executing it; successful transport is not canonical-history admission.
    #[test]
    fn route_to_host_client_enqueues_but_holds_unverified_provider_source() {
        use thegn_core::remote::GitLoc;
        use thegn_core::store::{WorkspaceStore, WorktreeAuxStore};
        use thegn_svc::control::client::{ControlAddr, ControlClient};

        #[expect(clippy::disallowed_methods)] // deterministic real-Git fixture, test only
        fn git(dir: &std::path::Path, args: &[&str]) -> Vec<u8> {
            let output = thegn_core::util::git_cmd(dir).args(args).output().unwrap();
            assert!(
                output.status.success(),
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr)
            );
            output.stdout
        }

        #[derive(Debug, PartialEq, Eq)]
        struct RepoSnapshot {
            refs: Vec<u8>,
            index: Vec<u8>,
            config: Vec<u8>,
            base: Vec<u8>,
            remote: Option<Vec<u8>>,
        }

        fn snapshot(path: &std::path::Path) -> RepoSnapshot {
            let remote = match std::fs::read(path.join("remote.txt")) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => panic!("private tracked file snapshot failed: {error}"),
            };
            RepoSnapshot {
                refs: git(path, &["show-ref"]),
                index: std::fs::read(path.join(".git/index")).unwrap(),
                config: std::fs::read(path.join(".git/config")).unwrap(),
                base: std::fs::read(path.join("base.txt")).unwrap(),
                remote,
            }
        }

        fn init_repo(path: &std::path::Path) {
            std::fs::create_dir_all(path).unwrap();
            git(path, &["init", "-q", "-b", "main"]);
            git(path, &["config", "user.name", "Thegn Test"]);
            git(path, &["config", "user.email", "thegn@example.invalid"]);
            git(path, &["config", "commit.gpgsign", "false"]);
            std::fs::write(path.join("base.txt"), "base\n").unwrap();
            git(path, &["add", "-A"]);
            git(path, &["commit", "-q", "-m", "base"]);
        }

        let temp = tempfile::Builder::new()
            .prefix("thegn-provider-history-")
            .tempdir_in(std::fs::canonicalize(std::env::temp_dir()).unwrap())
            .unwrap();
        let global = temp.path().join("gitconfig");
        let template = temp.path().join("template");
        std::fs::write(&global, "").unwrap();
        std::fs::create_dir(&template).unwrap();
        // Set and retain isolation before constructing any runtime or Git
        // worker. The implicit canonical-history Db::open is private too.
        let _env = crate::daemon::support::IsolatedState::with_env(&[
            ("THEGN_PROFILE", ""),
            ("GIT_CONFIG_GLOBAL", global.to_str().unwrap()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_COUNT", "0"),
            ("GIT_CONFIG_PARAMETERS", ""),
            ("GIT_TEMPLATE_DIR", template.to_str().unwrap()),
        ]);
        let _private_registry = Db::open().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let host_repo = temp.path().join("host-repo");
            let remote_repo = temp.path().join("remote-repo");
            init_repo(&host_repo);
            git(
                temp.path(),
                &[
                    "clone",
                    "-q",
                    &host_repo.to_string_lossy(),
                    &remote_repo.to_string_lossy(),
                ],
            );
            git(&remote_repo, &["config", "user.name", "Thegn Test"]);
            git(
                &remote_repo,
                &["config", "user.email", "thegn@example.invalid"],
            );
            git(&remote_repo, &["config", "commit.gpgsign", "false"]);
            git(&remote_repo, &["checkout", "-q", "-b", "feat/transport"]);
            std::fs::write(remote_repo.join("remote.txt"), "through transport\n").unwrap();
            git(&remote_repo, &["add", "-A"]);
            git(&remote_repo, &["commit", "-q", "-m", "remote"]);

            let remote_id = temp
                .path()
                .join("opaque-host-id")
                .to_string_lossy()
                .into_owned();
            assert!(!std::path::Path::new(&remote_id).exists());
            let remote_db = Db::open_at(&temp.path().join("remote.db")).unwrap();
            let provider_marker = temp.path().join("provider-must-not-run");
            let provider_armed = temp.path().join("provider-armed");
            let provider_audit = temp.path().join("provider-lookups");
            assert_eq!(
                String::from_utf8(git(&remote_repo, &["rev-parse", "--abbrev-ref", "HEAD"]))
                    .unwrap()
                    .trim(),
                "feat/transport"
            );
            let expected_query = thegn_core::util::sh_join(&[
                "env".into(),
                "git".into(),
                "-C".into(),
                remote_repo.to_str().unwrap().into(),
                "rev-parse".into(),
                "--symbolic-full-name".into(),
                "HEAD".into(),
            ]);
            // Fixture provider: acknowledge only this exact branch lookup,
            // without evaluating the appended script or starting a login shell.
            // The HTTP/auth/registry flow is real; provider lookup is stubbed.
            let location = GitLoc::provider_db_string(
                &[
                    "sh".into(),
                    "-c".into(),
                    concat!(
                        "if [ -e \"$1\" ]; then printf invoked > \"$2\"; exit 97; fi; ",
                        "if [ \"$#\" -ne 7 ] || [ \"$5\" != /bin/sh ] || ",
                        "[ \"$6\" != -lc ] || [ \"$7\" != \"$4\" ]; then ",
                        "printf unexpected > \"$2\"; exit 96; fi; ",
                        "printf 'lookup\\n' >> \"$3\"; printf 'feat/transport\\n'"
                    )
                    .into(),
                    "private-provider-canary".into(),
                    provider_armed.to_str().unwrap().into(),
                    provider_marker.to_str().unwrap().into(),
                    provider_audit.to_str().unwrap().into(),
                    expected_query,
                ],
                &remote_repo.to_string_lossy(),
            );
            let mut config = thegn_core::config::Config::default();
            config.merge_queue.organize_folders = false;
            config.merge_queue.gate_command.clear();
            let (svc, _events) = service_with_config(0, config.clone());
            svc.db
                .lock()
                .unwrap()
                .put_worktree(
                    "repo/feat-transport",
                    &host_repo.to_string_lossy(),
                    &remote_id,
                    "feat/transport",
                    Some(&location),
                    None,
                )
                .unwrap();

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let control_addr = listener.local_addr().unwrap();
            let svc = Arc::new(svc);
            let now = thegn_core::util::now().saturating_mul(1_000);
            let minted = thegn_svc::control::auth::mint(
                thegn_core::control::TokenKind::Control,
                thegn_core::control::ScopeSet::of(&[thegn_core::control::Scope::MergeAdd]),
                &thegn_core::control::RouteToHostTokenBinding {
                    owner: "integration-test".into(),
                    worktree: remote_id.clone(),
                }
                .label(),
                None,
                Some(now + 60_000),
                now,
            );
            svc.db.lock().unwrap().put_pairing(&minted.row).unwrap();
            let state = thegn_svc::control::http::ControlState {
                api: svc.clone(),
                store: svc.db.clone() as Arc<Mutex<dyn ControlStore + Send>>,
                shutdown: svc.shutdown.clone(),
                local_admin: false,
                daemon_euid: None,
                require_approval: false,
                server_label: "test thegn".into(),
                cors_origins: Vec::new(),
                event_streams: Default::default(),
                input_idempotency: Default::default(),
                lead_listener: false,
                lead_token_ttl_secs: 0,
                device_token_idle_secs: 0,
                device_token_max_secs: 0,
            };
            let app = thegn_svc::control::http::router(state);
            let server = tokio::spawn(async move { axum::serve(listener, app).await });

            let reply = ControlClient::new(ControlAddr::HttpOrigin {
                origin: format!("http://{control_addr}"),
                token: minted.token,
            })
            .merge_add(&remote_id)
            .await
            .expect("remote client enqueue through the real handler");
            assert_eq!(reply["queued"], true);
            assert_eq!(reply["message"], "queued feat/transport");
            let rows = svc.db.lock().unwrap().list_merge_queue().unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].worktree, remote_id);
            assert_eq!(rows[0].location, location);
            assert_eq!(rows[0].status, "queued");
            assert_eq!(rows[0].agent_attempts, 0);
            assert!(remote_db.list_merge_queue().unwrap().is_empty());
            assert_eq!(std::fs::read(&provider_audit).unwrap(), b"lookup\n");
            assert!(!provider_marker.exists());
            std::fs::write(&provider_armed, "drain must not invoke provider").unwrap();
            let host_before = snapshot(&host_repo);
            let source_before = snapshot(&remote_repo);
            let mut progress = Vec::new();

            let item = crate::merge_driver::QueueItem {
                worktree: rows[0].worktree.clone(),
                branch: rows[0].branch.clone(),
                location: rows[0].location.clone(),
            };
            let outcome = crate::merge_driver::drive_queue(
                &config.merge_queue,
                &config,
                &host_repo,
                &svc.db.lock().unwrap(),
                vec![item],
                |step| progress.push(step.status.to_owned()),
            );
            assert_eq!(outcome.gate_error, ["feat/transport"]);
            assert!(outcome.landed.is_empty());
            assert!(outcome.ready.is_empty());
            assert!(outcome.deferred.is_empty());
            assert!(outcome.needs_human.is_empty());
            assert!(outcome.resyncs.is_empty());
            assert!(outcome.warnings.is_empty());
            assert_eq!(progress, ["folding", "gate_error"]);
            let after_rows = svc.db.lock().unwrap().list_merge_queue().unwrap();
            assert_eq!(after_rows.len(), 1);
            let held = &after_rows[0];
            assert_eq!(held.status, "gate_error");
            assert_eq!(held.worktree, rows[0].worktree);
            assert_eq!(held.branch, rows[0].branch);
            assert_eq!(held.target_branch, rows[0].target_branch);
            assert_eq!(held.location, rows[0].location);
            assert_eq!(held.queued_at, rows[0].queued_at);
            assert_eq!(held.agent_attempts, rows[0].agent_attempts);
            assert!(held.result_oid.is_none());
            assert!(held.conflict_paths.is_none());
            let detail = held.error_detail.as_deref().unwrap();
            if thegn_core::sandbox_backend::host_os()
                == thegn_core::sandbox_backend::HostOs::Windows
            {
                assert!(
                    detail.contains("verified local gate state is unsupported on this platform")
                );
                assert!(!detail.contains("unsupported for remote/provider"));
            } else {
                assert!(detail.contains(
                    "canonical history is unsupported for remote/provider merge operations"
                ));
            }
            assert!(!provider_marker.exists());
            assert_eq!(std::fs::read(&provider_audit).unwrap(), b"lookup\n");
            assert_eq!(snapshot(&host_repo), host_before);
            assert_eq!(snapshot(&remote_repo), source_before);
            assert!(remote_db.list_merge_queue().unwrap().is_empty());

            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
        });
    }

    fn leases(svc: &DaemonService) -> Vec<LeaseRow> {
        svc.db.lock().unwrap().leases(&svc.daemon_id).unwrap()
    }

    #[tokio::test]
    async fn migration_fence_refuses_matching_open_after_initial_listing() {
        let (svc, _events) = service(0);
        let paths = thegn_core::profile::ProfilePaths {
            name: "default".into(),
            root: svc.profile_root.clone(),
        };
        let migration = thegn_core::profile::acquire_session_migration(&paths, "/worktree")
            .expect("migration takes the cold source fence");
        assert!(svc.list_sessions().await.unwrap().is_empty());

        let error = svc
            .open(OpenSpec {
                argv: vec!["must-not-spawn".into()],
                worktree: Some("/worktree".into()),
                rows: 24,
                cols: 80,
                ..Default::default()
            })
            .await
            .expect_err("open after migration listing must be refused");
        assert!(error.to_string().contains("being migrated"));
        drop(migration);
        let _ = std::fs::remove_dir_all(&paths.root); // best-effort: test cleanup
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

    /// The roster answers "which of my workers are done?" in one call. A
    /// worker that exited moments ago must still be listed — dropping the row
    /// the instant the child dies is what would make a supervisor re-dispatch
    /// finished work — and it must be distinguishable from a live one.
    #[tokio::test]
    async fn the_roster_lists_finished_sessions_marked_as_such() {
        let (svc, _rx) = service(0);
        svc.tombs.lock().await.insert(
            "dead1".into(),
            super::super::tombstone::tests::tomb("dead1", Some(7)),
            now_ms(),
        );

        let rows = svc.list_sessions().await.expect("roster");
        let row = rows
            .iter()
            .find(|r| r.id == "dead1")
            .expect("a finished session stays on the roster");
        assert_eq!(row.exit_code, Some(7), "with its outcome");
        assert_eq!(row.final_state.as_deref(), Some("done"));
        assert!(
            row.exited_at_ms.is_some(),
            "and marked finished, so a caller can tell it from a live session"
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn list_sessions_reports_live_blocked_state() {
        let (svc, mut events) = service(0);
        crate::daemon::fork::spawn_session(
            &svc,
            crate::daemon::fork::SpawnRequest {
                id: "a1".into(),
                argv: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf '\\033]9;pick a branch\\007'; exec cat".into(),
                ],
                cwd: None,
                env: Vec::new(),
                rows: 24,
                cols: 80,
                worktree: None,
                program: "claude".into(),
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
        .expect("spawn agent session");

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(frame) => {
                        if let EventFrame::Activity { json } = &*frame
                            && let Ok(event) = serde_json::from_str::<SessionActivityEvent>(json)
                            && event.session == "a1"
                            && event.state == "blocked"
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => panic!("activity feed closed"),
                }
            }
        })
        .await
        .expect("actor publishes blocked activity");

        let rows = svc.list_sessions().await.expect("roster");
        let row = rows.iter().find(|row| row.id == "a1").expect("live row");
        assert!(row.agent);
        assert_eq!(row.state.as_deref(), Some("blocked"));
        assert_eq!(row.final_state, None);
        let json = serde_json::to_value(row).expect("serialize row");
        assert_eq!(json["state"], "blocked");
        assert_eq!(json["agent"], true);
        svc.shutdown_sessions().await;
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn list_sessions_omits_agent_fields_for_ordinary_command() {
        let mut config = thegn_core::config::Config::default();
        config.agents.push(thegn_core::config::NamedCommand {
            name: "cat".into(),
            command: "claude --model opus".into(),
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            hints: Vec::new(),
            provider: None,
            harness: None,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            resume: false,
            route_via_proxy: false,
            drawer_scope: None,
            drawer_cwd: None,
        });
        let (svc, _events) = service_with_config(0, config);
        crate::daemon::fork::spawn_session(
            &svc,
            crate::daemon::fork::SpawnRequest {
                id: "cat1".into(),
                argv: vec!["/bin/cat".into()],
                cwd: None,
                env: Vec::new(),
                rows: 24,
                cols: 80,
                worktree: None,
                program: "cat".into(),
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
        .expect("spawn ordinary command");

        let rows = svc.list_sessions().await.expect("roster");
        let row = rows.iter().find(|row| row.id == "cat1").expect("live row");
        assert!(!row.agent);
        assert!(row.state.is_none());
        let json = serde_json::to_value(row).expect("serialize row");
        assert!(json.get("agent").is_none());
        assert!(json.get("state").is_none());
        let facts = svc.session_facts("cat1").await.expect("raw session facts");
        assert!(!facts.is_agent_pane);
        svc.shutdown_sessions().await;
    }

    #[tokio::test]
    async fn list_sessions_omits_state_for_shell_pane() {
        let (svc, _rx) = service(0);
        insert_stub_session(&svc, "shell1").await;

        let rows = svc.list_sessions().await.expect("roster");
        let row = rows
            .iter()
            .find(|row| row.id == "shell1")
            .expect("shell row");
        assert!(!row.agent);
        assert!(row.state.is_none());
        let json = serde_json::to_value(row).expect("serialize row");
        assert!(json.get("state").is_none());
        assert!(json.get("agent").is_none());
    }

    #[tokio::test]
    async fn list_sessions_keeps_final_state_for_tombstone() {
        let (svc, _rx) = service(0);
        svc.tombs.lock().await.insert(
            "dead1".into(),
            super::super::tombstone::tests::tomb("dead1", Some(0)),
            now_ms(),
        );

        let rows = svc.list_sessions().await.expect("roster");
        let row = rows
            .iter()
            .find(|row| row.id == "dead1")
            .expect("corpse row");
        assert_eq!(row.final_state.as_deref(), Some("done"));
        assert!(row.state.is_none());
        assert!(!row.agent);
    }

    #[tokio::test]
    async fn open_editor_only_queues_a_safe_target_intent() {
        let (svc, _rx) = service(0);
        let target = EditorTarget::file("/w/project", "src/lib.rs", Some(12), Some(4))
            .expect("valid target");

        svc.open_editor(target).await.expect("queue editor intent");

        let rows = svc.db.lock().unwrap().take_intents("open_editor").unwrap();
        assert_eq!(rows.len(), 1);
        let payload: serde_json::Value = serde_json::from_str(&rows[0].payload).unwrap();
        assert_eq!(payload["worktree"], "/w/project");
        assert_eq!(payload["path"], "src/lib.rs");
        assert_eq!(payload["line"], 12);
        assert_eq!(payload["col"], 4);
        assert_eq!(payload["source"], "control_api");
        for forbidden in ["argv", "executable", "provider", "environment", "env"] {
            assert!(payload.get(forbidden).is_none(), "leaked {forbidden}");
        }
    }

    #[tokio::test]
    async fn sandbox_profile_set_refuses_an_unregistered_worktree_without_writing() {
        let (svc, _rx) = service(0);
        let result = svc
            .set_worktree_sandbox_profile(thegn_svc::control::SandboxProfileSetReq {
                worktree: "/nowhere/unregistered".into(),
                profile: Some("sealed".into()),
                clear: false,
            })
            .await;
        assert!(
            matches!(result, Err(ControlError::NotFound(_))),
            "{result:?}"
        );
        use thegn_core::store::WorkspaceStore;
        assert!(svc.db.lock().unwrap().worktrees().unwrap().is_empty());

        let read = svc
            .worktree_sandbox_profile(thegn_svc::control::SandboxProfileQuery {
                worktree: "/nowhere/unregistered".into(),
            })
            .await;
        assert!(matches!(read, Err(ControlError::NotFound(_))), "{read:?}");

        let invalid = svc
            .set_worktree_sandbox_profile(thegn_svc::control::SandboxProfileSetReq {
                worktree: "/nowhere/unregistered".into(),
                profile: Some("open".into()),
                clear: false,
            })
            .await;
        assert!(
            matches!(invalid, Err(ControlError::InvalidArgument(_))),
            "{invalid:?}"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture runs git init in a private temp repository"
    )]
    async fn zone_assign_matches_tui_state_and_requires_widening_confirmation() {
        use thegn_core::store::ZoneStore;

        let (svc, _rx) = service(0);
        let repo = tempfile::tempdir().unwrap();
        let init = thegn_core::util::git_cmd(repo.path())
            .arg("init")
            .arg("--quiet")
            .status()
            .unwrap();
        assert!(init.success());
        let repo_path = repo.path().display().to_string();
        {
            let db = svc.db.lock().unwrap();
            db.create_zone("zone-a", 1).unwrap();
            db.create_zone("zone-b", 2).unwrap();
        }

        let choices = svc
            .zone_list(thegn_svc::control::ZoneListReq {
                repo: Some(repo_path.clone()),
            })
            .await
            .unwrap();
        assert_eq!(choices.zones, ["zone-a", "zone-b"]);
        assert_eq!(choices.current, None);

        let assigned = svc
            .zone_assign(thegn_svc::control::ZoneAssignReq {
                repo: repo_path.clone(),
                zone: Some("zone-a".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(assigned.zone.as_deref(), Some("zone-a"));
        let widening = svc
            .zone_assign(thegn_svc::control::ZoneAssignReq {
                repo: repo_path.clone(),
                zone: Some("zone-b".into()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(matches!(widening, ControlError::FailedPrecondition(_)));
        assert_eq!(
            svc.zone_list(thegn_svc::control::ZoneListReq {
                repo: Some(repo_path.clone()),
            })
            .await
            .unwrap()
            .current
            .as_deref(),
            Some("zone-a"),
            "a refused widening request leaves the shared membership unchanged"
        );

        let moved = svc
            .zone_assign(thegn_svc::control::ZoneAssignReq {
                repo: repo_path.clone(),
                zone: Some("zone-b".into()),
                confirm_widen: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(moved.zone.as_deref(), Some("zone-b"));
        assert_eq!(
            svc.zone_list(thegn_svc::control::ZoneListReq {
                repo: Some(repo_path.clone()),
            })
            .await
            .unwrap()
            .current
            .as_deref(),
            Some("zone-b"),
            "the control API and TUI read the same persisted membership"
        );

        let cleared = svc
            .zone_assign(thegn_svc::control::ZoneAssignReq {
                repo: repo_path.clone(),
                clear: true,
                confirm_widen: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(cleared.zone, None);
        assert_eq!(
            svc.zone_list(thegn_svc::control::ZoneListReq {
                repo: Some(repo_path),
            })
            .await
            .unwrap()
            .current,
            None
        );
    }

    /// A human paste into a Lead-opened worker takes the session over, the same
    /// as typing does: the Lead's right to type into it is revoked.
    #[tokio::test]
    async fn a_paste_takes_a_lead_opened_session_over() {
        let (svc, _rx) = service(0);
        let (msg_tx, mut msg_rx) = mpsc::channel(4);
        svc.sessions.lock().await.insert(
            "s1".into(),
            SessionEntry {
                msg_tx,
                exit_result: Arc::new(std::sync::Mutex::new(None)),
                meta: SessionMeta {
                    id: "s1".into(),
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
                lead_opener: Some("lead:g/0".into()),
                draft: Default::default(),
            },
        );
        svc.paste("s1", "echo hi".into())
            .await
            .expect("paste is delivered");
        assert!(
            matches!(msg_rx.recv().await, Some(SessionMsg::Paste { .. })),
            "the paste reaches the session"
        );
        assert_eq!(
            svc.sessions.lock().await.get("s1").unwrap().lead_opener,
            None,
            "the Lead no longer owns the session's input"
        );
    }

    /// A supervisor waiting for a line the agent never printed still has to
    /// learn how the run ended. The actor buries the tombstone before dropping
    /// its matchers, so by the time the waiter sees a closed channel the exit
    /// code is knowable — reporting `None` would make a crash indistinguishable
    /// from a clean finish.
    #[tokio::test]
    async fn a_matcher_wait_reports_the_exit_code_of_a_session_that_died() {
        let (svc, _rx) = service(0);
        let (msg_tx, mut msg_rx) = mpsc::channel(4);
        svc.sessions.lock().await.insert(
            "s1".into(),
            SessionEntry {
                msg_tx,
                exit_result: Arc::new(std::sync::Mutex::new(None)),
                meta: SessionMeta {
                    id: "s1".into(),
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
            },
        );

        // Stand in for the actor's teardown, in its real order: bury the
        // corpse, *then* drop the matcher's reply sender.
        let tombs = Arc::clone(&svc.tombs);
        tokio::spawn(async move {
            let Some(SessionMsg::WatchOutput { reply, .. }) = msg_rx.recv().await else {
                panic!("the wait must register a matcher");
            };
            tombs.lock().await.insert(
                "s1".into(),
                super::super::tombstone::tests::tomb("s1", Some(9)),
                now_ms(),
            );
            drop(reply);
        });

        let out = svc
            .wait(
                "s1",
                WaitCondition::OutputMatches {
                    regex: "NEVER".into(),
                },
                Some(5_000),
            )
            .await
            .expect("wait resolves");
        assert_eq!(out.condition, "exited", "it ended rather than matching");
        assert_eq!(out.exit_code, Some(9), "and the outcome survives");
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

    /// Stand in for the actor's teardown in its real order (close mailbox,
    /// bury, send `SessionExit`, leave the table), then flood the feed past
    /// its capacity so a parked waiter's receiver lags over the exit frame.
    async fn die_under_a_flood(
        svc: &DaemonService,
        msg_rx: &mut mpsc::Receiver<SessionMsg>,
        id: &str,
        code: Option<i32>,
        flood: usize,
    ) {
        msg_rx.close();
        let exit_result = svc
            .sessions
            .lock()
            .await
            .get(id)
            .map(|entry| Arc::clone(&entry.exit_result));
        if let Some(exit_result) = exit_result {
            *exit_result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(code);
        }
        svc.tombs.lock().await.insert(
            id.into(),
            super::super::tombstone::tests::tomb(id, code),
            now_ms(),
        );
        svc.emit(EventFrame::SessionExit {
            session: id.into(),
            code,
        });
        for _ in 0..flood {
            svc.emit(EventFrame::Sessions);
        }
        for index in 0..=super::super::tombstone::MAX_TOMBSTONES {
            let filler = format!("filler-{index}");
            svc.tombs.lock().await.insert(
                filler.clone(),
                super::super::tombstone::tests::tomb(&filler, Some(0)),
                now_ms(),
            );
        }
    }

    /// Park a wait on the feed: spawn it, then let it subscribe and pass its
    /// level checks before the test mutates anything.
    async fn park_wait(
        svc: &Arc<DaemonService>,
        id: &'static str,
        cond: WaitCondition,
    ) -> tokio::task::JoinHandle<ControlResult<WaitOutcome>> {
        let waiter = {
            let svc = Arc::clone(svc);
            tokio::spawn(async move { svc.wait(id, cond, Some(2_000)).await })
        };
        while svc.events.receiver_count() == 0 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        waiter
    }

    /// THE-3646: a `wait --until exited` whose receiver lags past the session's
    /// `SessionExit` frame must still resolve, from the tombstone, instead of
    /// blocking until its timeout (forever without one).
    #[tokio::test]
    async fn an_exited_wait_resolves_when_the_feed_lags_past_the_exit_frame() {
        let capacity = 4;
        let (svc, rx) =
            service_with_feed_capacity(0, thegn_core::config::Config::default(), capacity);
        drop(rx);
        let svc = Arc::new(svc);
        let (msg_tx, mut msg_rx) = mpsc::channel(4);
        svc.sessions
            .lock()
            .await
            .insert("s1".into(), fake_live_entry(msg_tx, "s1"));

        let waiter = park_wait(&svc, "s1", WaitCondition::Exited).await;
        assert!(!waiter.is_finished(), "the session is still live");
        die_under_a_flood(&svc, &mut msg_rx, "s1", Some(7), capacity * 4).await;

        let out = waiter.await.expect("join").expect("wait resolves");
        assert!(out.matched, "the lagged waiter must not time out");
        assert_eq!(out.condition, "exited");
        assert_eq!(
            out.exit_code,
            Some(7),
            "the retained terminal code is reported"
        );
        assert!(
            svc.tombstone("s1").await.is_none(),
            "the graveyard evicted the target"
        );
        assert!(
            svc.sessions.lock().await.contains_key("s1"),
            "the live entry remains"
        );
    }

    /// During actor teardown a session is in the live table and the graveyard
    /// at once; the roster must list it once, as live, not twice.
    #[tokio::test]
    async fn list_sessions_lists_a_session_in_teardown_once_as_live() {
        let (svc, _rx) = service(0);
        let (msg_tx, _msg_rx) = mpsc::channel(4);
        svc.sessions
            .lock()
            .await
            .insert("s1".into(), fake_live_entry(msg_tx, "s1"));
        svc.tombs.lock().await.insert(
            "s1".into(),
            super::super::tombstone::tests::tomb("s1", Some(0)),
            now_ms(),
        );
        svc.tombs.lock().await.insert(
            "s2".into(),
            super::super::tombstone::tests::tomb("s2", Some(0)),
            now_ms(),
        );
        let listed = svc.list_sessions().await.expect("list sessions");
        let s1: Vec<_> = listed.iter().filter(|info| info.id == "s1").collect();
        assert_eq!(s1.len(), 1, "one row per session id: {listed:?}");
        assert_eq!(s1[0].exited_at_ms, None, "the live row wins");
        assert!(
            listed
                .iter()
                .any(|info| info.id == "s2" && info.exited_at_ms.is_some()),
            "an exited session is still listed"
        );
    }

    /// THE-3646: the output-match fallback that waits for the exit frame after
    /// the actor dropped its matcher used to `continue` on a lag, so a skipped
    /// `SessionExit` left it blocked until the timeout (forever without one).
    #[tokio::test]
    async fn the_exit_frame_fallback_resolves_when_the_feed_lags_past_the_exit() {
        let capacity = 4;
        let (svc, rx) =
            service_with_feed_capacity(0, thegn_core::config::Config::default(), capacity);
        drop(rx);
        let (msg_tx, mut msg_rx) = mpsc::channel(4);
        svc.sessions
            .lock()
            .await
            .insert("s1".into(), fake_live_entry(msg_tx, "s1"));
        let mut rx = svc.events.subscribe();
        msg_rx.close();
        svc.tombs.lock().await.insert(
            "s1".into(),
            super::super::tombstone::tests::tomb("s1", Some(5)),
            now_ms(),
        );
        svc.emit(EventFrame::SessionExit {
            session: "s1".into(),
            code: Some(5),
        });
        for _ in 0..capacity * 4 {
            svc.emit(EventFrame::Sessions);
        }

        let out = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            svc.exited_after_live_feed(&mut rx, "s1", None),
        )
        .await
        .expect("a lagged fallback must not block past the dropped exit frame");
        assert!(out.matched);
        assert_eq!(out.condition, "exited");
        assert_eq!(out.exit_code, Some(5));
    }

    /// THE-3646: if the exit frame is skipped, the tombstone is later evicted
    /// from the graveyard, and the closed live entry remains in `sessions`, the
    /// output-match fallback still resolves with the retained exit code.
    #[tokio::test]
    async fn an_output_match_wait_resolves_from_the_retained_exit_when_the_tombstone_is_evicted() {
        let capacity = 4;
        let (svc, rx) =
            service_with_feed_capacity(0, thegn_core::config::Config::default(), capacity);
        drop(rx);
        let svc = Arc::new(svc);
        let (msg_tx, mut msg_rx) = mpsc::channel(4);
        svc.sessions
            .lock()
            .await
            .insert("s1".into(), fake_live_entry(msg_tx, "s1"));
        let actor_svc = Arc::clone(&svc);
        // Stay alive until the wait is parked: dying on receipt can resolve it
        // before `park_wait` ever observes its subscription.
        let (die_tx, die_rx) = oneshot::channel::<()>();
        let actor = tokio::spawn(async move {
            let Some(SessionMsg::WatchOutput { reply, .. }) = msg_rx.recv().await else {
                panic!("the wait must register a matcher");
            };
            die_rx.await.expect("the test releases the actor");
            die_under_a_flood(&actor_svc, &mut msg_rx, "s1", Some(9), capacity * 4).await;
            drop(reply);
        });

        let waiter = park_wait(
            &svc,
            "s1",
            WaitCondition::OutputMatches {
                regex: "NEVER".into(),
            },
        )
        .await;
        assert!(!waiter.is_finished(), "the session is still live");
        die_tx.send(()).expect("the actor waits for its release");
        actor.await.expect("actor drains the matcher");

        let out = waiter.await.expect("join").expect("wait resolves");
        assert!(out.matched, "the lagged waiter must not time out");
        assert_eq!(out.condition, "exited");
        assert_eq!(out.exit_code, Some(9));
        assert!(
            svc.tombstone("s1").await.is_none(),
            "the graveyard evicted the target"
        );
        assert!(
            svc.sessions.lock().await.contains_key("s1"),
            "the live entry remains"
        );
    }

    /// THE-3646: the agent-state waits (`idle`/`blocked`/`done`) resolve as
    /// `exited` too when the dropped frames include the session's exit.
    #[tokio::test]
    async fn a_state_wait_resolves_when_the_feed_lags_past_the_exit_frame() {
        let capacity = 4;
        let (svc, rx) =
            service_with_feed_capacity(0, thegn_core::config::Config::default(), capacity);
        drop(rx);
        let svc = Arc::new(svc);
        let (msg_tx, mut msg_rx) = mpsc::channel(4);
        svc.sessions
            .lock()
            .await
            .insert("s1".into(), fake_live_entry(msg_tx, "s1"));
        // Answer the wait's up-front probe: busy, not idle yet.
        let actor = tokio::spawn(async move {
            let Some(SessionMsg::Probe { reply }) = msg_rx.recv().await else {
                panic!("the wait must probe first");
            };
            let _ = reply.send(ProbeReply {
                state: PaneAgentState::Working,
                ever_busy: true,
            });
            msg_rx
        });
        let waiter = park_wait(&svc, "s1", WaitCondition::Idle).await;
        let mut msg_rx = actor.await.expect("probe answered");
        assert!(!waiter.is_finished(), "the agent is still busy");
        die_under_a_flood(&svc, &mut msg_rx, "s1", Some(3), capacity * 4).await;

        let out = waiter.await.expect("join").expect("wait resolves");
        assert!(out.matched, "the lagged waiter must not time out");
        assert_eq!(out.condition, "exited");
        assert_eq!(out.exit_code, Some(3));
    }

    /// THE-3646: a lag that dropped the session's transition into the wanted
    /// state is caught by re-probing the still-live actor.
    #[tokio::test]
    async fn a_state_wait_reprobes_a_live_session_after_a_lag() {
        let capacity = 4;
        let (svc, rx) =
            service_with_feed_capacity(0, thegn_core::config::Config::default(), capacity);
        drop(rx);
        let svc = Arc::new(svc);
        let (msg_tx, mut msg_rx) = mpsc::channel(4);
        svc.sessions
            .lock()
            .await
            .insert("s1".into(), fake_live_entry(msg_tx, "s1"));
        // First probe: still working. Every later probe: finished its turn.
        tokio::spawn(async move {
            let mut first = true;
            while let Some(msg) = msg_rx.recv().await {
                if let SessionMsg::Probe { reply } = msg {
                    let state = if first {
                        PaneAgentState::Working
                    } else {
                        PaneAgentState::Idle
                    };
                    first = false;
                    let _ = reply.send(ProbeReply {
                        state,
                        ever_busy: true,
                    });
                }
            }
        });
        let waiter = park_wait(&svc, "s1", WaitCondition::Idle).await;
        assert!(!waiter.is_finished(), "the agent is still busy");
        // The fake actor transitions to idle and publishes that matching
        // activity frame before the rest of the burst overwrites it.
        svc.emit(EventFrame::Activity {
            json: serde_json::json!({
                "session": "s1",
                "worktree": null,
                "state": "idle",
                "activity": "active",
                "since_ms": 1,
                "seq": 1,
                "message": null,
                "error_active": false
            })
            .to_string(),
        });
        for _ in 0..capacity * 4 {
            svc.emit(EventFrame::Sessions);
        }

        let out = waiter.await.expect("join").expect("wait resolves");
        assert!(out.matched, "the lagged waiter must not time out");
        assert_eq!(out.condition, "idle");
        assert_eq!(out.exit_code, None);
    }

    /// An expired corpse is gone from the roster too — the graveyard's TTL is
    /// what stops a long-lived daemon accumulating stale rows.
    #[tokio::test]
    async fn an_expired_corpse_leaves_the_roster() {
        let (svc, _rx) = service(0);
        let buried = now_ms() - super::super::tombstone::TOMBSTONE_TTL_MS - 1;
        svc.tombs.lock().await.insert(
            "old".into(),
            super::super::tombstone::tests::tomb("old", Some(0)),
            buried,
        );
        let rows = svc.list_sessions().await.expect("roster");
        assert!(
            !rows.iter().any(|r| r.id == "old"),
            "expired rows are swept"
        );
    }

    // --- retroactive supervision coverage (THE-57) --------------------------
    // The substrate landed in d51ab92e; these lock the wait/tombstone contracts
    // the orchestration surface depends on, using injected corpses (no PTY).

    /// A dead session answers every activity condition uniformly as `exited`
    /// with its code — no supervisor ever blocks on a corpse, and the exit code
    /// is the answer it actually wanted.
    #[tokio::test]
    async fn every_wait_on_a_dead_session_resolves_to_its_exit_code() {
        for cond in [
            WaitCondition::Exited,
            WaitCondition::Idle,
            WaitCondition::Blocked,
            WaitCondition::Done,
        ] {
            let (svc, _rx) = service(0);
            svc.tombs.lock().await.insert(
                "gone".into(),
                super::super::tombstone::tests::tomb("gone", Some(5)),
                now_ms(),
            );
            let out = svc.wait("gone", cond.clone(), Some(1_000)).await.unwrap();
            assert!(
                out.matched,
                "a corpse never leaves a waiter hanging: {cond:?}"
            );
            assert_eq!(out.condition, "exited", "{cond:?}");
            assert_eq!(out.exit_code, Some(5), "the outcome survives: {cond:?}");
        }
    }

    /// The actor's exit frame can precede removal from the live table. A
    /// waiter that subscribes in that interval has already missed the frame,
    /// but the tombstone written before the broadcast makes the result
    /// available from the one live lookup's follow-up check.
    #[tokio::test]
    async fn wait_after_exit_broadcast_before_live_removal_keeps_the_exit_code() {
        let (svc, _rx) = service(0);
        let (msg_tx, _msg_rx) = mpsc::channel(1);
        svc.sessions
            .lock()
            .await
            .insert("s1".into(), shutdown_test_entry(msg_tx));
        svc.tombs.lock().await.insert(
            "s1".into(),
            super::super::tombstone::tests::tomb("s1", Some(17)),
            now_ms(),
        );
        svc.emit(EventFrame::SessionExit {
            session: "s1".into(),
            code: Some(17),
        });

        let out = svc
            .wait("s1", WaitCondition::Exited, Some(5_000))
            .await
            .unwrap();
        assert_eq!(out.condition, "exited");
        assert_eq!(out.exit_code, Some(17));
    }

    /// Teardown closes and drains the actor mailbox only after the tombstone
    /// is written. Even while the live entry is still visible, a rejected
    /// output-watch request therefore resolves with the known child status.
    #[tokio::test]
    async fn output_wait_after_mailbox_close_keeps_the_tombstone_exit_code() {
        let (svc, _rx) = service(0);
        let svc = Arc::new(svc);
        let (msg_tx, msg_rx) = mpsc::channel(1);
        svc.sessions
            .lock()
            .await
            .insert("s1".into(), shutdown_test_entry(msg_tx));
        drop(msg_rx);

        let waiter = tokio::spawn({
            let svc = Arc::clone(&svc);
            async move {
                svc.wait(
                    "s1",
                    WaitCondition::OutputMatches {
                        regex: "never-seen".into(),
                    },
                    Some(5_000),
                )
                .await
            }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        svc.tombs.lock().await.insert(
            "s1".into(),
            super::super::tombstone::tests::tomb("s1", Some(23)),
            now_ms(),
        );
        svc.emit(EventFrame::SessionExit {
            session: "s1".into(),
            code: Some(23),
        });

        let out = waiter.await.unwrap().unwrap();
        assert_eq!(out.condition, "exited");
        assert_eq!(out.exit_code, Some(23));
    }

    /// Shared-layout authority does not outlive its session (THE-3426): once a
    /// session leaves the live table, the next layout call drops its snapshot
    /// and every owner row — including one left by a client that disconnected
    /// without releasing — so a long-running daemon's maps stay bounded.
    #[tokio::test]
    async fn layout_authority_is_pruned_once_its_session_ends() {
        let (svc, _rx) = service(0);
        let ctx = thegn_svc::control::auth::AuthCtx::scoped_token(
            "pair-1",
            "remote client",
            thegn_core::control::ScopeSet::parse("write"),
        );
        for id in ["ended", "alive"] {
            let (msg_tx, _msg_rx) = mpsc::channel(1);
            svc.sessions
                .lock()
                .await
                .insert(id.into(), shutdown_test_entry(msg_tx));
            svc.admit_layout(&ctx, "client-a", id).await.expect("admit");
        }
        svc.shared_layouts.lock().unwrap().insert(
            "ended".into(),
            LayoutSnapshot {
                binding: thegn_core::shared_layout::LayoutBinding {
                    session_id: "ended".into(),
                    workspace: "/w".into(),
                    owner: "pair-1".into(),
                    epoch: "d0".into(),
                },
                sequence: 0,
                panes: vec!["ended".into()],
            },
        );
        // The session ends; its client never releases.
        svc.sessions.lock().await.remove("ended");

        let ended_read = svc.shared_layout_read(&ctx, "ended").await;
        assert!(
            matches!(
                &ended_read,
                Err(ControlError::FailedPrecondition(message)) if message.contains("expired")
            ),
            "an ended binding keeps its expired response: {ended_read:?}"
        );
        assert!(
            !svc.shared_layouts.lock().unwrap().contains_key("ended"),
            "the expired response does not retain the snapshot"
        );
        assert!(
            svc.layout_owners
                .lock()
                .unwrap()
                .keys()
                .all(|(session, _)| session != "ended"),
            "the expired response does not retain authority"
        );

        svc.admit_layout(&ctx, "client-b", "alive")
            .await
            .expect("admit on the live session");

        let owners = svc.layout_owners.lock().unwrap();
        assert!(
            owners.keys().all(|(session, _)| session == "alive"),
            "owner rows of an ended session are dropped: {owners:?}"
        );
        assert_eq!(owners.len(), 2, "the live session keeps both clients");
        assert!(
            !svc.shared_layouts.lock().unwrap().contains_key("ended"),
            "an ended session's snapshot is dropped"
        );
    }

    /// Releasing an older attach attempt cannot remove a same-pairing
    /// reconnect's layout admission.
    #[tokio::test]
    async fn stale_layout_admission_release_preserves_replacement() {
        let (svc, _rx) = service(0);
        let ctx = thegn_svc::control::auth::AuthCtx::scoped_token(
            "pair-1",
            "remote client",
            thegn_core::control::ScopeSet::parse("write"),
        );
        let (msg_tx, _msg_rx) = mpsc::channel(1);
        svc.sessions
            .lock()
            .await
            .insert("alive".into(), shutdown_test_entry(msg_tx));

        let old = svc.admit_layout(&ctx, "client", "alive").await.unwrap();
        let replacement = svc.admit_layout(&ctx, "client", "alive").await.unwrap();
        svc.release_layout(&ctx, "client", "alive", old);
        assert!(svc.layout_admitted(&ctx, "alive"));
        assert_eq!(
            svc.layout_admissions
                .lock()
                .unwrap()
                .get(&("alive".into(), "client".into())),
            Some(&replacement)
        );

        svc.release_layout(&ctx, "client", "alive", replacement);
        assert!(!svc.layout_admitted(&ctx, "alive"));
    }

    /// Hold the first layout map after the sweep has started. A registration
    /// racing that sweep must wait for the session-membership lock and then
    /// install fresh authority after cleanup, rather than being removed using
    /// the sweep's stale live-session snapshot.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn layout_sweep_serializes_with_concurrent_session_registration() {
        let (svc, _rx) = service(0);
        let svc = Arc::new(svc);
        let layouts = Arc::clone(&svc.shared_layouts);
        let (locked_tx, locked_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let lock_task = tokio::task::spawn_blocking(move || {
            let _guard = layouts.lock().unwrap();
            locked_tx.send(()).expect("report layout-map lock acquired");
            release_rx.recv().expect("release layout-map lock");
        });
        locked_rx.await.expect("layout-map lock is held");

        let sweep_svc = Arc::clone(&svc);
        let sweep = tokio::spawn(async move { sweep_svc.sweep_ended_layouts("ended").await });
        tokio::task::yield_now().await;

        let registration_svc = Arc::clone(&svc);
        let (started_tx, started_rx) = oneshot::channel();
        let registration = tokio::spawn(async move {
            started_tx.send(()).expect("report registration start");
            let (msg_tx, _msg_rx) = mpsc::channel(1);
            registration_svc
                .sessions
                .lock()
                .await
                .insert("fresh".into(), shutdown_test_entry(msg_tx));
            registration_svc
                .layout_owners
                .lock()
                .unwrap()
                .insert(("fresh".into(), "client".into()), "pair".into());
            registration_svc.shared_layouts.lock().unwrap().insert(
                "fresh".into(),
                LayoutSnapshot {
                    binding: thegn_core::shared_layout::LayoutBinding {
                        session_id: "fresh".into(),
                        workspace: "/w".into(),
                        owner: "pair".into(),
                        epoch: "d0".into(),
                    },
                    sequence: 0,
                    panes: vec!["fresh".into()],
                },
            );
        });
        started_rx.await.expect("registration task started");
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        release_tx.send(()).expect("release layout-map lock");
        lock_task.await.expect("layout-map lock task completes");
        sweep.await.expect("sweep completes");
        registration.await.expect("registration completes");

        assert!(svc.sessions.lock().await.contains_key("fresh"));
        assert!(
            svc.layout_owners
                .lock()
                .unwrap()
                .contains_key(&("fresh".into(), "client".into()))
        );
        assert!(svc.shared_layouts.lock().unwrap().contains_key("fresh"));
    }

    /// A session that exits while a wait is being resolved still answers
    /// `exited` with its code (THE-3426). The interleave is forced with the
    /// session-table lock on the current-thread runtime: the waiter's lookup
    /// sees the live session, and the teardown (remove from the table, bury the
    /// tombstone, drop the mailbox, emit the exit) lands before the waiter can
    /// read the table again. A second lookup there answered 404 / Conflict.
    #[tokio::test]
    async fn a_wait_racing_the_session_teardown_still_answers_exited() {
        for cond in [
            WaitCondition::Exited,
            WaitCondition::Idle,
            WaitCondition::Blocked,
            WaitCondition::Done,
            WaitCondition::OutputMatches {
                regex: "NEVER".into(),
            },
        ] {
            let (svc, _rx) = service(0);
            let svc = Arc::new(svc);
            let (msg_tx, msg_rx) = mpsc::channel(4);
            svc.sessions
                .lock()
                .await
                .insert("s1".into(), shutdown_test_entry(msg_tx));

            let table = Arc::clone(&svc.sessions);
            let held = table.lock().await;
            let waiter = tokio::spawn({
                let svc = Arc::clone(&svc);
                let cond = cond.clone();
                async move { svc.wait("s1", cond, Some(5_000)).await }
            });
            // Let the waiter subscribe and queue on the table lock.
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            drop(held);
            // FIFO: the waiter's lookup runs first, then this teardown.
            let mut guard = table.lock().await;
            guard.remove("s1");
            svc.tombs.lock().await.insert(
                "s1".into(),
                super::super::tombstone::tests::tomb("s1", Some(7)),
                now_ms(),
            );
            drop(msg_rx);
            svc.emit(EventFrame::SessionExit {
                session: "s1".into(),
                code: Some(7),
            });
            drop(guard);

            let out = waiter
                .await
                .unwrap()
                .unwrap_or_else(|e| panic!("a closed session still answers {cond:?}: {e:?}"));
            assert!(out.matched, "{cond:?}");
            assert_eq!(out.condition, "exited", "{cond:?}");
            assert_eq!(out.exit_code, Some(7), "the outcome survives: {cond:?}");
        }
    }

    /// An `OutputMatches` wait that lands after the session died still sees the
    /// pattern in the corpse's retained scrollback — "exited" would be a lie
    /// when the line the caller wanted is right there in the tail.
    #[tokio::test]
    async fn a_matcher_wait_on_a_dead_session_scans_the_retained_tail() {
        let (svc, _rx) = service(0);
        // `tomb()` seeds the tail with "one"/"two".
        svc.tombs.lock().await.insert(
            "dead".into(),
            super::super::tombstone::tests::tomb("dead", Some(0)),
            now_ms(),
        );
        // A pattern present in the tail matches (not "exited").
        let hit = svc
            .wait(
                "dead",
                WaitCondition::OutputMatches {
                    regex: "two".into(),
                },
                Some(1_000),
            )
            .await
            .unwrap();
        assert!(hit.matched);
        assert_eq!(hit.condition, "output_matches");
        // A pattern absent from the tail falls back to the exit outcome.
        let miss = svc
            .wait(
                "dead",
                WaitCondition::OutputMatches {
                    regex: "NEVER".into(),
                },
                Some(1_000),
            )
            .await
            .unwrap();
        assert_eq!(miss.condition, "exited");
        assert_eq!(miss.exit_code, Some(0));
    }

    #[tokio::test]
    async fn session_facts_reports_worktree_and_agent_for_live_agent_session() {
        let (svc, _rx) = service(0);
        let (msg_tx, _msg_rx) = mpsc::channel(4);
        let mut entry = shutdown_test_entry(msg_tx);
        entry.meta.worktree = Some("/wt/a".into());
        entry.meta.program = "claude".into();
        svc.sessions.lock().await.insert("s1".into(), entry);

        let facts = svc.session_facts("s1").await.unwrap();
        assert_eq!(
            facts,
            SessionFacts {
                worktree: Some("/wt/a".into()),
                is_agent_pane: true,
                live: true,
            }
        );
    }

    #[tokio::test]
    async fn session_facts_reports_non_agent_for_shell() {
        let (svc, _rx) = service(0);
        let (msg_tx, _msg_rx) = mpsc::channel(4);
        let mut entry = shutdown_test_entry(msg_tx);
        entry.meta.worktree = Some("/wt/shell".into());
        entry.meta.program = "bash".into();
        svc.sessions.lock().await.insert("s1".into(), entry);

        let facts = svc.session_facts("s1").await.unwrap();
        assert_eq!(facts.worktree.as_deref(), Some("/wt/shell"));
        assert!(!facts.is_agent_pane);
        assert!(facts.live);
    }

    #[tokio::test]
    async fn session_facts_reads_tombstone_after_exit() {
        let (svc, _rx) = service(0);
        let mut tomb = super::super::tombstone::tests::tomb("t1", Some(0));
        tomb.exited_at_ms = now_ms();
        svc.tombs.lock().await.insert("t1".into(), tomb, now_ms());

        let facts = svc.session_facts("t1").await.unwrap();
        assert_eq!(facts.worktree.as_deref(), Some("/wt/a"));
        assert!(facts.is_agent_pane);
        assert!(!facts.live);
    }

    #[tokio::test]
    async fn session_facts_unknown_session_is_not_found() {
        let (svc, _rx) = service(0);
        let facts_error = svc.session_facts("nope").await.unwrap_err();
        let snapshot_error = svc.snapshot("nope").await.unwrap_err();
        assert!(matches!(&facts_error, ControlError::NotFound(_)));
        assert_eq!(facts_error.to_string(), snapshot_error.to_string());
    }

    /// `snapshot` on a corpse serves its final screen rather than 404ing — the
    /// late-poller-reads-the-corpse contract.
    #[tokio::test]
    async fn snapshot_reads_a_dead_sessions_final_screen() {
        let (svc, _rx) = service(0);
        svc.tombs.lock().await.insert(
            "corpse".into(),
            super::super::tombstone::tests::tomb("corpse", Some(0)),
            now_ms(),
        );
        let frame = svc.snapshot("corpse").await.expect("the corpse answers");
        match frame {
            EventFrame::PaneSnapshot { bytes, .. } => assert_eq!(bytes, b"final"),
            other => panic!("expected the final screen, got {other:?}"),
        }
        // An id that never existed is still a genuine not-found.
        assert!(matches!(
            svc.snapshot("nobody").await,
            Err(ControlError::NotFound(_))
        ));
    }

    /// A caller can hold the live sender after teardown has published its
    /// tombstone but before the live table entry is removed. Failed sends in
    /// that overlap still resolve as the exited session.
    #[tokio::test]
    async fn closed_live_sender_uses_retained_tombstone_for_snapshot_and_attach() {
        let (svc, _rx) = service(0);
        let (msg_tx, msg_rx) = mpsc::channel(1);
        drop(msg_rx);
        svc.sessions
            .lock()
            .await
            .insert("s1".into(), shutdown_test_entry(msg_tx));
        svc.tombs.lock().await.insert(
            "s1".into(),
            super::super::tombstone::tests::tomb("s1", Some(17)),
            now_ms(),
        );

        let frame = svc
            .snapshot("s1")
            .await
            .expect("closed sender falls back to the final screen");
        match frame {
            EventFrame::PaneSnapshot { bytes, .. } => assert_eq!(bytes, b"final"),
            other => panic!("expected the final screen, got {other:?}"),
        }
        assert!(matches!(
            svc.attach("client", "s1", AttachKind::Interactive, 24, 80, false)
                .await,
            Err(ControlError::Conflict(message)) if message.contains("exited")
        ));
    }

    /// The `idle` condition requires the session to have been busy at least
    /// once: a just-spawned agent that has done nothing is *not* "done", so a
    /// `wait --until idle` on it must not return instantly.
    #[test]
    fn idle_wait_requires_ever_busy_but_done_and_blocked_are_level_triggered() {
        use thegn_core::attention::PaneAgentState as S;
        let fresh_idle = ProbeReply {
            state: S::Idle,
            ever_busy: false,
        };
        let worked_then_idle = ProbeReply {
            state: S::Idle,
            ever_busy: true,
        };
        // Idle is "not working, and it has worked" — a fresh spawn fails it.
        assert!(!satisfied(&fresh_idle, S::Idle));
        assert!(satisfied(&worked_then_idle, S::Idle));
        // Done satisfies an idle wait too (finished ⇒ not working).
        assert!(satisfied(
            &ProbeReply {
                state: S::Done,
                ever_busy: true
            },
            S::Idle
        ));
        // Blocked/Done are exact level checks, no ever-busy gate.
        assert!(satisfied(
            &ProbeReply {
                state: S::Blocked,
                ever_busy: false
            },
            S::Blocked
        ));
    }

    /// The dispatch roster round-trips through the control plane: put appends a
    /// typed row, set_status advances it (and 404s an unknown id), list reads
    /// it back newest-first — the ledger a supervisor resumes from.
    #[tokio::test]
    async fn dispatch_roster_put_list_and_set_status_round_trip() {
        use thegn_core::issue::AgentDispatchStatus as St;
        let (svc, _rx) = service(0);
        let (_dir, wt) = git_worktree();
        assert!(
            svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
                .await
                .unwrap()
                .dispatches
                .is_empty()
        );
        let row = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:A-1".into(),
                worktree_path: wt.to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(row.status, St::Queued, "a fresh dispatch starts queued");
        assert_eq!(
            (row.stage.as_deref(), row.parent_id),
            (None, None),
            "a plain dispatch carries no pipeline columns"
        );

        // The v56 pipeline columns ride `put` (no second verb) and come back on
        // the row.
        let child = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:A-1".into(),
                worktree_path: wt.to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                stage: Some("code".into()),
                parent_id: Some(row.id),
                session_id: Some("sess-code-1".into()),
                artifact_path: Some(".thegn/pipeline/architect/1.md".into()),
                lead: None,
            })
            .await
            .unwrap();
        assert_eq!(child.stage.as_deref(), Some("code"));
        assert_eq!(child.parent_id, Some(row.id));
        assert_eq!(child.session_id.as_deref(), Some("sess-code-1"));
        assert_eq!(
            child.artifact_path.as_deref(),
            Some(".thegn/pipeline/architect/1.md")
        );
        svc.dispatch_set_status(child.id, St::Running)
            .await
            .unwrap();
        svc.dispatch_set_status(child.id, St::Failed).await.unwrap();
        assert!(matches!(
            svc.dispatch_set_status(child.id, St::Running).await,
            Err(ControlError::FailedPrecondition(_))
        ));
        assert_eq!(
            svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
                .await
                .unwrap()
                .dispatches
                .into_iter()
                .find(|dispatch| dispatch.id == child.id)
                .unwrap()
                .status,
            St::Failed,
            "a rejected terminal resurrection leaves the row unchanged"
        );
        assert!(matches!(
            svc.dispatch_set_status(row.id, St::Unknown).await,
            Err(ControlError::InvalidArgument(_))
        ));
        assert_eq!(
            svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
                .await
                .unwrap()
                .dispatches
                .into_iter()
                .find(|dispatch| dispatch.id == row.id)
                .unwrap()
                .status,
            St::Queued,
            "unknown is rejected without modifying the row"
        );
        svc.dispatch_set_status(row.id, St::Running).await.unwrap();
        let rows = svc
            .dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
            .await
            .unwrap()
            .dispatches;
        assert_eq!(rows.len(), 2);
        // Newest first (id DESC breaks the same-millisecond tie).
        assert_eq!(rows[0].id, child.id);
        assert_eq!(rows[0].status, St::Failed);
        assert_eq!(rows[1].status, St::Running);
        // Advancing a non-existent row is a clean error, not a silent no-op.
        assert!(matches!(
            svc.dispatch_set_status(9999, St::Done).await,
            Err(ControlError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn dispatch_set_status_bound_row_maps_lease_refusal_to_failed_precondition() {
        use thegn_core::db::LeadProof;
        use thegn_core::issue::{AgentDispatchStatus as St, NewDispatch};

        let (svc, _rx) = service(0);
        let row_id = svc
            .with_db(|db| {
                db.acquire_pipeline_lease("repo:linear:A-1", "lead-a", 300)?
                    .map_err(anyhow::Error::msg)?;
                db.claim_dispatch_admitted_led(
                    NewDispatch::new("linear:A-1", "/wt/a", "coder"),
                    20,
                    None,
                    None,
                    None,
                    LeadProof::Lease {
                        name: "repo:linear:A-1",
                        owner: "lead-a",
                    },
                )?
                .map_err(|decision| anyhow::anyhow!("unexpected admission refusal: {decision:?}"))
            })
            .await
            .unwrap();

        assert!(matches!(
            svc.dispatch_set_status(row_id, St::Running).await,
            Err(ControlError::FailedPrecondition(_))
        ));
    }

    #[tokio::test]
    async fn dispatch_set_status_done_checks_the_lease_before_the_gate() {
        use thegn_core::db::LeadProof;
        use thegn_core::issue::{AgentDispatchStatus as St, NewDispatch};
        use thegn_core::store::NotificationStore;

        let (svc, _rx) = service(0);
        let row_id = svc
            .with_db(|db| {
                db.acquire_pipeline_lease("repo:linear:A-1", "lead-a", 300)?
                    .map_err(anyhow::Error::msg)?;
                let row_id = db
                    .claim_dispatch_admitted_led(
                        NewDispatch::new("linear:A-1", "/wt/a", "coder"),
                        20,
                        None,
                        None,
                        None,
                        LeadProof::Lease {
                            name: "repo:linear:A-1",
                            owner: "lead-a",
                        },
                    )?
                    .map_err(|decision| {
                        anyhow::anyhow!("unexpected admission refusal: {decision:?}")
                    })?;
                db.update_dispatch_status(row_id, St::Spawning)?;
                Ok(row_id)
            })
            .await
            .unwrap();

        assert!(matches!(
            svc.dispatch_set_status(row_id, St::Done).await,
            Err(ControlError::FailedPrecondition(message))
                if !message.starts_with("missing_evidence")
        ));
        let stored = svc
            .dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
            .await
            .unwrap()
            .dispatches
            .into_iter()
            .find(|dispatch| dispatch.id == row_id)
            .unwrap();
        assert_eq!(stored.status, St::Spawning);
    }

    async fn leased_issue(svc: &DaemonService) -> thegn_svc::control::DispatchLeadReq {
        let generation = svc
            .with_db(|db| {
                db.acquire_pipeline_lease_fenced("repo:linear:A-1", "lead-a", 300)?
                    .map_err(anyhow::Error::msg)
            })
            .await
            .unwrap();
        thegn_svc::control::DispatchLeadReq {
            lease: "repo:linear:A-1".into(),
            owner: "lead-a".into(),
            lease_gen: Some(generation),
        }
    }

    #[tokio::test]
    async fn dispatch_control_lead_put_binds_the_row_to_the_held_lease() {
        let (svc, _rx) = service(0);
        let (_dir, wt) = git_worktree();
        let lead = leased_issue(&svc).await;
        let row = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:A-1".into(),
                worktree_path: wt.to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                lead: Some(lead),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(row.status, thegn_core::issue::AgentDispatchStatus::Queued);
        assert!(matches!(
            svc.dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:A-1".into(),
                worktree_path: wt.to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                ..Default::default()
            })
            .await,
            Err(ControlError::FailedPrecondition(_))
        ));
        assert_eq!(
            svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
                .await
                .unwrap()
                .dispatches
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn dispatch_control_lead_put_stale_generation_is_failed_precondition() {
        let (svc, _rx) = service(0);
        let (_dir, wt) = git_worktree();
        let mut lead = leased_issue(&svc).await;
        lead.lease_gen = lead.lease_gen.map(|generation| generation + 1000);
        let result = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:A-1".into(),
                worktree_path: wt.to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                lead: Some(lead),
                ..Default::default()
            })
            .await;
        assert!(matches!(
            result,
            Err(ControlError::FailedPrecondition(message)) if message.contains("stale")
        ));
        assert!(
            svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
                .await
                .unwrap()
                .dispatches
                .is_empty()
        );
    }

    #[tokio::test]
    async fn dispatch_control_lead_put_by_a_non_holder_is_failed_precondition() {
        let (svc, _rx) = service(0);
        let (_dir, wt) = git_worktree();
        let mut lead = leased_issue(&svc).await;
        lead.owner = "lead-b".into();
        let result = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:A-1".into(),
                worktree_path: wt.to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                lead: Some(lead),
                ..Default::default()
            })
            .await;
        assert!(matches!(result, Err(ControlError::FailedPrecondition(_))));
        assert!(
            svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
                .await
                .unwrap()
                .dispatches
                .is_empty()
        );
    }

    #[tokio::test]
    async fn dispatch_control_lead_put_with_an_empty_lease_is_invalid_argument() {
        let (svc, _rx) = service(0);
        let (_dir, wt) = git_worktree();
        let mut lead = leased_issue(&svc).await;
        lead.lease.clear();
        let result = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:A-1".into(),
                worktree_path: wt.to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                lead: Some(lead),
                ..Default::default()
            })
            .await;
        assert!(matches!(result, Err(ControlError::InvalidArgument(_))));
        assert!(
            svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
                .await
                .unwrap()
                .dispatches
                .is_empty()
        );
    }

    #[tokio::test]
    async fn dispatch_control_lead_set_status_presents_the_proof() {
        use thegn_core::issue::AgentDispatchStatus as St;

        let (svc, _rx) = service(0);
        let (_dir, wt) = git_worktree();
        let lead = leased_issue(&svc).await;
        let row = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:A-1".into(),
                worktree_path: wt.to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                lead: Some(lead.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(matches!(
            svc.dispatch_set_status(row.id, St::Running).await,
            Err(ControlError::FailedPrecondition(_))
        ));
        let mut stale = lead.clone();
        stale.lease_gen = stale.lease_gen.map(|generation| generation + 1000);
        assert!(matches!(
            svc.dispatch_set_status_led(row.id, St::Running, stale)
                .await,
            Err(ControlError::FailedPrecondition(_))
        ));
        let mut other_holder = lead.clone();
        other_holder.owner = "lead-b".into();
        assert!(matches!(
            svc.dispatch_set_status_led(row.id, St::Running, other_holder)
                .await,
            Err(ControlError::FailedPrecondition(_))
        ));
        svc.dispatch_set_status_led(row.id, St::Running, lead)
            .await
            .unwrap();
        let row_id = row.id;
        let updated = svc
            .with_db(move |db| {
                use thegn_core::store::NotificationStore;
                db.get_dispatch(row_id)?
                    .ok_or_else(|| anyhow::anyhow!("dispatch vanished"))
            })
            .await
            .unwrap();
        assert_eq!(updated.status, St::Running);
    }

    /// An envelope executed by the push inbox is an ADMITTED caller (one
    /// capability at its scope), never the local owner; the owner's own
    /// in-process handle (`dispatch_owner`) still is.
    #[tokio::test]
    async fn an_envelope_executed_by_the_inbox_is_admitted_not_the_owner() {
        use thegn_core::control::Scope;
        let (svc, _rx) = service(0);
        let state = dispatch_put_http_state(Arc::new(svc));
        let acc = thegn_core::push_inbox::Accepted {
            id: "1".into(),
            cap: "me".into(),
            params: serde_json::json!({}),
            scope: Scope::Read,
        };
        let (status, body) = crate::daemon::inbox::execute_admitted(&state, &acc)
            .await
            .unwrap();
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["scopes"], "read", "{body}");
        assert!(
            body["label"].as_str().unwrap().starts_with("push inbox"),
            "{body}"
        );
        let (status, owner) =
            thegn_svc::control::http::dispatch_owner(state.clone(), "me", "GET", "/v1/me", None)
                .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{owner}");
        assert!(
            owner["scopes"].as_str().unwrap().contains("admin"),
            "the owner's handle is local admin: {owner}"
        );
        // An unknown capability is a build error, never a dispatch.
        let unknown = thegn_core::push_inbox::Accepted {
            cap: "no.such.capability".into(),
            ..acc
        };
        assert!(
            crate::daemon::inbox::execute_admitted(&state, &unknown)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn dispatch_control_lead_http_status_body_accepts_the_lead_object() {
        let (svc, _rx) = service(0);
        let svc = Arc::new(svc);
        let (_dir, wt) = git_worktree();
        let lead = leased_issue(&svc).await;
        let (put_status, put_body) = thegn_svc::control::http::dispatch_local(
            dispatch_put_http_state(svc.clone()),
            "dispatches.put",
            "POST",
            "/v1/dispatches",
            Some(serde_json::json!({
                "issue_id": "linear:A-1",
                "worktree_path": wt.to_string_lossy(),
                "agent_name": "claude",
                "lead": {
                    "lease": lead.lease,
                    "owner": lead.owner,
                    "lease_gen": lead.lease_gen
                }
            })),
        )
        .await;
        assert_eq!(put_status, axum::http::StatusCode::OK, "{put_body}");
        let id = put_body["id"].as_i64().unwrap();
        let (without_proof, _) = thegn_svc::control::http::dispatch_local(
            dispatch_put_http_state(svc.clone()),
            "dispatches.set_status",
            "POST",
            &format!("/v1/dispatches/{id}/status"),
            Some(serde_json::json!({"status": "running"})),
        )
        .await;
        assert_eq!(without_proof, axum::http::StatusCode::PRECONDITION_FAILED);
        let (with_proof, body) = thegn_svc::control::http::dispatch_local(
            dispatch_put_http_state(svc),
            "dispatches.set_status",
            "POST",
            &format!("/v1/dispatches/{id}/status"),
            Some(serde_json::json!({
                "status": "running",
                "lead": {
                    "lease": lead.lease,
                    "owner": lead.owner,
                    "lease_gen": lead.lease_gen
                }
            })),
        )
        .await;
        assert_eq!(with_proof, axum::http::StatusCode::OK, "{body}");
    }

    #[test]
    fn dispatch_control_lead_wire_shape_is_additive() {
        use thegn_core::db::LeadProof;
        use thegn_svc::control::{DispatchLeadReq, DispatchPutReq};

        let legacy: DispatchPutReq = serde_json::from_value(serde_json::json!({
            "issue_id": "i",
            "worktree_path": "w",
            "agent_name": "a"
        }))
        .unwrap();
        assert!(legacy.lead.is_none());
        assert!(
            serde_json::to_value(DispatchPutReq::default())
                .unwrap()
                .get("lead")
                .is_none()
        );
        let unfenced = DispatchLeadReq {
            lease: "repo:issue".into(),
            owner: "lead".into(),
            lease_gen: None,
        };
        assert!(
            serde_json::to_value(&unfenced)
                .unwrap()
                .get("lease_gen")
                .is_none()
        );
        assert!(matches!(unfenced.proof(), LeadProof::Lease { .. }));
        let fenced = DispatchLeadReq {
            lease_gen: Some(3),
            ..unfenced
        };
        assert!(matches!(
            fenced.proof(),
            LeadProof::Fenced { generation: 3, .. }
        ));
    }

    #[tokio::test]
    async fn dispatch_set_status_door_matches_the_transition_table_for_every_pair() {
        use thegn_core::issue::AgentDispatchStatus as St;

        let (mut svc, _rx) = service(0);
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("dispatch-door.sqlite");
        svc.db = Arc::new(Mutex::new(Db::open_at(&db_path).unwrap()));
        let stored = [
            St::Queued,
            St::Spawning,
            St::Running,
            St::WaitingHuman,
            St::PrOpen,
            St::Merged,
            St::Abandoned,
            St::Done,
            St::Failed,
            St::Unknown,
        ];
        let targets = stored;
        let mut pair: usize = 0;

        for (index, from) in stored.iter().copied().enumerate() {
            for to in targets {
                let pair_index = pair;
                pair += 1;
                let db_path = db_path.clone();
                let id = svc
                    .with_db(move |db| {
                        use thegn_core::store::NotificationStore;

                        let issue_id = format!("linear:DOOR-{index}-{pair_index}");
                        let worktree_path = format!("/wt/door-{index}-{pair_index}");
                        let id = db.put_agent_dispatch(thegn_core::issue::NewDispatch::new(
                            &issue_id,
                            &worktree_path,
                            "claude",
                        ))?;
                        if from == St::Unknown {
                            rusqlite::Connection::open(db_path)?.execute(
                                "UPDATE agent_dispatches SET status='zombie' WHERE id=?1",
                                [id],
                            )?;
                        } else {
                            db.update_dispatch_status(id, from)?;
                        }
                        Ok(id)
                    })
                    .await
                    .unwrap();

                let result = svc.dispatch_set_status(id, to).await;
                let allowed = thegn_core::db::set_status_transition_allowed(from, to);
                let outcome_matches = if to == St::Unknown {
                    matches!(&result, Err(ControlError::InvalidArgument(_)))
                } else if allowed && !(from == St::Spawning && to == St::Done) {
                    result.is_ok()
                } else {
                    matches!(&result, Err(ControlError::FailedPrecondition(_)))
                };
                assert!(
                    outcome_matches,
                    "{} -> {}: {result:?}",
                    from.as_str(),
                    to.as_str()
                );

                let actual_status = svc
                    .dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
                    .await
                    .unwrap()
                    .dispatches
                    .into_iter()
                    .find(|row| row.id == id)
                    .unwrap()
                    .status;
                let expected_status = if result.is_ok() { to } else { from };
                assert_eq!(
                    actual_status,
                    expected_status,
                    "{} -> {}: refusal must leave the stored row unchanged",
                    from.as_str(),
                    to.as_str()
                );
            }
        }

        assert!(matches!(
            svc.dispatch_set_status(9_999_999, St::Running).await,
            Err(ControlError::NotFound(_))
        ));

        let codes = [
            ControlError::NotFound(String::new()).code(),
            ControlError::InvalidArgument(String::new()).code(),
            ControlError::FailedPrecondition(String::new()).code(),
            ControlError::Conflict(String::new()).code(),
        ];
        assert!(
            codes
                .iter()
                .enumerate()
                .all(|(index, code)| !codes[..index].contains(code))
        );
    }

    #[tokio::test]
    async fn dispatch_put_refuses_a_missing_parent_without_a_row() {
        let (svc, _rx) = service(0);
        let (_dir, wt) = git_worktree();
        let result = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:A-1".into(),
                worktree_path: wt.to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                parent_id: Some(4242),
                ..Default::default()
            })
            .await;
        assert!(matches!(
            result,
            Err(ControlError::FailedPrecondition(message)) if message.contains("4242")
        ));
        assert!(
            svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
                .await
                .unwrap()
                .dispatches
                .is_empty()
        );
    }

    #[tokio::test]
    async fn dispatch_put_refuses_a_cross_issue_parent() {
        let (svc, _rx) = service(0);
        let (_dir_a, wt_a) = git_worktree();
        let (_dir_b, wt_b) = git_worktree();
        let parent = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:A-1".into(),
                worktree_path: wt_a.to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let result = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:B-2".into(),
                worktree_path: wt_b.to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                parent_id: Some(parent.id),
                ..Default::default()
            })
            .await;
        assert!(matches!(
            result,
            Err(ControlError::FailedPrecondition(message)) if message.contains("another issue")
        ));
        assert_eq!(
            svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
                .await
                .unwrap()
                .dispatches
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn dispatch_put_refuses_a_later_stage_parent() {
        let mut config = thegn_core::config::Config::default();
        config.pipeline.stages = vec![
            thegn_core::config_pipeline::PipelineStage {
                name: "code".into(),
                ..Default::default()
            },
            thegn_core::config_pipeline::PipelineStage {
                name: "review".into(),
                ..Default::default()
            },
        ];
        let (svc, _rx) = service_with_config(0, config);
        let (_dir_parent, parent_wt) = git_worktree();
        let (_dir_child, child_wt) = git_worktree();
        let parent = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:A-1".into(),
                worktree_path: parent_wt.to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                stage: Some("review".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        let result = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:A-1".into(),
                worktree_path: child_wt.to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                stage: Some("code".into()),
                parent_id: Some(parent.id),
                ..Default::default()
            })
            .await;
        assert!(matches!(
            result,
            Err(ControlError::FailedPrecondition(message))
                if message == format!(
                    "parent dispatch {} is from stage review, later than stage code",
                    parent.id
                )
        ));
        assert_eq!(
            svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
                .await
                .unwrap()
                .dispatches
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn dispatch_put_refuses_terminal_controls_as_invalid_argument() {
        let (svc, _rx) = service(0);
        let result = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:A-1\x1b[2J".into(),
                worktree_path: "/wt/a".into(),
                agent_name: "claude".into(),
                ..Default::default()
            })
            .await;
        assert!(matches!(result, Err(ControlError::InvalidArgument(_))));
        let path_result = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:A-1".into(),
                worktree_path: "/wt/a\x1b[2J".into(),
                agent_name: "claude".into(),
                ..Default::default()
            })
            .await;
        assert!(matches!(
            path_result,
            Err(ControlError::InvalidArgument(message)) if !message.contains('\x1b')
        ));
        assert!(
            svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
                .await
                .unwrap()
                .dispatches
                .is_empty()
        );
    }

    #[tokio::test]
    async fn dispatches_list_pages_the_roster_newest_first() {
        use std::collections::HashSet;

        let (svc, _rx) = service(0);
        let (_dir, wt) = git_worktree();
        let mut inserted = Vec::new();
        for index in 1..=5 {
            inserted.push(
                svc.dispatch_put(thegn_svc::control::DispatchPutReq {
                    issue_id: format!("linear:P-{index}"),
                    worktree_path: wt.to_string_lossy().into_owned(),
                    agent_name: "claude".into(),
                    ..Default::default()
                })
                .await
                .unwrap(),
            );
        }

        let first = svc.dispatches_list(None, 2).await.unwrap();
        assert_eq!(first.dispatches.len(), 2);
        assert_eq!(first.dispatches[0].id, inserted[4].id);
        assert_eq!(first.dispatches[1].id, inserted[3].id);
        assert!(first.truncated);
        assert_eq!(first.next_before, Some(first.dispatches[1].id));

        let second = svc.dispatches_list(first.next_before, 2).await.unwrap();
        assert_eq!(second.dispatches.len(), 2);
        assert!(second.truncated);
        assert_eq!(second.next_before, Some(second.dispatches[1].id));

        let third = svc.dispatches_list(second.next_before, 2).await.unwrap();
        assert_eq!(third.dispatches.len(), 1);
        assert!(!third.truncated);
        assert_eq!(third.next_before, None);

        let walked_ids: Vec<_> = first
            .dispatches
            .iter()
            .chain(&second.dispatches)
            .chain(&third.dispatches)
            .map(|row| row.id)
            .collect();
        let complete = svc
            .dispatches_list(None, Db::ROSTER_ACTIVE_LIMIT)
            .await
            .unwrap();
        let complete_ids: Vec<_> = complete.dispatches.iter().map(|row| row.id).collect();
        assert_eq!(walked_ids, complete_ids);
        assert_eq!(walked_ids.iter().copied().collect::<HashSet<_>>().len(), 5);
    }

    #[tokio::test]
    async fn dispatches_list_refuses_an_unknown_cursor_and_a_bad_limit() {
        let (svc, _rx) = service(0);
        assert!(matches!(
            svc.dispatches_list(Some(9_999), 2).await,
            Err(ControlError::NotFound(_))
        ));
        assert!(matches!(
            svc.dispatches_list(None, 0).await,
            Err(ControlError::InvalidArgument(_))
        ));
        assert!(matches!(
            svc.dispatches_list(None, 4097).await,
            Err(ControlError::InvalidArgument(_))
        ));
    }

    #[tokio::test]
    async fn dispatch_put_assigns_the_canonical_artifact_to_a_stage_row() {
        let (svc, _rx) = service(0);
        let (_dir, wt) = git_worktree();
        let row = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:A-1".into(),
                worktree_path: wt.to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                stage: Some("code".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            row.artifact_path.as_deref(),
            Some(thegn_core::pipeline_run::artifact_path("linear:A-1", "code", row.id).as_str())
        );
    }

    #[tokio::test]
    async fn dispatch_set_status_done_refuses_a_stage_row_without_a_published_artifact() {
        use thegn_core::issue::AgentDispatchStatus as St;

        let _state = isolated_state();
        let (svc, _rx) = service(0);
        let (_dir, wt) = git_worktree();
        let row = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:A-1".into(),
                worktree_path: wt.to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                stage: Some("code".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        svc.with_db(move |db| {
            use thegn_core::store::NotificationStore;
            db.update_dispatch_status(row.id, St::Spawning)
        })
        .await
        .unwrap();

        let result = svc.dispatch_set_status(row.id, St::Done).await;
        assert!(matches!(
            result,
            Err(ControlError::FailedPrecondition(message))
                if message.contains("missing_evidence")
                    && message.contains("unpublished reservation")
        ));
        let stored = svc
            .dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
            .await
            .unwrap()
            .dispatches
            .into_iter()
            .find(|dispatch| dispatch.id == row.id)
            .unwrap();
        assert_eq!(stored.status, St::Spawning);
    }

    #[tokio::test]
    async fn dispatch_set_status_done_refuses_a_bound_stage_row_with_no_report_or_attestation() {
        use thegn_core::issue::AgentDispatchStatus as St;

        let _state = isolated_state();
        let (svc, _rx) = service(0);
        let (_dir, wt) = git_worktree();
        let row = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:A-1".into(),
                worktree_path: wt.to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                stage: Some("code".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        svc.with_db(move |db| {
            use thegn_core::store::NotificationStore;
            assert!(db.bind_dispatch_session(row.id, "sess-x")?);
            db.update_dispatch_status(row.id, St::Running)
        })
        .await
        .unwrap();

        let result = svc.dispatch_set_status(row.id, St::Done).await;
        assert!(matches!(
            result,
            Err(ControlError::FailedPrecondition(message))
                if message.contains("missing_evidence")
        ));
        let stored = svc
            .dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
            .await
            .unwrap()
            .dispatches
            .into_iter()
            .find(|dispatch| dispatch.id == row.id)
            .unwrap();
        assert_eq!(stored.status, St::Running);
    }

    #[tokio::test]
    async fn dispatch_set_status_done_still_completes_a_plain_dispatch() {
        use thegn_core::issue::AgentDispatchStatus as St;

        let _state = isolated_state();
        let (svc, _rx) = service(0);
        let (_dir, wt) = git_worktree();
        let row = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:A-1".into(),
                worktree_path: wt.to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        svc.dispatch_set_status(row.id, St::Running).await.unwrap();
        svc.dispatch_set_status(row.id, St::Done).await.unwrap();
        let stored = svc
            .dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
            .await
            .unwrap()
            .dispatches
            .into_iter()
            .find(|dispatch| dispatch.id == row.id)
            .unwrap();
        assert_eq!(stored.status, St::Done);
    }

    #[test]
    fn dispatch_status_error_maps_done_gate_refusal_to_failed_precondition() {
        let error = anyhow::Error::new(crate::cmd::dispatch::DoneGateRefused {
            id: 7,
            reasons: vec!["x".into()],
            evidence: vec![thegn_core::pipeline_run::VerifyRefusal::TrustedGateUnproven],
        });
        assert!(matches!(
            map_dispatch_status_error(error),
            ControlError::FailedPrecondition(message)
                if message.starts_with("missing_evidence:")
                    && message.contains("no force option")
        ));
    }

    #[tokio::test]
    async fn dispatch_put_identity_canonicalizes_issue_and_worktree_spelling() {
        let (svc, _rx) = service(0);
        let (_dir, wt) = git_worktree();
        std::fs::create_dir_all(wt.join("sub")).unwrap();
        let row = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: " LINEAR:THE-74".into(),
                worktree_path: wt.join("sub").join("..").to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(row.issue_id, "linear:THE-74");
        assert_eq!(row.worktree_path, wt.to_string_lossy());
    }

    #[tokio::test]
    async fn dispatch_put_identity_refuses_unusable_worktrees_without_a_row() {
        let (svc, _rx) = service(0);
        let (_dir, wt) = git_worktree();
        std::fs::create_dir_all(wt.join("sub")).unwrap();
        for path in [
            wt.join("missing"),
            wt.join("sub"),
            std::path::PathBuf::from("/wt/a"),
        ] {
            let path_text = path.to_string_lossy().into_owned();
            let result = svc
                .dispatch_put(thegn_svc::control::DispatchPutReq {
                    issue_id: "linear:A-1".into(),
                    worktree_path: path_text.clone(),
                    agent_name: "claude".into(),
                    ..Default::default()
                })
                .await;
            assert!(
                matches!(result, Err(ControlError::InvalidArgument(message)) if message.contains(&path_text))
            );
        }
        assert!(
            svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
                .await
                .unwrap()
                .dispatches
                .is_empty()
        );
    }

    #[tokio::test]
    async fn dispatch_put_identity_refuses_a_malformed_issue_id() {
        let (svc, _rx) = service(0);
        let (_dir, wt) = git_worktree();
        for issue_id in ["linear:", "two words"] {
            let result = svc
                .dispatch_put(thegn_svc::control::DispatchPutReq {
                    issue_id: issue_id.into(),
                    worktree_path: wt.to_string_lossy().into_owned(),
                    agent_name: "claude".into(),
                    ..Default::default()
                })
                .await;
            assert!(matches!(result, Err(ControlError::InvalidArgument(_))));
        }
        assert!(
            svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
                .await
                .unwrap()
                .dispatches
                .is_empty()
        );
    }

    #[tokio::test]
    async fn dispatch_put_identity_keeps_a_canonical_request_unchanged() {
        use thegn_core::issue::AgentDispatchStatus;

        let (svc, _rx) = service(0);
        let (_dir, wt) = git_worktree();
        let row = svc
            .dispatch_put(thegn_svc::control::DispatchPutReq {
                issue_id: "linear:A-1".into(),
                worktree_path: wt.to_string_lossy().into_owned(),
                agent_name: "claude".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(row.issue_id, "linear:A-1");
        assert_eq!(row.worktree_path, wt.to_string_lossy());
        assert_eq!(row.status, AgentDispatchStatus::Queued);
    }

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

    #[tokio::test]
    async fn dispatch_put_http_route_canonicalizes_every_alias_spelling() {
        let (svc, _rx) = service(0);
        let svc = Arc::new(svc);
        let (_dir, wt) = git_worktree();
        std::fs::create_dir_all(wt.join("sub")).unwrap();

        let issue_spellings = ["linear:THE-74", " LINEAR:THE-74"];
        let worktree_spellings = [
            wt.to_string_lossy().into_owned(),
            wt.join("sub").join("..").to_string_lossy().into_owned(),
            wt.join(".").to_string_lossy().into_owned(),
        ];
        for issue_id in issue_spellings {
            for worktree_path in &worktree_spellings {
                let (status, body) = thegn_svc::control::http::dispatch_local(
                    dispatch_put_http_state(svc.clone()),
                    "dispatches.put",
                    "POST",
                    "/v1/dispatches",
                    Some(serde_json::json!({
                        "issue_id": issue_id,
                        "worktree_path": worktree_path,
                        "agent_name": "claude"
                    })),
                )
                .await;

                assert_eq!(status, axum::http::StatusCode::OK, "{body}");
                assert_eq!(body["issue_id"], "linear:THE-74");
                let canonical_worktree = wt.to_string_lossy();
                assert_eq!(body["worktree_path"].as_str(), Some(&*canonical_worktree));
            }
        }

        let rows = svc
            .dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
            .await
            .unwrap()
            .dispatches;
        assert_eq!(rows.len(), 6);
        assert!(rows.iter().all(|row| {
            row.issue_id == "linear:THE-74" && row.worktree_path == wt.to_string_lossy()
        }));
    }

    #[tokio::test]
    async fn dispatch_put_http_route_refuses_unusable_identities_with_a_typed_400_and_no_row() {
        let (svc, _rx) = service(0);
        let svc = Arc::new(svc);
        let (_dir, wt) = git_worktree();
        std::fs::create_dir_all(wt.join("sub")).unwrap();

        for path in [
            wt.join("missing"),
            wt.join("sub"),
            std::path::PathBuf::from("/wt/a"),
        ] {
            let path_text = path.to_string_lossy().into_owned();
            let (status, body) = thegn_svc::control::http::dispatch_local(
                dispatch_put_http_state(svc.clone()),
                "dispatches.put",
                "POST",
                "/v1/dispatches",
                Some(serde_json::json!({
                    "issue_id": "linear:A-1",
                    "worktree_path": path_text,
                    "agent_name": "claude"
                })),
            )
            .await;

            assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["code"], "bad_request");
            assert!(body["error"].as_str().unwrap().contains(&path_text));
        }

        let (status, body) = thegn_svc::control::http::dispatch_local(
            dispatch_put_http_state(svc.clone()),
            "dispatches.put",
            "POST",
            "/v1/dispatches",
            Some(serde_json::json!({
                "issue_id": "two words",
                "worktree_path": wt.to_string_lossy(),
                "agent_name": "claude"
            })),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "bad_request");

        let (status, _) = thegn_svc::control::http::dispatch_local(
            dispatch_put_http_state(svc.clone()),
            "dispatches.list",
            "POST",
            "/v1/dispatches",
            Some(serde_json::json!({
                "issue_id": "linear:A-1",
                "worktree_path": wt.to_string_lossy(),
                "agent_name": "claude"
            })),
        )
        .await;
        assert_ne!(status, axum::http::StatusCode::OK);

        assert!(
            svc.dispatches_list(None, Db::ROSTER_HISTORY_LIMIT)
                .await
                .unwrap()
                .dispatches
                .is_empty()
        );
    }

    #[test]
    fn dispatch_status_error_maps_checked_transition_conflicts() {
        use thegn_core::db::DispatchTransitionConflict;
        use thegn_core::issue::AgentDispatchStatus as St;

        assert!(matches!(
            map_dispatch_status_error(anyhow::Error::new(DispatchTransitionConflict::Stale {
                id: 7,
                expected: St::Queued,
                actual: St::Running,
            })),
            ControlError::Conflict(_)
        ));
        assert!(matches!(
            map_dispatch_status_error(anyhow::Error::new(DispatchTransitionConflict::Illegal {
                id: 7,
                from: St::Done,
                to: St::Running,
            })),
            ControlError::FailedPrecondition(_)
        ));
    }

    #[test]
    fn done_fence_missing_row_is_not_found_not_an_unfenced_write() {
        let db = Db::open_memory().unwrap();
        let err = dispatch_set_status_with_proof(
            &db,
            9_999,
            thegn_core::issue::AgentDispatchStatus::Done,
            thegn_core::db::LeadProof::Unbound,
        )
        .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<DispatchStatusError>(),
            Some(DispatchStatusError::NotFound(9_999))
        ));
    }

    #[test]
    fn done_fence_evidence_change_maps_to_conflict() {
        assert!(matches!(
            map_dispatch_status_error(anyhow::Error::new(thegn_core::db::DoneEvidenceChanged {
                id: 7,
                field: "report",
            })),
            ControlError::Conflict(_)
        ));
    }

    #[test]
    fn report_fence_run_change_maps_to_failed_precondition() {
        assert!(matches!(
            map_with_db_error(anyhow::Error::new(thegn_core::db::ReportRunChanged {
                id: 7
            })),
            ControlError::FailedPrecondition(_)
        ));
        assert!(matches!(
            map_with_db_error(anyhow::anyhow!("boom")),
            ControlError::Internal(_)
        ));
    }

    async fn worker_capability_fixture(svc: &DaemonService) -> (i64, String) {
        svc.with_db(|db| {
            let row = staged_dispatch(db, Some("code"));
            assert!(db.bind_dispatch_session(row, "sess-a")?);
            let secret = [7_u8; 32];
            let verbs = [
                thegn_core::CapabilityVerb::Report,
                thegn_core::CapabilityVerb::Note,
            ];
            let grant = db
                .mint_dispatch_capability(
                    &secret,
                    &thegn_core::CapabilityMint {
                        dispatch_id: row,
                        verbs: &verbs,
                        ttl_ms: 60_000,
                        now_ms: thegn_core::util::now_ms(),
                    },
                )?
                .map_err(anyhow::Error::new)?;
            assert_eq!(grant.dispatch_id, row);
            Ok((row, "07".repeat(32)))
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn worker_capability_report_writes_with_a_valid_token() {
        let _state = isolated_state();
        let (svc, _rx) = service(0);
        let (row, token) = worker_capability_fixture(&svc).await;
        let reply = svc
            .dispatch_report(
                row,
                thegn_svc::control::DispatchWorkerWriteReq {
                    text: "findings: none".into(),
                    token,
                },
            )
            .await
            .unwrap();
        assert_eq!(reply.id, row);
        assert_eq!(reply.bytes, "findings: none".len());
        let stored = svc
            .with_db(move |db| Ok(db.get_dispatch(row)?.unwrap().report))
            .await
            .unwrap();
        assert_eq!(stored.as_deref(), Some("findings: none"));
    }

    #[tokio::test]
    async fn worker_capability_note_writes_with_a_valid_token() {
        let _state = isolated_state();
        let (svc, _rx) = service(0);
        let (row, token) = worker_capability_fixture(&svc).await;
        let reply = svc
            .dispatch_note(
                row,
                thegn_svc::control::DispatchWorkerWriteReq {
                    text: "progress update".into(),
                    token,
                },
            )
            .await
            .unwrap();
        let notes = svc
            .with_db(move |db| db.dispatch_notes(row, None, 20))
            .await
            .unwrap();
        assert_eq!(reply.id, row);
        assert_eq!(reply.note_id, notes[0].id);
        assert_eq!(notes[0].text, "progress update");
    }

    #[tokio::test]
    async fn worker_capability_token_for_another_row_is_refused_and_writes_nothing() {
        let _state = isolated_state();
        let (svc, _rx) = service(0);
        let (row, token) = worker_capability_fixture(&svc).await;
        let other = svc
            .with_db(|db| Ok(staged_dispatch(db, Some("code"))))
            .await
            .unwrap();
        let result = svc
            .dispatch_report(
                other,
                thegn_svc::control::DispatchWorkerWriteReq {
                    text: "findings: none".into(),
                    token,
                },
            )
            .await;
        assert!(
            matches!(result, Err(ControlError::FailedPrecondition(ref message)) if message.contains("wrong_row"))
        );
        let report = svc
            .with_db(move |db| Ok(db.get_dispatch(row)?.unwrap().report))
            .await
            .unwrap();
        assert!(report.is_none());
    }

    #[tokio::test]
    async fn worker_capability_unknown_and_malformed_tokens_are_refused() {
        let _state = isolated_state();
        let (svc, _rx) = service(0);
        let (row, _) = worker_capability_fixture(&svc).await;
        for (token, expected) in [
            ("00".repeat(32), "unknown_token"),
            ("not-hex".into(), "malformed"),
        ] {
            let result = svc
                .dispatch_note(
                    row,
                    thegn_svc::control::DispatchWorkerWriteReq {
                        text: "progress".into(),
                        token,
                    },
                )
                .await;
            assert!(
                matches!(result, Err(ControlError::FailedPrecondition(ref message)) if message.contains(expected))
            );
        }
        let notes = svc
            .with_db(move |db| db.dispatch_notes(row, None, 20))
            .await
            .unwrap();
        assert!(notes.is_empty());
    }

    #[tokio::test]
    async fn worker_capability_revoked_and_expired_tokens_are_refused() {
        let _state = isolated_state();
        let (svc, _rx) = service(0);
        let (revoked_row, revoked_token) = worker_capability_fixture(&svc).await;
        svc.with_db(move |db| {
            let count = db.revoke_dispatch_capabilities(revoked_row, thegn_core::util::now_ms())?;
            assert!(count > 0);
            Ok(())
        })
        .await
        .unwrap();
        let revoked = svc
            .dispatch_note(
                revoked_row,
                thegn_svc::control::DispatchWorkerWriteReq {
                    text: "progress".into(),
                    token: revoked_token,
                },
            )
            .await;
        assert!(
            matches!(revoked, Err(ControlError::FailedPrecondition(ref message)) if message.contains("revoked"))
        );
        let revoked_notes = svc
            .with_db(move |db| db.dispatch_notes(revoked_row, None, 20))
            .await
            .unwrap();
        assert!(revoked_notes.is_empty());

        let (expired_row, expired_token) = svc
            .with_db(|db| {
                let row = staged_dispatch(db, Some("code"));
                assert!(db.bind_dispatch_session(row, "sess-expired")?);
                let secret = [8_u8; 32];
                let verbs = [thegn_core::CapabilityVerb::Note];
                let grant = db
                    .mint_dispatch_capability(
                        &secret,
                        &thegn_core::CapabilityMint {
                            dispatch_id: row,
                            verbs: &verbs,
                            ttl_ms: 1,
                            now_ms: 0,
                        },
                    )?
                    .map_err(anyhow::Error::new)?;
                assert_eq!(grant.dispatch_id, row);
                Ok((row, "08".repeat(32)))
            })
            .await
            .unwrap();
        let expired = svc
            .dispatch_note(
                expired_row,
                thegn_svc::control::DispatchWorkerWriteReq {
                    text: "progress".into(),
                    token: expired_token,
                },
            )
            .await;
        assert!(
            matches!(expired, Err(ControlError::FailedPrecondition(ref message)) if message.contains("expired"))
        );
        let expired_notes = svc
            .with_db(move |db| db.dispatch_notes(expired_row, None, 20))
            .await
            .unwrap();
        assert!(expired_notes.is_empty());
    }

    #[tokio::test]
    async fn worker_capability_stale_run_gen_is_refused() {
        let _state = isolated_state();
        let (svc, _rx) = service(0);
        let (row, token) = worker_capability_fixture(&svc).await;
        svc.with_db(move |db| {
            let outcome = db.publish_dispatch_run(row, "sess-b", "a.md")?;
            assert!(matches!(
                outcome,
                thegn_core::issue::DispatchRunPublishOutcome::Published
            ));
            Ok(())
        })
        .await
        .unwrap();
        let result = svc
            .dispatch_report(
                row,
                thegn_svc::control::DispatchWorkerWriteReq {
                    text: "findings: none".into(),
                    token,
                },
            )
            .await;
        assert!(matches!(
            result,
            Err(ControlError::FailedPrecondition(ref message))
                if message.contains("session_changed") || message.contains("stale_run_gen")
        ));
        let report = svc
            .with_db(move |db| Ok(db.get_dispatch(row)?.unwrap().report))
            .await
            .unwrap();
        assert!(report.is_none());
    }

    fn door_fixture(secret: [u8; 32]) -> (Db, i64) {
        let db = Db::open_memory().unwrap();
        let row = staged_dispatch(&db, Some("code"));
        assert!(db.bind_dispatch_session(row, "sess-a").unwrap());
        let verbs = [thegn_core::CapabilityVerb::Report];
        db.mint_dispatch_capability(
            &secret,
            &thegn_core::CapabilityMint {
                dispatch_id: row,
                verbs: &verbs,
                ttl_ms: 60_000,
                now_ms: thegn_core::util::now_ms(),
            },
        )
        .unwrap()
        .map_err(anyhow::Error::new)
        .unwrap();
        (db, row)
    }

    #[test]
    fn worker_report_door_loses_to_a_republish_inside_the_window() {
        let secret = [9_u8; 32];
        let (db, row) = door_fixture(secret);
        let result = worker_report_in_db(&db, row, &secret, "findings: none", &mut || {
            let outcome = db.publish_dispatch_run(row, "sess-b", "a.md").unwrap();
            assert!(matches!(
                outcome,
                thegn_core::issue::DispatchRunPublishOutcome::Published
            ));
        });
        match result {
            Err(error) => {
                assert!(
                    error
                        .downcast_ref::<thegn_core::db::ReportRunChanged>()
                        .is_some(),
                    "expected the run fence, got {error:#}"
                );
                assert!(matches!(
                    map_with_db_error(error),
                    ControlError::FailedPrecondition(_)
                ));
            }
            Ok(_) => panic!("the stale report was not refused"),
        }
        assert!(db.get_dispatch(row).unwrap().unwrap().report.is_none());
    }

    #[test]
    fn worker_report_door_without_a_race_stores_the_report() {
        let secret = [9_u8; 32];
        let (db, row) = door_fixture(secret);
        match worker_report_in_db(&db, row, &secret, "findings: none", &mut || {}) {
            Ok(Ok(reply)) => {
                assert_eq!(reply.id, row);
                assert_eq!(reply.bytes, "findings: none".len());
            }
            _ => panic!("the report was not stored"),
        }
        assert_eq!(
            db.get_dispatch(row).unwrap().unwrap().report.as_deref(),
            Some("findings: none")
        );
    }

    #[test]
    fn worker_report_door_refused_capability_never_runs_the_hook() {
        let (db, row) = door_fixture([9_u8; 32]);
        let mut hook_ran = false;
        let result = worker_report_in_db(&db, row, &[1_u8; 32], "findings: none", &mut || {
            hook_ran = true;
        });
        match result {
            Ok(Err(refusal)) => assert_eq!(refusal.kind(), "unknown_token"),
            _ => panic!("an unminted token was not refused"),
        }
        assert!(!hook_ran);
        assert!(db.get_dispatch(row).unwrap().unwrap().report.is_none());
    }

    /// With no `[issues]` provider configured, the issue verbs answer
    /// `Unimplemented` rather than pretending — the AI-free shell contract (the
    /// row exists, the tracker simply is not wired).
    #[tokio::test]
    async fn issue_verbs_are_unimplemented_without_a_configured_tracker() {
        let (svc, _rx) = service(0);
        let filter = thegn_core::issue::IssueFilter::default();
        assert!(matches!(
            svc.issues_list(&filter, None).await,
            Err(ControlError::Unimplemented(_))
        ));
    }

    /// `pr.status` is an honest projection of `pr_cache`: valid rows come
    /// back with their facts + `fetched_at`, and a row whose cached JSON no
    /// longer parses is skipped, never an error.
    #[tokio::test]
    async fn pr_status_projects_the_cache_and_skips_garbage_rows() {
        let (svc, _rx) = service(0);
        {
            use thegn_core::store::CacheStore;
            let db = svc.db.lock().unwrap();
            db.put_pr_cache(
                "/w/a",
                "feat-a",
                r#"{"number":42,"title":"a change","state":"OPEN",
                    "url":"https://forge/pr/42","isDraft":true,"headRefName":"feat-a"}"#,
            )
            .unwrap();
            db.put_pr_cache("/w/b", "feat-b", "not json").unwrap();
        }
        let rows = svc.pr_status().await.unwrap();
        assert_eq!(rows.len(), 1, "the unparseable row is skipped");
        let r = &rows[0];
        assert_eq!(r.worktree, "/w/a");
        assert_eq!(r.branch, "feat-a");
        assert_eq!(r.number, 42);
        assert_eq!(r.state, "OPEN");
        assert_eq!(r.url, "https://forge/pr/42");
        assert!(r.is_draft);
        assert!(r.fetched_at > 0, "cache stamp survives the projection");
    }

    /// `notify.push` appends a tray row like any other producer: explicit
    /// kinds and worktrees survive, while legacy urgency and source defaults
    /// remain compatible.
    #[tokio::test]
    async fn notify_push_stores_a_tray_row_with_urgency_mapped_to_kind() {
        use thegn_core::store::NotificationStore;
        let (svc, _rx) = service(0);
        let id = svc
            .notify_push(thegn_svc::control::PushedNote {
                title: "build done".into(),
                body: "all green".into(),
                urgency: None,
                source: None,
                kind: None,
                worktree: None,
                automation_origin: None,
            })
            .await
            .unwrap();
        let id2 = svc
            .notify_push(thegn_svc::control::PushedNote {
                title: "build broke".into(),
                body: String::new(),
                urgency: Some("alert".into()),
                source: Some("ci".into()),
                kind: None,
                worktree: None,
                automation_origin: None,
            })
            .await
            .unwrap();
        let id3 = svc
            .notify_push(thegn_svc::control::PushedNote {
                title: "pipeline finished".into(),
                body: String::new(),
                urgency: None,
                source: Some("pipeline:THE-1".into()),
                kind: Some("queue_landed".into()),
                worktree: Some("/worktrees/issue-1".into()),
                automation_origin: None,
            })
            .await
            .unwrap();
        assert_ne!(id, id2);
        assert_ne!(id2, id3);

        let db = svc.db.lock().unwrap();
        let all = db.get_all_notifications(10).unwrap();
        assert_eq!(all.len(), 3);
        let normal = all.iter().find(|n| n.id == id).unwrap();
        assert_eq!(normal.kind.as_str(), "agent_done");
        assert_eq!(normal.source_ref, "api");
        assert_eq!(normal.message, "build done — all green");
        let alert = all.iter().find(|n| n.id == id2).unwrap();
        assert_eq!(alert.kind.as_str(), "agent_attention");
        assert_eq!(alert.source_ref, "ci");
        assert_eq!(alert.message, "build broke", "empty body ⇒ title only");
        let custom = all.iter().find(|n| n.id == id3).unwrap();
        assert_eq!(custom.kind.as_str(), "queue_landed");
        assert_eq!(custom.source_ref, "pipeline:THE-1");
        assert_eq!(custom.message, "pipeline finished");
        assert_eq!(custom.worktree_path, "/worktrees/issue-1");
    }

    /// `calendar.events` reads the cache through the service and rejects a
    /// malformed window as a bad request; `calendar.clocks` leads with home.
    #[tokio::test]
    async fn calendar_reads_serve_the_cache_and_config() {
        use thegn_core::calendar::{CalEvent, EventTime};
        use thegn_core::store::{CalendarRow, CalendarStore};
        let mut config = thegn_core::config::Config::default();
        config.calendar.home_zone = "UTC".into();
        config.calendar.accounts = vec![thegn_core::config_calendar::CalendarAccount {
            name: "work".into(),
            provider: thegn_core::config_calendar::CalendarProviderKind::Ics,
            enabled: true,
            ..thegn_core::config_calendar::CalendarAccount::default()
        }];
        let (svc, _rx) = service_with_config(0, config);
        let at: chrono::DateTime<chrono::Utc> = "2026-03-10T09:00:00Z".parse().unwrap();
        let ev = CalEvent::new(
            "u1",
            "standup",
            EventTime::Instant { at },
            EventTime::Instant {
                at: at + chrono::Duration::hours(1),
            },
        );
        {
            let db = svc.db.lock().unwrap();
            db.put_calendar_events(
                "work",
                &[CalendarRow {
                    uid: "u1".into(),
                    calendar: String::new(),
                    start_ms: at.timestamp_millis(),
                    end_ms: at.timestamp_millis() + 3_600_000,
                    recurring: false,
                    json: serde_json::to_string(&ev).unwrap(),
                    ..Default::default()
                }],
            )
            .unwrap();
        }
        let got = svc
            .calendar_events("2026-03-01", "2026-03-31")
            .await
            .unwrap();
        assert_eq!(got.events.len(), 1);
        assert_eq!(got.events[0].title, "standup");
        assert_eq!(got.skipped_rows, 0);
        assert!(!got.incomplete);
        assert!(matches!(
            svc.calendar_events("garbage", "2026-03-31").await,
            Err(ControlError::InvalidArgument(_))
        ));
        let clocks = svc.calendar_clocks().await.unwrap();
        assert_eq!(clocks[0]["is_home"], true);
    }

    #[tokio::test]
    async fn calendar_events_requires_active_accounts_and_filters_removed_accounts() {
        use thegn_core::calendar::{CalEvent, EventTime};
        use thegn_core::config_calendar::{CalendarAccount, CalendarProviderKind};
        use thegn_core::store::{CalendarRow, CalendarStore};
        let at: chrono::DateTime<chrono::Utc> = "2026-03-10T09:00:00Z".parse().unwrap();
        let event = |uid: &str| {
            CalEvent::new(
                uid,
                uid,
                EventTime::Instant { at },
                EventTime::Instant {
                    at: at + chrono::Duration::hours(1),
                },
            )
        };
        let mut config = thegn_core::config::Config::default();
        config.calendar.home_zone = "UTC".into();
        config.calendar.accounts = vec![CalendarAccount {
            name: "current".into(),
            provider: CalendarProviderKind::Ics,
            enabled: true,
            ..CalendarAccount::default()
        }];
        let (svc, _rx) = service_with_config(0, config);
        {
            let db = svc.db.lock().unwrap();
            let row_for = |uid: &str| CalendarRow {
                uid: uid.into(),
                calendar: String::new(),
                start_ms: at.timestamp_millis(),
                end_ms: at.timestamp_millis() + 3_600_000,
                recurring: false,
                json: serde_json::to_string(&event(uid)).unwrap(),
                ..Default::default()
            };
            db.put_calendar_events("current", &[row_for("active")])
                .unwrap();
            db.put_calendar_events("removed", &[row_for("removed")])
                .unwrap();
        }
        let got = svc
            .calendar_events("2026-03-01", "2026-03-31")
            .await
            .unwrap();
        assert_eq!(
            got.events
                .iter()
                .map(|e| e.uid.as_str())
                .collect::<Vec<_>>(),
            ["active"]
        );

        let (svc, _rx) = service_with_config(0, thegn_core::config::Config::default());
        assert!(matches!(
            svc.calendar_events("2026-03-01", "2026-03-31").await,
            Err(ControlError::Unimplemented("calendar is not configured"))
        ));

        let mut disabled = thegn_core::config::Config::default();
        disabled.calendar.enabled = false;
        let (svc, _rx) = service_with_config(0, disabled);
        assert!(matches!(
            svc.calendar_events("2026-03-01", "2026-03-31").await,
            Err(ControlError::Unimplemented("calendar is not configured"))
        ));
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

    /// Insert a live-looking session entry backed by a stub actor task that
    /// answers `Attach` with an empty snapshot — enough to exercise the
    /// service-level attach path (lease bookkeeping included) without a PTY.
    async fn insert_stub_session(svc: &DaemonService, id: &str) {
        let (msg_tx, mut msg_rx) = mpsc::channel(8);
        let meta = SessionMeta {
            id: id.into(),
            worktree: None,
            program: "sh".into(),
            agent_launch: false,
            cwd: None,
            created_at_ms: 0,
            pid: None,
            forked_from: None,
            parent_session: None,
        };
        let live = Arc::new(Mutex::new(LiveMeta {
            rows: 24,
            cols: 80,
            attached: 0,
            ..Default::default()
        }));
        svc.sessions.lock().await.insert(
            id.to_string(),
            SessionEntry {
                msg_tx,
                exit_result: Arc::new(std::sync::Mutex::new(None)),
                meta,
                live,
                recipe: None,
                process: None,
                lead_opener: None,
                draft: Default::default(),
            },
        );
        tokio::spawn(async move {
            while let Some(msg) = msg_rx.recv().await {
                if let SessionMsg::Attach { reply, .. } = msg {
                    let (_tx, rx) = mpsc::channel(1);
                    // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                    let _ = reply.send(Ok(AttachReply {
                        attachment_id: 0,
                        snapshot: EventFrame::PaneSnapshot {
                            session: "stub".into(),
                            seq: 0,
                            cols: 80,
                            rows: 24,
                            bytes: vec![],
                        },
                        frames: rx,
                        subscription: None,
                    }));
                }
            }
        });
    }

    /// The Observer contract at the service seam: an observer attach must NOT
    /// release (cancel) the relay lease keeping a detached session in grace;
    /// an interactive attach must.
    #[tokio::test]
    async fn observer_attach_leaves_the_relay_lease_open() {
        let (svc, _rx) = service(60_000);
        insert_stub_session(&svc, "s1").await;
        svc.on_session_idle("s1").await;
        assert_eq!(leases(&svc).len(), 1, "detached session holds its lease");

        svc.attach("obs", "s1", AttachKind::Observer, 24, 80, true)
            .await
            .expect("observer attach");
        assert_eq!(
            leases(&svc).len(),
            1,
            "an Observer must not cancel the relay grace"
        );

        svc.attach("int", "s1", AttachKind::Interactive, 24, 80, true)
            .await
            .expect("interactive attach");
        assert!(
            leases(&svc).is_empty(),
            "an interactive attach cancels the relay grace"
        );
    }

    fn tui_spec() -> OpenSpec {
        OpenSpec {
            program: Some(thegn_svc::control::SessionProgram::Tui),
            env: vec![("TERM".into(), "xterm-256color".into())],
            rows: 24,
            cols: 80,
            ..Default::default()
        }
    }

    /// The daemon picks the binary: a `Tui` program becomes a raw launch of the
    /// daemon's own executable, with the caller's terminal-identity env intact.
    #[test]
    fn a_tui_program_resolves_to_the_daemons_own_executable() {
        let exe = std::path::PathBuf::from("/opt/thegn/bin/thegn");
        let resolved = resolve_program(tui_spec(), Some(exe.clone())).unwrap();
        assert_eq!(resolved.argv, vec!["/opt/thegn/bin/thegn".to_string()]);
        assert_eq!(resolved.program, None, "downstream sees an ordinary launch");
        assert_eq!(resolved.env, tui_spec().env);
        // No program: the spec is untouched, whatever the executable.
        let raw = OpenSpec {
            argv: vec!["sh".into()],
            ..Default::default()
        };
        assert_eq!(resolve_program(raw.clone(), None).unwrap(), raw);
    }

    /// The refusals: ambiguity with `argv`/`agent`, any environment key beyond
    /// the terminal-identity allowlist (refused, not silently dropped), and a
    /// daemon that cannot find itself.
    #[test]
    fn a_daemon_chosen_program_refuses_what_is_not_the_clients_to_set() {
        let exe = Some(std::path::PathBuf::from("/opt/thegn/bin/thegn"));
        let with_argv = OpenSpec {
            argv: vec!["thegn".into()],
            ..tui_spec()
        };
        let with_agent = OpenSpec {
            agent: Some(thegn_svc::control::AgentLaunch {
                agent: "claude".into(),
                backend: None,
                prompt: String::new(),
                headless: None,
                bind_worktree: false,
                resume: None,
                continue_last: false,
                stage: None,
                permissions: Vec::new(),
                widen_permissions: false,
                fork: false,
                native_session_id: None,
            }),
            ..tui_spec()
        };
        for spec in [with_argv, with_agent] {
            assert!(
                matches!(
                    resolve_program(spec, exe.clone()),
                    Err(ControlError::InvalidArgument(_))
                ),
                "program is exclusive of argv and agent"
            );
        }
        for key in [
            "PATH",
            "LD_PRELOAD",
            "THEGN_CONTROL_SOCKET",
            "HOME",
            "XDG_RUNTIME_DIR",
        ] {
            let spec = OpenSpec {
                env: vec![("TERM".into(), "xterm".into()), (key.into(), "x".into())],
                ..tui_spec()
            };
            match resolve_program(spec, exe.clone()) {
                Err(ControlError::InvalidArgument(message)) => {
                    assert!(message.contains(key), "{message}");
                }
                other => panic!("{key} must be refused, got {other:?}"),
            }
        }
        for key in thegn_svc::control::SESSION_PROGRAM_ENV_ALLOWLIST {
            let spec = OpenSpec {
                env: vec![((*key).into(), "x".into())],
                ..tui_spec()
            };
            assert!(resolve_program(spec, exe.clone()).is_ok(), "{key}");
        }
        assert!(matches!(
            resolve_program(tui_spec(), None),
            Err(ControlError::Unavailable(_))
        ));
    }

    /// Closing a session closes the sessions it opened (a hosted TUI's panes)
    /// and only those; a sibling that merely shares no parent is untouched.
    #[tokio::test]
    async fn killing_a_session_kills_the_sessions_it_opened() {
        let (svc, _rx) = service(0);
        let mut receivers = HashMap::new();
        for (id, parent) in [
            ("tui", None),
            ("pane1", Some("tui")),
            ("pane2", Some("tui")),
            ("grandchild", Some("pane1")),
            ("other", None),
        ] {
            let (msg_tx, msg_rx) = mpsc::channel(4);
            let mut entry = shutdown_test_entry(msg_tx);
            entry.meta.id = id.into();
            entry.meta.parent_session = parent.map(str::to_string);
            svc.sessions.lock().await.insert(id.into(), entry);
            receivers.insert(id, msg_rx);
        }
        svc.kill("tui").await.unwrap();
        for id in ["tui", "pane1", "pane2", "grandchild"] {
            assert!(
                matches!(
                    receivers.get_mut(id).unwrap().try_recv(),
                    Ok(SessionMsg::Kill)
                ),
                "{id} must be killed with its ancestor"
            );
        }
        assert!(
            receivers.get_mut("other").unwrap().try_recv().is_err(),
            "an unrelated session is untouched"
        );
    }

    /// An oversized geometry is refused at the service seam: `resize` and
    /// `attach` never reach the actor and leave the recorded size alone.
    #[tokio::test]
    async fn oversized_resize_and_attach_are_refused_before_the_actor() {
        let (svc, _rx) = service(0);
        let (msg_tx, mut msg_rx) = mpsc::channel(8);
        let entry = shutdown_test_entry(msg_tx);
        let live = Arc::clone(&entry.live);
        svc.sessions.lock().await.insert("s1".into(), entry);

        match svc.resize("s1", 24, 65535).await {
            Err(ControlError::InvalidArgument(msg)) => assert!(msg.contains("limit"), "{msg}"),
            other => panic!("oversized resize gave {other:?}"),
        }
        match svc
            .attach("c1", "s1", AttachKind::Interactive, 24, 65535, false)
            .await
        {
            Err(ControlError::InvalidArgument(msg)) => assert!(msg.contains("limit"), "{msg}"),
            Err(other) => panic!("oversized attach gave {other:?}"),
            Ok(_) => panic!("oversized attach was accepted"),
        }
        assert!(
            msg_rx.try_recv().is_err(),
            "no message reached the session actor"
        );
        let size = {
            let guard = live.lock().unwrap();
            (guard.rows, guard.cols)
        };
        assert_eq!(size, (24, 80), "recorded geometry unchanged");
    }

    /// `open` refuses an oversized geometry before registering anything.
    #[tokio::test]
    async fn oversized_open_is_refused_before_registration() {
        let _state = crate::daemon::support::IsolatedState::new();
        let (svc, _rx) = service(0);
        let result = svc
            .open(OpenSpec {
                argv: vec!["sh".into()],
                rows: 2000,
                cols: 80,
                ..Default::default()
            })
            .await;
        match result {
            Err(ControlError::InvalidArgument(msg)) => assert!(msg.contains("limit"), "{msg}"),
            other => panic!("oversized open gave {other:?}"),
        }
        assert!(svc.sessions.lock().await.is_empty(), "nothing registered");
    }

    /// `publish_pairing` lands on the broadcast feed — the producer half of
    /// the pairing lifecycle events the HTTP handlers emit.
    #[tokio::test]
    async fn publish_pairing_reaches_the_event_feed() {
        let (svc, mut rx) = service(0);
        svc.publish_pairing("p1", "phone", "read,git", PairingState::Requested);
        loop {
            let frame = rx.try_recv().expect("a pairing frame was emitted");
            if let EventFrame::Pairing {
                pairing_id,
                label,
                scope,
                state,
            } = &*frame
            {
                assert_eq!(pairing_id, "p1");
                assert_eq!(label, "phone");
                assert_eq!(scope, "read,git");
                assert_eq!(*state, PairingState::Requested);
                return;
            }
        }
    }

    /// Keep the public observer vocabulary honest by driving every actual
    /// daemon producer rather than merely constructing each frame variant.
    /// Session creation/exit supplies `sessions` + `exit`, an agent-bearing
    /// PTY supplies `activity`, and the service lifecycle methods supply
    /// `lease` + `pairing`; together they must equal the advertised set.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn advertised_observer_kinds_are_emitted_by_real_daemon_producers() {
        let temp = tempfile::tempdir().unwrap();
        let agent = temp.path().join("claude");
        let sh = thegn_core::util::which_path("sh").expect("shell on test host");
        std::fs::copy(sh, &agent).expect("agent-named shell fixture");

        let mut config = thegn_core::config::Config::default();
        config.activity.spawn_grace_secs = 0.0;
        let (svc, mut rx) = service_with_config(0, config);
        let profile_root = svc.profile_root.clone();
        let session = svc
            .open(OpenSpec {
                argv: vec![
                    agent.to_string_lossy().into_owned(),
                    "-c".into(),
                    "printf 'agent output\\n'; sleep 0.2; exit 0".into(),
                ],
                rows: 24,
                cols: 80,
                ..Default::default()
            })
            .await
            .expect("open agent-bearing producer fixture");
        svc.on_session_idle(&session.id).await;
        svc.publish_pairing("p1", "phone", "read", PairingState::Requested);

        let expected: std::collections::BTreeSet<&str> = thegn_core::control_wire::OBSERVER_KINDS
            .iter()
            .copied()
            .collect();
        let mut observed = std::collections::BTreeSet::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while observed != expected && std::time::Instant::now() < deadline {
            if let Ok(Ok(frame)) =
                tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv()).await
                && expected.contains(frame.kind())
            {
                observed.insert(frame.kind());
            }
        }
        assert_eq!(
            observed, expected,
            "every advertised observer kind must come from a real daemon producer"
        );
        let _ = std::fs::remove_dir_all(profile_root);
    }

    /// The daemon WS warm-attach pipeline, end to end and in process: a real
    /// `DaemonService` behind the real axum router on a real unix socket,
    /// attached through the real `ControlClient` WS path. Locks the seq
    /// contract (first frame after `Hello` is the snapshot; the first delta is
    /// `snapshot.seq + 1`), input echo, and the exit frame on kill.
    #[tokio::test(flavor = "multi_thread")]
    async fn ws_warm_attach_pipeline_over_a_real_socket() {
        use thegn_svc::control::client::{AttachControl, ControlAddr, ControlClient};

        async fn next_frame(rx: &mut mpsc::Receiver<EventFrame>) -> EventFrame {
            tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
                .await
                .expect("frame within 10s")
                .expect("stream open")
        }

        let dir = std::env::temp_dir().join(format!("thegn-daemon-ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("d.sock");
        let ep = thegn_svc::ipc::IpcEndpoint::for_socket_path(&sock);
        let listener = match thegn_svc::ipc::IpcListener::bind_exclusive(&ep)
            .await
            .unwrap()
        {
            thegn_svc::ipc::BindOutcome::Bound(l) => l,
            thegn_svc::ipc::BindOutcome::AlreadyRunning => panic!("fresh socket must bind"),
        };

        let (svc, _events) = service(0);
        let svc = Arc::new(svc);
        let state = thegn_svc::control::http::ControlState {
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
        };
        let app = thegn_svc::control::http::router(state);
        let server = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<thegn_svc::ipc::IpcConnectInfo>(),
            )
            .await; // best-effort: test scaffolding: a dead server fails the client assertions below
        });

        let client = ControlClient::new(ControlAddr::Unix(sock.clone()));
        // A panicking executor worker must not take the daemon's control
        // listener down; the request below is sent to this same service.
        let failed_worker = tokio::spawn(async {
            panic!("injected daemon worker panic");
        });
        assert!(failed_worker.await.is_err());
        // Resolve `cat` via PATH — `/bin/cat` doesn't exist on NixOS (no FHS
        // /bin except /bin/sh); this keeps the test portable across distros/CI.
        let cat = thegn_core::util::which_path("cat").unwrap_or_else(|| "/bin/cat".into());
        let info = client
            .open(&OpenSpec {
                argv: vec![cat],
                cwd: None,
                env: vec![],
                rows: 24,
                cols: 80,
                worktree: None,
                ..Default::default()
            })
            .await
            .expect("open a session over the socket");

        let mut stream = client
            .attach(&info.id, "itest", 24, 80, false)
            .await
            .expect("warm-attach over WS");

        // (a) Greeting, then the snapshot; the next delta continues its seq.
        match next_frame(&mut stream.frames).await {
            EventFrame::Hello(h) => {
                assert_eq!(h.proto, thegn_core::control_wire::PROTO_VERSION);
            }
            other => panic!("first frame must be Hello, got {other:?}"),
        }
        let snap_seq = match next_frame(&mut stream.frames).await {
            EventFrame::PaneSnapshot { seq, session, .. } => {
                assert_eq!(session, info.id);
                seq
            }
            other => panic!("second frame must be the warm snapshot, got {other:?}"),
        };

        // (b) Input echoes back through `cat`; the first delta is seq + 1.
        stream
            .control
            .send(AttachControl::Input(b"marker\n".to_vec()))
            .await
            .expect("control channel open");
        let mut echoed: Vec<u8> = Vec::new();
        let mut first_delta_seq = None;
        while !String::from_utf8_lossy(&echoed).contains("marker") {
            match next_frame(&mut stream.frames).await {
                EventFrame::PaneDelta { seq, bytes, .. } => {
                    if first_delta_seq.is_none() {
                        first_delta_seq = Some(seq);
                    }
                    echoed.extend_from_slice(&bytes);
                }
                other => panic!("expected deltas, got {other:?}"),
            }
        }
        assert_eq!(
            first_delta_seq,
            Some(snap_seq + 1),
            "the first live delta continues the snapshot's sequence"
        );

        // (c) Kill ends the session; the attach stream reports the exit.
        client.kill(&info.id).await.expect("kill over the socket");
        loop {
            match next_frame(&mut stream.frames).await {
                EventFrame::SessionExit { session, .. } => {
                    assert_eq!(session, info.id);
                    break;
                }
                EventFrame::PaneDelta { .. } | EventFrame::PaneSnapshot { .. } => continue,
                other => panic!("unexpected frame while awaiting exit: {other:?}"),
            }
        }

        server.abort();
        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    /// Detach a live client and reconnect over the real WS route. The first
    /// connection's echoed output must remain in the pane snapshot, and the
    /// second connection's first live delta must continue its sequence.
    #[tokio::test(flavor = "multi_thread")]
    async fn ws_detach_then_reattach_keeps_the_session_and_its_screen() {
        use thegn_svc::control::client::{AttachControl, ControlAddr, ControlClient};

        async fn next_frame(rx: &mut mpsc::Receiver<EventFrame>) -> EventFrame {
            tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
                .await
                .expect("frame within 10s")
                .expect("stream open")
        }

        let root = tempfile::tempdir_in("/tmp").unwrap();
        let dir = root
            .path()
            .join(format!("thegn-daemon-reattach-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let sock = dir.join("d.sock");
        let ep = thegn_svc::ipc::IpcEndpoint::for_socket_path(&sock);
        let listener = match thegn_svc::ipc::IpcListener::bind_exclusive(&ep)
            .await
            .unwrap()
        {
            thegn_svc::ipc::BindOutcome::Bound(listener) => listener,
            thegn_svc::ipc::BindOutcome::AlreadyRunning => panic!("fresh socket must bind"),
        };

        let (svc, _events) = service(0);
        let svc = Arc::new(svc);
        let state = thegn_svc::control::http::ControlState {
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
        };
        let app = thegn_svc::control::http::router(state);
        let server = tokio::spawn(
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<thegn_svc::ipc::IpcConnectInfo>(),
            )
            .into_future(),
        );

        let client = ControlClient::new(ControlAddr::Unix(sock.clone()));
        let cat = thegn_core::util::which_path("cat").unwrap_or_else(|| "/bin/cat".into());
        let info = client
            .open(&OpenSpec {
                argv: vec![cat],
                cwd: None,
                env: vec![],
                rows: 24,
                cols: 80,
                worktree: None,
                ..Default::default()
            })
            .await
            .expect("open session");

        let mut first = client
            .attach(&info.id, "first", 24, 80, false)
            .await
            .expect("first attach");
        assert!(matches!(
            next_frame(&mut first.frames).await,
            EventFrame::Hello(_)
        ));
        assert!(matches!(
            next_frame(&mut first.frames).await,
            EventFrame::PaneSnapshot { .. }
        ));
        first
            .control
            .send(AttachControl::Input(b"marker-one\n".to_vec()))
            .await
            .expect("first input channel is open");
        let mut first_echo = Vec::new();
        while !String::from_utf8_lossy(&first_echo).contains("marker-one") {
            match next_frame(&mut first.frames).await {
                EventFrame::PaneDelta { bytes, .. } => first_echo.extend_from_slice(&bytes),
                other => panic!("expected first client's pane delta, got {other:?}"),
            }
        }

        first
            .control
            .send(AttachControl::Close)
            .await
            .expect("close first attach");
        drop(first);
        client
            .detach(&info.id, "first")
            .await
            .expect("detach is idempotent after the closed subscriber");
        assert!(
            client
                .sessions()
                .await
                .unwrap()
                .iter()
                .any(|session| session.id == info.id)
        );

        let mut second = client
            .attach(&info.id, "second", 24, 80, false)
            .await
            .expect("reattach kept session alive");
        assert!(matches!(
            next_frame(&mut second.frames).await,
            EventFrame::Hello(_)
        ));
        let snap_seq = match next_frame(&mut second.frames).await {
            EventFrame::PaneSnapshot { seq, .. } => seq,
            other => panic!("second frame is the reattach snapshot, got {other:?}"),
        };
        let (_, rows, cols, ansi) = client.snapshot(&info.id).await.expect("snapshot retained");
        let screen = crate::cmd::session::snapshot_text(rows, cols, &ansi);
        assert!(
            screen.contains("marker-one"),
            "reattach snapshot retained first output: {screen:?}"
        );

        second
            .control
            .send(AttachControl::Input(b"marker-two\n".to_vec()))
            .await
            .expect("second input channel is open");
        let mut second_echo = Vec::new();
        let mut first_delta_seq = None;
        while !String::from_utf8_lossy(&second_echo).contains("marker-two") {
            match next_frame(&mut second.frames).await {
                EventFrame::PaneDelta { seq, bytes, .. } => {
                    if first_delta_seq.is_none() {
                        first_delta_seq = Some(seq);
                    }
                    second_echo.extend_from_slice(&bytes);
                }
                other => panic!("expected second client's pane delta, got {other:?}"),
            }
        }
        assert_eq!(first_delta_seq, Some(snap_seq + 1));

        client
            .kill(&info.id)
            .await
            .expect("kill reattached session");
        loop {
            match next_frame(&mut second.frames).await {
                EventFrame::SessionExit { session, .. } => {
                    assert_eq!(session, info.id);
                    break;
                }
                EventFrame::PaneDelta { .. } | EventFrame::PaneSnapshot { .. } => continue,
                other => panic!("unexpected frame while awaiting exit: {other:?}"),
            }
        }
        server.abort();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), server)
                .await
                .expect("test server task stops promptly")
                .is_err(),
            "aborted server task reports cancellation"
        );
        drop(root); // owns and removes the private socket directory
    }

    /// A session opened by a session is marked with it (only when the claimed
    /// parent really is a live session), the marker reaches the roster, and an
    /// explicit kill of the parent closes the child.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn sessions_opened_by_a_session_carry_and_follow_their_parent() {
        let _state = crate::daemon::support::IsolatedState::new();
        let (svc, _events) = service(0);
        let sh = thegn_core::util::which_path("sh").unwrap_or_else(|| "/bin/sh".into());
        let spec = |parent: Option<&str>| OpenSpec {
            argv: vec![sh.clone(), "-c".into(), "while :; do sleep 1; done".into()],
            rows: 24,
            cols: 80,
            parent_session: parent.map(str::to_string),
            ..Default::default()
        };
        let tui = svc.open(spec(None)).await.expect("open the parent");
        assert_eq!(tui.parent_session, None);
        let pane = svc.open(spec(Some(&tui.id))).await.expect("open a child");
        assert_eq!(pane.parent_session.as_deref(), Some(tui.id.as_str()));
        let forged = svc
            .open(spec(Some("not-a-session")))
            .await
            .expect("an unknown parent is ignored, not an error");
        assert_eq!(
            forged.parent_session, None,
            "only a live session can be a parent"
        );

        let rows = svc.list_sessions().await.unwrap();
        let listed = rows.iter().find(|r| r.id == pane.id).expect("child listed");
        assert_eq!(listed.parent_session.as_deref(), Some(tui.id.as_str()));

        svc.kill(&tui.id).await.unwrap();
        let outcome = svc
            .wait(
                &pane.id,
                thegn_svc::control::WaitCondition::Exited,
                Some(10_000),
            )
            .await
            .expect("the child is closed with its parent");
        assert!(outcome.matched, "the child exited");
        svc.kill(&forged.id).await.unwrap();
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
        super::super::fork::set_test_handoff_writer(Some(controlled_fork_handoff));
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
        super::super::fork::set_test_handoff_writer(Some(controlled_fork_handoff));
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

    /// A daemon keeps its boot config as a fallback, but an agent open uses the
    /// current per-request config. The retained recipe must use that same
    /// provider or a later live fork can select a different native command
    /// than the provider that actually launched.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn agent_open_retains_the_provider_used_by_fresh_resolution() {
        let state = crate::daemon::support::IsolatedState::new();
        let worktree = tempfile::tempdir().expect("isolated worktree");
        let config_dir = state.config_home().join("thegn");
        std::fs::create_dir_all(&config_dir).expect("config directory");
        std::fs::write(
            config_dir.join("config.toml"),
            "[sandbox]\nenabled = false\n\n[[agents]]\nname = \"worker\"\ncommand = \"sh\"\nprovider = \"codex\"\n",
        )
        .expect("fresh config");

        let mut boot = thegn_core::config::Config::default();
        boot.sandbox.enabled = false;
        boot.agents.push(thegn_core::config::NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            drawer_scope: Default::default(),
            drawer_cwd: Default::default(),
            name: "worker".into(),
            command: "sh".into(),
            hints: Vec::new(),
            provider: Some("claude".into()),
            harness: None,
            resume: false,
            route_via_proxy: false,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
        });
        let (svc, _events) = service_with_config(0, boot);
        // Model a config change after service construction: the daemon starts
        // with the Claude snapshot, then the request reloads the Codex entry.
        crate::config_source::install(Vec::new(), None);

        let source = svc
            .open(OpenSpec {
                cwd: Some(worktree.path().to_string_lossy().into_owned()),
                worktree: Some(worktree.path().to_string_lossy().into_owned()),
                rows: 24,
                cols: 80,
                agent: Some(thegn_svc::control::AgentLaunch {
                    agent: "worker".into(),
                    backend: None,
                    prompt: String::new(),
                    headless: Some(false),
                    bind_worktree: false,
                    resume: None,
                    continue_last: false,
                    stage: None,
                    permissions: Vec::new(),
                    widen_permissions: false,
                    fork: false,
                    native_session_id: Some("native-codex".into()),
                }),
                ..Default::default()
            })
            .await
            .expect("open configured agent");

        let recipe = svc
            .sessions
            .lock()
            .await
            .get(&source.id)
            .and_then(|entry| entry.recipe.clone())
            .expect("agent recipe retained");
        assert!(matches!(
            &recipe,
            thegn_core::session_fork::DaemonRecipe::Agent { harness, .. }
                if harness == "codex"
        ));

        // The later fork plan must be built from that retained recipe, so a
        // provider change cannot make the launched Codex session look like a
        // Claude source (or vice versa).
        let source_id = source.id.clone();
        let source = svc
            .sessions
            .lock()
            .await
            .get(&source_id)
            .and_then(super::super::fork::source)
            .expect("fork source");
        let plan = thegn_core::session_fork::ForkRequest {
            source,
            options: Default::default(),
        }
        .plan()
        .expect("fork plan");
        match plan {
            thegn_core::session_fork::ForkPlan::Harness {
                harness, command, ..
            } => {
                assert_eq!(harness, "codex");
                assert!(command.starts_with("codex fork "), "got {command}");
            }
            other => panic!("fresh configured agent must retain a harness plan: {other:?}"),
        }
        svc.kill(&source_id).await.expect("kill source");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn sessions_open_preserves_identity_from_fresh_named_agent_config() {
        let state = crate::daemon::support::IsolatedState::new();
        let worktree = tempfile::tempdir().expect("isolated worktree");
        let config_dir = state.config_home().join("thegn");
        std::fs::create_dir_all(&config_dir).expect("config directory");
        std::fs::write(
            config_dir.join("config.toml"),
            "[sandbox]\nenabled = false\n\n[[agents]]\nname = \"claude-opus\"\ncommand = \"sh -c 'sleep 30'\"\n",
        )
        .expect("fresh config");
        crate::config_source::install(Vec::new(), None);

        let mut boot = thegn_core::config::Config::default();
        boot.sandbox.enabled = false;
        let (svc, _events) = service_with_config(0, boot);
        let opened = svc
            .open(OpenSpec {
                cwd: Some(worktree.path().to_string_lossy().into_owned()),
                worktree: Some(worktree.path().to_string_lossy().into_owned()),
                rows: 24,
                cols: 80,
                agent: Some(thegn_svc::control::AgentLaunch {
                    agent: "claude-opus".into(),
                    backend: None,
                    prompt: String::new(),
                    headless: Some(true),
                    bind_worktree: false,
                    resume: None,
                    continue_last: false,
                    stage: None,
                    permissions: Vec::new(),
                    widen_permissions: false,
                    fork: false,
                    native_session_id: None,
                }),
                ..Default::default()
            })
            .await
            .expect("open agent from fresh config");

        let rows = svc.list_sessions().await.expect("list sessions");
        let row = rows
            .iter()
            .find(|row| row.id == opened.id)
            .expect("live row");
        assert!(row.agent);
        assert_eq!(row.state.as_deref(), Some("idle"));

        svc.kill(&opened.id).await.expect("kill agent session");
        svc.shutdown_sessions().await;
        drop(state);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous Git fixture in a test"
    )]
    async fn sessions_open_holds_prompt_file_through_prepare_until_actor_teardown() {
        use std::os::unix::fs::PermissionsExt;

        let worktree = tempfile::Builder::new()
            .prefix("thegn-prompt-session-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .expect("private worktree");
        let state = crate::daemon::support::IsolatedState::new();
        let config_dir = state.config_home().join("thegn");
        std::fs::create_dir_all(&config_dir).expect("config directory");
        std::fs::write(
            config_dir.join("config.toml"),
            "[sandbox]\nenabled = false\n\n[[agents]]\nname = \"filer\"\ncommand = \"sh -c 'cat {prompt_file} >/dev/null; sleep 30'\"\n",
        )
        .expect("fresh config");
        crate::config_source::install(Vec::new(), None);
        let status = thegn_core::util::git_cmd(worktree.path())
            .args(["init", "-q"])
            .status()
            .expect("initialize worktree repository");
        assert!(status.success(), "git init succeeds");

        let mut cfg = thegn_core::config::Config::default();
        cfg.sandbox.enabled = false;
        cfg.agents.push(thegn_core::config::NamedCommand {
            backends: Vec::new(),
            drawer_scope: Default::default(),
            drawer_cwd: Default::default(),
            name: "filer".into(),
            command: "sh -c 'cat {prompt_file} >/dev/null; sleep 30'".into(),
            hints: Vec::new(),
            provider: None,
            harness: None,
            resume: false,
            route_via_proxy: false,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
        });
        let (svc, _events) = service_with_config(0, cfg);
        let open = || OpenSpec {
            rows: 24,
            cols: 80,
            worktree: Some(worktree.path().to_string_lossy().into_owned()),
            agent: Some(thegn_svc::control::AgentLaunch {
                agent: "filer".into(),
                backend: None,
                prompt: "service-held-prompt".into(),
                headless: Some(true),
                bind_worktree: false,
                resume: None,
                continue_last: false,
                stage: None,
                permissions: Vec::new(),
                widen_permissions: false,
                fork: false,
                native_session_id: None,
            }),
            ..OpenSpec::default()
        };

        let first = svc.open(open()).await.expect("open first session");
        let prompt_dir = worktree.path().join(".git/thegn-task");
        let first_prompt = std::fs::read_dir(&prompt_dir)
            .expect("prompt directory")
            .map(|entry| entry.expect("prompt entry").path())
            .next()
            .expect("first prompt file");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&first_prompt)
            .expect("open prompt metadata handle")
            .set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(60))
            .expect("age prompt file");

        let second = svc.open(open()).await.expect("second prepare session");
        assert!(
            first_prompt.exists(),
            "the live session prompt survives sweep"
        );

        svc.kill(&first.id).await.expect("kill first session");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while first_prompt.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "teardown removes prompt file"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        svc.kill(&second.id).await.expect("kill second session");
        svc.shutdown_sessions().await;
        drop(state);
    }

    /// THE-121: `session open --stage` is headless, so it never reaches the
    /// compositor's PTY drain. The daemon event observer must stamp both a clean
    /// and a failed headless process exit, with duplicate observers remaining
    /// harmless.
    #[tokio::test]
    async fn daemon_session_exit_stamps_a_headless_dispatch_once() {
        use crate::daemon::pipeline_retry;
        use thegn_core::issue::{AgentDispatchStatus as St, NewDispatch};
        use thegn_core::store::NotificationStore;

        let (svc, rx) = service(0);
        let (row_id, failed_row_id) = {
            let db = svc.db.lock().unwrap();
            let id = db
                .put_agent_dispatch(NewDispatch {
                    session_id: Some("s-headless"),
                    stage: Some("code"),
                    ..NewDispatch::new("linear:THE-121", "/wt/121", "claude")
                })
                .unwrap();
            db.update_dispatch_status(id, St::Running).unwrap();
            let failed = db
                .put_agent_dispatch(NewDispatch {
                    session_id: Some("s-headless-failed"),
                    stage: Some("code"),
                    ..NewDispatch::new("linear:THE-121", "/wt/122", "claude")
                })
                .unwrap();
            db.update_dispatch_status(failed, St::Running).unwrap();
            (id, failed)
        };
        let svc = Arc::new(svc);
        pipeline_retry::spawn(svc.clone(), rx);
        svc.emit(EventFrame::SessionExit {
            session: "s-headless".into(),
            code: Some(0),
        });
        svc.emit(EventFrame::SessionExit {
            session: "s-headless-failed".into(),
            code: Some(9),
        });

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        let (first, failed) = loop {
            let (row, failed) = {
                let db = svc.db.lock().unwrap();
                (
                    db.get_dispatch(row_id).unwrap().unwrap(),
                    db.get_dispatch(failed_row_id).unwrap().unwrap(),
                )
            };
            if row.exited_at_ms.is_some() && failed.exited_at_ms.is_some() {
                break (row, failed);
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "exit was not stamped"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        assert_eq!(first.exit_code, Some(0));
        assert_eq!(first.status, St::Running, "exit is not a verdict");
        assert_eq!(failed.exit_code, Some(9));
        assert_eq!(failed.status, St::Running, "exit is not a verdict");

        // Model the adopted-pane observer seeing the same event after the
        // daemon observer. The first observation is the durable exit fact.
        {
            let db = svc.db.lock().unwrap();
            let run = db.dispatch_run_ref(row_id).unwrap().unwrap();
            assert_eq!(
                db.stamp_dispatch_exit(&run, Some(9)).unwrap(),
                thegn_core::issue::ExitStamp::AlreadyStamped
            );
        }
        let repeated = svc
            .db
            .lock()
            .unwrap()
            .get_dispatch(row_id)
            .unwrap()
            .unwrap();
        assert_eq!(repeated.exit_code, Some(0));
        assert_eq!(repeated.exited_at_ms, first.exited_at_ms);
    }

    /// The exit observer's contract (THE-86), driven as a stub: a synthetic
    /// nonzero exit on a headless row's session. It ignores the terminal screen
    /// and parks because the session event has no typed exit category.
    #[tokio::test]
    async fn transport_retry_observer_stamps_waiting_human_and_note_never_terminal() {
        use crate::daemon::pipeline_retry;
        use thegn_core::control_wire::EventFrame;
        use thegn_core::issue::{AgentDispatchStatus as St, NewDispatch};
        use thegn_core::store::NotificationStore;

        let (svc, _rx) = service(0);
        // A headless pipeline row mid-flight, run by session "s-retry".
        let row_id = {
            let db = svc.db.lock().unwrap();
            let id = db
                .put_agent_dispatch(NewDispatch {
                    session_id: Some("s-retry"),
                    stage: Some("code"),
                    ..NewDispatch::new("linear:THE-86", "/wt/86", "aider")
                })
                .unwrap();
            // Mid-flight means running: a queued row cannot be parked (THE-242).
            db.update_dispatch_status(id, thegn_core::issue::AgentDispatchStatus::Running)
                .unwrap();
            id
        };

        // The corpse has transport-looking output, but the screen is untrusted
        // and nobody was attached. The stamps and human-review park are pinned.
        let tomb = super::super::tombstone::Tombstone {
            attached: 0,
            final_screen: EventFrame::PaneSnapshot {
                session: "s-retry".into(),
                seq: 0,
                cols: 80,
                rows: 24,
                bytes: b"Connection error. SDK retry budget exhausted".to_vec(),
            },
            ..super::super::tombstone::tests::tomb("s-retry", Some(1))
        };
        svc.tombs
            .lock()
            .await
            .insert("s-retry".into(), tomb, now_ms());

        // A limit-looking screen is ignored; absent typed evidence parks.
        let tomb = super::super::tombstone::Tombstone {
            final_screen: EventFrame::PaneSnapshot {
                session: "s-retry".into(),
                seq: 0,
                cols: 80,
                rows: 24,
                bytes: b"You have hit your weekly limit".to_vec(),
            },
            ..super::super::tombstone::tests::tomb("s-limit", Some(1))
        };
        let limit_row = {
            let db = svc.db.lock().unwrap();
            let id = db
                .put_agent_dispatch(NewDispatch {
                    session_id: Some("s-limit"),
                    stage: Some("code"),
                    ..NewDispatch::new("linear:THE-86", "/wt/86", "aider")
                })
                .unwrap();
            db.update_dispatch_status(id, thegn_core::issue::AgentDispatchStatus::Running)
                .unwrap();
            id
        };
        svc.tombs
            .lock()
            .await
            .insert("s-limit".into(), tomb, now_ms());

        // Drive both synthetic exits through the observer's real path.
        pipeline_retry::handle_exit(&svc, "s-retry", Some(1), None)
            .await
            .expect("transport exit handled");
        pipeline_retry::handle_exit(&svc, "s-limit", Some(1), None)
            .await
            .expect("limit exit handled");

        let (row, limit) = {
            let db = svc.db.lock().unwrap();
            (
                db.get_dispatch(row_id).unwrap().unwrap(),
                db.get_dispatch(limit_row).unwrap().unwrap(),
            )
        };
        assert_eq!(row.status, St::WaitingHuman);
        assert!(row.note.is_some(), "the attempt note is the durable ledger");
        assert_ne!(row.status, St::Done, "the observer never finishes a row");
        assert_ne!(row.status, St::Failed, "the observer never fails a row");
        assert_eq!(limit.status, St::WaitingHuman);
        assert!(
            limit
                .note
                .as_deref()
                .unwrap_or_default()
                .contains("final screen is untrusted")
        );
    }

    /// A concurrent human verdict wins after unknown exit evidence parks
    /// the row; the observer does not launch or overwrite the verdict.
    #[tokio::test]
    async fn unknown_exit_preserves_a_row_closed_concurrently_after_park() {
        use crate::daemon::pipeline_retry;
        use thegn_core::control_wire::EventFrame;
        use thegn_core::issue::{AgentDispatchStatus as St, NewDispatch};
        use thegn_core::store::NotificationStore;

        let mut cfg = thegn_core::config::Config::default();
        cfg.pipeline.transport_retry.backoff_ms = 150;
        let (svc, _rx) = service_with_config(0, cfg);
        // A screen hint is not consulted and cannot reach an automatic retry.
        let row_id = {
            let db = svc.db.lock().unwrap();
            let id = db
                .put_agent_dispatch(NewDispatch {
                    session_id: Some("s-race"),
                    stage: Some("code"),
                    ..NewDispatch::new("linear:THE-86", "/wt/86", "claude")
                })
                .unwrap();
            // A queued row cannot be parked (THE-242): the exiting run was running.
            db.update_dispatch_status(id, thegn_core::issue::AgentDispatchStatus::Running)
                .unwrap();
            id
        };
        let tomb = super::super::tombstone::Tombstone {
            attached: 0,
            final_screen: EventFrame::PaneSnapshot {
                session: "s-race".into(),
                seq: 0,
                cols: 80,
                rows: 24,
                bytes: b"Connection error. SDK retry budget exhausted".to_vec(),
            },
            ..super::super::tombstone::tests::tomb("s-race", Some(1))
        };
        svc.tombs
            .lock()
            .await
            .insert("s-race".into(), tomb, now_ms());

        // The concurrent verdict wins as soon as the observer parks the row.
        let flipper = {
            let db_handle = svc.db.clone();
            tokio::spawn(async move {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    {
                        let db = db_handle.lock().unwrap();
                        if db.get_dispatch(row_id).unwrap().unwrap().status == St::WaitingHuman {
                            db.update_dispatch_status(row_id, St::Done).unwrap();
                            break;
                        }
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the observer never parked the row"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
        };

        pipeline_retry::handle_exit(&svc, "s-race", Some(1), None)
            .await
            .expect("transport exit handled");
        flipper.await.unwrap();

        let row = {
            let db = svc.db.lock().unwrap();
            db.get_dispatch(row_id).unwrap().unwrap()
        };
        assert_eq!(row.status, St::Done, "the Lead's verdict must survive");
        assert_eq!(
            svc.db
                .lock()
                .unwrap()
                .dispatch_retry_attempt(row_id)
                .unwrap(),
            Some(0),
            "missing typed evidence did not spend a durable attempt"
        );
        let note = row.note.unwrap_or_default();
        assert!(note.contains("final screen is untrusted"), "{note}");
        assert!(!note.contains("relaunch failed"), "{note}");
    }

    fn transport_tomb(session: &str) -> super::super::tombstone::Tombstone {
        use thegn_core::control_wire::EventFrame;
        super::super::tombstone::Tombstone {
            attached: 0,
            final_screen: EventFrame::PaneSnapshot {
                session: session.into(),
                seq: 0,
                cols: 80,
                rows: 24,
                bytes: b"Connection error. SDK retry budget exhausted".to_vec(),
            },
            ..super::super::tombstone::tests::tomb(session, Some(1))
        }
    }

    async fn wait_parked(svc: &DaemonService, ids: &[i64]) {
        use thegn_core::issue::AgentDispatchStatus as St;
        use thegn_core::store::NotificationStore;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let all = {
                let db = svc.db.lock().unwrap();
                ids.iter()
                    .all(|id| db.get_dispatch(*id).unwrap().unwrap().status == St::WaitingHuman)
            };
            if all {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "rows were not parked"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// THE-265: the native id assigned at launch is made durable by the exit
    /// observer, fenced to the run that owned the session; an id for a session
    /// the row no longer carries is never recorded.
    #[tokio::test]
    async fn exit_observer_records_the_native_id_fenced_to_its_run() {
        use crate::daemon::pipeline_retry;
        use thegn_core::issue::NewDispatch;
        use thegn_core::store::NotificationStore;

        let (svc, _rx) = service(0);
        let (cur, other) = {
            let db = svc.db.lock().unwrap();
            let cur = db
                .put_agent_dispatch(NewDispatch {
                    session_id: Some("s-cur"),
                    stage: Some("code"),
                    ..NewDispatch::new("linear:THE-265", "/wt/n1", "aider")
                })
                .unwrap();
            let other = db
                .put_agent_dispatch(NewDispatch {
                    session_id: Some("s-new-run"),
                    stage: Some("code"),
                    ..NewDispatch::new("linear:THE-265", "/wt/n2", "aider")
                })
                .unwrap();
            // A queued row cannot be parked (THE-242): the exiting runs were running.
            for id in [cur, other] {
                db.update_dispatch_status(id, thegn_core::issue::AgentDispatchStatus::Running)
                    .unwrap();
            }
            (cur, other)
        };
        for (sid, native) in [("s-cur", "native-cur"), ("s-old-run", "native-old")] {
            svc.native_ids
                .lock()
                .unwrap()
                .insert(sid.into(), native.into());
            let mut t = transport_tomb(sid);
            t.final_screen = EventFrame::PaneSnapshot {
                session: sid.into(),
                seq: 0,
                cols: 80,
                rows: 24,
                bytes: b"plain failure".to_vec(),
            };
            svc.tombs.lock().await.insert(sid.into(), t, now_ms());
        }
        pipeline_retry::handle_exit(&svc, "s-cur", Some(1), None)
            .await
            .unwrap();
        // The row `other` has moved on to "s-new-run"; "s-old-run" is stale.
        // (No row carries it, so there is nothing to record against.)
        pipeline_retry::handle_exit(&svc, "s-old-run", Some(1), None)
            .await
            .unwrap();
        let db = svc.db.lock().unwrap();
        let run = db.dispatch_run_ref(cur).unwrap().unwrap();
        assert_eq!(
            db.dispatch_native_session(&run).unwrap().as_deref(),
            Some("native-cur")
        );
        let run = db.dispatch_run_ref(other).unwrap().unwrap();
        assert_eq!(db.dispatch_native_session(&run).unwrap(), None);
        assert!(
            svc.native_ids.lock().unwrap().is_empty(),
            "entries consumed"
        );
    }

    /// THE-266: row A sitting in a long backoff must not delay row B's
    /// classification. Pre-fix the receive loop awaited A's whole retry cycle
    /// inline, so B was never parked inside the window.
    #[tokio::test]
    async fn transport_backoff_of_one_row_does_not_block_another() {
        use crate::daemon::pipeline_retry;
        use thegn_core::issue::NewDispatch;
        use thegn_core::store::NotificationStore;

        let mut cfg = thegn_core::config::Config::default();
        cfg.pipeline.transport_retry.backoff_ms = 60_000;
        let (svc, rx) = service_with_config(0, cfg);
        let ids: Vec<i64> = ["a", "b"]
            .iter()
            .map(|n| {
                let db = svc.db.lock().unwrap();
                let id = db
                    .put_agent_dispatch(NewDispatch {
                        session_id: Some(&format!("s-{n}")),
                        stage: Some("code"),
                        ..NewDispatch::new("linear:THE-266", &format!("/wt/{n}"), "claude")
                    })
                    .unwrap();
                // A queued row cannot be parked (THE-242): the exiting run was running.
                db.update_dispatch_status(id, thegn_core::issue::AgentDispatchStatus::Running)
                    .unwrap();
                id
            })
            .collect();
        for n in ["a", "b"] {
            let sid = format!("s-{n}");
            svc.tombs
                .lock()
                .await
                .insert(sid.clone(), transport_tomb(&sid), now_ms());
        }
        let svc = Arc::new(svc);
        pipeline_retry::spawn(svc.clone(), rx);
        svc.emit(EventFrame::SessionExit {
            session: "s-a".into(),
            code: Some(1),
        });
        svc.emit(EventFrame::SessionExit {
            session: "s-b".into(),
            code: Some(1),
        });
        wait_parked(&svc, &ids).await;
    }

    /// THE-266: an exit the bounded broadcast dropped is recovered from the
    /// durable roster + tombstone instead of being lost.
    #[tokio::test]
    async fn lagged_receiver_reconciles_missed_exits_from_durable_state() {
        use crate::daemon::pipeline_retry;
        use thegn_core::issue::NewDispatch;
        use thegn_core::store::NotificationStore;

        let mut cfg = thegn_core::config::Config::default();
        cfg.pipeline.transport_retry.backoff_ms = 60_000;
        let (svc, rx) = service_with_config(0, cfg);
        let id = {
            let db = svc.db.lock().unwrap();
            let id = db
                .put_agent_dispatch(NewDispatch {
                    session_id: Some("s-lag"),
                    stage: Some("code"),
                    ..NewDispatch::new("linear:THE-266", "/wt/lag", "claude")
                })
                .unwrap();
            db.update_dispatch_status(id, thegn_core::issue::AgentDispatchStatus::Running)
                .unwrap();
            id
        };
        svc.tombs
            .lock()
            .await
            .insert("s-lag".into(), transport_tomb("s-lag"), now_ms());
        let svc = Arc::new(svc);
        // The frame for s-lag is followed by more than the channel capacity
        // (64) before the observer first polls, so it is overwritten.
        svc.emit(EventFrame::SessionExit {
            session: "s-lag".into(),
            code: Some(1),
        });
        for i in 0..80 {
            svc.emit(EventFrame::SessionExit {
                session: format!("filler-{i}"),
                code: Some(0),
            });
        }
        pipeline_retry::spawn(svc.clone(), rx);
        wait_parked(&svc, &[id]).await;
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

    #[tokio::test]
    async fn spawn_refuses_a_session_id_the_wire_cannot_carry() {
        // THE-3357: pane frame headers carry the session id behind a u16 length
        // prefix, so ids are bounded at creation; an oversized id is refused
        // before any PTY is opened or session registered.
        let (svc, _events) = service(0);
        let spawn = |id: String| {
            crate::daemon::fork::spawn_session(
                &svc,
                crate::daemon::fork::SpawnRequest {
                    id,
                    argv: vec!["true".into()],
                    cwd: None,
                    env: Vec::new(),
                    rows: 24,
                    cols: 80,
                    worktree: None,
                    program: "true".into(),
                    agent_launch: false,
                    recipe: None,
                    forked_from: None,
                    parent_session: None,
                    handoff: None,
                    prompt_file: None,
                    secret_env_file: None,
                },
            )
        };
        let long = "s".repeat(thegn_core::control_wire::MAX_FEED_SESSION_LEN + 1);
        assert!(matches!(
            spawn(long).await,
            Err(ControlError::InvalidArgument(_))
        ));
        assert!(matches!(
            spawn(String::new()).await,
            Err(ControlError::InvalidArgument(_))
        ));
        assert!(svc.sessions.lock().await.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn spawn_refused_after_open_reaps_the_child() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::Builder::new()
            .prefix("thegn-refused-spawn-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .expect("private spawn fixture directory");
        let sh = thegn_core::util::which_path("sh").unwrap_or_else(|| "/bin/sh".into());
        let (svc, _events) = service(0);
        let sessions = svc.sessions.lock().await;
        let spawn = crate::daemon::fork::spawn_session(
            &svc,
            crate::daemon::fork::SpawnRequest {
                id: "refused".into(),
                argv: vec![
                    sh,
                    "-c".into(),
                    "trap '' TERM HUP; echo $$ > c.pid; exec sleep 30".into(),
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
        assert!(svc.sessions.lock().await.is_empty());
        assert!(
            awaited_process_death(child_pid).await,
            "refused PTY child {child_pid} survived the spawn refusal"
        );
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
}

#[cfg(test)]
#[path = "service_tests/identity_env_tests.rs"]
mod identity_env_tests;

#[cfg(test)]
#[path = "service_tests/merge_claim_conflict_tests.rs"]
mod merge_claim_conflict_tests;
