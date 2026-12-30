//! Host-side LSP integration: the [`LspSupervisor`] (lazy, warm, per-worktree
//! server lifecycle) and the [`LspDiagnostics`] store that folds server-pushed
//! diagnostics into the existing Problems panel.
//!
//! The supervisor owns the [`thegn_svc::lsp::LspClient`] connections, keyed
//! by `(worktree_root, language)`. Servers are **never** started eagerly — the
//! first request for a `(root, lang)` spawns and initializes one, and it then
//! stays warm across tab switches (rust-analyzer's index is expensive). The
//! inner state is `Arc`-shared so an off-loop request task can lazily start and
//! reuse clients without blocking the render loop.
//!
//! Diagnostics arrive asynchronously on each client's reader thread and land
//! in the bounded [`thegn_svc::lsp::DiagnosticsSender`] bus. The host runs a
//! bridge thread (it owns the `TerminalWaker`; svc does not) that blocks on the
//! bus's single wake obligation and pulses the waker; the loop then drains a
//! bounded slice per iteration with [`drain_diagnostics`].
//!
//! Lifecycle: every client is registered on the bus under a supervisor-minted
//! generation. [`LspInner::reconcile_roots`] (driven off-loop from the host's
//! worktree set) retires closed worktrees' streams, frees their registry and
//! negative-cache slots, and tears the subprocesses down on a worker thread;
//! the store then drops exactly the retired streams' data, proven by the bus's
//! registration set rather than by any number carried on a publication.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::lsp_admission::{AdmittedClient, RootAdmission};
use thegn_core::config::Config;
use thegn_svc::lsp::{
    CancelToken, DiagnosticKey, DiagnosticsReceiver, DiagnosticsSender, LspClient, LspDiagnostic,
    LspError, LspHealth, LspSeverity, PublishedDiagnostics, Registry, StreamKey, limits,
};

use crate::panel::{DiagnosticItem, Severity};

/// Shared LSP state, owned by the event loop and cloned into off-loop tasks.
pub struct LspSupervisor {
    inner: Arc<LspInner>,
    /// Receiver end of the diagnostics bus handed to clients; taken once by
    /// the host to drive the bridge thread and the budgeted drain.
    raw_rx: Option<DiagnosticsReceiver>,
}

/// One `(root, registry key)` slot: a started client under its registered
/// generation, or a cached "no server" (so we don't re-spawn on every
/// request). Negative-cache entries do not consume process caps and are
/// independently bounded; all slots are released by `LspInner::reconcile_roots`
/// or `LspInner::close`.
enum ClientSlot {
    Live {
        client: Arc<LspClient>,
        generation: u64,
        started_at: Instant,
        last_used: Instant,
        failures: u32,
    },
    Unavailable,
    Starting {
        cell: Arc<StartCell>,
        generation: u64,
    },
    Failed {
        until: Instant,
        failures: u32,
    },
}

/// Ensures a stale client extracted under the map lock is torn down only
/// after that lock has been released, including every early-return path.
struct DeferredClientTeardown {
    client: Option<Arc<LspClient>>,
    #[cfg(test)]
    probe: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Drop for DeferredClientTeardown {
    fn drop(&mut self) {
        if let Some(client) = self.client.take() {
            #[cfg(test)]
            let probe = self.probe.take();
            #[cfg(not(test))]
            let probe = None;
            teardown_off_loop_with_probe(vec![client], probe);
        }
    }
}

struct StartCell {
    result: Mutex<Option<Result<Arc<LspClient>, LspError>>>,
    ready: Condvar,
    #[cfg(test)]
    waiters: std::sync::atomic::AtomicUsize,
}

impl StartCell {
    fn new() -> Self {
        Self {
            result: Mutex::new(None),
            ready: Condvar::new(),
            #[cfg(test)]
            waiters: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn finish(&self, result: Result<Arc<LspClient>, LspError>) {
        let mut current = self.result.lock().unwrap();
        if current.is_none() {
            *current = Some(result);
            self.ready.notify_all();
        }
    }

    /// Block until the start finishes, or until `cancel` fires: a superseded
    /// lookup coalesced behind a slow initializer must not keep its admission
    /// permit (and its thread) until the initialize timeout.
    fn wait(self: &Arc<Self>, cancel: Option<&CancelToken>) -> Result<Arc<LspClient>, LspError> {
        // Held for the whole wait: dropping the registration unregisters the
        // wake-up callback.
        let _cancel_registration = match cancel {
            Some(cancel) => {
                let cell = Arc::downgrade(self);
                Some(cancel.on_cancel(move || {
                    if let Some(cell) = cell.upgrade() {
                        // Taking the result lock orders this wake after the
                        // waiter's cancellation check, so it cannot be lost.
                        let _result = cell.result.lock();
                        cell.ready.notify_all();
                    }
                })?)
            }
            None => None,
        };
        #[cfg(test)]
        self.waiters
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut result = self.result.lock().unwrap();
        while result.is_none() {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(LspError::Cancelled);
            }
            result = self.ready.wait(result).unwrap();
        }
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(LspError::Cancelled);
        }
        result.as_ref().unwrap().clone()
    }
}

struct StartGuard<'a> {
    inner: &'a LspInner,
    root: &'a Path,
    key: &'a str,
    map_key: (PathBuf, String),
    cell: Arc<StartCell>,
    generation: u64,
    armed: bool,
}

impl StartGuard<'_> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StartGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = match self.inner.clients.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        if matches!(state.map.get(&self.map_key), Some(ClientSlot::Starting { cell, .. }) if Arc::ptr_eq(cell, &self.cell))
        {
            state.map.remove(&self.map_key);
        }
        drop(state);
        self.inner
            .diag_tx
            .retire(self.root, self.key, self.generation);
        self.cell
            .finish(Err(LspError::Protocol("LSP start aborted".into())));
    }
}

const LSP_RESTART_STABILITY: Duration = Duration::from_secs(10);

/// Maximum live or starting language-server processes across the host.
const MAX_TOTAL_INSTANCES: usize = 64;
/// Bound cached unavailable and failed slots independently of process caps.
const MAX_NEGATIVE_CACHE_ENTRIES: usize = limits::MAX_ROOTS * limits::MAX_SERVERS_PER_ROOT;
/// Most simultaneously live-or-starting servers of ONE registry key across every root.
// TODO(pin): primary sets this from a measurement
const MAX_INSTANCES_PER_LANGUAGE: usize = 16;
const _: () = assert!(MAX_INSTANCES_PER_LANGUAGE < limits::MAX_ROOTS);

fn start_backoff(failures: u32) -> Instant {
    let shift = failures.saturating_sub(1).min(6);
    let seconds = limits::START_BACKOFF_INITIAL_SECS
        .saturating_mul(1u64 << shift)
        .min(limits::START_BACKOFF_MAX_SECS);
    Instant::now() + Duration::from_secs(seconds)
}

/// Keying on the registry key (not the tree-sitter `Lang`) is what lets an
/// arbitrary language server — `zls`, `clangd`, an in-house DSL server — hold
/// a per-worktree instance.
type ClientMap = HashMap<(PathBuf, String), ClientSlot>;

fn make_negative_cache_room(map: &mut ClientMap) {
    let negative_count = map
        .values()
        .filter(|slot| matches!(slot, ClientSlot::Unavailable | ClientSlot::Failed { .. }))
        .count();
    if negative_count < MAX_NEGATIVE_CACHE_ENTRIES {
        return;
    }
    if let Some(key) = map.iter().find_map(|(key, slot)| {
        matches!(slot, ClientSlot::Unavailable | ClientSlot::Failed { .. }).then(|| key.clone())
    }) {
        map.remove(&key);
    }
}

/// One language server whose start failed and is inside its backoff window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedServer {
    /// Registry key (for example `rust`), untrusted text: sanitize before display.
    pub key: String,
    /// Consecutive failed starts recorded on the slot.
    pub failures: u32,
    /// Whole seconds until the next start attempt is allowed (at least 1).
    pub retry_in_secs: u64,
}

/// How the slots of one root are doing, counted from the client map. `Unavailable` ("no server installed") and expired backoff slots are not counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LspSlotCounts {
    /// Started clients (`ClientSlot::Live`).
    pub live: u32,
    /// Starts in flight (`ClientSlot::Starting`).
    pub starting: u32,
    /// Failed starts still inside their backoff window (`ClientSlot::Failed` with `now < until`).
    pub backing_off: u32,
}

/// The observable state of one language-server slot.
///
/// Teardown removes slots from the map, so no closed state exists in this
/// snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LspSlotState {
    Starting,
    Ready,
    Degraded { failures: u32 },
    Backoff { retry_in_secs: u64 },
}

/// A non-blocking snapshot of the live LSP resource footprint.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LspResourceCounts {
    /// Live clients and clients whose subprocess startup is in flight.
    pub total_clients: u32,
    /// Roots with at least one live or starting client.
    pub roots: u32,
}

/// The client map plus the worktree-root set it was last reconciled against.
/// Both live under one lock so a request for a root that was just closed can
/// never respawn a server behind a reconcile.
#[derive(Default)]
struct ClientState {
    map: ClientMap,
    /// `None` until the host first reconciles; afterwards only these roots
    /// may start servers.
    live: Option<HashSet<PathBuf>>,
    /// Epoch of the applied root set. Reconcile tasks can run out of order
    /// (they queue on this lock); an older epoch is never applied over a newer.
    epoch: u64,
    /// Epoch of the applied LSP configuration.
    config_epoch: u64,
}

pub struct LspInner {
    enabled: AtomicBool,
    /// `[lsp] require_containment`; applies to the next server start.
    require_containment: AtomicBool,
    /// The resolved server registry (built-ins + user `[[lsp.servers]]`). It is
    /// swappable on config reload; readers clone the Arc and release the lock
    /// before resolving or doing any other work.
    registry: RwLock<Arc<Registry>>,
    diag_tx: DiagnosticsSender,
    admission: RootAdmission,
    clients: Mutex<ClientState>,
    #[cfg(test)]
    teardown_probe: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl LspSupervisor {
    /// Build from config. Starts nothing; just records the policy + registry.
    pub fn from_config(cfg: &Config) -> Self {
        let (diag_tx, raw_rx) = thegn_svc::lsp::diagnostics_channel();
        LspSupervisor {
            inner: Arc::new(LspInner {
                enabled: AtomicBool::new(cfg.lsp.enabled),
                require_containment: AtomicBool::new(cfg.lsp.require_containment),
                registry: RwLock::new(Arc::new(Registry::build(&cfg.lsp.servers))),
                diag_tx,
                admission: RootAdmission::new(),
                clients: Mutex::new(ClientState::default()),
                #[cfg(test)]
                teardown_probe: Mutex::new(None),
            }),
            raw_rx: Some(raw_rx),
        }
    }

    /// Take the diagnostics receiver to drive the host bridge thread (once).
    pub fn take_diagnostics_rx(&mut self) -> Option<DiagnosticsReceiver> {
        self.raw_rx.take()
    }

    /// An `Arc` handle for use inside an off-loop (`spawn_blocking`) task.
    pub fn handle(&self) -> Arc<LspInner> {
        self.inner.clone()
    }
}

impl Drop for LspSupervisor {
    fn drop(&mut self) {
        self.inner.shutdown_all(LSP_QUIT_BUDGET);
    }
}

/// Grace for the LSP shutdown request and for the child's exit before kill.
const LSP_CLOSE_GRACE: std::time::Duration = std::time::Duration::from_millis(500);
/// One synchronous shutdown budget for all clients during host quit.
const LSP_QUIT_BUDGET: std::time::Duration = std::time::Duration::from_secs(1);
/// Stop idle language servers after thirty minutes, except the active worktree.
pub(crate) const LSP_IDLE_EVICT_AFTER: Duration = Duration::from_secs(30 * 60);
/// Check for idle language servers at most once per minute during hydration.
pub(crate) const LSP_EVICT_CHECK_EVERY: Duration = Duration::from_secs(60);

/// Gracefully close and drop clients on a worker thread, never the render/input
/// thread.
fn teardown_off_loop(clients: Vec<Arc<LspClient>>) {
    teardown_off_loop_with_probe(clients, None);
}

fn teardown_off_loop_with_probe(
    clients: Vec<Arc<LspClient>>,
    probe: Option<Arc<dyn Fn() + Send + Sync>>,
) {
    if clients.is_empty() {
        return;
    }
    let spawned = thegn_core::thread_name::try_spawn_named("thegn-lsp-down", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        if let Some(probe) = probe {
            probe();
        }
        for client in &clients {
            client.shutdown(LSP_CLOSE_GRACE);
        }
        drop(clients);
    });
    if let Err(error) = spawned {
        tracing::warn!(target: "thegn::lsp", %error, "LSP teardown thread failed to spawn");
    }
}

/// Whether `root` is an ssh or provider worktree. A language server runs
/// repository code (build scripts, proc macros), so this uses the op-grade
/// lookup: a state DB that exists but cannot be read refuses instead of
/// assuming local.
pub(crate) fn root_is_off_host(root: &Path) -> Result<bool, String> {
    crate::hydrate::worktree_is_off_host(root)
}

impl LspInner {
    fn registry(&self) -> Arc<Registry> {
        match self.registry.read() {
            Ok(registry) => registry.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Drain live clients synchronously within one total quit budget. Startup
    /// and negative-cache slots are intentionally left alone: a handle may
    /// outlive the supervisor and remain usable for future starts.
    fn shutdown_all(&self, budget: Duration) -> usize {
        let clients = {
            let mut state = match self.clients.lock() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
            let keys = state
                .map
                .iter()
                .filter(|(_, slot)| matches!(slot, ClientSlot::Live { .. }))
                .map(|(key, _)| key.clone())
                .collect::<Vec<_>>();
            let mut clients = Vec::with_capacity(keys.len());
            for (root, key) in keys {
                if let Some(ClientSlot::Live {
                    client, generation, ..
                }) = state.map.remove(&(root.clone(), key.clone()))
                {
                    self.diag_tx.retire(&root, &key, generation);
                    clients.push(client);
                }
            }
            clients
        };

        let count = clients.len();
        let deadline = Instant::now() + budget;
        for client in clients {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                drop(client);
                continue;
            }
            // LspClient::shutdown bounds protocol and process waits separately.
            // Splitting the remaining budget keeps their combined wait within
            // the single supervisor quit allowance.
            client.shutdown(LSP_CLOSE_GRACE.min(remaining / 2));
        }
        count
    }

    /// Resolve a file path to its registry key (the LSP tier), by extension.
    /// Pure; safe to call anywhere. `None` for an unregistered extension.
    pub fn resolve_key(&self, path: &str) -> Option<String> {
        self.registry().resolve_key(path)
    }

    /// Get the warm client for `(root, key)`, lazily spawning+initializing it on
    /// first use. **Blocks** (spawn + initialize) — call off the event loop.
    #[cfg(test)]
    pub fn client(&self, root: &Path, key: &str) -> Result<AdmittedClient, LspError> {
        self.client_with_cancel(root, key, None)
    }

    pub(crate) fn client_with_cancel(
        &self,
        root: &Path,
        key: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<AdmittedClient, LspError> {
        self.located_client(
            root,
            key,
            cancel,
            root_is_off_host,
            |root, key, diagnostics, generation| {
                self.start_local_client(root, key, diagnostics, generation)
            },
        )
    }

    /// Whether requests for `root` are refused because the worktree lives off
    /// this host. For a caller that fails before it would ask for a client,
    /// such as an outline whose file is not on this host. **Blocks** (state DB
    /// read) — call off the event loop.
    pub(crate) fn refuses_remote_root(&self, root: &Path) -> bool {
        self.enabled.load(Ordering::Acquire) && matches!(root_is_off_host(root), Ok(true))
    }

    /// Refuse an off-host root before admission: no permit, no slot, no
    /// starter. The answer is not cached, because a provider bring-up records
    /// the location after the worktree row exists.
    fn located_client(
        &self,
        root: &Path,
        key: &str,
        cancel: Option<&CancelToken>,
        off_host: impl Fn(&Path) -> Result<bool, String>,
        start: impl FnOnce(&Path, &str, DiagnosticsSender, u64) -> Result<Arc<LspClient>, LspError>,
    ) -> Result<AdmittedClient, LspError> {
        // Disabled LSP is not a remote-worktree problem, and needs no DB read.
        if !self.enabled.load(Ordering::Acquire) {
            return Err(LspError::NotAvailable);
        }
        match off_host(root) {
            Ok(true) => return Err(LspError::RemoteWorktree),
            Ok(false) => {}
            Err(error) => return Err(LspError::Spawn(error)),
        }
        self.admitted_with(root, key, cancel, off_host, start)
    }

    fn start_local_client(
        &self,
        root: &Path,
        key: &str,
        diagnostics: DiagnosticsSender,
        generation: u64,
    ) -> Result<Arc<LspClient>, LspError> {
        let registry = self.registry();
        let Some(spec) = registry.resolve(key) else {
            return Err(LspError::NotAvailable);
        };
        // Join the shared aggregate slice, like every pane and background
        // job. rust-analyzer alone can take gigabytes — a language server
        // is exactly the background hog the slice exists to bound. The
        // wrap is fail-safe: no published policy / unusable systemd-run ⇒
        // the server spawns unwrapped, with the degraded case logged once
        // per process. Off-loop, so the wrap's probe spawn is fine here. The
        // recorded executable identity is re-checked right before spawn.
        let (resolved_path, identity) = thegn_svc::lsp::resolve_server_executable(
            &spec.command,
            std::env::var_os("PATH").as_deref(),
        )?;
        let resolved = resolved_path.to_str().ok_or_else(|| {
            LspError::Spawn("resolved language server path is not valid UTF-8".into())
        })?;
        let mut argv = spec.argv();
        argv[0] = resolved.to_string();
        let (argv, wrap) = thegn_core::sandbox_cpucap::wrap_background_argv_reporting(argv);
        self.containment_gate(wrap)?;
        if matches!(
            wrap,
            thegn_core::sandbox_cpucap::BackgroundWrap::ScopeUnusable
                | thegn_core::sandbox_cpucap::BackgroundWrap::NotInSlice
        ) {
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    target: "thegn::lsp",
                    server = %key,
                    "language servers run outside the thegn slice"
                );
            }
        }
        thegn_svc::lsp::reattest_server_executable(&resolved_path, &identity)?;
        let client = LspClient::start_argv_with_identity(
            &argv,
            &spec.language_id,
            root,
            diagnostics,
            key.to_string(),
            generation,
        )?;
        client.initialize(root)?;
        Ok(Arc::new(client))
    }

    fn admitted_with(
        &self,
        root: &Path,
        key: &str,
        cancel: Option<&CancelToken>,
        off_host: impl Fn(&Path) -> Result<bool, String>,
        start: impl FnOnce(&Path, &str, DiagnosticsSender, u64) -> Result<Arc<LspClient>, LspError>,
    ) -> Result<AdmittedClient, LspError> {
        let permit = self.admission.admit(root, cancel)?;
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(LspError::Cancelled);
        }
        match off_host(root) {
            Ok(true) => return Err(LspError::RemoteWorktree),
            Ok(false) => {}
            Err(error) => return Err(LspError::Spawn(error)),
        }
        let client = self.client_with_inner(root, key, cancel, start)?;
        Ok(AdmittedClient::new(permit, client))
    }

    /// `LspInner::client` with an injectable starter (tests drive the
    /// lifecycle with in-memory transports). The starter receives the bus and
    /// the freshly registered generation it must publish under.
    #[cfg(test)]
    pub(crate) fn client_with(
        &self,
        root: &Path,
        key: &str,
        start: impl FnOnce(&Path, &str, DiagnosticsSender, u64) -> Result<Arc<LspClient>, LspError>,
    ) -> Result<Arc<LspClient>, LspError> {
        self.client_with_inner(root, key, None, start)
    }

    /// `client_with`, where a caller coalesced behind another caller's start
    /// stops waiting with `Cancelled` once `cancel` fires.
    fn client_with_inner(
        &self,
        root: &Path,
        key: &str,
        cancel: Option<&CancelToken>,
        start: impl FnOnce(&Path, &str, DiagnosticsSender, u64) -> Result<Arc<LspClient>, LspError>,
    ) -> Result<Arc<LspClient>, LspError> {
        if !self.enabled.load(Ordering::Acquire) {
            return Err(LspError::NotAvailable);
        }
        // Bounds on the borrowed inputs, before anything is cloned.
        if root.as_os_str().is_empty()
            || root.as_os_str().as_encoded_bytes().len() > limits::MAX_IDENTITY_BYTES
            || key.is_empty()
            || key.len() > limits::MAX_IDENTITY_BYTES
        {
            return Err(LspError::Bounded("LSP authority identity limit".into()));
        }
        let map_key = (root.to_path_buf(), key.to_string());
        let mut stale_client = DeferredClientTeardown {
            client: None,
            #[cfg(test)]
            probe: self
                .teardown_probe
                .lock()
                .ok()
                .and_then(|probe| probe.clone()),
        };
        let (cell, generation, previous_failures, restart_backoff) = {
            let mut state = self
                .clients
                .lock()
                .map_err(|_| LspError::Protocol("LSP client map poisoned".into()))?;
            if !self.enabled.load(Ordering::Acquire) {
                return Err(LspError::NotAvailable);
            }
            if state.live.as_ref().is_some_and(|live| !live.contains(root)) {
                return Err(LspError::NotAvailable);
            }
            let mut previous_failures = 0;
            let mut restart_backoff = false;
            if let Some(slot) = state.map.get_mut(&map_key) {
                match slot {
                    ClientSlot::Live {
                        client, last_used, ..
                    } if !client.is_closed() => {
                        *last_used = Instant::now();
                        return Ok(client.clone());
                    }
                    ClientSlot::Live { .. } => {
                        if let Some(ClientSlot::Live {
                            client,
                            generation,
                            started_at,
                            failures,
                            ..
                        }) = state.map.remove(&map_key)
                        {
                            self.diag_tx.retire(root, key, generation);
                            stale_client.client = Some(client);
                            previous_failures = if started_at.elapsed() < LSP_RESTART_STABILITY {
                                failures.saturating_add(1)
                            } else {
                                0
                            };
                            restart_backoff = previous_failures >= 2;
                        }
                    }
                    ClientSlot::Unavailable => return Err(LspError::NotAvailable),
                    ClientSlot::Starting { cell, .. } => {
                        let waiting = cell.clone();
                        drop(state);
                        return waiting.wait(cancel);
                    }
                    ClientSlot::Failed { until, .. } if Instant::now() < *until => {
                        return Err(LspError::Protocol("LSP start backoff active".into()));
                    }
                    ClientSlot::Failed { failures, .. } => {
                        previous_failures = *failures;
                        state.map.remove(&map_key);
                    }
                }
            }
            let root_known = state.map.iter().any(|((existing, _), slot)| {
                existing == root
                    && matches!(slot, ClientSlot::Live { .. } | ClientSlot::Starting { .. })
            });
            if state
                .map
                .values()
                .filter(|slot| {
                    matches!(slot, ClientSlot::Live { .. } | ClientSlot::Starting { .. })
                })
                .count()
                >= MAX_TOTAL_INSTANCES
            {
                return Err(LspError::Bounded("LSP total instance limit reached".into()));
            }
            if !root_known
                && state
                    .map
                    .iter()
                    .filter(|(_, slot)| {
                        matches!(slot, ClientSlot::Live { .. } | ClientSlot::Starting { .. })
                    })
                    .map(|((existing, _), _)| existing)
                    .collect::<HashSet<_>>()
                    .len()
                    >= limits::MAX_ROOTS
            {
                return Err(LspError::Bounded("LSP root limit reached".into()));
            }
            if state
                .map
                .iter()
                .filter(|((existing, _), slot)| {
                    existing == root
                        && matches!(slot, ClientSlot::Live { .. } | ClientSlot::Starting { .. })
                })
                .count()
                >= limits::MAX_SERVERS_PER_ROOT
            {
                return Err(LspError::Bounded(
                    "LSP servers-per-root limit reached".into(),
                ));
            }
            if state
                .map
                .iter()
                .filter(|((_, existing_key), slot)| {
                    existing_key == key
                        && matches!(slot, ClientSlot::Live { .. } | ClientSlot::Starting { .. })
                })
                .count()
                >= MAX_INSTANCES_PER_LANGUAGE
            {
                return Err(LspError::Bounded(
                    "LSP per-language instance limit reached".into(),
                ));
            }
            let generation = self.diag_tx.register(root, key)?;
            let cell = Arc::new(StartCell::new());
            state.map.insert(
                map_key.clone(),
                ClientSlot::Starting {
                    cell: cell.clone(),
                    generation,
                },
            );
            (cell, generation, previous_failures, restart_backoff)
        };
        if let Some(client) = stale_client.client.take() {
            teardown_off_loop(vec![client]);
        }

        let mut start_guard = StartGuard {
            inner: self,
            root,
            key,
            map_key: map_key.clone(),
            cell: cell.clone(),
            generation,
            armed: true,
        };

        if restart_backoff {
            self.diag_tx.retire(root, key, generation);
            let backoff = start_backoff(previous_failures);
            if let Ok(mut state) = self.clients.lock() {
                let same_cell = matches!(state.map.get(&map_key), Some(ClientSlot::Starting { cell: existing, .. }) if Arc::ptr_eq(existing, &cell));
                if same_cell {
                    // The Starting slot becomes a negative-cache entry: keep
                    // that cache inside its bound like every other insert.
                    make_negative_cache_room(&mut state.map);
                    state.map.insert(
                        map_key,
                        ClientSlot::Failed {
                            until: backoff,
                            failures: previous_failures,
                        },
                    );
                }
            }
            cell.finish(Err(LspError::Protocol("LSP start backoff active".into())));
            start_guard.disarm();
            return Err(LspError::Protocol("LSP start backoff active".into()));
        }

        // Only the caller that installed this cell runs startup. All map I/O
        // and process startup happen after the global lock has been released.
        let started = start(root, key, self.diag_tx.clone(), generation);
        let result = match started {
            Ok(client) => match self.clients.lock() {
                Ok(mut state) => {
                    let same_cell = matches!(state.map.get(&map_key), Some(ClientSlot::Starting { cell: existing, .. }) if Arc::ptr_eq(existing, &cell));
                    let root_live = state.live.as_ref().is_none_or(|live| live.contains(root));
                    if same_cell && root_live {
                        state.map.insert(
                            map_key,
                            ClientSlot::Live {
                                client: client.clone(),
                                generation,
                                started_at: Instant::now(),
                                last_used: Instant::now(),
                                failures: previous_failures,
                            },
                        );
                        Ok(client)
                    } else {
                        self.diag_tx.retire(root, key, generation);
                        teardown_off_loop(vec![client]);
                        Err(LspError::NotAvailable)
                    }
                }
                Err(_) => {
                    self.diag_tx.retire(root, key, generation);
                    teardown_off_loop(vec![client]);
                    Err(LspError::Protocol("LSP client map poisoned".into()))
                }
            },
            Err(error) => {
                self.diag_tx.retire(root, key, generation);
                if let Ok(mut state) = self.clients.lock() {
                    let same_cell = matches!(state.map.get(&map_key), Some(ClientSlot::Starting { cell: existing, .. }) if Arc::ptr_eq(existing, &cell));
                    let root_live = state.live.as_ref().is_none_or(|live| live.contains(root));
                    if same_cell && root_live {
                        if error == LspError::NotAvailable {
                            make_negative_cache_room(&mut state.map);
                            state.map.insert(map_key, ClientSlot::Unavailable);
                        } else {
                            let failures = previous_failures.saturating_add(1);
                            make_negative_cache_room(&mut state.map);
                            state.map.insert(
                                map_key,
                                ClientSlot::Failed {
                                    until: start_backoff(failures),
                                    failures,
                                },
                            );
                        }
                    }
                }
                Err(error)
            }
        };
        cell.finish(result.clone());
        start_guard.disarm();
        result
    }

    /// Retire `(root, key)`'s stream and tear its client down off-loop. A late
    /// publication from the old reader is stale from this point on.
    #[allow(dead_code)] // single-server close seam; the loop reconciles whole roots
    pub fn close(&self, root: &Path, key: &str) {
        let removed = self
            .clients
            .lock()
            .ok()
            .and_then(|mut state| state.map.remove(&(root.to_path_buf(), key.to_string())));
        match removed {
            Some(ClientSlot::Live {
                client, generation, ..
            }) => {
                self.diag_tx.retire(root, key, generation);
                teardown_off_loop(vec![client]);
            }
            Some(ClientSlot::Starting { cell, generation }) => {
                self.diag_tx.retire(root, key, generation);
                cell.finish(Err(LspError::NotAvailable));
            }
            _ => {}
        }
    }

    /// Retire live clients unused for at least `idle`, unless their root is
    /// exempt (the host exempts the active worktree) or a request still holds
    /// a client handle. The caller supplies `now` for deterministic tests.
    /// This sweep runs only after hydration applies, at most once per minute;
    /// a fully idle session therefore evicts at its next hydration apply. It
    /// never changes Starting, Failed, or Unavailable slots. Evicted clients
    /// are shut down and reaped off-loop.
    pub fn evict_idle(
        &self,
        idle: Duration,
        now: Instant,
        exempt: &dyn Fn(&Path) -> bool,
    ) -> usize {
        let mut teardown = Vec::new();
        let mut removed_count = 0;
        if let Ok(mut state) = self.clients.lock() {
            let stale = state
                .map
                .iter()
                .filter_map(|(key, slot)| match slot {
                    ClientSlot::Live {
                        client, last_used, ..
                    } if now.saturating_duration_since(*last_used) >= idle
                        && !exempt(&key.0)
                        && Arc::strong_count(client) == 1 =>
                    {
                        Some(key.clone())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            for (root, key) in stale {
                if let Some(ClientSlot::Live {
                    client, generation, ..
                }) = state.map.remove(&(root.clone(), key.clone()))
                {
                    self.diag_tx.retire(&root, &key, generation);
                    teardown.push(client);
                    removed_count += 1;
                }
            }
        }
        teardown_off_loop(teardown);
        removed_count
    }

    /// Read-only, NON-BLOCKING snapshot of `root`'s servers that are backing off after a failed start. `None` when the map lock is
    /// busy (a spawn bookkeeping step or reconcile holds it) or poisoned: the caller keeps what it last showed. Only `Failed` slots whose
    /// deadline is still in the future are reported; `Live`, `Starting` and `Unavailable` ("no server installed") slots are not.
    /// Sorted by key and bounded by `limits::MAX_SERVERS_PER_ROOT`.
    pub fn failed_servers(&self, root: &Path) -> Option<Vec<FailedServer>> {
        let state = self.clients.try_lock().ok()?;
        let now = Instant::now();
        let mut out: Vec<FailedServer> = state
            .map
            .iter()
            .filter(|((slot_root, _), _)| slot_root == root)
            .filter_map(|((_, key), slot)| match slot {
                ClientSlot::Failed { until, failures } if now < *until => Some(FailedServer {
                    key: key.clone(),
                    failures: *failures,
                    retry_in_secs: until
                        .saturating_duration_since(now)
                        .as_secs()
                        .saturating_add(1),
                }),
                _ => None,
            })
            .collect();
        out.sort_by(|a, b| a.key.cmp(&b.key));
        out.truncate(limits::MAX_SERVERS_PER_ROOT);
        Some(out)
    }

    /// Read-only, NON-BLOCKING per-root slot counts. `None` when the map lock is busy or poisoned (the caller keeps what it last showed).
    /// Bounded by the map itself: every count is at most `limits::MAX_SERVERS_PER_ROOT`.
    pub fn slot_counts(&self, root: &Path) -> Option<LspSlotCounts> {
        let state = self.clients.try_lock().ok()?;
        let now = Instant::now();
        let mut counts = LspSlotCounts::default();
        for ((slot_root, _), slot) in &state.map {
            if slot_root != root {
                continue;
            }
            match slot {
                ClientSlot::Live { .. } => counts.live = counts.live.saturating_add(1),
                ClientSlot::Starting { .. } => counts.starting = counts.starting.saturating_add(1),
                ClientSlot::Failed { until, .. } if now < *until => {
                    counts.backing_off = counts.backing_off.saturating_add(1)
                }
                ClientSlot::Failed { .. } | ClientSlot::Unavailable => {}
            }
        }
        Some(counts)
    }

    /// Read-only, NON-BLOCKING per-root slot states. `None` when the map lock
    /// is busy or poisoned (the caller keeps what it last showed).
    ///
    /// Ready and degraded live slots, starts in flight, and active backoffs
    /// are reported in sorted key order. Unavailable slots and expired
    /// backoffs have no actionable state and are omitted. Teardown removes
    /// slots from the map, so no closed state exists in this snapshot.
    /// Results are bounded by `limits::MAX_SERVERS_PER_ROOT`.
    pub fn slot_states(&self, root: &Path) -> Option<Vec<(String, LspSlotState)>> {
        let state = self.clients.try_lock().ok()?;
        let now = Instant::now();
        let mut states: Vec<(String, LspSlotState)> = state
            .map
            .iter()
            .filter(|((slot_root, _), _)| slot_root == root)
            .filter_map(|((_, key), slot)| {
                let slot_state = match slot {
                    ClientSlot::Live { failures, .. } if *failures == 0 => LspSlotState::Ready,
                    ClientSlot::Live { failures, .. } => LspSlotState::Degraded {
                        failures: *failures,
                    },
                    ClientSlot::Starting { .. } => LspSlotState::Starting,
                    ClientSlot::Failed { until, .. } if now < *until => LspSlotState::Backoff {
                        retry_in_secs: until
                            .saturating_duration_since(now)
                            .as_secs()
                            .saturating_add(1),
                    },
                    ClientSlot::Failed { .. } | ClientSlot::Unavailable => return None,
                };
                Some((key.clone(), slot_state))
            })
            .collect();
        states.sort_by(|a, b| a.0.cmp(&b.0));
        states.truncate(limits::MAX_SERVERS_PER_ROOT);
        Some(states)
    }

    /// Read-only, NON-BLOCKING resource counts from the same client-map lock
    /// as the per-root snapshots. Failed and unavailable cache entries do not
    /// own a client or a root resource, so they are omitted.
    pub fn resource_counts(&self) -> Option<LspResourceCounts> {
        let state = self.clients.try_lock().ok()?;
        let mut counts = LspResourceCounts::default();
        let mut roots = HashSet::new();
        for ((root, _), slot) in &state.map {
            if matches!(slot, ClientSlot::Live { .. } | ClientSlot::Starting { .. }) {
                counts.total_clients = counts.total_clients.saturating_add(1);
                roots.insert(root);
            }
        }
        counts.roots = u32::try_from(roots.len()).unwrap_or(u32::MAX);
        Some(counts)
    }

    /// Retire every server (and negative-cache slot) whose worktree is no
    /// longer in `live_roots`, releasing registry capacity; subprocess
    /// teardown happens on a worker thread. This only briefly takes the map
    /// lock; an in-progress spawn does not hold it.
    ///
    /// `epoch` orders concurrent calls: the host bumps it on every root-set
    /// change, and a call whose epoch is not newer than the applied one is a
    /// no-op, so out-of-order tasks converge on the latest set. Returns how
    /// many slots were released.
    pub fn reconcile_roots(&self, epoch: u64, live_roots: HashSet<PathBuf>) -> usize {
        let mut teardown = Vec::new();
        let mut cancelled = Vec::new();
        let mut released = 0usize;
        if let Ok(mut state) = self.clients.lock() {
            if state.live.is_some() && epoch <= state.epoch {
                return 0;
            }
            state.epoch = epoch;
            let clients = &mut state.map;
            let stale: Vec<(PathBuf, String)> = clients
                .keys()
                .filter(|(root, _)| !live_roots.contains(root))
                .cloned()
                .collect();
            for map_key in stale {
                let Some(slot) = clients.remove(&map_key) else {
                    continue;
                };
                released += 1;
                match slot {
                    ClientSlot::Live {
                        client, generation, ..
                    } => {
                        self.diag_tx.retire(&map_key.0, &map_key.1, generation);
                        teardown.push(client);
                    }
                    ClientSlot::Starting { cell, generation } => {
                        self.diag_tx.retire(&map_key.0, &map_key.1, generation);
                        cancelled.push(cell);
                    }
                    _ => {}
                }
            }
            state.live = Some(live_roots);
        }
        for cell in cancelled {
            cell.finish(Err(LspError::NotAvailable));
        }
        teardown_off_loop(teardown);
        released
    }

    /// Retire clients for roots that are no longer local, including roots
    /// whose path stayed the same while their effective placement changed.
    pub(crate) fn reconcile_placements(
        &self,
        epoch: u64,
        placements: HashMap<PathBuf, bool>,
    ) -> usize {
        let local_roots = placements
            .into_iter()
            .filter_map(|(root, off_host)| (!off_host).then_some(root))
            .collect();
        self.reconcile_roots(epoch, local_roots)
    }

    /// Applies epochs in order, retiring changed or disabled slots, including
    /// negative-cache entries. Subprocess teardown happens off-loop.
    /// Returns the number of released slots.
    pub(crate) fn reconfigure(
        &self,
        epoch: u64,
        enabled: bool,
        require_containment: bool,
        servers: &[thegn_core::config::LspServerConfig],
    ) -> usize {
        let next = Registry::build(servers);
        let mut teardown = Vec::new();
        let mut cancelled = Vec::new();
        let mut released = 0usize;
        let mut state = match self.clients.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        if epoch <= state.config_epoch {
            return 0;
        }
        state.config_epoch = epoch;
        let changed = changed_registry_keys(&self.registry(), &next);
        match self.registry.write() {
            Ok(mut registry) => *registry = Arc::new(next),
            Err(poisoned) => *poisoned.into_inner() = Arc::new(next),
        }
        self.enabled.store(enabled, Ordering::Release);
        let previous_containment = self
            .require_containment
            .swap(require_containment, Ordering::AcqRel);
        if previous_containment != require_containment {
            state
                .map
                .retain(|_, slot| !matches!(slot, ClientSlot::Failed { .. }));
        }
        // A start in flight may have passed the containment gate under the
        // old best-effort policy; retire it so it cannot land as a live,
        // uncontained server after the stricter policy has been applied.
        let containment_tightened = require_containment && !previous_containment;

        let stale: Vec<(PathBuf, String)> = state
            .map
            .iter()
            .filter(|((_, key), slot)| {
                !enabled
                    || changed.contains(key)
                    || (containment_tightened && matches!(slot, ClientSlot::Starting { .. }))
            })
            .map(|(map_key, _)| map_key.clone())
            .collect();
        for map_key in stale {
            let Some(slot) = state.map.remove(&map_key) else {
                continue;
            };
            released += 1;
            match slot {
                ClientSlot::Live {
                    client, generation, ..
                } => {
                    self.diag_tx.retire(&map_key.0, &map_key.1, generation);
                    teardown.push(client);
                }
                ClientSlot::Starting { cell, generation } => {
                    self.diag_tx.retire(&map_key.0, &map_key.1, generation);
                    cancelled.push(cell);
                }
                ClientSlot::Unavailable | ClientSlot::Failed { .. } => {}
            }
        }
        drop(state);
        for cell in cancelled {
            cell.finish(Err(LspError::NotAvailable));
        }
        teardown_off_loop(teardown);
        released
    }

    fn containment_gate(
        &self,
        wrap: thegn_core::sandbox_cpucap::BackgroundWrap,
    ) -> Result<(), LspError> {
        containment_refusal(self.require_containment.load(Ordering::Acquire), wrap)
            .map_or(Ok(()), Err)
    }
}

/// `[lsp] require_containment`: the refusal for a server whose background
/// wrap did not join the thegn slice, or `None` when it may start.
fn containment_refusal(
    require: bool,
    wrap: thegn_core::sandbox_cpucap::BackgroundWrap,
) -> Option<LspError> {
    use thegn_core::sandbox_cpucap::BackgroundWrap;
    let reason = match wrap {
        BackgroundWrap::Wrapped | BackgroundWrap::AlreadyCapped => return None,
        BackgroundWrap::NotInSlice => "the server did not join the thegn slice",
        BackgroundWrap::ScopeUnusable => "the systemd scope for the thegn slice is unavailable",
        BackgroundWrap::NoPolicy => "no resource policy is published",
    };
    require.then(|| {
        LspError::Spawn(format!(
            "[lsp] require_containment is set and {reason}; not starting the language server"
        ))
    })
}

fn changed_registry_keys(old: &Registry, new: &Registry) -> HashSet<String> {
    let keys: HashSet<String> = old
        .entries()
        .iter()
        .chain(new.entries())
        .map(|entry| entry.key.clone())
        .collect();
    keys.into_iter()
        .filter(|key| old.entry(key) != new.entry(key))
        .collect()
}

/// Shuts the diagnostics bus down when dropped: frees queued publications,
/// loss marks and registrations and lets the bridge thread exit, on every
/// path out of the event loop.
pub struct BusShutdown(DiagnosticsReceiver);

impl BusShutdown {
    pub fn new(rx: DiagnosticsReceiver) -> Self {
        BusShutdown(rx)
    }
}

impl Drop for BusShutdown {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

// ─── the budgeted drain ──────────────────────────────────────────────────────

/// Per-iteration host budget for applying diagnostics (see `limits::DRAIN_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrainBudget {
    pub publications: usize,
    pub bytes: usize,
    pub time: Duration,
}

impl Default for DrainBudget {
    fn default() -> Self {
        DrainBudget {
            publications: limits::DRAIN_PUBLICATIONS,
            bytes: limits::DRAIN_BYTES,
            time: Duration::from_micros(limits::DRAIN_MICROS),
        }
    }
}

/// Why a drain slice stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainStop {
    /// The bus is empty: nothing left, no re-arm.
    Empty,
    Publications,
    Bytes,
    Time,
    /// Pending terminal input preempted the slice.
    Input,
}

/// What the visible Problems list needs after a slice. Never a full rebuild
/// for ordinary traffic: `Patch` touches only the named files (plus the
/// health rows) of the active root.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum VisibleRefresh {
    #[default]
    None,
    /// Replace the LSP items of these (root-relative) files and the health
    /// rows; an empty set rewrites only the health rows.
    Patch(HashSet<String>),
    /// A retirement changed the active partition wholesale (rare).
    Full,
}

impl VisibleRefresh {
    fn file(&mut self, file: String) {
        match self {
            VisibleRefresh::Full => {}
            VisibleRefresh::Patch(files) => {
                files.insert(file);
            }
            VisibleRefresh::None => *self = VisibleRefresh::Patch(HashSet::from([file])),
        }
    }

    fn rows(&mut self) {
        if *self == VisibleRefresh::None {
            *self = VisibleRefresh::Patch(HashSet::new());
        }
    }

    /// Apply to `dst` for `root` — a bounded patch, or a full merge.
    pub fn apply_to(&self, store: &LspDiagnostics, root: &Path, dst: &mut Vec<DiagnosticItem>) {
        match self {
            VisibleRefresh::None => {}
            VisibleRefresh::Patch(files) => store.patch_into(root, dst, files),
            VisibleRefresh::Full => store.merge_into(root, dst),
        }
    }

    pub fn is_none(&self) -> bool {
        *self == VisibleRefresh::None
    }
}

/// Which root the visible Problems list currently holds. A patch is only
/// valid for the list it was computed against: after a tab switch the list
/// still holds the previous worktree's items (the hydration swap that rebuilds
/// it runs later), and patching by root-relative path alone would splice the
/// new worktree's file over the old one's and leave the rest of the old
/// worktree's problems on screen. Any root change therefore forces a full
/// rebuild — the partition boundary the store exists to keep.
#[derive(Debug, Default)]
pub struct VisibleTarget {
    root: Option<PathBuf>,
}

impl VisibleTarget {
    /// The refresh to actually apply for `root`, given what the slice asked
    /// for. Records `root` as the list's owner.
    pub fn refresh_for(&mut self, root: &Path, refresh: VisibleRefresh) -> VisibleRefresh {
        if self.root.as_deref() == Some(root) {
            return refresh;
        }
        self.root = Some(root.to_path_buf());
        VisibleRefresh::Full
    }

    /// The list was rebuilt for `root` by something other than a drain slice
    /// (the hydration swap).
    pub fn rebuilt(&mut self, root: &Path) {
        self.root = Some(root.to_path_buf());
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainOutcome {
    pub applied: usize,
    pub bytes: usize,
    pub stop: DrainStop,
    /// How the active root's visible list must be refreshed for this slice.
    pub refresh: VisibleRefresh,
    /// The slice stopped with work queued and re-armed the bridge wake.
    pub rearmed: bool,
}

/// Apply one bounded slice of queued diagnostics to `store`.
///
/// Order matters: loss marks are taken *before* publications, so a mark can
/// never land after (and wrongly shadow) the newer publication that
/// superseded it. The first publication is always applied (progress under a
/// steady input stream); after that the slice stops at the publication/byte/
/// time budget or when `input_pending` reports queued terminal input, finishing
/// at most one publication past a limit. A slice that stops with work left
/// re-arms the bus's single wake obligation — never a timer. The returned
/// refresh names only the active root's files this slice touched, so the
/// visible update is bounded by the slice too (see [`LspDiagnostics::patch_into`]).
pub fn drain_diagnostics(
    rx: &DiagnosticsReceiver,
    store: &mut LspDiagnostics,
    active_root: &Path,
    budget: DrainBudget,
    mut elapsed: impl FnMut() -> Duration,
    mut input_pending: impl FnMut() -> bool,
    mut on_item: impl FnMut(),
) -> DrainOutcome {
    let mut refresh = VisibleRefresh::None;
    if let Some(active) = rx.take_retirements()
        && store.retain_streams(&active).contains(active_root)
    {
        refresh = VisibleRefresh::Full;
    }
    let marks = rx.take_loss_marks();
    if !marks.is_empty() {
        let docs = store.mark_incomplete(marks.documents, active_root);
        let streams = store.mark_streams_incomplete(marks.streams, active_root);
        if docs || streams {
            refresh.rows();
        }
    }
    let mut applied = 0usize;
    let mut bytes = 0usize;
    let mut stop = DrainStop::Empty;
    loop {
        if applied > 0 {
            if applied >= budget.publications {
                stop = DrainStop::Publications;
                break;
            }
            if bytes >= budget.bytes {
                stop = DrainStop::Bytes;
                break;
            }
            if elapsed() >= budget.time {
                stop = DrainStop::Time;
                break;
            }
            if input_pending() {
                stop = DrainStop::Input;
                break;
            }
        }
        let Ok(pd) = rx.try_recv() else {
            break;
        };
        on_item();
        bytes = bytes.saturating_add(thegn_svc::lsp::published_diagnostics_bytes(&pd));
        applied += 1;
        let active = pd.root == active_root;
        if let Some(file) = store.apply(pd)
            && active
        {
            refresh.file(file);
        }
    }
    let health = rx.take_health();
    if health.has_findings() {
        store.record_health(health);
        // The counters only render inside the active root's loss summary.
        if store.active_loss(active_root) > 0 {
            refresh.rows();
        }
    }
    let rearmed = stop != DrainStop::Empty && rx.rearm_if_pending();
    DrainOutcome {
        applied,
        bytes,
        stop,
        refresh,
        rearmed,
    }
}

// ─── the retained store ──────────────────────────────────────────────────────

/// Persistent store of LSP-pushed diagnostics, partitioned by the worktree
/// root that produced them and keyed by `(server stream, file)` within each
/// root. Survives model-hydration swaps (which only carry git/db state) so the
/// Problems panel keeps showing them. The partition is what keeps one
/// workspace's warm servers (they stay alive across tab switches) from
/// bleeding diagnostics into another's panel.
///
/// Bounds: `MAX_ROOTS` roots, `MAX_FILES_PER_ROOT` files per root,
/// `MAX_DIAGNOSTICS` items per file and `MAX_RETAINED_BYTES` in total, counted
/// over every owned byte (keys, the per-item duplicated file path, strings and
/// inline struct sizes) and checked on borrowed lengths *before* any item is
/// built.
///
/// Loss: a document whose latest state was dropped (refused here, evicted or
/// unparseable upstream) keeps its previous items but is marked lost, and the
/// Problems list for that root carries a warning row naming it — so old items
/// are never presented as current. A document mark ends when a complete
/// publication for it is committed; a stream-wide mark (losses the bus could
/// not attribute) marks every stored document of the stream and ends once
/// those are all republished complete. Retirement ends all of a stream's
/// marks. The health rows appear only while the root has loss.
#[derive(Debug, Default)]
pub struct LspDiagnostics {
    by_root: HashMap<PathBuf, RootDiagnostics>,
    retained_bytes: usize,
    /// Lifetime counters (sticky); rendered only inside a loss summary.
    health: LspHealth,
    loss: HashMap<StoreStreamKey, StreamLoss>,
    /// Total document marks across `loss` (bounded by `MAX_LOSS_DOCUMENTS`).
    loss_documents: usize,
    /// Owned bytes held by `loss` (the marks are retained memory too, and a
    /// count bound alone would admit `MAX_LOSS_DOCUMENTS` × 4 KiB of paths).
    /// Bounded by `MAX_LOSS_MARK_BYTES`; over it, marks escalate to their
    /// stream rather than being dropped.
    loss_bytes: usize,
    /// A stream's loss could not even be recorded (stream table full). Ends
    /// when no loss remains anywhere.
    loss_overflow: bool,
    /// Backing-off servers per root, refreshed by the loop at hydration apply; empty entries are never stored.
    servers: HashMap<PathBuf, Vec<FailedServer>>,
    /// Slot counts per root while something is starting or backing off, refreshed with `servers`; roots without pressure are never stored.
    slot_counts: HashMap<PathBuf, LspSlotCounts>,
    /// Bounded per-root slot states, refreshed with `slot_counts`.
    slot_states: HashMap<PathBuf, Vec<(String, LspSlotState)>>,
    /// Latest host-wide live/starting footprint, rendered near the host cap.
    resource_counts: Option<LspResourceCounts>,
}

#[derive(Debug, Default)]
struct StreamLoss {
    documents: BTreeSet<String>,
    stream_wide: bool,
}

#[derive(Debug, Default)]
struct RootDiagnostics {
    files: BTreeMap<StoreFileKey, RetainedFile>,
}

#[derive(Debug, Default)]
struct RetainedFile {
    items: Vec<DiagnosticItem>,
    /// This file was retained when its stream-wide loss was escalated and
    /// still needs a complete publication before the warning can clear.
    escalated_loss_pending: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct StoreFileKey {
    root: PathBuf,
    server_identity: String,
    generation: u64,
    path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct StoreStreamKey {
    root: PathBuf,
    server_identity: String,
    generation: u64,
}

impl StoreFileKey {
    fn stream_key(&self) -> StoreStreamKey {
        StoreStreamKey {
            root: self.root.clone(),
            server_identity: self.server_identity.clone(),
            generation: self.generation,
        }
    }

    fn is_stream(&self, stream: &StoreStreamKey) -> bool {
        self.root == stream.root
            && self.server_identity == stream.server_identity
            && self.generation == stream.generation
    }
}

impl StoreStreamKey {
    fn bus_key(&self) -> StreamKey {
        StreamKey {
            root: self.root.clone(),
            server_identity: self.server_identity.clone(),
            generation: self.generation,
        }
    }
}

const LSP_SOURCE_PREFIX: &str = "lsp:";
const LSP_DEFAULT_SOURCE: &str = "server";
/// Health rows are tagged with both, so a server whose `source` happens to be
/// "health" is never mistaken for one.
const HEALTH_SOURCE: &str = "lsp:health";
const HEALTH_CODE: &str = "thegn-lsp-loss";
const MAX_LOSS_DOCUMENTS: usize = limits::MAX_FILES_PER_ROOT * 4;
/// Retained-byte ceiling for the loss marks themselves.
const MAX_LOSS_MARK_BYTES: usize = 1024 * 1024;
const MAX_LOSS_STREAMS: usize = 2 * limits::MAX_ROOTS * limits::MAX_SERVERS_PER_ROOT;
/// Per-document loss rows shown for one root (the summary counts them all).
const MAX_LOSS_ROWS: usize = 64;
/// Diagnostic code identifying warnings for servers backing off after failed starts.
const SERVER_CODE: &str = "thegn-lsp-server";
/// Maximum backing-off server warning rows shown for one root.
const MAX_SERVER_ROWS: usize = limits::MAX_SERVERS_PER_ROOT;
/// Diagnostic code identifying the per-root LSP slot-count health row.
const SERVER_COUNT_CODE: &str = "thegn-lsp-counts";
/// Maximum bytes of state detail appended to the single slot-count row.
const MAX_SLOT_STATE_TEXT_BYTES: usize = 512;
/// Maximum bytes of one untrusted registry key shown in that row.
const MAX_SLOT_KEY_TEXT_BYTES: usize = 64;

/// Owned bytes of one loss entry (its stream key plus the empty set).
fn loss_entry_bytes(stream: &StoreStreamKey) -> usize {
    stream
        .root
        .as_os_str()
        .as_encoded_bytes()
        .len()
        .saturating_add(stream.server_identity.len())
        .saturating_add(std::mem::size_of::<StoreStreamKey>())
        .saturating_add(std::mem::size_of::<StreamLoss>())
}

/// Owned bytes of one marked document path.
fn loss_document_bytes(path: &str) -> usize {
    path.len().saturating_add(std::mem::size_of::<String>())
}

fn is_health_row(item: &DiagnosticItem) -> bool {
    item.source == HEALTH_SOURCE
        && matches!(
            item.code.as_deref(),
            Some(HEALTH_CODE) | Some(SERVER_CODE) | Some(SERVER_COUNT_CODE)
        )
}

fn bounded_display(value: &str, max_bytes: usize) -> String {
    let mut out = String::new();
    for character in value.chars() {
        if out.len().saturating_add(character.len_utf8()) > max_bytes {
            break;
        }
        out.push(character);
    }
    out
}

fn slot_state_label(state: &LspSlotState) -> String {
    match state {
        LspSlotState::Starting => "starting".to_string(),
        LspSlotState::Ready => "ready".to_string(),
        LspSlotState::Degraded { failures } => format!("degraded({failures})"),
        LspSlotState::Backoff { retry_in_secs } => format!("backoff({retry_in_secs}s)"),
    }
}

fn severity_rank(item: &DiagnosticItem) -> u8 {
    item.severity as u8
}

fn store_key_bytes(key: &StoreFileKey) -> usize {
    key.root
        .as_os_str()
        .as_encoded_bytes()
        .len()
        .saturating_add(key.server_identity.len())
        .saturating_add(key.path.len())
        .saturating_add(std::mem::size_of::<StoreFileKey>())
}

fn root_bytes(root: &Path) -> usize {
    root.as_os_str()
        .as_encoded_bytes()
        .len()
        .saturating_add(std::mem::size_of::<PathBuf>())
        .saturating_add(std::mem::size_of::<RootDiagnostics>())
}

/// Upper bound of one panel item built from `d` for `file`, on borrowed
/// lengths (sanitization only removes characters).
fn projected_item_bytes(file: &str, d: &LspDiagnostic) -> usize {
    std::mem::size_of::<DiagnosticItem>()
        .saturating_add(file.len())
        .saturating_add(d.message.len())
        .saturating_add(LSP_SOURCE_PREFIX.len())
        .saturating_add(
            d.source
                .as_ref()
                .map_or(LSP_DEFAULT_SOURCE.len(), String::len),
        )
        .saturating_add(d.code.as_ref().map_or(0, String::len))
}

fn item_bytes(item: &DiagnosticItem) -> usize {
    std::mem::size_of::<DiagnosticItem>()
        .saturating_add(item.file.len())
        .saturating_add(item.message.len())
        .saturating_add(item.source.len())
        .saturating_add(item.code.as_ref().map_or(0, String::len))
}

/// Exact cost of one retained file entry: its map key, the retained-file
/// header and every item (each carrying its own copy of the file path).
fn entry_bytes(key: &StoreFileKey, items: &[DiagnosticItem]) -> usize {
    items.iter().fold(
        store_key_bytes(key).saturating_add(std::mem::size_of::<RetainedFile>()),
        |n, item| n.saturating_add(item_bytes(item)),
    )
}

/// The retained footprint, maintained vs recomputed — tests only.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StoreFootprint {
    bytes: usize,
    recomputed: usize,
    roots: usize,
    files: usize,
    loss_bytes: usize,
    recomputed_loss_bytes: usize,
}

impl LspDiagnostics {
    pub fn new() -> Self {
        LspDiagnostics::default()
    }

    /// Apply a server's latest diagnostics for one document, filed under the
    /// originating client's worktree root (stamped on the message). A
    /// complete empty set clears that file; an incomplete (malformed or
    /// truncated) empty set never masquerades as a clear. Returns the
    /// root-relative file the publication concerned (for a visible patch).
    pub fn apply(&mut self, pd: PublishedDiagnostics) -> Option<String> {
        if pd.root.as_os_str().is_empty()
            || pd.root.as_os_str().as_encoded_bytes().len() > limits::MAX_IDENTITY_BYTES
            || pd.server_identity.len() > limits::MAX_IDENTITY_BYTES
            || pd.path.as_os_str().as_encoded_bytes().len() > limits::MAX_IDENTITY_BYTES
        {
            self.health.invalid = self.health.invalid.saturating_add(1);
            return None;
        }
        let file = relativize(&pd.path, &pd.root);
        let key = StoreFileKey {
            root: pd.root,
            server_identity: pd.server_identity,
            generation: pd.generation,
            path: file,
        };
        if pd.diagnostics.is_empty() {
            if pd.complete {
                self.remove_file(&key);
                self.commit_complete(&key);
            } else {
                self.health.incomplete = self.health.incomplete.saturating_add(1);
                self.remember_document(&key);
            }
            return Some(key.path);
        }

        // ── admission, on borrowed lengths, before building anything ──
        let root_state = self.by_root.get(&key.root);
        let old_bytes = root_state
            .and_then(|root| root.files.get(&key))
            .map(|file| entry_bytes(&key, &file.items));
        let new_root_bytes = if root_state.is_none() {
            root_bytes(&key.root)
        } else {
            0
        };
        let projected = pd.diagnostics.iter().fold(
            store_key_bytes(&key).saturating_add(std::mem::size_of::<RetainedFile>()),
            |n, d| n.saturating_add(projected_item_bytes(&key.path, d)),
        );
        let over_roots = root_state.is_none() && self.by_root.len() >= limits::MAX_ROOTS;
        let over_files = old_bytes.is_none()
            && root_state.is_some_and(|root| root.files.len() >= limits::MAX_FILES_PER_ROOT);
        let over_bytes = self
            .retained_bytes
            .saturating_sub(old_bytes.unwrap_or(0))
            .saturating_add(projected)
            .saturating_add(new_root_bytes)
            > limits::MAX_RETAINED_BYTES;
        if pd.diagnostics.len() > limits::MAX_DIAGNOSTICS || over_roots || over_files || over_bytes
        {
            self.health.dropped = self.health.dropped.saturating_add(1);
            self.health.incomplete = self.health.incomplete.saturating_add(1);
            self.remember_document(&key);
            return Some(key.path);
        }

        let items: Vec<DiagnosticItem> = pd
            .diagnostics
            .into_iter()
            .map(|d| to_panel_item(&key.path, d))
            .collect();
        let bytes = entry_bytes(&key, &items);
        debug_assert!(bytes <= projected, "projection must bound the build");
        self.retained_bytes = self
            .retained_bytes
            .saturating_sub(old_bytes.unwrap_or(0))
            .saturating_add(bytes)
            .saturating_add(new_root_bytes);
        let root = self.by_root.entry(key.root.clone()).or_default();
        let escalated_loss_pending = root
            .files
            .get(&key)
            .is_some_and(|file| file.escalated_loss_pending);
        root.files.insert(
            key.clone(),
            RetainedFile {
                items,
                escalated_loss_pending,
            },
        );
        if pd.complete {
            self.commit_complete(&key);
        } else {
            self.health.incomplete = self.health.incomplete.saturating_add(1);
            self.remember_document(&key);
        }
        Some(key.path)
    }

    /// Replace the LSP-sourced entries in `dst` with the current store's
    /// entries **for `root` only** (plus its loss rows), keeping any non-LSP
    /// (task-output) diagnostics, then re-sort by severity. A full rebuild —
    /// used on hydration swaps and retirements; per-slice updates go through
    /// [`LspDiagnostics::patch_into`].
    pub fn merge_into(&self, root: &Path, dst: &mut Vec<DiagnosticItem>) {
        dst.retain(|d| !d.source.starts_with(LSP_SOURCE_PREFIX));
        if let Some(files) = self.by_root.get(root) {
            for file in files.files.values() {
                dst.extend(file.items.iter().cloned());
            }
        }
        dst.extend(self.health_rows(root));
        dst.sort_by_key(severity_rank);
    }

    /// Incremental form of [`LspDiagnostics::merge_into`]: replace only the
    /// LSP items of `files` and the health rows, splicing the new items into
    /// their severity bands. No clone or sort of the untouched partition — the
    /// cost is one linear pass over `dst` plus the changed files' items. Falls
    /// back to a full merge if `dst` is not in severity order (e.g. a caller
    /// appended unsorted task output).
    pub fn patch_into(&self, root: &Path, dst: &mut Vec<DiagnosticItem>, files: &HashSet<String>) {
        if !dst.is_sorted_by_key(severity_rank) {
            self.merge_into(root, dst);
            return;
        }
        dst.retain(|d| {
            !(is_health_row(d)
                || (d.source.starts_with(LSP_SOURCE_PREFIX) && files.contains(&d.file)))
        });
        let mut add: Vec<DiagnosticItem> = Vec::new();
        if !files.is_empty()
            && let Some(state) = self.by_root.get(root)
        {
            for (key, file) in &state.files {
                if files.contains(&key.path) {
                    add.extend(file.items.iter().cloned());
                }
            }
        }
        add.extend(self.health_rows(root));
        add.sort_by_key(severity_rank);
        while let Some(last) = add.last() {
            let rank = severity_rank(last);
            let split = add.partition_point(|d| severity_rank(d) < rank);
            let band = add.split_off(split);
            let at = dst.partition_point(|d| severity_rank(d) <= rank);
            dst.splice(at..at, band);
        }
    }

    /// Every health row for `root`: loss rows, one warning per backing-off server, and a slot-count info row under pressure.
    fn health_rows(&self, root: &Path) -> Vec<DiagnosticItem> {
        let mut rows = self.loss_rows(root);
        rows.extend(self.server_rows(root));
        rows
    }

    /// One bounded warning per server backing off after a failed start, plus the root's slot-count info row under pressure.
    /// The snapshots are refreshed at hydration apply, so they may be stale between hydrations.
    fn server_rows(&self, root: &Path) -> Vec<DiagnosticItem> {
        let mut rows: Vec<DiagnosticItem> = self
            .servers
            .get(root)
            .into_iter()
            .flatten()
            .take(MAX_SERVER_ROWS)
            .map(|server| DiagnosticItem {
                file: String::new(),
                line: 0,
                col: None,
                severity: Severity::Warning,
                message: format!(
                    "LSP server {} failed to start ({} failure(s)); retrying in {}s",
                    thegn_svc::lsp::sanitize_for_terminal(&server.key),
                    server.failures,
                    server.retry_in_secs
                ),
                source: HEALTH_SOURCE.to_string(),
                code: Some(SERVER_CODE.to_string()),
            })
            .collect();
        let states = self.slot_states.get(root);
        let state_counts = states.map_or_else(LspSlotCounts::default, |states| {
            states
                .iter()
                .fold(LspSlotCounts::default(), |mut counts, (_, state)| {
                    match state {
                        LspSlotState::Starting => {
                            counts.starting = counts.starting.saturating_add(1)
                        }
                        LspSlotState::Ready | LspSlotState::Degraded { .. } => {
                            counts.live = counts.live.saturating_add(1)
                        }
                        LspSlotState::Backoff { .. } => {
                            counts.backing_off = counts.backing_off.saturating_add(1)
                        }
                    }
                    counts
                })
        });
        let counts = self.slot_counts.get(root).copied().unwrap_or(state_counts);
        let states_need_row = states.is_some_and(|states| {
            states
                .iter()
                .any(|(_, state)| !matches!(state, LspSlotState::Ready))
        });
        let host_pressure = self
            .resource_counts
            .is_some_and(|counts| counts.total_clients as usize >= MAX_TOTAL_INSTANCES * 3 / 4);
        let counts_need_row = counts.starting > 0 || counts.backing_off > 0;
        if counts_need_row || states_need_row || host_pressure {
            let mut message = format!(
                "LSP servers: {} running, {} starting, {} backing off",
                counts.live, counts.starting, counts.backing_off
            );
            if host_pressure && let Some(host) = self.resource_counts {
                message.push_str(&format!(
                    "; host capacity {}/{} across {} worktree roots",
                    host.total_clients, MAX_TOTAL_INSTANCES, host.roots
                ));
            }
            if let Some(states) = states {
                let mut detail = String::new();
                for (key, state) in states.iter().take(MAX_SERVER_ROWS) {
                    let entry = format!(
                        "{}={}",
                        bounded_display(
                            &thegn_svc::lsp::sanitize_for_terminal(key),
                            MAX_SLOT_KEY_TEXT_BYTES
                        ),
                        slot_state_label(state)
                    );
                    let separator = usize::from(!detail.is_empty()) * 2;
                    if detail
                        .len()
                        .saturating_add(separator)
                        .saturating_add(entry.len())
                        > MAX_SLOT_STATE_TEXT_BYTES
                    {
                        break;
                    }
                    if !detail.is_empty() {
                        detail.push_str(", ");
                    }
                    detail.push_str(&entry);
                }
                if !detail.is_empty() {
                    message.push_str("; states: ");
                    message.push_str(&detail);
                }
            }
            rows.push(DiagnosticItem {
                file: String::new(),
                line: 0,
                col: None,
                severity: Severity::Info,
                message,
                source: HEALTH_SOURCE.to_string(),
                code: Some(SERVER_COUNT_CODE.to_string()),
            });
        }
        rows
    }

    /// The loss rows for `root`: nothing while the root has no active loss;
    /// otherwise a bounded summary plus up to `MAX_LOSS_ROWS` per-document
    /// rows naming the files whose shown diagnostics are out of date.
    fn loss_rows(&self, root: &Path) -> Vec<DiagnosticItem> {
        if self.active_loss(root) == 0 {
            return Vec::new();
        }
        let mut streams: Vec<(&StoreStreamKey, &StreamLoss)> = self
            .loss
            .iter()
            .filter(|(key, _)| key.root == root)
            .collect();
        streams.sort_by(|a, b| a.0.cmp(b.0));
        let documents: usize = streams.iter().map(|(_, l)| l.documents.len()).sum();
        let wide = streams.iter().filter(|(_, l)| l.stream_wide).count();
        let h = self.health;
        let mut rows = vec![DiagnosticItem {
            file: String::new(),
            line: 0,
            col: None,
            severity: Severity::Warning,
            message: format!(
                "LSP diagnostics may be out of date: {documents} file(s) and {wide} server(s) \
                 lost updates{} (dropped={} truncated={} stale={} invalid={})",
                if self.loss_overflow {
                    ", more untracked"
                } else {
                    ""
                },
                h.dropped,
                h.truncated,
                h.stale,
                h.invalid
            ),
            source: HEALTH_SOURCE.to_string(),
            code: Some(HEALTH_CODE.to_string()),
        }];
        'rows: for (stream, loss) in streams {
            let server = thegn_svc::lsp::sanitize_for_terminal(&stream.server_identity);
            for path in &loss.documents {
                if rows.len() > MAX_LOSS_ROWS {
                    break 'rows;
                }
                rows.push(DiagnosticItem {
                    file: thegn_svc::lsp::sanitize_for_terminal(path),
                    line: 1,
                    col: None,
                    severity: Severity::Warning,
                    message: format!(
                        "{server}: latest diagnostics for this file were lost; shown items may be out of date"
                    ),
                    source: HEALTH_SOURCE.to_string(),
                    code: Some(HEALTH_CODE.to_string()),
                });
            }
        }
        rows
    }

    /// Documents/streams under `root` whose latest state is known lost.
    pub fn active_loss(&self, root: &Path) -> usize {
        self.loss
            .iter()
            .filter(|(key, _)| key.root == root)
            .map(|(_, l)| l.documents.len() + usize::from(l.stream_wide))
            .sum::<usize>()
            + usize::from(self.loss_overflow)
    }

    /// Drop everything a closed worktree's servers pushed (memory hygiene —
    /// rendering already ignores non-active roots).
    #[allow(dead_code)] // exercised by tests; the loop evicts via `retain_roots`
    pub fn evict_root(&mut self, root: &Path) {
        self.retain_roots(|candidate| candidate != root);
    }

    /// Keep only the roots `keep` approves — called on the periodic model swap
    /// with the set of open worktree tabs, so closed/deleted worktrees' entries
    /// don't accumulate for the life of the process.
    pub fn retain_roots(&mut self, keep: impl Fn(&Path) -> bool) {
        let removed = self
            .by_root
            .iter()
            .filter(|(root, _)| !keep(root))
            .map(|(root, state)| {
                state.files.iter().fold(root_bytes(root), |n, (key, file)| {
                    n.saturating_add(entry_bytes(key, &file.items))
                })
            })
            .fold(0usize, usize::saturating_add);
        self.by_root.retain(|root, _| keep(root));
        self.retained_bytes = self.retained_bytes.saturating_sub(removed);
        self.loss.retain(|key, _| keep(&key.root));
        self.servers.retain(|root, _| keep(root));
        self.slot_counts.retain(|root, _| keep(root));
        self.slot_states.retain(|root, _| keep(root));
        self.settle_loss();
    }

    /// Keep only data from streams that are still registered on the bus
    /// (`active`). This is the only path by which a stream's retained
    /// diagnostics and loss marks end besides explicit clears: the evidence is
    /// the supervisor's registration set, never a publication's own numbers.
    /// Returns the roots whose partitions or loss rows changed.
    pub fn retain_streams(&mut self, active: &HashSet<StreamKey>) -> HashSet<PathBuf> {
        let mut changed = HashSet::new();
        let mut released = 0usize;
        let mut emptied = Vec::new();
        for (root, state) in &mut self.by_root {
            let before = state.files.len();
            state.files.retain(|key, file| {
                let keep = active.contains(&key.stream_key().bus_key());
                if !keep {
                    released = released.saturating_add(entry_bytes(key, &file.items));
                }
                keep
            });
            if state.files.len() != before {
                changed.insert(root.clone());
            }
            if state.files.is_empty() {
                emptied.push(root.clone());
            }
        }
        for root in emptied {
            self.by_root.remove(&root);
            released = released.saturating_add(root_bytes(&root));
        }
        self.retained_bytes = self.retained_bytes.saturating_sub(released);
        self.loss.retain(|key, _| {
            let keep = active.contains(&key.bus_key());
            if !keep {
                changed.insert(key.root.clone());
            }
            keep
        });
        self.settle_loss();
        changed
    }

    #[allow(dead_code)] // exercised by tests; the loop-side caller was removed
    pub fn is_empty(&self) -> bool {
        self.by_root.is_empty()
            && self.loss.is_empty()
            && !self.loss_overflow
            && self.servers.is_empty()
            && self.slot_counts.is_empty()
            && self.slot_states.is_empty()
            && self.resource_counts.is_none()
    }

    pub fn record_health(&mut self, health: LspHealth) {
        self.health.saturating_add(health);
    }

    pub fn set_failed_servers(&mut self, root: &Path, servers: Vec<FailedServer>) {
        if servers.is_empty() {
            self.servers.remove(root);
        } else {
            self.servers.insert(root.to_path_buf(), servers);
        }
    }

    /// Record the latest slot counts of `root` for use if a health row is needed.
    pub fn set_slot_counts(&mut self, root: &Path, counts: LspSlotCounts) {
        self.slot_counts.insert(root.to_path_buf(), counts);
    }

    /// Record bounded slot states for `root`; a ready-only snapshot is shown
    /// only when another condition, such as host pressure, requires the row.
    pub fn set_slot_states(&mut self, root: &Path, mut states: Vec<(String, LspSlotState)>) {
        states.sort_by(|a, b| a.0.cmp(&b.0));
        states.truncate(MAX_SERVER_ROWS);
        if states.is_empty() {
            self.slot_states.remove(root);
        } else {
            self.slot_states.insert(root.to_path_buf(), states);
        }
    }

    /// Refresh the host-wide footprint used to explain an approaching instance cap.
    pub fn set_resource_counts(&mut self, counts: Option<LspResourceCounts>) -> bool {
        if self.resource_counts == counts {
            return false;
        }
        self.resource_counts = counts;
        true
    }

    /// Documents whose latest publication the bus had to drop (health was
    /// already counted by the bus). Returns whether `active_root` was touched.
    pub fn mark_incomplete(
        &mut self,
        keys: impl IntoIterator<Item = DiagnosticKey>,
        active_root: &Path,
    ) -> bool {
        let mut touched = false;
        for key in keys {
            let path = relativize(&key.path, &key.root);
            touched |= key.root == active_root;
            self.remember_document(&StoreFileKey {
                root: key.root,
                server_identity: key.server_identity,
                generation: key.generation,
                path,
            });
        }
        touched
    }

    /// Streams with losses the bus could not attribute: every stored document
    /// of the stream is marked, and the stream stays marked until those are
    /// republished complete. Returns whether `active_root` was touched.
    pub fn mark_streams_incomplete(
        &mut self,
        streams: impl IntoIterator<Item = StreamKey>,
        active_root: &Path,
    ) -> bool {
        let mut touched = false;
        for stream in streams {
            touched |= stream.root == active_root;
            let stream = StoreStreamKey {
                root: stream.root,
                server_identity: stream.server_identity,
                generation: stream.generation,
            };
            let stored: Vec<StoreFileKey> = self
                .by_root
                .get(&stream.root)
                .map(|state| {
                    state
                        .files
                        .keys()
                        .filter(|key| key.is_stream(&stream))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            for key in &stored {
                self.remember_document(key);
            }
            let Some(loss) = self.loss_entry(stream.clone()) else {
                // Untracked (`loss_overflow` is set): without an entry no
                // complete publication could ever clear an escalation flag,
                // so a stale flag would later pin a zombie entry.
                continue;
            };
            loss.stream_wide = true;
            if let Some(state) = self.by_root.get_mut(&stream.root) {
                for (key, file) in &mut state.files {
                    if key.is_stream(&stream) {
                        file.escalated_loss_pending = true;
                    }
                }
            }
        }
        touched
    }

    fn loss_entry(&mut self, stream: StoreStreamKey) -> Option<&mut StreamLoss> {
        if !self.loss.contains_key(&stream) {
            let cost = loss_entry_bytes(&stream);
            if self.loss.len() >= MAX_LOSS_STREAMS
                || self.loss_bytes.saturating_add(cost) > MAX_LOSS_MARK_BYTES
            {
                self.loss_overflow = true;
                return None;
            }
            self.loss_bytes = self.loss_bytes.saturating_add(cost);
        }
        Some(self.loss.entry(stream).or_default())
    }

    fn remember_document(&mut self, key: &StoreFileKey) {
        let cost = loss_document_bytes(&key.path);
        let stream = key.stream_key();
        let already_marked = {
            let Some(loss) = self.loss_entry(stream.clone()) else {
                return;
            };
            loss.documents.contains(&key.path)
        };
        if already_marked {
            return;
        }
        // `loss_entry` above charged a new stream before this admission test;
        // include both stream and document costs in the byte ceiling.
        let room = self.loss_documents < MAX_LOSS_DOCUMENTS
            && self.loss_bytes.saturating_add(cost) <= MAX_LOSS_MARK_BYTES;
        if room {
            if let Some(loss) = self.loss.get_mut(&stream) {
                loss.documents.insert(key.path.clone());
            }
            self.loss_documents += 1;
            self.loss_bytes = self.loss_bytes.saturating_add(cost);
        } else {
            // Never evict a mark (that would turn a loss into "clean"):
            // escalate to the stream and mark retained files in place. The
            // flags are bounded by the store's file cap and need no paths.
            if let Some(state) = self.by_root.get_mut(&stream.root) {
                for (stored, file) in &mut state.files {
                    if stored.is_stream(&stream) {
                        file.escalated_loss_pending = true;
                    }
                }
            }
            if let Some(loss) = self.loss.get_mut(&stream) {
                loss.stream_wide = true;
            }
        }
    }

    /// A complete publication for `key` was committed: its document mark ends,
    /// and a stream-wide mark ends once no document of the stream is marked.
    fn commit_complete(&mut self, key: &StoreFileKey) {
        let stream = key.stream_key();
        let Some(loss) = self.loss.get_mut(&stream) else {
            return;
        };
        if loss.documents.remove(&key.path) {
            self.loss_documents = self.loss_documents.saturating_sub(1);
            self.loss_bytes = self
                .loss_bytes
                .saturating_sub(loss_document_bytes(&key.path));
        }
        let documents_empty = loss.documents.is_empty();
        if let Some(file) = self
            .by_root
            .get_mut(&key.root)
            .and_then(|root| root.files.get_mut(key))
        {
            file.escalated_loss_pending = false;
        }
        let escalated_pending = self.by_root.get(&key.root).is_some_and(|root| {
            root.files
                .iter()
                .any(|(stored, file)| stored.is_stream(&stream) && file.escalated_loss_pending)
        });
        if documents_empty && !escalated_pending {
            self.loss.remove(&stream);
        }
        self.settle_loss();
    }

    fn settle_loss(&mut self) {
        self.loss_documents = self.loss.values().map(|l| l.documents.len()).sum();
        self.loss_bytes = self
            .loss
            .iter()
            .map(|(stream, loss)| {
                loss.documents
                    .iter()
                    .fold(loss_entry_bytes(stream), |n, path| {
                        n.saturating_add(loss_document_bytes(path))
                    })
            })
            .fold(0usize, usize::saturating_add);
        if self.loss.is_empty() {
            self.loss_overflow = false;
        }
    }

    fn remove_file(&mut self, key: &StoreFileKey) {
        let Some(root) = self.by_root.get_mut(&key.root) else {
            return;
        };
        let Some(file) = root.files.remove(key) else {
            return;
        };
        let mut released = entry_bytes(key, &file.items);
        if root.files.is_empty() {
            self.by_root.remove(&key.root);
            released = released.saturating_add(root_bytes(&key.root));
        }
        self.retained_bytes = self.retained_bytes.saturating_sub(released);
    }

    #[cfg(test)]
    fn footprint(&self) -> StoreFootprint {
        let recomputed = self
            .by_root
            .iter()
            .map(|(root, state)| {
                state.files.iter().fold(root_bytes(root), |n, (key, file)| {
                    n.saturating_add(entry_bytes(key, &file.items))
                })
            })
            .fold(0usize, usize::saturating_add);
        let recomputed_loss_bytes = self
            .loss
            .iter()
            .map(|(stream, loss)| {
                loss.documents
                    .iter()
                    .fold(loss_entry_bytes(stream), |n, path| {
                        n.saturating_add(loss_document_bytes(path))
                    })
            })
            .fold(0usize, usize::saturating_add);
        StoreFootprint {
            bytes: self.retained_bytes,
            recomputed,
            roots: self.by_root.len(),
            files: self.by_root.values().map(|root| root.files.len()).sum(),
            loss_bytes: self.loss_bytes,
            recomputed_loss_bytes,
        }
    }

    #[cfg(test)]
    fn is_incomplete(&self, root: &str, identity: &str, generation: u64, file: &str) -> bool {
        let stream = StoreStreamKey {
            root: PathBuf::from(root),
            server_identity: identity.to_string(),
            generation,
        };
        self.loss_overflow
            || self
                .loss
                .get(&stream)
                .is_some_and(|l| l.stream_wide || l.documents.contains(file))
    }
}

/// Convert one svc diagnostic to a panel item (source tagged `lsp:<source>`).
fn to_panel_item(file: &str, d: thegn_svc::lsp::LspDiagnostic) -> DiagnosticItem {
    DiagnosticItem {
        file: file.to_string(),
        line: d.line as u64 + 1, // LSP is 0-based; the panel shows 1-based
        col: Some(d.character as u64 + 1),
        severity: match d.severity {
            LspSeverity::Error => Severity::Error,
            LspSeverity::Warning => Severity::Warning,
            LspSeverity::Info => Severity::Info,
            LspSeverity::Hint => Severity::Hint,
        },
        message: thegn_svc::lsp::sanitize_for_terminal(&d.message),
        source: format!(
            "{LSP_SOURCE_PREFIX}{}",
            thegn_svc::lsp::sanitize_for_terminal(
                d.source.as_deref().unwrap_or(LSP_DEFAULT_SOURCE)
            )
        ),
        code: d
            .code
            .map(|code| thegn_svc::lsp::sanitize_for_terminal(&code)),
    }
}

/// Strip `root` from `path` when `path` is lexically under it; otherwise
/// return `path`. A server-chosen `root/../outside` shares the root's prefix
/// but escapes it, so it stays absolute rather than reading as a worktree file.
fn relativize(path: impl AsRef<Path>, root: &Path) -> String {
    let path = path.as_ref();
    if thegn_svc::lsp::classify_location(root, path) == thegn_svc::lsp::LocationScope::InWorktree
        && let Ok(rel) = path.strip_prefix(root)
    {
        return rel.to_string_lossy().into_owned();
    }
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use thegn_svc::lsp::LspDiagnostic;

    struct CapturingWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for CapturingWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn pd(root: &str, path: &str, diags: Vec<LspDiagnostic>) -> PublishedDiagnostics {
        PublishedDiagnostics {
            root: PathBuf::from(root),
            path: PathBuf::from(path),
            scope: thegn_svc::lsp::LocationScope::InWorktree,
            diagnostics: diags,
            server_identity: "test".into(),
            generation: 1,
            sequence: 1,
            complete: true,
        }
    }

    fn diag(line: u32, sev: LspSeverity, msg: &str) -> LspDiagnostic {
        LspDiagnostic {
            line,
            character: 0,
            severity: sev,
            message: msg.to_string(),
            code: None,
            source: Some("rustc".into()),
        }
    }

    #[test]
    fn apply_relativizes_and_converts() {
        let mut store = LspDiagnostics::new();
        store.apply(pd(
            "/proj",
            "/proj/src/lib.rs",
            vec![diag(5, LspSeverity::Error, "boom")],
        ));
        let mut dst = Vec::new();
        store.merge_into(Path::new("/proj"), &mut dst);
        assert_eq!(dst.len(), 1);
        assert_eq!(dst[0].file, "src/lib.rs");
        assert_eq!(dst[0].line, 6); // 0-based 5 → 1-based 6
        assert_eq!(dst[0].source, "lsp:rustc");
        assert_eq!(dst[0].severity, Severity::Error);
    }

    #[test]
    fn a_lexical_escape_from_the_root_is_not_shown_as_a_worktree_file() {
        let mut store = LspDiagnostics::new();
        store.apply(pd(
            "/proj",
            "/proj/../home/user/.ssh/config",
            vec![diag(0, LspSeverity::Error, "outside")],
        ));
        store.apply(pd(
            "/proj",
            "/proj/src/../lib.rs",
            vec![diag(0, LspSeverity::Error, "inside")],
        ));
        let mut dst = Vec::new();
        store.merge_into(Path::new("/proj"), &mut dst);
        let file_of = |message: &str| {
            dst.iter()
                .find(|item| item.message == message)
                .map(|item| item.file.clone())
                .unwrap()
        };
        assert_eq!(file_of("outside"), "/proj/../home/user/.ssh/config");
        assert_eq!(file_of("inside"), "src/../lib.rs");
        assert_eq!(
            relativize("/other/src/a.rs", Path::new("/proj")),
            "/other/src/a.rs"
        );
    }

    #[test]
    fn empty_set_clears_a_file() {
        let mut store = LspDiagnostics::new();
        store.apply(pd(
            "/p",
            "/p/x.rs",
            vec![diag(0, LspSeverity::Warning, "w")],
        ));
        assert!(!store.is_empty());
        store.apply(pd("/p", "/p/x.rs", vec![]));
        assert!(store.is_empty());
    }

    #[test]
    fn merge_is_partitioned_by_root() {
        let mut store = LspDiagnostics::new();
        store.apply(pd(
            "/a",
            "/a/x.rs",
            vec![diag(1, LspSeverity::Error, "a-err")],
        ));
        store.apply(pd(
            "/b",
            "/b/y.rs",
            vec![diag(2, LspSeverity::Warning, "b-warn")],
        ));

        // Merging for root /a yields only /a's diagnostics.
        let mut dst = Vec::new();
        store.merge_into(Path::new("/a"), &mut dst);
        assert_eq!(dst.len(), 1);
        assert_eq!(dst[0].message, "a-err");

        // Switching to /b swaps the set — /a's entry (lsp-sourced) is dropped.
        store.merge_into(Path::new("/b"), &mut dst);
        assert_eq!(dst.len(), 1);
        assert_eq!(dst[0].message, "b-warn");

        // Evicting a root removes its partition entirely.
        store.evict_root(Path::new("/b"));
        store.merge_into(Path::new("/b"), &mut dst);
        assert!(dst.is_empty());
        assert!(!store.is_empty()); // /a still stored
    }

    #[test]
    fn merge_keeps_task_diags_and_replaces_lsp() {
        let mut store = LspDiagnostics::new();
        store.apply(pd(
            "/p",
            "/p/a.rs",
            vec![diag(1, LspSeverity::Error, "lsp-err")],
        ));

        // A pre-existing task diagnostic plus a stale LSP one.
        let mut dst = vec![
            DiagnosticItem {
                file: "b.rs".into(),
                line: 2,
                col: None,
                severity: Severity::Warning,
                message: "task-warn".into(),
                source: "cargo clippy".into(),
                code: None,
            },
            DiagnosticItem {
                file: "old.rs".into(),
                line: 9,
                col: None,
                severity: Severity::Hint,
                message: "stale-lsp".into(),
                source: "lsp:rustc".into(),
                code: None,
            },
        ];
        store.merge_into(Path::new("/p"), &mut dst);

        // The task diagnostic survives; the stale LSP one is gone; ours is added.
        assert!(dst.iter().any(|d| d.source == "cargo clippy"));
        assert!(!dst.iter().any(|d| d.message == "stale-lsp"));
        assert!(dst.iter().any(|d| d.message == "lsp-err"));
        // Sorted by severity → Error (0) before Warning (1).
        assert_eq!(dst[0].severity, Severity::Error);
    }

    #[test]
    fn disabled_supervisor_yields_unavailable() {
        let mut cfg = Config::default();
        cfg.lsp.enabled = false;
        let sup = LspSupervisor::from_config(&cfg);
        let res = sup.handle().client(Path::new("/tmp"), "rust");
        assert_eq!(res.err(), Some(LspError::NotAvailable));
    }

    #[test]
    fn missing_server_is_unavailable_and_cached() {
        // Override Rust to a binary that cannot exist → NotAvailable, cached.
        let mut cfg = Config::default();
        cfg.lsp.servers = vec![thegn_core::config::LspServerConfig {
            lang: "rust".into(),
            command: "/nonexistent/definitely-not-a-server".into(),
            args: vec![],
            extensions: vec![],
            language_id: None,
        }];
        let sup = LspSupervisor::from_config(&cfg);
        let inner = sup.handle();
        // An explicit override command is trusted, so it attempts to spawn and
        // fails with Spawn (not NotAvailable) — still an error, not a panic.
        let res = inner.client(Path::new("/tmp"), "rust");
        assert!(res.is_err());
    }

    #[test]
    fn unregistered_extension_resolves_to_no_key() {
        let cfg = Config::default();
        let inner = LspSupervisor::from_config(&cfg).handle();
        assert_eq!(inner.resolve_key("src/lib.rs").as_deref(), Some("rust"));
        assert_eq!(inner.resolve_key("README.md"), None);
    }

    #[test]
    fn registry_key_resolves_for_a_non_builtin_language() {
        let mut cfg = Config::default();
        cfg.lsp.servers = vec![thegn_core::config::LspServerConfig {
            lang: "zig".into(),
            command: "zls".into(),
            args: vec![],
            extensions: vec!["zig".into(), "zon".into()],
            language_id: None,
        }];
        let inner = LspSupervisor::from_config(&cfg).handle();
        assert_eq!(inner.resolve_key("main.zig").as_deref(), Some("zig"));
    }

    #[test]
    fn same_document_streams_do_not_clear_each_other() {
        let mut store = LspDiagnostics::new();
        let mut rust = pd("/p", "/p/a.rs", vec![diag(0, LspSeverity::Error, "rust")]);
        rust.server_identity = "rust".into();
        let mut clang = pd(
            "/p",
            "/p/a.rs",
            vec![diag(1, LspSeverity::Warning, "clang")],
        );
        clang.server_identity = "clang".into();
        store.apply(rust.clone());
        store.apply(clang);
        store.apply(PublishedDiagnostics {
            diagnostics: vec![],
            ..rust
        });
        let mut dst = Vec::new();
        store.merge_into(Path::new("/p"), &mut dst);
        assert_eq!(
            dst.iter()
                .filter(|item| item.source.starts_with("lsp:"))
                .count(),
            1
        );
        assert_eq!(dst[0].message, "clang");
    }

    #[test]
    fn retained_store_caps_files_and_sanitizes_display_text() {
        let mut store = LspDiagnostics::new();
        for index in 0..=thegn_svc::lsp::limits::MAX_FILES_PER_ROOT {
            store.apply(pd(
                "/p",
                &format!("/p/{index}.rs"),
                vec![diag(0, LspSeverity::Error, "bad\u{1b}]0;title\u{7} text")],
            ));
        }
        let mut dst = Vec::new();
        store.merge_into(Path::new("/p"), &mut dst);
        assert!(dst.len() <= thegn_svc::lsp::limits::MAX_FILES_PER_ROOT + 1 + MAX_LOSS_ROWS);
        assert!(
            dst.iter()
                .all(|item| !item.message.chars().any(char::is_control))
        );
        assert!(dst.iter().any(is_health_row));
        assert!(
            dst.iter()
                .any(|item| is_health_row(item) && item.file == "4096.rs")
        );
    }

    // ── THE-336: bounded store, lifecycle and budgeted drain ────────────────

    fn fake_client(
        root: &Path,
        key: &str,
        diagnostics: DiagnosticsSender,
        generation: u64,
    ) -> Result<Arc<LspClient>, LspError> {
        Ok(Arc::new(LspClient::from_io_with_identity(
            Box::new(std::io::empty()),
            Box::new(std::io::sink()),
            key,
            root,
            diagnostics,
            key.to_string(),
            generation,
        )?))
    }

    fn live_fake_client(
        root: &Path,
        key: &str,
        diagnostics: DiagnosticsSender,
        generation: u64,
    ) -> Result<Arc<LspClient>, LspError> {
        let (reader, server_writer) = std::io::pipe().unwrap();
        // Keep the server side open so this fixture remains a valid cache hit.
        std::mem::forget(server_writer);
        Ok(Arc::new(LspClient::from_io_with_identity(
            Box::new(reader),
            Box::new(std::io::sink()),
            key,
            root,
            diagnostics,
            key.to_string(),
            generation,
        )?))
    }

    #[test]
    fn remote_root_never_invokes_the_local_starter() {
        let (inner, _rx) = enabled_inner();
        let root = Path::new("/remote-root");
        let started = AtomicBool::new(false);
        let err = inner
            .located_client(
                root,
                "rust",
                None,
                |_| Ok(true),
                |root, key, diagnostics, generation| {
                    started.store(true, Ordering::SeqCst);
                    fake_client(root, key, diagnostics, generation)
                },
            )
            .err()
            .expect("a remote root must be refused");
        assert_eq!(err, LspError::RemoteWorktree);
        assert_eq!(err.to_string(), "no language server for remote worktrees");
        assert!(!started.load(Ordering::SeqCst));
        assert!(inner.clients.lock().unwrap().map.is_empty());
    }

    #[test]
    fn placement_change_after_admission_refuses_before_creating_a_slot() {
        let (inner, _rx) = enabled_inner();
        let root = Path::new("/placement-change");
        let checks = std::sync::atomic::AtomicUsize::new(0);
        let started = AtomicBool::new(false);
        let err = inner
            .located_client(
                root,
                "rust",
                None,
                |_| Ok(checks.fetch_add(1, Ordering::SeqCst) > 0),
                |root, key, diagnostics, generation| {
                    started.store(true, Ordering::SeqCst);
                    fake_client(root, key, diagnostics, generation)
                },
            )
            .err()
            .expect("a root that becomes remote while queued must be refused");
        assert_eq!(err, LspError::RemoteWorktree);
        assert!(!started.load(Ordering::SeqCst));
        assert!(inner.clients.lock().unwrap().map.is_empty());
    }

    #[test]
    fn placement_reconciliation_retires_slots_when_root_path_is_unchanged() {
        let (inner, _rx) = enabled_inner();
        let root = PathBuf::from("/same-root");
        let client = inner
            .client_with(&root, "rust", live_fake_client)
            .expect("local root starts");
        drop(client);
        assert_eq!(
            inner.slot_counts(&root).unwrap(),
            LspSlotCounts {
                live: 1,
                ..Default::default()
            }
        );
        assert_eq!(
            inner.reconcile_placements(1, HashMap::from([(root.clone(), true)])),
            1
        );
        assert_eq!(inner.slot_counts(&root).unwrap(), LspSlotCounts::default());
    }

    #[test]
    fn local_root_still_starts_through_the_located_gate() {
        let (inner, _rx) = enabled_inner();
        let starts = std::sync::atomic::AtomicUsize::new(0);
        let client = inner.located_client(
            Path::new("/local-root"),
            "rust",
            None,
            |_| Ok(false),
            |root, key, diagnostics, generation| {
                starts.fetch_add(1, Ordering::SeqCst);
                live_fake_client(root, key, diagnostics, generation)
            },
        );
        assert!(client.is_ok());
        assert_eq!(starts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn unreadable_placement_refuses_without_a_slot() {
        let (inner, _rx) = enabled_inner();
        let started = AtomicBool::new(false);
        let err = inner
            .located_client(
                Path::new("/unknown-root"),
                "rust",
                None,
                |_| Err("x".into()),
                |root, key, diagnostics, generation| {
                    started.store(true, Ordering::SeqCst);
                    fake_client(root, key, diagnostics, generation)
                },
            )
            .err()
            .expect("an unreadable placement must be refused");
        assert_eq!(err, LspError::Spawn("x".into()));
        assert!(!started.load(Ordering::SeqCst));
        assert!(inner.clients.lock().unwrap().map.is_empty());
    }

    fn enabled_inner() -> (Arc<LspInner>, DiagnosticsReceiver) {
        let mut cfg = Config::default();
        cfg.lsp.enabled = true;
        let mut sup = LspSupervisor::from_config(&cfg);
        let rx = sup.take_diagnostics_rx().unwrap();
        (sup.handle(), rx)
    }

    #[test]
    fn dropping_supervisor_shuts_down_live_clients_before_exit() {
        let mut cfg = Config::default();
        cfg.lsp.enabled = true;
        let sup = LspSupervisor::from_config(&cfg);
        let handle = sup.handle();
        let (reader, server_writer) = std::io::pipe().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_writer = captured.clone();
        handle
            .client_with(
                Path::new("/shutdown-test"),
                "rust",
                move |root, key, diagnostics, generation| {
                    Ok(Arc::new(LspClient::from_io_with_identity(
                        Box::new(reader),
                        Box::new(CapturingWriter(captured_writer)),
                        key,
                        root,
                        diagnostics,
                        key.to_string(),
                        generation,
                    )?))
                },
            )
            .unwrap();

        let started = Instant::now();
        drop(sup);
        assert!(started.elapsed() < Duration::from_secs(2));
        let deadline = Instant::now() + Duration::from_secs(1);
        while !String::from_utf8(captured.lock().unwrap().clone())
            .unwrap()
            .contains("\"method\":\"exit\"")
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        let bytes = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        let shutdown = bytes.find("\"method\":\"shutdown\"").unwrap();
        let exit = bytes.find("\"method\":\"exit\"").unwrap();
        assert!(shutdown < exit, "shutdown request must precede exit");
        drop(server_writer);
    }

    #[test]
    fn idle_eviction_uses_injected_time_and_keeps_recent_clients() {
        let (inner, _rx) = enabled_inner();
        let idle_root = Path::new("/idle");
        let active_root = Path::new("/active");
        let idle_client = inner
            .client_with(idle_root, "rust", live_fake_client)
            .unwrap();
        let active_client = inner
            .client_with(active_root, "rust", live_fake_client)
            .unwrap();
        let now = Instant::now();
        {
            let mut state = inner.clients.lock().unwrap();
            if let Some(ClientSlot::Live { last_used, .. }) =
                state.map.get_mut(&(idle_root.to_path_buf(), "rust".into()))
            {
                *last_used = now - Duration::from_secs(10);
            } else {
                panic!("idle client must be live");
            }
        }

        drop((idle_client, active_client));
        assert_eq!(inner.evict_idle(Duration::from_secs(5), now, &|_| false), 1);
        assert!(
            !inner
                .clients
                .lock()
                .unwrap()
                .map
                .contains_key(&(idle_root.to_path_buf(), "rust".into()))
        );
        assert!(
            inner
                .clients
                .lock()
                .unwrap()
                .map
                .contains_key(&(active_root.to_path_buf(), "rust".into()))
        );
    }

    #[test]
    fn blocked_start_does_not_stall_another_root_and_same_key_is_single_flight() {
        let (inner, _rx) = enabled_inner();
        let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let a_inner = inner.clone();
        let a_starts = starts.clone();
        let first = std::thread::spawn(move || {
            a_inner.client_with(Path::new("/a"), "rust", move |root, key, tx, generation| {
                a_starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                live_fake_client(root, key, tx, generation)
            })
        });
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        let started = Instant::now();
        let (b_tx, b_rx) = std::sync::mpsc::channel();
        let b_inner = inner.clone();
        let b_thread = std::thread::spawn(move || {
            b_tx.send(b_inner.client_with(Path::new("/b"), "rust", fake_client))
                .unwrap();
        });
        let b_result = b_rx.recv_timeout(Duration::from_millis(500));
        if b_result.is_err() {
            release_tx.send(()).unwrap();
            first.join().unwrap().unwrap();
            b_thread.join().unwrap();
            panic!("root B startup waited behind root A's blocked initialization");
        }
        let b = b_result.unwrap().unwrap();
        b_thread.join().unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "root B starts independently"
        );
        drop(b);

        let waiter_inner = inner.clone();
        let waiter = std::thread::spawn(move || {
            waiter_inner.client_with(Path::new("/a"), "rust", live_fake_client)
        });
        let cell = {
            let state = inner.clients.lock().unwrap();
            match state.map.get(&(PathBuf::from("/a"), "rust".to_string())) {
                Some(ClientSlot::Starting { cell, .. }) => cell.clone(),
                _ => panic!("starter must still own the Starting slot"),
            }
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        while cell.waiters.load(std::sync::atomic::Ordering::SeqCst) == 0
            && Instant::now() < deadline
        {
            std::thread::yield_now();
        }
        let waiter_parked = cell.waiters.load(std::sync::atomic::Ordering::SeqCst) == 1;
        if !waiter_parked {
            release_tx.send(()).unwrap();
            first.join().unwrap().unwrap();
            drop(waiter.join().unwrap().unwrap());
            panic!("same-key caller did not enter StartCell::wait before release");
        }
        release_tx.send(()).unwrap();
        let first = first.join().unwrap().unwrap();
        let second = waiter.join().unwrap().unwrap();
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn closing_root_during_start_retires_its_generation_and_stream() {
        let (inner, rx) = enabled_inner();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let starter_inner = inner.clone();
        let start = std::thread::spawn(move || {
            starter_inner.client_with(
                Path::new("/closing"),
                "rust",
                move |root, key, tx, generation| {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    fake_client(root, key, tx, generation)
                },
            )
        });
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let (reconciled_tx, reconciled_rx) = std::sync::mpsc::channel();
        let reconcile_inner = inner.clone();
        let reconcile = std::thread::spawn(move || {
            reconciled_tx
                .send(reconcile_inner.reconcile_roots(1, HashSet::new()))
                .unwrap();
        });
        let reconciled = reconciled_rx.recv_timeout(Duration::from_millis(500));
        release_tx.send(()).unwrap();
        reconcile.join().unwrap();
        assert_eq!(
            reconciled.unwrap(),
            1,
            "root close does not wait for startup"
        );
        assert_eq!(start.join().unwrap().err(), Some(LspError::NotAvailable));
        assert!(inner.clients.lock().unwrap().map.is_empty());
        assert_eq!(rx.footprint().active_streams, 0);
    }

    #[test]
    fn retiring_start_wakes_same_key_waiters_before_initializer_returns() {
        let (inner, _rx) = enabled_inner();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let starter_inner = inner.clone();
        let starter = std::thread::spawn(move || {
            starter_inner.client_with(
                Path::new("/retired"),
                "rust",
                move |root, key, tx, generation| {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    fake_client(root, key, tx, generation)
                },
            )
        });
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        let cell = {
            let state = inner.clients.lock().unwrap();
            let ClientSlot::Starting { cell, .. } = state
                .map
                .get(&(PathBuf::from("/retired"), "rust".into()))
                .unwrap()
            else {
                panic!("initializer should own a starting slot")
            };
            cell.clone()
        };
        let waiter_inner = inner.clone();
        let waiter = std::thread::spawn(move || {
            waiter_inner.client_with(Path::new("/retired"), "rust", |_, _, _, _| {
                panic!("coalesced waiter must not start another client")
            })
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        while cell.waiters.load(std::sync::atomic::Ordering::SeqCst) == 0
            && Instant::now() < deadline
        {
            std::thread::yield_now();
        }
        assert_eq!(cell.waiters.load(std::sync::atomic::Ordering::SeqCst), 1);

        assert_eq!(inner.reconcile_roots(1, HashSet::new()), 1);
        assert_eq!(
            waiter.join().unwrap().err(),
            Some(LspError::NotAvailable),
            "retiring the slot releases its coalesced callers immediately"
        );
        release_tx.send(()).unwrap();
        assert_eq!(starter.join().unwrap().err(), Some(LspError::NotAvailable));
    }

    #[test]
    fn cancelled_coalesced_waiter_returns_before_the_initializer() {
        let (inner, _rx) = enabled_inner();
        let root = Path::new("/coalesced-cancel");
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let starter_inner = inner.clone();
        let starter = std::thread::spawn(move || {
            starter_inner.client_with(root, "rust", move |root, key, tx, generation| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                live_fake_client(root, key, tx, generation)
            })
        });
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let cell = {
            let state = inner.clients.lock().unwrap();
            let Some(ClientSlot::Starting { cell, .. }) =
                state.map.get(&(root.to_path_buf(), "rust".into()))
            else {
                panic!("initializer should own a starting slot")
            };
            cell.clone()
        };

        let cancel = CancelToken::new();
        let waiter_cancel = cancel.clone();
        let waiter_inner = inner.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let result = waiter_inner
                .admitted_with(
                    root,
                    "rust",
                    Some(&waiter_cancel),
                    |_| Ok(false),
                    |_, _, _, _| panic!("coalesced waiter must not start another client"),
                )
                .map(|_| ());
            done_tx.send(result).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        while cell.waiters.load(std::sync::atomic::Ordering::SeqCst) == 0
            && Instant::now() < deadline
        {
            std::thread::yield_now();
        }
        assert_eq!(cell.waiters.load(std::sync::atomic::Ordering::SeqCst), 1);

        cancel.cancel();
        let result = done_rx.recv_timeout(Duration::from_millis(500));
        release_tx.send(()).unwrap();
        waiter.join().unwrap();
        assert_eq!(
            result.expect("a cancelled waiter must not wait for the initializer"),
            Err(LspError::Cancelled)
        );
        assert!(
            starter.join().unwrap().is_ok(),
            "the start itself completes"
        );
    }

    #[test]
    fn cancelled_coalesced_waiter_releases_permit_when_start_is_already_complete() {
        let (inner, _rx) = enabled_inner();
        let root = Path::new("/completed-coalesced-cancel");
        let generation = inner.diag_tx.register(root, "rust").unwrap();
        let client = fake_client(root, "rust", inner.diag_tx.clone(), generation).unwrap();
        let cell = Arc::new(StartCell::new());
        cell.finish(Ok(client));
        let waiting_cell = cell.clone();
        inner.clients.lock().unwrap().map.insert(
            (root.to_path_buf(), "rust".into()),
            ClientSlot::Starting { cell, generation },
        );

        // Hold the completed result lock so the waiter registers cancellation
        // and then blocks before observing the successful start.
        let result_guard = waiting_cell.result.lock().unwrap();
        let cancel = CancelToken::new();
        let waiter_cancel = cancel.clone();
        let cancel_observer = cancel.clone();
        let waiter_inner = inner.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let result = waiter_inner
                .admitted_with(
                    root,
                    "rust",
                    Some(&waiter_cancel),
                    |_| Ok(false),
                    |_, _, _, _| panic!("coalesced waiter must not start another client"),
                )
                .map(|_| ());
            done_tx.send(result).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        while inner.admission.in_flight(root) == 0 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(inner.admission.in_flight(root), 1);
        let deadline = Instant::now() + Duration::from_secs(1);
        while waiting_cell
            .waiters
            .load(std::sync::atomic::Ordering::SeqCst)
            == 0
            && Instant::now() < deadline
        {
            std::thread::yield_now();
        }
        assert_eq!(
            waiting_cell
                .waiters
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        let cancel_thread = std::thread::spawn(move || cancel.cancel());
        let deadline = Instant::now() + Duration::from_secs(1);
        while !cancel_observer.is_cancelled() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(cancel_observer.is_cancelled());
        drop(result_guard);
        cancel_thread.join().unwrap();

        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            Err(LspError::Cancelled)
        );
        waiter.join().unwrap();
        assert_eq!(inner.admission.in_flight(root), 0);
    }

    #[test]
    fn closed_cached_client_restarts_with_a_new_generation() {
        let (inner, _rx) = enabled_inner();
        let starts = std::sync::atomic::AtomicUsize::new(0);
        let first = inner
            .client_with(Path::new("/dead"), "rust", |root, key, tx, generation| {
                starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                fake_client(root, key, tx, generation)
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while !first.is_closed() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(first.is_closed(), "fixture reader reached EOF");
        let old_generation = first.generation();
        let second = inner
            .client_with(Path::new("/dead"), "rust", |root, key, tx, generation| {
                starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                fake_client(root, key, tx, generation)
            })
            .unwrap();
        assert!(second.generation() > old_generation);
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn failed_start_is_backoff_cached() {
        let (inner, _rx) = enabled_inner();
        let starts = std::sync::atomic::AtomicUsize::new(0);
        let start = |_: &Path, _: &str, _: DiagnosticsSender, _: u64| {
            starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(LspError::Spawn("missing fixture binary".into()))
        };
        assert!(matches!(
            inner.client_with(Path::new("/failed"), "rust", start),
            Err(LspError::Spawn(_))
        ));
        assert!(matches!(
            inner.client_with(Path::new("/failed"), "rust", |_, _, _, _| panic!("backoff must not retry")),
            Err(LspError::Protocol(message)) if message == "LSP start backoff active"
        ));
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn panicking_start_releases_waiters_and_allows_a_later_start() {
        let (inner, _rx) = enabled_inner();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            inner.client_with(Path::new("/panic"), "rust", |_, _, _, _| {
                panic!("fixture startup panic")
            })
        }));
        assert!(panicked.is_err(), "fixture starter panicked");

        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let retry_inner = inner.clone();
        let retry = std::thread::spawn(move || {
            result_tx
                .send(retry_inner.client_with(Path::new("/panic"), "rust", live_fake_client))
                .unwrap();
        });
        let result = result_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("retry must not wait forever on the aborted Starting cell");
        assert!(result.is_ok());
        retry.join().unwrap();
    }

    #[test]
    fn repeated_fast_client_closure_enters_restart_backoff() {
        let (inner, _rx) = enabled_inner();
        let starts = std::sync::atomic::AtomicUsize::new(0);
        let start = |root: &Path, key: &str, tx: DiagnosticsSender, generation| {
            starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            fake_client(root, key, tx, generation)
        };
        let first = inner
            .client_with(Path::new("/storm"), "rust", start)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while !first.is_closed() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(first.is_closed(), "first fixture client reached EOF");
        let second = inner
            .client_with(Path::new("/storm"), "rust", start)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while !second.is_closed() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(second.is_closed(), "restarted fixture client reached EOF");
        assert!(matches!(
            inner.client_with(Path::new("/storm"), "rust", start),
            Err(LspError::Protocol(message)) if message == "LSP start backoff active"
        ));
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    fn stamped(
        root: &str,
        identity: &str,
        generation: u64,
        sequence: u64,
        path: &str,
        diags: Vec<LspDiagnostic>,
    ) -> PublishedDiagnostics {
        PublishedDiagnostics {
            server_identity: identity.into(),
            generation,
            sequence,
            ..pd(root, path, diags)
        }
    }

    #[track_caller]
    fn assert_store_conserved(store: &LspDiagnostics) -> StoreFootprint {
        let f = store.footprint();
        assert_eq!(f.bytes, f.recomputed, "store bytes drifted: {f:?}");
        assert_eq!(
            f.loss_bytes, f.recomputed_loss_bytes,
            "loss-mark bytes drifted: {f:?}"
        );
        assert!(f.bytes <= limits::MAX_RETAINED_BYTES);
        assert!(f.loss_bytes <= MAX_LOSS_MARK_BYTES);
        assert!(f.roots <= limits::MAX_ROOTS);
        f
    }

    #[test]
    fn more_than_max_roots_sequential_open_close_keeps_working() {
        let (inner, rx) = enabled_inner();
        for index in 0..(limits::MAX_ROOTS * 3) {
            let root = PathBuf::from(format!("/wt/{index}"));
            let epoch = 2 * index as u64 + 1;
            // The worktree opens: it joins the live set.
            assert_eq!(
                inner.reconcile_roots(epoch, HashSet::from([root.clone()])),
                0
            );
            let client = inner
                .client_with(&root, "rust", fake_client)
                .unwrap_or_else(|e| panic!("open #{index}: {e}"));
            assert_eq!(client.root(), root.as_path());
            // A negative-cache slot for another language on the same root.
            assert_eq!(
                inner
                    .client_with(&root, "zig", |_, _, _, _| Err(LspError::NotAvailable))
                    .err(),
                Some(LspError::NotAvailable)
            );
            // The worktree closes: both slots and the registration are released.
            assert_eq!(inner.reconcile_roots(epoch + 1, HashSet::new()), 2);
            // A late request for the closed root cannot respawn a server.
            assert_eq!(
                inner.client_with(&root, "rust", fake_client).err(),
                Some(LspError::NotAvailable)
            );
        }
        assert_eq!(rx.footprint().active_streams, 0);
        assert_eq!(rx.footprint().metadata_bytes, 0);
        assert!(inner.clients.lock().unwrap().map.is_empty());
    }

    #[test]
    fn supervisor_bounds_roots_and_servers_per_root() {
        let (inner, _rx) = enabled_inner();
        let languages = limits::MAX_ROOTS.div_ceil(MAX_INSTANCES_PER_LANGUAGE);
        for index in 0..limits::MAX_ROOTS {
            let key = format!("lang{}", index % languages);
            inner
                .client_with(Path::new(&format!("/r/{index}")), &key, fake_client)
                .unwrap();
        }
        assert!(matches!(
            inner.client_with(Path::new("/r/extra"), "lang0", fake_client),
            Err(LspError::Bounded(message)) if message.contains("root limit")
        ));
        let long = "k".repeat(limits::MAX_IDENTITY_BYTES + 1);
        assert!(matches!(
            inner.client_with(Path::new("/r/0"), &long, fake_client),
            Err(LspError::Bounded(_))
        ));
    }

    #[test]
    fn negative_cache_slots_do_not_consume_live_server_caps() {
        let (inner, _rx) = enabled_inner();
        {
            let mut state = inner.clients.lock().unwrap();
            for index in 0..limits::MAX_SERVERS_PER_ROOT {
                state.map.insert(
                    (PathBuf::from("/negative"), format!("missing-{index}")),
                    ClientSlot::Unavailable,
                );
            }
        }
        assert!(
            inner
                .client_with(Path::new("/negative"), "installed", fake_client)
                .is_ok()
        );

        let (other, _rx) = enabled_inner();
        {
            let mut state = other.clients.lock().unwrap();
            for index in 0..limits::MAX_ROOTS {
                state.map.insert(
                    (
                        PathBuf::from(format!("/missing-root/{index}")),
                        "missing".into(),
                    ),
                    ClientSlot::Unavailable,
                );
            }
        }
        assert!(
            other
                .client_with(Path::new("/installed-root"), "installed", fake_client)
                .is_ok()
        );
    }

    #[test]
    fn a_full_negative_cache_still_admits_a_live_start() {
        let (inner, _rx) = enabled_inner();
        {
            let mut state = inner.clients.lock().unwrap();
            for index in 0..MAX_NEGATIVE_CACHE_ENTRIES {
                state.map.insert(
                    (PathBuf::from(format!("/cached/{index}")), "missing".into()),
                    ClientSlot::Unavailable,
                );
            }
        }
        assert!(matches!(
            inner.client_with(Path::new("/new-missing"), "missing", |_, _, _, _| {
                Err(LspError::NotAvailable)
            }),
            Err(LspError::NotAvailable)
        ));
        assert!(
            inner
                .client_with(Path::new("/installed"), "rust", fake_client)
                .is_ok()
        );
        let negative_count = inner
            .clients
            .lock()
            .unwrap()
            .map
            .values()
            .filter(|slot| matches!(slot, ClientSlot::Unavailable | ClientSlot::Failed { .. }))
            .count();
        assert_eq!(negative_count, MAX_NEGATIVE_CACHE_ENTRIES);
    }

    #[test]
    fn restart_backoff_keeps_the_negative_cache_within_its_bound() {
        let (inner, _rx) = enabled_inner();
        {
            let mut state = inner.clients.lock().unwrap();
            for index in 0..MAX_NEGATIVE_CACHE_ENTRIES {
                state.map.insert(
                    (PathBuf::from(format!("/cached/{index}")), "missing".into()),
                    ClientSlot::Unavailable,
                );
            }
        }
        let first = inner
            .client_with(Path::new("/storm"), "rust", fake_client)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while !first.is_closed() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(first.is_closed(), "fixture client reached EOF");
        // A second fast closure is what enters restart backoff.
        if let Some(ClientSlot::Live { failures, .. }) = inner
            .clients
            .lock()
            .unwrap()
            .map
            .get_mut(&(PathBuf::from("/storm"), "rust".to_string()))
        {
            *failures = 1;
        }
        assert!(matches!(
            inner.client_with(Path::new("/storm"), "rust", |_, _, _, _| panic!("backoff must not start")),
            Err(LspError::Protocol(message)) if message == "LSP start backoff active"
        ));
        let state = inner.clients.lock().unwrap();
        assert!(matches!(
            state
                .map
                .get(&(PathBuf::from("/storm"), "rust".to_string())),
            Some(ClientSlot::Failed { failures: 2, .. })
        ));
        let negative_count = state
            .map
            .values()
            .filter(|slot| matches!(slot, ClientSlot::Unavailable | ClientSlot::Failed { .. }))
            .count();
        assert_eq!(negative_count, MAX_NEGATIVE_CACHE_ENTRIES);
    }

    #[test]
    fn stale_client_teardown_runs_after_the_client_map_lock_is_released() {
        let (inner, _rx) = enabled_inner();
        let root = Path::new("/stale-cap");
        let stale = inner.client_with(root, "rust", fake_client).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while !stale.is_closed() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(stale.is_closed());
        drop(stale);

        {
            let mut state = inner.clients.lock().unwrap();
            for index in 0..MAX_TOTAL_INSTANCES {
                state.map.insert(
                    (PathBuf::from(format!("/starting/{index}")), "rust".into()),
                    ClientSlot::Starting {
                        cell: Arc::new(StartCell::new()),
                        generation: index as u64,
                    },
                );
            }
        }

        let (probe_tx, probe_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let release_rx = Mutex::new(release_rx);
        *inner.teardown_probe.lock().unwrap() = Some(Arc::new(move || {
            probe_tx.send(()).unwrap();
            release_rx.lock().unwrap().recv().unwrap();
        }));
        let worker_inner = inner.clone();
        let worker = std::thread::spawn(move || {
            worker_inner.client_with(root, "rust", |_, _, _, _| {
                panic!("a capped replacement must not start")
            })
        });
        probe_rx.recv().unwrap();
        assert!(inner.clients.try_lock().is_ok());
        release_tx.send(()).unwrap();
        assert!(matches!(
            worker.join().unwrap(),
            Err(LspError::Bounded(message)) if message.contains("total instance limit")
        ));
        assert!(
            !inner
                .clients
                .lock()
                .unwrap()
                .map
                .contains_key(&(root.to_path_buf(), "rust".into()))
        );
    }

    #[test]
    fn per_language_cap_refuses_the_next_live_server_of_the_same_key() {
        let (inner, _rx) = enabled_inner();
        let mut clients = Vec::new();
        for index in 0..MAX_INSTANCES_PER_LANGUAGE {
            clients.push(
                inner
                    .client_with(Path::new(&format!("/p/{index}")), "k0", fake_client)
                    .unwrap(),
            );
        }

        let result = inner.client_with(Path::new("/p/extra"), "k0", |_, _, _, _| {
            panic!("a refused start must not run")
        });
        assert!(matches!(
            result,
            Err(LspError::Bounded(message)) if message == "LSP per-language instance limit reached"
        ));
        assert_eq!(clients.len(), MAX_INSTANCES_PER_LANGUAGE);
    }

    #[test]
    fn global_instance_cap_counts_live_and_starting_slots_and_frees_on_close() {
        let (inner, _rx) = enabled_inner();
        for index in 0..MAX_TOTAL_INSTANCES - 1 {
            let root = format!("/global/{}", index / 2);
            let key = format!("lang{index}");
            inner
                .client_with(Path::new(&root), &key, fake_client)
                .unwrap();
        }

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let starter_inner = inner.clone();
        let starter = std::thread::spawn(move || {
            starter_inner.client_with(
                Path::new("/global/31"),
                &format!("lang{}", MAX_TOTAL_INSTANCES - 1),
                move |root, key, diagnostics, generation| {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    fake_client(root, key, diagnostics, generation)
                },
            )
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("last server start entered its initializer");

        assert!(matches!(
            inner.client_with(Path::new("/global/0"), "extra", |_, _, _, _| {
                panic!("a refused global start must not run")
            }),
            Err(LspError::Bounded(message)) if message == "LSP total instance limit reached"
        ));

        release_tx.send(()).unwrap();
        starter.join().unwrap().unwrap();
        assert_eq!(
            inner.resource_counts().unwrap().total_clients as usize,
            MAX_TOTAL_INSTANCES
        );

        inner.close(Path::new("/global/0"), "lang0");
        assert!(
            inner
                .client_with(Path::new("/global/0"), "extra", fake_client)
                .is_ok()
        );
        assert_eq!(
            inner.resource_counts().unwrap().total_clients as usize,
            MAX_TOTAL_INSTANCES
        );
    }

    #[test]
    fn per_language_cap_is_independent_per_key_and_freed_by_close() {
        let (inner, _rx) = enabled_inner();
        let mut clients = Vec::new();
        for index in 0..MAX_INSTANCES_PER_LANGUAGE {
            clients.push(
                inner
                    .client_with(Path::new(&format!("/p/{index}")), "k0", fake_client)
                    .unwrap(),
            );
        }

        assert!(
            inner
                .client_with(Path::new("/p/extra"), "k1", fake_client)
                .is_ok()
        );
        inner.close(Path::new("/p/0"), "k0");
        assert!(
            inner
                .client_with(Path::new("/p/extra"), "k0", fake_client)
                .is_ok()
        );
        assert_eq!(clients.len(), MAX_INSTANCES_PER_LANGUAGE);
    }

    #[test]
    fn per_language_cap_ignores_unavailable_and_failed_slots() {
        let (inner, _rx) = enabled_inner();
        for index in 0..MAX_INSTANCES_PER_LANGUAGE {
            assert_eq!(
                inner
                    .client_with(
                        Path::new(&format!("/p/unavailable-{index}")),
                        "k0",
                        |_, _, _, _| { Err(LspError::NotAvailable) }
                    )
                    .err(),
                Some(LspError::NotAvailable)
            );
        }
        assert!(matches!(
            inner.client_with(Path::new("/p/failed"), "k0", |_, _, _, _| {
                Err(LspError::Spawn("boom".into()))
            }),
            Err(LspError::Spawn(message)) if message == "boom"
        ));
        assert!(
            inner
                .client_with(Path::new("/p/live"), "k0", fake_client)
                .is_ok()
        );
    }

    #[test]
    fn hung_start_counts_toward_the_per_language_cap_without_blocking_the_refusal() {
        let (inner, _rx) = enabled_inner();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let mut releases = Vec::new();
        let mut starters = Vec::new();
        for index in 0..MAX_INSTANCES_PER_LANGUAGE {
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            releases.push(release_tx);
            let starter_inner = inner.clone();
            let starter_entered = entered_tx.clone();
            starters.push(std::thread::spawn(move || {
                starter_inner.client_with(
                    Path::new(&format!("/h/{index}")),
                    "k0",
                    move |root, key, diagnostics, generation| {
                        starter_entered.send(index).expect("entered receiver");
                        release_rx.recv().expect("starter release");
                        live_fake_client(root, key, diagnostics, generation)
                    },
                )
            }));
        }
        for _ in 0..MAX_INSTANCES_PER_LANGUAGE {
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("each starter enters its initializer");
        }

        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let refusal_inner = inner.clone();
        let refusal = std::thread::spawn(move || {
            let result = refusal_inner.client_with(Path::new("/h/extra"), "k0", |_, _, _, _| {
                panic!("a refused start must not run")
            });
            result_tx.send(result).expect("refusal result receiver");
        });
        let result = result_rx.recv_timeout(Duration::from_secs(5));
        for release in releases {
            release.send(()).expect("starter is waiting for release");
        }
        for starter in starters {
            assert!(starter.join().expect("starter thread").is_ok());
        }
        refusal.join().expect("refusal thread");
        assert!(matches!(
            result.expect("refusal does not wait for hung starters"),
            Err(LspError::Bounded(message)) if message == "LSP per-language instance limit reached"
        ));
    }

    #[test]
    fn hung_start_of_one_language_does_not_block_another_language_on_the_same_root() {
        let (inner, _rx) = enabled_inner();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let starter_inner = inner.clone();
        let starter = std::thread::spawn(move || {
            starter_inner.client_with(
                Path::new("/same"),
                "k0",
                move |root, key, diagnostics, generation| {
                    entered_tx.send(()).expect("entered receiver");
                    release_rx.recv().expect("starter release");
                    live_fake_client(root, key, diagnostics, generation)
                },
            )
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first language entered its initializer");

        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let other_inner = inner.clone();
        let other = std::thread::spawn(move || {
            result_tx
                .send(other_inner.client_with(Path::new("/same"), "k1", fake_client))
                .expect("other-language result receiver");
        });
        let other_result = result_rx.recv_timeout(Duration::from_secs(5));
        release_tx
            .send(())
            .expect("first-language starter is waiting");
        let starter_result = starter.join().expect("starter thread");
        other.join().expect("other-language thread");
        assert!(starter_result.is_ok());
        assert!(
            other_result
                .expect("another language starts independently")
                .is_ok()
        );
    }

    #[test]
    fn close_reopen_purges_only_the_retired_stream_from_the_store() {
        let (inner, rx) = enabled_inner();
        let root = Path::new("/p");
        let rust = inner.client_with(root, "rust", fake_client).unwrap();
        let clang = inner.client_with(root, "clang", fake_client).unwrap();
        let (g_rust, g_clang) = (rust.generation(), clang.generation());
        let tx = inner.diag_tx.clone();
        tx.publish(stamped(
            "/p",
            "rust",
            g_rust,
            1,
            "/p/a.c",
            vec![diag(0, LspSeverity::Error, "rust-old")],
        ));
        tx.publish(stamped(
            "/p",
            "clang",
            g_clang,
            1,
            "/p/a.c",
            vec![diag(1, LspSeverity::Warning, "clang")],
        ));
        let mut store = LspDiagnostics::new();
        let budget = DrainBudget::default();
        drain_diagnostics(
            &rx,
            &mut store,
            root,
            budget,
            || Duration::ZERO,
            || false,
            || {},
        );
        assert_eq!(store.footprint().files, 2);

        // Restart rust: old generation retired, clang untouched.
        drop(rust);
        inner.close(root, "rust");
        let rust2 = inner.client_with(root, "rust", fake_client).unwrap();
        assert!(rust2.generation() > g_rust);
        // A late old-generation publication is stale at the bus.
        tx.publish(stamped(
            "/p",
            "rust",
            g_rust,
            99,
            "/p/a.c",
            vec![diag(0, LspSeverity::Error, "late")],
        ));
        let outcome = drain_diagnostics(
            &rx,
            &mut store,
            root,
            budget,
            || Duration::ZERO,
            || false,
            || {},
        );
        assert_eq!(
            outcome.refresh,
            VisibleRefresh::Full,
            "retirement changed the active partition"
        );
        let mut dst = Vec::new();
        store.merge_into(root, &mut dst);
        let messages: Vec<&str> = dst.iter().map(|d| d.message.as_str()).collect();
        // An ordinary restart (with a stale late publication) is not loss:
        // no health row appears.
        assert_eq!(messages, vec!["clang"]);
        assert_eq!(store.health.stale, 1);
        assert_store_conserved(&store);
    }

    #[test]
    fn drain_stops_at_eight_publications_and_rearms() {
        let (inner, rx) = enabled_inner();
        let client = inner
            .client_with(Path::new("/p"), "rust", fake_client)
            .unwrap();
        let g = client.generation();
        for seq in 1..=20 {
            inner.diag_tx.publish(stamped(
                "/p",
                "rust",
                g,
                seq,
                &format!("/p/{seq}.rs"),
                vec![],
            ));
        }
        assert!(
            rx.wait(),
            "consume the admission wake so the re-arm is observable"
        );
        let mut store = LspDiagnostics::new();
        let mut items = 0;
        let outcome = drain_diagnostics(
            &rx,
            &mut store,
            Path::new("/p"),
            DrainBudget::default(),
            || Duration::ZERO,
            || false,
            || items += 1,
        );
        assert_eq!(outcome.applied, limits::DRAIN_PUBLICATIONS);
        assert_eq!(items, limits::DRAIN_PUBLICATIONS);
        assert_eq!(outcome.stop, DrainStop::Publications);
        assert!(
            outcome.rearmed && rx.wake_pending(),
            "remaining work re-arms the wake"
        );
        // Second and third slices finish the queue; the last one does not re-arm.
        let second = drain_diagnostics(
            &rx,
            &mut store,
            Path::new("/p"),
            DrainBudget::default(),
            || Duration::ZERO,
            || false,
            || {},
        );
        assert_eq!(second.applied, 8);
        assert!(rx.wait());
        let third = drain_diagnostics(
            &rx,
            &mut store,
            Path::new("/p"),
            DrainBudget::default(),
            || Duration::ZERO,
            || false,
            || {},
        );
        assert_eq!(
            (third.applied, third.stop, third.rearmed),
            (4, DrainStop::Empty, false)
        );
        assert!(!rx.wake_pending(), "an empty bus leaves no wake behind");
    }

    #[test]
    fn drain_byte_budget_overshoots_by_at_most_one_publication() {
        let (inner, rx) = enabled_inner();
        let client = inner
            .client_with(Path::new("/p"), "rust", fake_client)
            .unwrap();
        let g = client.generation();
        let big = "b".repeat(100 * 1024);
        for seq in 1..=6 {
            inner.diag_tx.publish(stamped(
                "/p",
                "rust",
                g,
                seq,
                &format!("/p/{seq}.rs"),
                vec![diag(0, LspSeverity::Error, &big)],
            ));
        }
        let mut store = LspDiagnostics::new();
        let outcome = drain_diagnostics(
            &rx,
            &mut store,
            Path::new("/p"),
            DrainBudget::default(),
            || Duration::ZERO,
            || false,
            || {},
        );
        assert_eq!(outcome.stop, DrainStop::Bytes);
        assert_eq!(
            outcome.applied, 3,
            "100 KiB ×3 crosses 256 KiB on the third"
        );
        assert!(outcome.bytes < limits::DRAIN_BYTES + limits::MAX_DIAGNOSTIC_BYTES);
        assert!(outcome.rearmed);
    }

    #[test]
    fn drain_time_budget_uses_the_injected_clock() {
        let (inner, rx) = enabled_inner();
        let client = inner
            .client_with(Path::new("/p"), "rust", fake_client)
            .unwrap();
        let g = client.generation();
        for seq in 1..=5 {
            inner.diag_tx.publish(stamped(
                "/p",
                "rust",
                g,
                seq,
                &format!("/p/{seq}.rs"),
                vec![],
            ));
        }
        let mut store = LspDiagnostics::new();
        // Each clock read advances 1 ms of logical time: the 2 ms budget
        // admits the first item unconditionally, then one more.
        let mut now = Duration::ZERO;
        let outcome = drain_diagnostics(
            &rx,
            &mut store,
            Path::new("/p"),
            DrainBudget::default(),
            || {
                now += Duration::from_millis(1);
                now
            },
            || false,
            || {},
        );
        assert_eq!((outcome.applied, outcome.stop), (2, DrainStop::Time));
        assert!(outcome.rearmed);
    }

    #[test]
    fn pending_input_preempts_between_items_but_first_item_progresses() {
        let (inner, rx) = enabled_inner();
        let client = inner
            .client_with(Path::new("/p"), "rust", fake_client)
            .unwrap();
        let g = client.generation();
        for seq in 1..=5 {
            inner.diag_tx.publish(stamped(
                "/p",
                "rust",
                g,
                seq,
                &format!("/p/{seq}.rs"),
                vec![],
            ));
        }
        let mut store = LspDiagnostics::new();
        let mut slices = 0;
        while rx.has_pending() {
            let outcome = drain_diagnostics(
                &rx,
                &mut store,
                Path::new("/p"),
                DrainBudget::default(),
                || Duration::ZERO,
                || true,
                || {},
            );
            assert_eq!(
                outcome.applied, 1,
                "one item per slice under continuous input"
            );
            slices += 1;
        }
        assert_eq!(slices, 5, "LSP still progresses while input streams");
    }

    #[test]
    fn inactive_root_publications_do_not_trigger_a_visible_rebuild() {
        let (inner, rx) = enabled_inner();
        let other = inner
            .client_with(Path::new("/other"), "rust", fake_client)
            .unwrap();
        inner.diag_tx.publish(stamped(
            "/other",
            "rust",
            other.generation(),
            1,
            "/other/x.rs",
            vec![diag(0, LspSeverity::Error, "x")],
        ));
        let mut store = LspDiagnostics::new();
        let outcome = drain_diagnostics(
            &rx,
            &mut store,
            Path::new("/active"),
            DrainBudget::default(),
            || Duration::ZERO,
            || false,
            || {},
        );
        assert_eq!(outcome.applied, 1);
        assert!(outcome.refresh.is_none());
    }

    #[test]
    fn quiet_root_progresses_across_budgeted_slices_under_a_flood() {
        let (inner, rx) = enabled_inner();
        let flood = inner
            .client_with(Path::new("/flood"), "rust", fake_client)
            .unwrap();
        let quiet = inner
            .client_with(Path::new("/quiet"), "rust", fake_client)
            .unwrap();
        for seq in 1..=200 {
            inner.diag_tx.publish(stamped(
                "/flood",
                "rust",
                flood.generation(),
                seq,
                &format!("/flood/{seq}"),
                vec![diag(0, LspSeverity::Error, "f")],
            ));
        }
        inner.diag_tx.publish(stamped(
            "/quiet",
            "rust",
            quiet.generation(),
            1,
            "/quiet/q.rs",
            vec![diag(0, LspSeverity::Error, "q")],
        ));
        let mut store = LspDiagnostics::new();
        let outcome = drain_diagnostics(
            &rx,
            &mut store,
            Path::new("/quiet"),
            DrainBudget::default(),
            || Duration::ZERO,
            || false,
            || {},
        );
        assert!(
            matches!(outcome.refresh, VisibleRefresh::Patch(ref files) if files.contains("q.rs")),
            "the quiet (active) root landed in the first slice: {:?}",
            outcome.refresh
        );
        let mut dst = Vec::new();
        store.merge_into(Path::new("/quiet"), &mut dst);
        assert!(dst.iter().any(|d| d.message == "q"));
    }

    #[test]
    fn refused_publication_keeps_old_data_marked_incomplete_until_complete_replacement() {
        let mut store = LspDiagnostics::new();
        store.apply(pd(
            "/p",
            "/p/a.rs",
            vec![diag(0, LspSeverity::Error, "old")],
        ));
        let too_many: Vec<_> = (0..=limits::MAX_DIAGNOSTICS as u32)
            .map(|line| diag(line, LspSeverity::Error, "n"))
            .collect();
        store.apply(pd("/p", "/p/a.rs", too_many));
        assert!(
            store.is_incomplete("/p", "test", 1, "a.rs"),
            "refusal is active loss"
        );
        let mut dst = Vec::new();
        store.merge_into(Path::new("/p"), &mut dst);
        assert!(dst.iter().any(|d| d.message == "old"));
        assert!(
            dst.iter()
                .any(|d| is_health_row(d) && d.message.contains("1 file(s)"))
        );
        assert!(
            dst.iter().any(|d| is_health_row(d) && d.file == "a.rs"),
            "the stale file is named, so its old items are not presented as current"
        );

        // An incomplete (truncated) publication replaces data but stays incomplete.
        let mut partial = pd(
            "/p",
            "/p/a.rs",
            vec![diag(0, LspSeverity::Error, "partial")],
        );
        partial.complete = false;
        store.apply(partial);
        assert!(store.is_incomplete("/p", "test", 1, "a.rs"));
        // An incomplete empty publication is never a clear.
        let mut bogus_clear = pd("/p", "/p/a.rs", vec![]);
        bogus_clear.complete = false;
        store.apply(bogus_clear);
        store.merge_into(Path::new("/p"), &mut dst);
        assert!(dst.iter().any(|d| d.message == "partial"));
        // Only a complete publication commits the recovery.
        store.apply(pd(
            "/p",
            "/p/a.rs",
            vec![diag(0, LspSeverity::Error, "fresh")],
        ));
        assert!(!store.is_incomplete("/p", "test", 1, "a.rs"));
        store.merge_into(Path::new("/p"), &mut dst);
        assert!(
            !dst.iter().any(is_health_row),
            "loss ended: the row goes away (counters stay internal)"
        );
        assert_store_conserved(&store);
    }

    #[test]
    fn store_bytes_are_conserved_and_capped_under_a_large_unique_flood() {
        let mut store = LspDiagnostics::new();
        let message = "m".repeat(limits::MAX_SCALAR_STRING_BYTES);
        let mut refused = 0;
        for index in 0..400 {
            let before = store.health.dropped;
            store.apply(pd(
                "/p",
                &format!("/p/{index}.rs"),
                (0..3)
                    .map(|l| diag(l, LspSeverity::Warning, &message))
                    .collect(),
            ));
            refused += usize::from(store.health.dropped > before);
            assert_store_conserved(&store);
        }
        assert!(refused > 0, "the 16 MiB cap engaged");
        // Replacements, clears, root eviction and stream retirement all conserve.
        store.apply(pd(
            "/p",
            "/p/0.rs",
            vec![diag(0, LspSeverity::Error, "small")],
        ));
        assert_store_conserved(&store);
        store.apply(pd("/p", "/p/1.rs", vec![]));
        assert_store_conserved(&store);
        store.apply(pd("/q", "/q/x.rs", vec![diag(0, LspSeverity::Error, "q")]));
        store.evict_root(Path::new("/q"));
        assert_store_conserved(&store);
        store.retain_streams(&HashSet::new());
        let f = assert_store_conserved(&store);
        assert_eq!((f.bytes, f.files, f.roots), (0, 0, 0));
        assert_eq!(
            store.active_loss(Path::new("/p")),
            0,
            "retired streams take their marks along"
        );
    }

    #[test]
    fn projected_admission_counts_duplicated_file_paths() {
        // A long file path is duplicated into every item; the preflight must
        // bound it before building (debug_assert in `apply` checks the build).
        let mut store = LspDiagnostics::new();
        let file = format!("/p/{}.rs", "d".repeat(limits::MAX_IDENTITY_BYTES - 16));
        let items: Vec<_> = (0..limits::MAX_DIAGNOSTICS as u32)
            .map(|line| diag(line, LspSeverity::Hint, "h"))
            .collect();
        store.apply(pd("/p", &file, items));
        let f = assert_store_conserved(&store);
        assert!(f.bytes >= limits::MAX_DIAGNOSTICS * (limits::MAX_IDENTITY_BYTES - 16));
    }

    // ── review round 2: F2–F5 ────────────────────────────────────────────────

    #[track_caller]
    fn assert_same_items(patched: &[DiagnosticItem], merged: &[DiagnosticItem]) {
        let key = |d: &DiagnosticItem| {
            (
                d.severity as u8,
                d.file.clone(),
                d.line,
                d.message.clone(),
                d.source.clone(),
            )
        };
        let mut a: Vec<_> = patched.iter().map(key).collect();
        let mut b: Vec<_> = merged.iter().map(key).collect();
        a.sort();
        b.sort();
        assert_eq!(a, b);
        assert!(
            patched.is_sorted_by_key(severity_rank),
            "patch keeps severity order"
        );
    }

    #[test]
    fn incremental_patch_matches_a_full_merge_without_rebuilding_untouched_files() {
        let mut store = LspDiagnostics::new();
        for index in 0..50u32 {
            let sev =
                [LspSeverity::Error, LspSeverity::Warning, LspSeverity::Hint][index as usize % 3];
            store.apply(pd(
                "/p",
                &format!("/p/{index}.rs"),
                vec![diag(index, sev, &format!("m{index}"))],
            ));
        }
        let task = DiagnosticItem {
            file: "task.rs".into(),
            line: 1,
            col: None,
            severity: Severity::Warning,
            message: "task".into(),
            source: "cargo clippy".into(),
            code: None,
        };
        let mut dst = vec![task];
        store.merge_into(Path::new("/p"), &mut dst);

        // Replace one file, clear another, refuse a third (loss row appears).
        store.apply(pd(
            "/p",
            "/p/3.rs",
            vec![
                diag(9, LspSeverity::Error, "new3"),
                diag(1, LspSeverity::Info, "info3"),
            ],
        ));
        store.apply(pd("/p", "/p/4.rs", vec![]));
        let too_many: Vec<_> = (0..=limits::MAX_DIAGNOSTICS as u32)
            .map(|l| diag(l, LspSeverity::Error, "x"))
            .collect();
        store.apply(pd("/p", "/p/5.rs", too_many));
        let files: HashSet<String> = ["3.rs", "4.rs", "5.rs"].map(String::from).into();
        let mut patched = dst.clone();
        store.patch_into(Path::new("/p"), &mut patched, &files);
        let mut merged = dst.clone();
        store.merge_into(Path::new("/p"), &mut merged);
        assert_same_items(&patched, &merged);
        assert!(
            patched.iter().any(|d| d.message == "task"),
            "task output kept"
        );
        assert!(
            patched.iter().any(|d| d.message == "m5"),
            "refused file keeps old items"
        );
        assert!(patched.iter().any(|d| is_health_row(d) && d.file == "5.rs"));

        // Loss ends: the rows-only patch removes the health rows again.
        store.apply(pd(
            "/p",
            "/p/5.rs",
            vec![diag(0, LspSeverity::Error, "ok5")],
        ));
        store.patch_into(
            Path::new("/p"),
            &mut patched,
            &HashSet::from(["5.rs".to_string()]),
        );
        store.merge_into(Path::new("/p"), &mut merged);
        assert_same_items(&patched, &merged);
        assert!(!patched.iter().any(is_health_row));
    }

    #[test]
    fn drain_refresh_names_only_the_touched_files() {
        let (inner, rx) = enabled_inner();
        let client = inner
            .client_with(Path::new("/p"), "rust", fake_client)
            .unwrap();
        let g = client.generation();
        for seq in 1..=3 {
            inner.diag_tx.publish(stamped(
                "/p",
                "rust",
                g,
                seq,
                &format!("/p/{seq}.rs"),
                vec![diag(0, LspSeverity::Error, "e")],
            ));
        }
        let mut store = LspDiagnostics::new();
        let outcome = drain_diagnostics(
            &rx,
            &mut store,
            Path::new("/p"),
            DrainBudget::default(),
            || Duration::ZERO,
            || false,
            || {},
        );
        assert_eq!(
            outcome.refresh,
            VisibleRefresh::Patch(["1.rs", "2.rs", "3.rs"].map(String::from).into())
        );
    }

    #[test]
    fn unparseable_publication_loss_is_shown_for_that_file() {
        let (inner, rx) = enabled_inner();
        let client = inner
            .client_with(Path::new("/p"), "rust", fake_client)
            .unwrap();
        let g = client.generation();
        inner.diag_tx.publish(stamped(
            "/p",
            "rust",
            g,
            1,
            "/p/a.rs",
            vec![diag(0, LspSeverity::Error, "ten")],
        ));
        let mut store = LspDiagnostics::new();
        let mut dst = Vec::new();
        drain_diagnostics(
            &rx,
            &mut store,
            Path::new("/p"),
            DrainBudget::default(),
            || Duration::ZERO,
            || false,
            || {},
        )
        .refresh
        .apply_to(&store, Path::new("/p"), &mut dst);
        // The next publication for a.rs failed the JSON bounds upstream.
        inner
            .diag_tx
            .mark_lost(Path::new("/p"), "rust", g, Some(Path::new("/p/a.rs")));
        let outcome = drain_diagnostics(
            &rx,
            &mut store,
            Path::new("/p"),
            DrainBudget::default(),
            || Duration::ZERO,
            || false,
            || {},
        );
        outcome.refresh.apply_to(&store, Path::new("/p"), &mut dst);
        assert!(store.is_incomplete("/p", "rust", g, "a.rs"));
        assert!(dst.iter().any(|d| d.message == "ten"));
        assert!(dst.iter().any(|d| is_health_row(d) && d.file == "a.rs"));
    }

    #[test]
    fn stream_wide_loss_clears_once_every_stored_file_is_republished_complete() {
        let mut store = LspDiagnostics::new();
        store.apply(pd("/p", "/p/a.rs", vec![diag(0, LspSeverity::Error, "a")]));
        store.apply(pd("/p", "/p/b.rs", vec![diag(0, LspSeverity::Error, "b")]));
        let stream = StreamKey {
            root: PathBuf::from("/p"),
            server_identity: "test".into(),
            generation: 1,
        };
        assert!(store.mark_streams_incomplete([stream], Path::new("/p")));
        assert_eq!(
            store.active_loss(Path::new("/p")),
            3,
            "two files + the stream"
        );
        store.apply(pd("/p", "/p/a.rs", vec![diag(0, LspSeverity::Error, "a2")]));
        assert!(store.active_loss(Path::new("/p")) > 0);
        store.apply(pd("/p", "/p/b.rs", vec![]));
        assert_eq!(
            store.active_loss(Path::new("/p")),
            0,
            "all republished complete"
        );
        let mut dst = Vec::new();
        store.merge_into(Path::new("/p"), &mut dst);
        assert!(!dst.iter().any(is_health_row));
    }

    #[test]
    fn escalated_stream_loss_survives_unrelated_complete_publication() {
        let mut store = LspDiagnostics::new();
        store.apply(pd("/p", "/p/a.rs", vec![diag(0, LspSeverity::Error, "a")]));
        store.apply(pd("/p", "/p/b.rs", vec![diag(0, LspSeverity::Error, "b")]));
        // Model a full document-mark budget: the next mark must escalate.
        store.loss_documents = MAX_LOSS_DOCUMENTS;
        let key = DiagnosticKey {
            root: PathBuf::from("/p"),
            server_identity: "test".into(),
            generation: 1,
            path: PathBuf::from("/p/a.rs"),
        };
        store.mark_incomplete([key], Path::new("/p"));

        // A recovers while B is still pending, then A is lost again. That
        // repeated escalation must refresh the recovery set for both files.
        store.apply(pd("/p", "/p/a.rs", vec![diag(0, LspSeverity::Error, "a2")]));
        assert!(store.active_loss(Path::new("/p")) > 0);
        let key = DiagnosticKey {
            root: PathBuf::from("/p"),
            server_identity: "test".into(),
            generation: 1,
            path: PathBuf::from("/p/a.rs"),
        };
        store.loss_documents = MAX_LOSS_DOCUMENTS;
        store.mark_incomplete([key], Path::new("/p"));
        store.apply(pd("/p", "/p/b.rs", vec![diag(0, LspSeverity::Error, "b2")]));

        assert!(store.is_incomplete("/p", "test", 1, "a.rs"));
        assert!(store.active_loss(Path::new("/p")) > 0);
        store.apply(pd("/p", "/p/a.rs", vec![diag(0, LspSeverity::Error, "a3")]));
        assert_eq!(store.active_loss(Path::new("/p")), 0);
    }

    #[test]
    fn byte_saturated_escalation_recovers_after_publication_or_retirement() {
        let mut store = LspDiagnostics::new();
        store.apply(pd("/p", "/p/a.rs", vec![diag(0, LspSeverity::Error, "a")]));
        store.apply(pd("/p", "/p/b.rs", vec![diag(0, LspSeverity::Error, "b")]));
        let stream = StoreStreamKey {
            root: PathBuf::from("/p"),
            server_identity: "test".into(),
            generation: 1,
        };
        // The stream entry itself fits, but leaves no room for a document mark.
        store.loss_bytes = MAX_LOSS_MARK_BYTES - loss_entry_bytes(&stream);
        let key = DiagnosticKey {
            root: PathBuf::from("/p"),
            server_identity: "test".into(),
            generation: 1,
            path: PathBuf::from("/p/a.rs"),
        };
        store.mark_incomplete([key], Path::new("/p"));
        assert!(store.active_loss(Path::new("/p")) > 0);
        store.apply(pd("/p", "/p/b.rs", vec![]));
        assert!(store.active_loss(Path::new("/p")) > 0);
        store.apply(pd("/p", "/p/a.rs", vec![]));
        assert_eq!(store.active_loss(Path::new("/p")), 0);

        let key = DiagnosticKey {
            root: PathBuf::from("/p"),
            server_identity: "test".into(),
            generation: 1,
            path: PathBuf::from("/p/a.rs"),
        };
        store.loss_bytes = MAX_LOSS_MARK_BYTES - loss_entry_bytes(&stream);
        store.mark_incomplete([key], Path::new("/p"));
        assert!(store.active_loss(Path::new("/p")) > 0);
        store.retain_streams(&HashSet::new());
        assert_eq!(store.active_loss(Path::new("/p")), 0);
    }

    #[test]
    fn untracked_stream_loss_leaves_no_flag_that_pins_a_later_entry() {
        let mut store = LspDiagnostics::new();
        store.apply(pd("/p", "/p/a.rs", vec![diag(0, LspSeverity::Error, "a")]));
        store.apply(pd("/p", "/p/b.rs", vec![diag(0, LspSeverity::Error, "b")]));
        let stream = StreamKey {
            root: PathBuf::from("/p"),
            server_identity: "test".into(),
            generation: 1,
        };
        // The loss table has no room: the stream-wide loss goes untracked.
        store.loss_bytes = MAX_LOSS_MARK_BYTES;
        store.mark_streams_incomplete([stream.clone()], Path::new("/p"));
        assert!(store.loss_overflow);
        assert!(store.loss.is_empty());
        // No loss remains anywhere, so the overflow ends.
        store.retain_streams(&HashSet::from([stream]));
        assert!(!store.loss_overflow);

        // A later, tracked document loss on the same stream recovers fully
        // once that document is republished complete.
        let key = DiagnosticKey {
            root: PathBuf::from("/p"),
            server_identity: "test".into(),
            generation: 1,
            path: PathBuf::from("/p/b.rs"),
        };
        store.mark_incomplete([key], Path::new("/p"));
        assert!(store.active_loss(Path::new("/p")) > 0);
        store.apply(pd("/p", "/p/b.rs", vec![diag(0, LspSeverity::Error, "b2")]));
        assert_eq!(store.active_loss(Path::new("/p")), 0);
        assert!(
            store.loss.is_empty(),
            "no zombie loss entry may outlive its marks: {:?}",
            store.loss
        );
        assert_store_conserved(&store);
    }

    #[test]
    fn counters_without_loss_never_render_a_health_row() {
        let mut store = LspDiagnostics::new();
        store.apply(pd("/p", "/p/a.rs", vec![diag(0, LspSeverity::Error, "a")]));
        store.record_health(LspHealth {
            stale: 3,
            truncated: 2,
            invalid: 1,
            ..LspHealth::default()
        });
        let mut dst = Vec::new();
        store.merge_into(Path::new("/p"), &mut dst);
        assert_eq!(dst.len(), 1);
        // Loss in another root does not leak a row into this one.
        let too_many: Vec<_> = (0..=limits::MAX_DIAGNOSTICS as u32)
            .map(|l| diag(l, LspSeverity::Error, "x"))
            .collect();
        store.apply(pd("/q", "/q/x.rs", too_many));
        store.merge_into(Path::new("/p"), &mut dst);
        assert!(!dst.iter().any(is_health_row));
    }

    #[test]
    fn out_of_order_reconciles_converge_on_the_latest_root_set() {
        let (inner, rx) = enabled_inner();
        let (a, b) = (PathBuf::from("/a"), PathBuf::from("/b"));
        inner.reconcile_roots(1, HashSet::from([a.clone(), b.clone()]));
        inner.client_with(&a, "rust", fake_client).unwrap();
        inner.client_with(&b, "rust", fake_client).unwrap();
        // S1 = {a} (epoch 2) and S2 = {b} (epoch 3) queued; S2 wins the lock.
        assert_eq!(inner.reconcile_roots(3, HashSet::from([b.clone()])), 1);
        assert_eq!(
            inner.reconcile_roots(2, HashSet::from([a.clone()])),
            0,
            "older epoch is a no-op"
        );
        assert_eq!(rx.footprint().active_streams, 1);
        assert!(
            inner.client_with(&b, "rust", fake_client).is_ok(),
            "b's server survived"
        );
        assert_eq!(
            inner.client_with(&a, "rust", fake_client).err(),
            Some(LspError::NotAvailable)
        );
    }

    // ── review round 3: B1 + N1 ─────────────────────────────────────────────

    #[test]
    fn a_patch_after_a_tab_switch_rebuilds_instead_of_mixing_two_worktrees() {
        // Both worktrees have src/lib.rs — patching by relative path alone
        // would splice B's items into A's still-displayed list.
        let mut store = LspDiagnostics::new();
        store.apply(pd(
            "/a",
            "/a/src/lib.rs",
            vec![diag(0, LspSeverity::Error, "a-lib")],
        ));
        store.apply(pd(
            "/a",
            "/a/src/other.rs",
            vec![diag(0, LspSeverity::Error, "a-other")],
        ));
        store.apply(pd(
            "/b",
            "/b/src/lib.rs",
            vec![diag(0, LspSeverity::Error, "b-lib")],
        ));

        let mut visible = VisibleTarget::default();
        let mut dst = Vec::new();
        // The list is built for /a.
        visible
            .refresh_for(Path::new("/a"), VisibleRefresh::None)
            .apply_to(&store, Path::new("/a"), &mut dst);
        assert_eq!(dst.len(), 2);

        // Tab switch to /b, then /b's warm server publishes src/lib.rs: the
        // slice asks for a patch, the tracker upgrades it to a full rebuild.
        let asked = VisibleRefresh::Patch(HashSet::from(["src/lib.rs".to_string()]));
        let applied = visible.refresh_for(Path::new("/b"), asked);
        assert_eq!(applied, VisibleRefresh::Full);
        applied.apply_to(&store, Path::new("/b"), &mut dst);
        let messages: Vec<&str> = dst.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(messages, vec!["b-lib"], "no /a items survive the switch");

        // Still on /b: an ordinary patch stays a patch.
        let asked = VisibleRefresh::Patch(HashSet::from(["src/lib.rs".to_string()]));
        assert!(matches!(
            visible.refresh_for(Path::new("/b"), asked),
            VisibleRefresh::Patch(_)
        ));
        // A rebuild by the hydration swap re-owns the list without a refresh.
        visible.rebuilt(Path::new("/a"));
        assert!(
            visible
                .refresh_for(Path::new("/a"), VisibleRefresh::None)
                .is_none()
        );
    }

    #[test]
    fn loss_mark_bytes_are_bounded_and_conserved() {
        let mut store = LspDiagnostics::new();
        // Long paths: a count-only bound would admit ~64 MiB of marks.
        let long = "p".repeat(limits::MAX_IDENTITY_BYTES - 32);
        let mut marked = 0usize;
        for index in 0..4_000 {
            let key = DiagnosticKey {
                root: PathBuf::from("/p"),
                server_identity: "rust".into(),
                generation: 1,
                path: PathBuf::from(format!("/p/{long}{index}.rs")),
            };
            store.mark_incomplete([key], Path::new("/p"));
            marked += 1;
            if marked.is_multiple_of(250) {
                assert_store_conserved(&store);
            }
        }
        let f = assert_store_conserved(&store);
        assert!(f.loss_bytes <= MAX_LOSS_MARK_BYTES);
        assert!(
            store.active_loss(Path::new("/p")) > 0,
            "over the byte bound the loss escalates to the stream, never vanishes"
        );
        assert!(
            store.is_incomplete("/p", "rust", 1, "nothing-was-ever-marked.rs"),
            "the stream-wide mark covers the documents that did not fit"
        );
        // Marks are released again.
        store.retain_streams(&HashSet::new());
        let f = assert_store_conserved(&store);
        assert_eq!((f.loss_bytes, store.active_loss(Path::new("/p"))), (0, 0));
    }

    #[test]
    fn a_new_streams_entry_bytes_count_against_room_for_its_first_mark() {
        let mut store = LspDiagnostics::new();
        let root = Path::new("/p");
        let mark = |store: &mut LspDiagnostics, identity: &str, name: &str| {
            store.mark_incomplete(
                [DiagnosticKey {
                    root: root.to_path_buf(),
                    server_identity: identity.into(),
                    generation: 1,
                    path: root.join(name),
                }],
                root,
            );
        };
        let stream = |identity: &str| StoreStreamKey {
            root: root.to_path_buf(),
            server_identity: identity.into(),
            generation: 1,
        };
        // Fill stream `a` until exactly 1000 bytes of mark budget remain.
        let target = MAX_LOSS_MARK_BYTES - 1000 - loss_entry_bytes(&stream("a"));
        let mut used = 0usize;
        let mut index = 0usize;
        while used < target {
            let rest = target - used;
            let mut cost = rest.min(4000);
            if rest > cost && rest - cost < 64 {
                cost -= 64;
            }
            let pad = cost - std::mem::size_of::<String>() - 8;
            mark(&mut store, "a", &format!("{index:08}{}", "p".repeat(pad)));
            used += cost;
            index += 1;
        }
        assert_eq!(
            assert_store_conserved(&store).loss_bytes,
            MAX_LOSS_MARK_BYTES - 1000
        );
        // A second stream whose entry (600) and first mark (600) each fit the
        // remaining 1000 bytes on their own, but not together.
        let fixed = loss_entry_bytes(&stream(""));
        let identity = "b".repeat(600 - fixed);
        assert_eq!(loss_entry_bytes(&stream(&identity)), 600);
        let name = "q".repeat(600 - std::mem::size_of::<String>());
        mark(&mut store, &identity, &name);

        let f = assert_store_conserved(&store);
        assert!(
            f.loss_bytes <= MAX_LOSS_MARK_BYTES,
            "loss marks exceeded their byte bound: {} > {MAX_LOSS_MARK_BYTES}",
            f.loss_bytes
        );
        assert!(
            store.is_incomplete("/p", &identity, 1, &name),
            "the mark that did not fit escalates to its stream"
        );
    }

    #[test]
    fn client_holds_a_permit_until_the_guard_drops() {
        let (inner, _rx) = enabled_inner();
        let root = Path::new("/admitted");
        let client = inner
            .admitted_with(root, "rust", None, |_| Ok(false), fake_client)
            .unwrap();
        assert_eq!(inner.admission.in_flight(root), 1);
        drop(client);
        assert_eq!(inner.admission.in_flight(root), 0);
    }

    #[test]
    fn idle_eviction_skips_the_exempt_active_root() {
        let (inner, _rx) = enabled_inner();
        let idle_root = Path::new("/idle");
        let active_root = Path::new("/active");
        let idle_client = inner
            .client_with(idle_root, "rust", live_fake_client)
            .unwrap();
        let active_client = inner
            .client_with(active_root, "rust", live_fake_client)
            .unwrap();
        let now = Instant::now();
        {
            let mut state = inner.clients.lock().unwrap();
            for root in [idle_root, active_root] {
                if let Some(ClientSlot::Live { last_used, .. }) =
                    state.map.get_mut(&(root.to_path_buf(), "rust".into()))
                {
                    *last_used = now - Duration::from_secs(10);
                } else {
                    panic!("test client must be live");
                }
            }
        }
        drop((idle_client, active_client));

        assert_eq!(
            inner.evict_idle(Duration::from_secs(5), now, &|root| root == active_root),
            1
        );
        let state = inner.clients.lock().unwrap();
        assert!(
            !state
                .map
                .contains_key(&(idle_root.to_path_buf(), "rust".into()))
        );
        assert!(
            state
                .map
                .contains_key(&(active_root.to_path_buf(), "rust".into()))
        );
    }

    #[test]
    fn idle_eviction_skips_a_client_held_by_a_request() {
        let (inner, _rx) = enabled_inner();
        let root = Path::new("/held");
        let client = inner.client_with(root, "rust", live_fake_client).unwrap();
        let held_by_request = client.clone();
        let now = Instant::now();
        if let Some(ClientSlot::Live { last_used, .. }) = inner
            .clients
            .lock()
            .unwrap()
            .map
            .get_mut(&(root.to_path_buf(), "rust".into()))
        {
            *last_used = now - Duration::from_secs(10);
        } else {
            panic!("test client must be live");
        }
        drop(client);

        assert_eq!(inner.evict_idle(Duration::from_secs(5), now, &|_| false), 0);
        assert!(
            inner
                .clients
                .lock()
                .unwrap()
                .map
                .contains_key(&(root.to_path_buf(), "rust".into()))
        );
        drop(held_by_request);
        assert_eq!(inner.evict_idle(Duration::from_secs(5), now, &|_| false), 1);
    }

    #[test]
    fn idle_eviction_never_touches_starting_failed_or_unavailable_slots() {
        let (inner, _rx) = enabled_inner();
        {
            let mut state = inner.clients.lock().unwrap();
            state.map.insert(
                (PathBuf::from("/starting"), "rust".into()),
                ClientSlot::Starting {
                    cell: Arc::new(StartCell::new()),
                    generation: 1,
                },
            );
            state.map.insert(
                (PathBuf::from("/failed"), "rust".into()),
                ClientSlot::Failed {
                    until: Instant::now() - Duration::from_secs(1),
                    failures: 1,
                },
            );
            state.map.insert(
                (PathBuf::from("/unavailable"), "rust".into()),
                ClientSlot::Unavailable,
            );
        }

        assert_eq!(
            inner.evict_idle(Duration::ZERO, Instant::now(), &|_| false),
            0
        );
        let state = inner.clients.lock().unwrap();
        assert!(
            state
                .map
                .contains_key(&(PathBuf::from("/starting"), "rust".into()))
        );
        assert!(
            state
                .map
                .contains_key(&(PathBuf::from("/failed"), "rust".into()))
        );
        assert!(
            state
                .map
                .contains_key(&(PathBuf::from("/unavailable"), "rust".into()))
        );
    }

    #[test]
    fn evicted_client_is_shut_down_off_loop() {
        let (inner, _rx) = enabled_inner();
        let (reader, server_writer) = std::io::pipe().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_writer = captured.clone();
        let root = Path::new("/evict-shutdown");
        let client = inner
            .client_with(root, "rust", move |root, key, diagnostics, generation| {
                Ok(Arc::new(LspClient::from_io_with_identity(
                    Box::new(reader),
                    Box::new(CapturingWriter(captured_writer)),
                    key,
                    root,
                    diagnostics,
                    key.to_string(),
                    generation,
                )?))
            })
            .unwrap();
        let now = Instant::now();
        if let Some(ClientSlot::Live { last_used, .. }) = inner
            .clients
            .lock()
            .unwrap()
            .map
            .get_mut(&(root.to_path_buf(), "rust".into()))
        {
            *last_used = now - Duration::from_secs(10);
        } else {
            panic!("test client must be live");
        }
        drop(client);

        assert_eq!(inner.evict_idle(Duration::from_secs(5), now, &|_| false), 1);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !String::from_utf8(captured.lock().unwrap().clone())
            .unwrap()
            .contains("\"method\":\"exit\"")
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        let bytes = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        let shutdown = bytes.find("\"method\":\"shutdown\"").unwrap();
        let exit = bytes.find("\"method\":\"exit\"").unwrap();
        assert!(shutdown < exit, "shutdown request must precede exit");
        drop(server_writer);
    }

    #[test]
    fn eviction_constants_match_the_owner_decision() {
        assert_eq!(LSP_IDLE_EVICT_AFTER, Duration::from_secs(30 * 60));
        assert_eq!(LSP_EVICT_CHECK_EVERY, Duration::from_secs(60));
    }

    #[test]
    fn reconfigure_restarts_only_the_changed_server_key() {
        let (inner, _rx) = enabled_inner();
        let rust = inner
            .client_with(Path::new("/r"), "rust", live_fake_client)
            .unwrap();
        let python = inner
            .client_with(Path::new("/r"), "python", live_fake_client)
            .unwrap();
        let python_config = thegn_core::config::LspServerConfig {
            lang: "python".into(),
            command: "/opt/changed/pylsp".into(),
            args: Vec::new(),
            extensions: Vec::new(),
            language_id: None,
        };
        assert_eq!(inner.reconfigure(1, true, false, &[python_config]), 1);
        let warm_rust = inner
            .client_with(Path::new("/r"), "rust", |_, _, _, _| {
                panic!("unchanged key must stay warm")
            })
            .unwrap();
        assert!(Arc::ptr_eq(&rust, &warm_rust));

        let starts = std::sync::atomic::AtomicUsize::new(0);
        let restarted_python = inner
            .client_with(
                Path::new("/r"),
                "python",
                |root, key, diagnostics, generation| {
                    starts.fetch_add(1, Ordering::SeqCst);
                    live_fake_client(root, key, diagnostics, generation)
                },
            )
            .unwrap();
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert!(restarted_python.generation() > python.generation());
        assert!(!Arc::ptr_eq(&python, &restarted_python));
    }

    #[test]
    fn reconfigure_clears_a_cached_unavailable_slot() {
        let (inner, _rx) = enabled_inner();
        let starts = std::sync::atomic::AtomicUsize::new(0);
        let unavailable = || {
            starts.fetch_add(1, Ordering::SeqCst);
            Err(LspError::NotAvailable)
        };
        assert!(matches!(
            inner.client_with(Path::new("/u"), "rust", |_, _, _, _| unavailable()),
            Err(LspError::NotAvailable)
        ));
        assert!(matches!(
            inner.client_with(Path::new("/u"), "rust", |_, _, _, _| unavailable()),
            Err(LspError::NotAvailable)
        ));
        assert_eq!(starts.load(Ordering::SeqCst), 1);

        let rust_config = thegn_core::config::LspServerConfig {
            lang: "rust".into(),
            command: "/opt/rust-analyzer".into(),
            ..Default::default()
        };
        assert_eq!(inner.reconfigure(1, true, false, &[rust_config]), 1);
        let restarted = inner.client_with(Path::new("/u"), "rust", live_fake_client);
        assert!(restarted.is_ok());
    }

    #[test]
    fn reconfigure_disabled_releases_every_slot_and_refuses_starts() {
        let (inner, _rx) = enabled_inner();
        inner
            .client_with(Path::new("/d"), "rust", live_fake_client)
            .unwrap();
        assert_eq!(
            inner.reconfigure(1, false, false, &Config::default().lsp.servers),
            1
        );
        assert!(matches!(
            inner.client_with(Path::new("/d"), "rust", |_, _, _, _| {
                panic!("disabled LSP must refuse starts")
            }),
            Err(LspError::NotAvailable)
        ));
    }

    #[test]
    fn older_reconfigure_epoch_is_ignored() {
        let (inner, _rx) = enabled_inner();
        assert_eq!(
            inner.reconfigure(2, true, false, &Config::default().lsp.servers),
            0
        );
        assert_eq!(
            inner.reconfigure(1, false, false, &Config::default().lsp.servers),
            0
        );
        assert!(
            inner
                .client_with(Path::new("/older"), "rust", live_fake_client)
                .is_ok()
        );
    }

    #[test]
    fn unchanged_reconfigure_keeps_every_slot() {
        let (inner, _rx) = enabled_inner();
        let original = inner
            .client_with(Path::new("/same"), "rust", live_fake_client)
            .unwrap();
        assert_eq!(
            inner.reconfigure(1, true, false, &Config::default().lsp.servers),
            0
        );
        let current = inner
            .client_with(Path::new("/same"), "rust", |_, _, _, _| {
                panic!("unchanged reload must keep every slot")
            })
            .unwrap();
        assert!(Arc::ptr_eq(&original, &current));
    }

    #[test]
    fn containment_refusal_follows_policy_and_wrap_outcome() {
        use thegn_core::sandbox_cpucap::BackgroundWrap;

        let cases = [
            (false, BackgroundWrap::Wrapped, false),
            (false, BackgroundWrap::NotInSlice, false),
            (false, BackgroundWrap::AlreadyCapped, false),
            (false, BackgroundWrap::NoPolicy, false),
            (false, BackgroundWrap::ScopeUnusable, false),
            (true, BackgroundWrap::Wrapped, false),
            (true, BackgroundWrap::NotInSlice, true),
            (true, BackgroundWrap::AlreadyCapped, false),
            (true, BackgroundWrap::NoPolicy, true),
            (true, BackgroundWrap::ScopeUnusable, true),
        ];

        for (require, wrap, refuses) in cases {
            let result = containment_refusal(require, wrap);
            assert_eq!(
                result.is_some(),
                refuses,
                "require={require}, wrap={wrap:?}"
            );
            if refuses {
                assert!(
                    matches!(result, Some(LspError::Spawn(message)) if message.contains("require_containment"))
                );
            }
        }
    }

    #[test]
    fn require_containment_gate_refuses_an_unwrapped_start() {
        use thegn_core::sandbox_cpucap::BackgroundWrap;

        let (inner, _rx) = enabled_inner();
        assert_eq!(inner.reconfigure(1, true, false, &[]), 0);
        assert_eq!(inner.reconfigure(2, true, true, &[]), 0);
        assert!(matches!(
            inner.containment_gate(BackgroundWrap::ScopeUnusable),
            Err(LspError::Spawn(_))
        ));
        assert!(inner.containment_gate(BackgroundWrap::Wrapped).is_ok());
    }

    #[test]
    fn reconfigure_applies_containment_before_publishing_the_new_epoch() {
        use thegn_core::sandbox_cpucap::BackgroundWrap;

        let (inner, _rx) = enabled_inner();
        assert_eq!(inner.reconfigure(1, true, true, &[]), 0);
        assert!(matches!(
            inner.containment_gate(BackgroundWrap::NoPolicy),
            Err(LspError::Spawn(message)) if message.contains("require_containment")
        ));
    }

    #[test]
    fn require_containment_flag_follows_reconfigure() {
        use thegn_core::sandbox_cpucap::BackgroundWrap;

        let (inner, _rx) = enabled_inner();
        assert_eq!(inner.reconfigure(1, true, false, &[]), 0);
        assert!(
            inner
                .containment_gate(BackgroundWrap::ScopeUnusable)
                .is_ok()
        );
        assert_eq!(inner.reconfigure(2, true, true, &[]), 0);
        assert!(
            inner
                .containment_gate(BackgroundWrap::ScopeUnusable)
                .is_err()
        );
        assert_eq!(inner.reconfigure(3, true, false, &[]), 0);
        assert!(
            inner
                .containment_gate(BackgroundWrap::ScopeUnusable)
                .is_ok()
        );

        let cfg = Config {
            lsp: thegn_core::config::LspConfig {
                require_containment: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let supervisor = LspSupervisor::from_config(&cfg);
        assert!(
            supervisor
                .handle()
                .containment_gate(BackgroundWrap::ScopeUnusable)
                .is_err()
        );
    }

    #[test]
    fn stale_require_containment_epoch_is_ignored() {
        use thegn_core::sandbox_cpucap::BackgroundWrap;

        let (inner, _rx) = enabled_inner();
        assert_eq!(inner.reconfigure(2, true, false, &[]), 0);
        assert_eq!(inner.reconfigure(1, true, true, &[]), 0);

        assert!(
            inner
                .containment_gate(BackgroundWrap::ScopeUnusable)
                .is_ok()
        );
    }

    #[test]
    fn requiring_containment_retires_a_start_that_passed_the_old_gate() {
        use thegn_core::sandbox_cpucap::BackgroundWrap;

        let (inner, rx) = enabled_inner();
        assert_eq!(inner.reconfigure(1, true, false, &[]), 0);
        let root = Path::new("/containment-race");
        let result = inner.client_with(root, "rust", |root, key, diagnostics, generation| {
            inner
                .containment_gate(BackgroundWrap::ScopeUnusable)
                .expect("best-effort policy admits the uncontained start");
            // The reload lands while the uncontained server is starting.
            assert_eq!(inner.reconfigure(2, true, true, &[]), 1);
            live_fake_client(root, key, diagnostics, generation)
        });
        assert_eq!(result.err(), Some(LspError::NotAvailable));
        assert!(inner.clients.lock().unwrap().map.is_empty());
        assert_eq!(rx.footprint().active_streams, 0);

        // Relaxing the policy does not retire starts.
        assert_eq!(inner.reconfigure(3, true, false, &[]), 0);
        let relaxed = inner.client_with(root, "rust", |root, key, diagnostics, generation| {
            assert_eq!(inner.reconfigure(4, true, false, &[]), 0);
            live_fake_client(root, key, diagnostics, generation)
        });
        assert!(relaxed.is_ok());
    }

    #[test]
    fn changing_require_containment_clears_cached_start_failure() {
        use thegn_core::sandbox_cpucap::BackgroundWrap;

        let (inner, _rx) = enabled_inner();
        assert_eq!(inner.reconfigure(1, true, false, &[]), 0);
        assert_eq!(inner.reconfigure(2, true, true, &[]), 0);
        let root = Path::new("/containment-backoff");
        let starts = std::sync::atomic::AtomicUsize::new(0);
        assert!(matches!(
            inner.client_with(root, "rust", |_, _, _, _| {
                starts.fetch_add(1, Ordering::SeqCst);
                inner.containment_gate(BackgroundWrap::ScopeUnusable)?;
                panic!("uncontained server must not reach startup")
            }),
            Err(LspError::Spawn(message)) if message.contains("require_containment")
        ));
        assert!(matches!(
            inner.client_with(root, "rust", |_, _, _, _| {
                panic!("cached failure must be in backoff before the policy changes")
            }),
            Err(LspError::Protocol(message)) if message == "LSP start backoff active"
        ));

        assert_eq!(inner.reconfigure(3, true, false, &[]), 0);
        assert!(matches!(
            inner.client_with(root, "rust", |_, _, _, _| {
                starts.fetch_add(1, Ordering::SeqCst);
                inner
                    .containment_gate(BackgroundWrap::ScopeUnusable)
                    .unwrap();
                Err(LspError::Spawn("server launch failed".into()))
            }),
            Err(LspError::Spawn(message)) if message == "server launch failed"
        ));
        assert_eq!(starts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn changed_registry_keys_reports_added_removed_and_modified_entries() {
        let old = Registry::build(&[]);
        let modified_and_added = Registry::build(&[
            thegn_core::config::LspServerConfig {
                lang: "rust".into(),
                command: "/opt/rust-analyzer".into(),
                ..Default::default()
            },
            thegn_core::config::LspServerConfig {
                lang: "zig".into(),
                command: "/opt/zls".into(),
                extensions: vec!["zig".into()],
                ..Default::default()
            },
        ]);
        let changed = changed_registry_keys(&old, &modified_and_added);
        assert_eq!(changed, HashSet::from(["rust".into(), "zig".into()]));
        assert!(changed_registry_keys(&old, &Registry::build(&[])).is_empty());

        let old_with_zig = Registry::build(&[thegn_core::config::LspServerConfig {
            lang: "zig".into(),
            command: "/opt/zls".into(),
            extensions: vec!["zig".into()],
            ..Default::default()
        }]);
        let removed = changed_registry_keys(&old_with_zig, &old);
        assert_eq!(removed, HashSet::from(["zig".into()]));
    }

    #[test]
    fn slot_health_lists_only_in_window_failed_slots_of_the_root() {
        let (inner, _rx) = enabled_inner();
        let now = Instant::now();
        {
            let mut state = inner.clients.lock().unwrap();
            state.map.insert(
                (PathBuf::from("/r"), "rust".into()),
                ClientSlot::Failed {
                    until: now + Duration::from_secs(30),
                    failures: 2,
                },
            );
            state.map.insert(
                (PathBuf::from("/r"), "go".into()),
                ClientSlot::Failed {
                    until: now - Duration::from_secs(1),
                    failures: 1,
                },
            );
            state
                .map
                .insert((PathBuf::from("/r"), "zig".into()), ClientSlot::Unavailable);
            state.map.insert(
                (PathBuf::from("/r"), "py".into()),
                ClientSlot::Starting {
                    cell: Arc::new(StartCell::new()),
                    generation: 1,
                },
            );
            state.map.insert(
                (PathBuf::from("/other"), "rust".into()),
                ClientSlot::Failed {
                    until: now + Duration::from_secs(30),
                    failures: 5,
                },
            );
        }

        let servers = inner.failed_servers(Path::new("/r")).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].key, "rust");
        assert_eq!(servers[0].failures, 2);
        assert!((1..=31).contains(&servers[0].retry_in_secs));
        assert_eq!(inner.failed_servers(Path::new("/nowhere")), Some(vec![]));
    }

    #[test]
    fn slot_health_snapshot_never_blocks_on_a_held_map_lock() {
        let (inner, _rx) = enabled_inner();
        let guard = inner.clients.lock().unwrap();
        assert!(inner.failed_servers(Path::new("/r")).is_none());
        drop(guard);
        assert_eq!(inner.failed_servers(Path::new("/r")), Some(vec![]));
    }

    #[test]
    fn slot_health_rows_survive_merge_and_patch_without_duplication() {
        let root = Path::new("/r");
        let mut store = LspDiagnostics::new();
        store.set_failed_servers(
            root,
            vec![FailedServer {
                key: "rust".into(),
                failures: 2,
                retry_in_secs: 12,
            }],
        );
        let mut dst = Vec::new();
        store.merge_into(root, &mut dst);
        let server_row_count = |items: &[DiagnosticItem]| {
            items
                .iter()
                .filter(|item| {
                    item.source == "lsp:health" && item.code.as_deref() == Some("thegn-lsp-server")
                })
                .count()
        };
        assert_eq!(server_row_count(&dst), 1);
        let row = dst
            .iter()
            .find(|item| item.code.as_deref() == Some(SERVER_CODE))
            .unwrap();
        assert_eq!(row.severity, Severity::Warning);
        assert!(row.message.contains("rust"));
        assert!(row.message.contains("retrying in 12s"));

        store.patch_into(root, &mut dst, &HashSet::new());
        store.patch_into(root, &mut dst, &HashSet::new());
        assert_eq!(server_row_count(&dst), 1);

        let mut other = Vec::new();
        store.merge_into(Path::new("/other"), &mut other);
        assert_eq!(server_row_count(&other), 0);

        assert!(
            store
                .apply(pd(
                    "/r",
                    "/r/src/lib.rs",
                    vec![diag(5, LspSeverity::Error, "boom")],
                ))
                .is_some()
        );
        store.merge_into(root, &mut dst);
        assert_eq!(server_row_count(&dst), 1);
        assert!(dst.iter().any(|item| item.file == "src/lib.rs"));
    }

    #[test]
    fn slot_health_rows_clear_and_follow_retain_roots() {
        let root = Path::new("/r");
        let server = FailedServer {
            key: "rust".into(),
            failures: 1,
            retry_in_secs: 5,
        };
        let mut store = LspDiagnostics::new();
        store.set_failed_servers(root, vec![server.clone()]);
        assert!(!store.is_empty());
        store.set_failed_servers(root, vec![]);
        assert!(store.is_empty());
        let mut dst = Vec::new();
        store.merge_into(root, &mut dst);
        assert!(!dst.iter().any(is_health_row));

        store.set_failed_servers(root, vec![server]);
        assert!(!store.is_empty());
        store.retain_roots(|candidate| candidate != root);
        assert!(store.is_empty());
        store.merge_into(root, &mut dst);
        assert!(!dst.iter().any(is_health_row));
    }

    #[test]
    fn slot_health_row_sanitizes_the_server_key() {
        let mut store = LspDiagnostics::new();
        store.set_failed_servers(
            Path::new("/r"),
            vec![FailedServer {
                key: "ru\u{1b}]0;evil\u{7}st".into(),
                failures: 1,
                retry_in_secs: 5,
            }],
        );
        let mut dst = Vec::new();
        store.merge_into(Path::new("/r"), &mut dst);
        let row = dst
            .iter()
            .find(|item| item.code.as_deref() == Some(SERVER_CODE))
            .unwrap();
        assert!(!row.message.contains('\u{1b}'));
        assert!(!row.message.contains('\u{7}'));
    }

    #[test]
    fn slot_states_report_ready_degraded_starting_and_backoff() {
        let (inner, _rx) = enabled_inner();
        let _ready = inner
            .client_with(Path::new("/r"), "rust", live_fake_client)
            .unwrap();
        let _degraded = inner
            .client_with(Path::new("/r"), "go", live_fake_client)
            .unwrap();
        let now = Instant::now();
        {
            let mut state = inner.clients.lock().unwrap();
            if let Some(ClientSlot::Live { failures, .. }) =
                state.map.get_mut(&(PathBuf::from("/r"), "go".into()))
            {
                *failures = 3;
            } else {
                panic!("degraded client must be live");
            }
            state.map.insert(
                (PathBuf::from("/r"), "py".into()),
                ClientSlot::Starting {
                    cell: Arc::new(StartCell::new()),
                    generation: 1,
                },
            );
            state.map.insert(
                (PathBuf::from("/r"), "zig".into()),
                ClientSlot::Failed {
                    until: now + Duration::from_secs(30),
                    failures: 2,
                },
            );
            state
                .map
                .insert((PathBuf::from("/r"), "lua".into()), ClientSlot::Unavailable);
        }

        let states = inner.slot_states(Path::new("/r")).unwrap();
        assert_eq!(
            states
                .iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>(),
            vec!["go", "py", "rust", "zig"]
        );
        assert!(matches!(
            states[0].1,
            LspSlotState::Degraded { failures: 3 }
        ));
        assert_eq!(states[1].1, LspSlotState::Starting);
        assert_eq!(states[2].1, LspSlotState::Ready);
        assert!(matches!(
            states[3].1,
            LspSlotState::Backoff { retry_in_secs } if (1..=31).contains(&retry_in_secs)
        ));
    }

    #[test]
    fn slot_states_snapshot_never_blocks_on_a_held_map_lock() {
        let (inner, _rx) = enabled_inner();
        let guard = inner.clients.lock().unwrap();
        assert!(inner.slot_states(Path::new("/r")).is_none());
        assert!(inner.resource_counts().is_none());
        drop(guard);
        assert_eq!(inner.slot_states(Path::new("/r")), Some(vec![]));
        assert_eq!(inner.resource_counts(), Some(LspResourceCounts::default()));
    }

    #[test]
    fn slot_states_are_sorted_and_truncated_at_server_cap() {
        let (inner, _rx) = enabled_inner();
        {
            let mut state = inner.clients.lock().unwrap();
            for index in (0..limits::MAX_SERVERS_PER_ROOT + 2).rev() {
                state.map.insert(
                    (PathBuf::from("/r"), format!("lang-{index:03}")),
                    ClientSlot::Starting {
                        cell: Arc::new(StartCell::new()),
                        generation: index as u64,
                    },
                );
            }
        }

        let states = inner.slot_states(Path::new("/r")).unwrap();
        assert_eq!(states.len(), limits::MAX_SERVERS_PER_ROOT);
        assert_eq!(
            states.first().map(|(key, _)| key.as_str()),
            Some("lang-000")
        );
        let expected_last = format!("lang-{:03}", limits::MAX_SERVERS_PER_ROOT - 1);
        assert_eq!(
            states.last().map(|(key, _)| key.as_str()),
            Some(expected_last.as_str())
        );
    }

    #[test]
    fn resource_counts_include_live_and_starting_clients_per_root() {
        let (inner, _rx) = enabled_inner();
        let _live = inner
            .client_with(Path::new("/r"), "rust", live_fake_client)
            .unwrap();
        {
            let mut state = inner.clients.lock().unwrap();
            for (root, key) in [("/r", "py"), ("/other", "rust")] {
                state.map.insert(
                    (PathBuf::from(root), key.into()),
                    ClientSlot::Starting {
                        cell: Arc::new(StartCell::new()),
                        generation: 1,
                    },
                );
            }
            state.map.insert(
                (PathBuf::from("/unused"), "zig".into()),
                ClientSlot::Failed {
                    until: Instant::now() + Duration::from_secs(30),
                    failures: 1,
                },
            );
        }

        assert_eq!(
            inner.resource_counts(),
            Some(LspResourceCounts {
                total_clients: 3,
                roots: 2,
            })
        );
    }

    #[test]
    fn slot_states_row_is_one_bounded_sanitized_info_row_replaced_not_duplicated() {
        let root = Path::new("/r");
        let mut store = LspDiagnostics::new();
        store.set_slot_counts(
            root,
            LspSlotCounts {
                live: 1,
                starting: 1,
                backing_off: 0,
            },
        );
        store.set_slot_states(
            root,
            vec![
                (
                    "ru\u{1b}]0;evil\u{7}".into(),
                    LspSlotState::Degraded { failures: 2 },
                ),
                ("py".into(), LspSlotState::Starting),
                ("rust".into(), LspSlotState::Ready),
            ],
        );

        let mut dst = Vec::new();
        store.merge_into(root, &mut dst);
        let count_row = |items: &[DiagnosticItem]| {
            items
                .iter()
                .filter(|item| item.code.as_deref() == Some(SERVER_COUNT_CODE))
                .count()
        };
        assert_eq!(count_row(&dst), 1);
        let row = dst
            .iter()
            .find(|item| item.code.as_deref() == Some(SERVER_COUNT_CODE))
            .unwrap();
        assert_eq!(row.severity, Severity::Info);
        assert!(row.message.contains("states:"));
        assert!(row.message.contains("degraded(2)"));
        assert!(row.message.contains("py=starting"));
        assert!(!row.message.contains('\u{1b}'));
        assert!(!row.message.contains('\u{7}'));
        assert!(row.message.len() <= MAX_SLOT_STATE_TEXT_BYTES + 128);

        store.patch_into(root, &mut dst, &HashSet::new());
        store.patch_into(root, &mut dst, &HashSet::new());
        assert_eq!(count_row(&dst), 1);
        assert_eq!(dst.iter().filter(|item| is_health_row(item)).count(), 1);
    }

    /// docs/help/panel.md: a degraded server keeps the count row even when
    /// nothing is starting or backing off; an all-ready root shows none.
    #[test]
    fn degraded_server_alone_keeps_the_documented_count_row() {
        let root = Path::new("/r");
        let mut store = LspDiagnostics::new();
        let idle = LspSlotCounts {
            live: 1,
            starting: 0,
            backing_off: 0,
        };
        store.set_slot_counts(root, idle);
        store.set_slot_states(
            root,
            vec![("rust".into(), LspSlotState::Degraded { failures: 1 })],
        );
        let mut dst = Vec::new();
        store.merge_into(root, &mut dst);
        let rows: Vec<_> = dst
            .iter()
            .filter(|item| item.code.as_deref() == Some(SERVER_COUNT_CODE))
            .collect();
        assert_eq!(rows.len(), 1);
        assert!(
            rows[0]
                .message
                .starts_with("LSP servers: 1 running, 0 starting, 0 backing off; states: ")
        );
        assert!(rows[0].message.contains("rust=degraded(1)"));

        store.set_slot_counts(root, idle);
        store.set_slot_states(root, vec![("rust".into(), LspSlotState::Ready)]);
        store.merge_into(root, &mut dst);
        assert!(
            !dst.iter()
                .any(|item| item.code.as_deref() == Some(SERVER_COUNT_CODE))
        );
    }

    #[test]
    fn slot_counts_tally_live_starting_and_in_window_failed_slots_of_the_root() {
        let (inner, _rx) = enabled_inner();
        let _live = inner
            .client_with(Path::new("/r"), "rust", live_fake_client)
            .unwrap();
        let now = Instant::now();
        {
            let mut state = inner.clients.lock().unwrap();
            state.map.insert(
                (PathBuf::from("/r"), "py".into()),
                ClientSlot::Starting {
                    cell: Arc::new(StartCell::new()),
                    generation: 1,
                },
            );
            state.map.insert(
                (PathBuf::from("/r"), "go".into()),
                ClientSlot::Failed {
                    until: now + Duration::from_secs(30),
                    failures: 2,
                },
            );
            state.map.insert(
                (PathBuf::from("/r"), "zig".into()),
                ClientSlot::Failed {
                    until: now - Duration::from_secs(1),
                    failures: 1,
                },
            );
            state
                .map
                .insert((PathBuf::from("/r"), "lua".into()), ClientSlot::Unavailable);
            state.map.insert(
                (PathBuf::from("/other"), "rust".into()),
                ClientSlot::Failed {
                    until: now + Duration::from_secs(30),
                    failures: 5,
                },
            );
        }

        assert_eq!(
            inner.slot_counts(Path::new("/r")),
            Some(LspSlotCounts {
                live: 1,
                starting: 1,
                backing_off: 1,
            })
        );
        assert_eq!(
            inner.slot_counts(Path::new("/nowhere")),
            Some(LspSlotCounts::default())
        );
    }

    #[test]
    fn slot_counts_snapshot_never_blocks_on_a_held_map_lock() {
        let (inner, _rx) = enabled_inner();
        let guard = inner.clients.lock().unwrap();
        assert!(inner.slot_counts(Path::new("/r")).is_none());
        drop(guard);
        assert_eq!(
            inner.slot_counts(Path::new("/r")),
            Some(LspSlotCounts::default())
        );
    }

    #[test]
    fn slot_counts_row_is_an_info_health_row_replaced_not_duplicated() {
        let root = Path::new("/r");
        let mut store = LspDiagnostics::new();
        store.set_slot_counts(
            root,
            LspSlotCounts {
                live: 2,
                starting: 1,
                backing_off: 1,
            },
        );
        let mut dst = Vec::new();
        store.merge_into(root, &mut dst);
        let count_row = |items: &[DiagnosticItem]| {
            items
                .iter()
                .filter(|item| item.code.as_deref() == Some(SERVER_COUNT_CODE))
                .count()
        };
        assert_eq!(count_row(&dst), 1);
        let row = dst
            .iter()
            .find(|item| item.code.as_deref() == Some(SERVER_COUNT_CODE))
            .unwrap();
        assert_eq!(row.severity, Severity::Info);
        assert_eq!(row.source, "lsp:health");
        assert_eq!(
            row.message,
            "LSP servers: 2 running, 1 starting, 1 backing off"
        );

        store.patch_into(root, &mut dst, &HashSet::new());
        store.patch_into(root, &mut dst, &HashSet::new());
        assert_eq!(count_row(&dst), 1);
        assert_eq!(dst.iter().filter(|item| is_health_row(item)).count(), 1);

        store.set_failed_servers(
            root,
            vec![FailedServer {
                key: "rust".into(),
                failures: 2,
                retry_in_secs: 12,
            }],
        );
        store.patch_into(root, &mut dst, &HashSet::new());
        assert_eq!(count_row(&dst), 1);
        let warning_index = dst
            .iter()
            .position(|item| item.code.as_deref() == Some(SERVER_CODE))
            .unwrap();
        let info_index = dst
            .iter()
            .position(|item| item.code.as_deref() == Some(SERVER_COUNT_CODE))
            .unwrap();
        assert_eq!(dst[warning_index].severity, Severity::Warning);
        assert_eq!(dst[info_index].severity, Severity::Info);
        assert!(warning_index < info_index);
    }

    #[test]
    fn host_capacity_pressure_is_visible_in_the_active_roots_health_row() {
        let root = Path::new("/active");
        let mut store = LspDiagnostics::new();
        // Match hydration order: root snapshots arrive before host pressure.
        store.set_slot_counts(
            root,
            LspSlotCounts {
                live: 3,
                starting: 0,
                backing_off: 0,
            },
        );
        store.set_slot_states(root, vec![("rust".into(), LspSlotState::Ready)]);
        assert!(store.set_resource_counts(Some(LspResourceCounts {
            total_clients: (MAX_TOTAL_INSTANCES * 3 / 4) as u32,
            roots: 11,
        })));
        assert!(!store.set_resource_counts(Some(LspResourceCounts {
            total_clients: (MAX_TOTAL_INSTANCES * 3 / 4) as u32,
            roots: 11,
        })));

        let mut dst = Vec::new();
        store.merge_into(root, &mut dst);
        let row = dst
            .iter()
            .find(|item| item.code.as_deref() == Some(SERVER_COUNT_CODE))
            .expect("host capacity pressure gets an info row");
        assert!(
            row.message
                .contains("LSP servers: 3 running, 0 starting, 0 backing off")
        );
        assert!(
            row.message
                .contains("host capacity 48/64 across 11 worktree roots")
        );
        assert!(row.message.contains("states: rust=ready"));
        assert_eq!(
            dst.iter()
                .filter(|item| item.code.as_deref() == Some(SERVER_COUNT_CODE))
                .count(),
            1
        );

        assert!(store.set_resource_counts(Some(LspResourceCounts {
            total_clients: 10,
            roots: 3,
        })));
        store.merge_into(root, &mut dst);
        assert!(
            !dst.iter()
                .any(|item| item.message.contains("host capacity"))
        );
    }

    #[test]
    fn ready_slot_snapshots_do_not_render_without_pressure_and_follow_retained_roots() {
        let root = Path::new("/r");
        let mut store = LspDiagnostics::new();
        store.set_slot_counts(
            root,
            LspSlotCounts {
                live: 3,
                starting: 0,
                backing_off: 0,
            },
        );
        assert!(!store.is_empty());
        let mut dst = Vec::new();
        store.merge_into(root, &mut dst);
        assert!(!dst.iter().any(is_health_row));

        store.set_slot_counts(
            root,
            LspSlotCounts {
                live: 0,
                starting: 1,
                backing_off: 0,
            },
        );
        assert!(!store.is_empty());
        store.retain_roots(|candidate| candidate != root);
        assert!(store.is_empty());

        store.set_slot_counts(
            root,
            LspSlotCounts {
                live: 0,
                starting: 1,
                backing_off: 0,
            },
        );
        store.set_slot_counts(root, LspSlotCounts::default());
        assert!(!store.is_empty());
    }
}
