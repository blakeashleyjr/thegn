//! Everything drawer: the per-scope occupant cache, the keep-alive pane pool,
//! and the async cold-spawn pipeline. The built-in manager is resolved through
//! the `thegn_core::file_manager` seam, so this module is manager-agnostic — it
//! names no vendor.
//!
//! Three rules keep the drawer off the event loop's critical path:
//!
//! 1. **Flags are memory-first.** Whether a worktree's drawer is open persists
//!    as a tiny scope-keyed file under `~/.thegn/drawer/` so it survives
//!    restarts. The global drawer slot is process-local because its PTY is
//!    local to this process and cannot be restored after restart. The loop only
//!    ever reads the in-process cache (`desired_occupant`); worktree writes
//!    are write-through (`set_desired_occupant`: cache now, file off-loop),
//!    and the latest request for a scope key wins.
//!    Before this cache every tab/worktree switch paid a synchronous
//!    `read_to_string` on the loop.
//! 2. **Cold spawns resolve off-loop.** Materializing a drawer pane means
//!    resolving the manager's spawn spec + private config — so a cold
//!    runtime transition only *requests* a spec (`request_occupant_spawn`); a
//!    blocking task resolves it and the loop's drawer drain opens the pane when
//!    it lands (or stashes it in the pool when the user has moved on).
//! 3. **Panes are pooled.** Hiding stashes the live manager pane (position
//!    survives); showing takes it back instantly (`DrawerPool`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use termwiz::terminal::TerminalWaker;
use tokio::sync::mpsc as tokio_mpsc;

use crate::compositor::Rect;
use crate::panes::Panes;
use thegn_core::config::{DrawerScope, expand_env_ref};
use thegn_core::config_drawer::{
    DrawerOccupant, DrawerPolicy, FILES_OCCUPANT_ID, GLOBAL_SCOPE_KEY, drawer_scope_key,
    resolve_drawer_cwd,
};

/// Capture only the local identity authorized by the selected registry row.
/// The native paths come from the creator or from hydration, not from a drawer
/// worker that might observe a replacement checkout later.
pub(crate) fn capture_registered_identity(
    db: &thegn_core::db::Db,
    cfg: &thegn_core::config::Config,
    tab: &str,
    repo_root: &Path,
    worktree: &Path,
) -> Option<thegn_core::worktree::GitWorktreeIdentity> {
    use thegn_core::store::WorkspaceStore;

    let rows = db.worktrees().ok()?;
    let worktree_display = worktree.to_string_lossy();
    let repo_display = repo_root.to_string_lossy();
    let row = rows.iter().find(|row| {
        row.tab_name == tab
            && row.worktree.as_str() == worktree_display.as_ref()
            && row.repo_root.as_str() == repo_display.as_ref()
    })?;
    let mut ambient = HashMap::new();
    if crate::hydrate::row_is_remote_effective(
        db,
        cfg,
        &row.location,
        row.env_name.as_deref(),
        &row.repo_root,
        &mut ambient,
    ) {
        return None;
    }
    let expected_common = thegn_core::repo::canonical_common_dir(repo_root).ok()?;
    let identity = thegn_core::worktree::inspect_registered(repo_root, worktree).ok()?;
    (identity.common_dir() == &expected_common).then_some(identity)
}

#[derive(Default)]
pub(crate) struct GroupIdentityCapturePlan {
    by_root: HashMap<String, Vec<usize>>,
}

pub(crate) fn prepare_group_identity_capture(
    db: &thegn_core::db::Db,
    cfg: &thegn_core::config::Config,
    groups: &mut [crate::session::WorktreeGroup],
) -> GroupIdentityCapturePlan {
    use thegn_core::store::WorkspaceStore;

    let Ok(rows) = db.worktrees() else {
        return GroupIdentityCapturePlan::default();
    };
    let mut rows_by_key = HashMap::new();
    for row in &rows {
        rows_by_key
            .entry((row.tab_name.as_str(), row.worktree.as_str()))
            .or_insert(row);
    }
    let mut ambient = HashMap::new();
    // Group indexes to inspect, batched per repository root so a session with
    // thousands of worktrees costs a constant number of git spawns per repo.
    let mut by_root: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, group) in groups.iter_mut().enumerate() {
        group.git_identity = None;
        if group.kind == crate::session::GroupKind::Terminal || group.path.is_empty() {
            continue;
        }
        let Some(row) = rows_by_key
            .get(&(group.name.as_str(), group.path.as_str()))
            .copied()
        else {
            if group.kind == crate::session::GroupKind::Home {
                let path = Path::new(&group.path);
                let env = crate::wizard::ambient_env_name(Some(db), cfg, path);
                if cfg.env.get(&env).is_some_and(|entry| {
                    !matches!(entry.placement, thegn_core::config::PlacementMode::Local)
                }) {
                    continue;
                }
                by_root.entry(group.path.clone()).or_default().push(index);
            }
            continue;
        };
        if crate::hydrate::row_is_remote_effective(
            db,
            cfg,
            &row.location,
            row.env_name.as_deref(),
            &row.repo_root,
            &mut ambient,
        ) {
            continue;
        }
        by_root
            .entry(row.repo_root.clone())
            .or_default()
            .push(index);
    }
    GroupIdentityCapturePlan { by_root }
}

pub(crate) fn run_group_identity_capture(
    groups: &mut [crate::session::WorktreeGroup],
    plan: GroupIdentityCapturePlan,
) {
    for (root, indexes) in plan.by_root {
        let paths: Vec<&Path> = indexes
            .iter()
            .map(|&index| Path::new(groups[index].path.as_str()))
            .collect();
        // The batch verifies every identity against `root`'s common dir.
        let Ok(identities) =
            thegn_core::worktree::inspect_registered_many(Path::new(&root), &paths)
        else {
            continue;
        };
        for (index, identity) in indexes.into_iter().zip(identities) {
            groups[index].git_identity = identity.ok();
        }
    }
}

pub(crate) fn capture_group_identities(
    db: &thegn_core::db::Db,
    cfg: &thegn_core::config::Config,
    groups: &mut [crate::session::WorktreeGroup],
) {
    let plan = prepare_group_identity_capture(db, cfg, groups);
    run_group_identity_capture(groups, plan);
}

pub(crate) fn capture_renamed_identity(
    db: &thegn_core::db::Db,
    cfg: &thegn_core::config::Config,
    old_path: &str,
    repo_root: &Path,
    new_path: &Path,
) -> Option<thegn_core::worktree::GitWorktreeIdentity> {
    use thegn_core::store::WorkspaceStore;

    let row = db
        .worktrees()
        .ok()?
        .into_iter()
        .find(|row| row.worktree == old_path)?;
    if row.repo_root.as_str() != repo_root.to_string_lossy().as_ref() {
        return None;
    }
    let mut ambient = HashMap::new();
    if crate::hydrate::row_is_remote_effective(
        db,
        cfg,
        &row.location,
        row.env_name.as_deref(),
        &row.repo_root,
        &mut ambient,
    ) {
        return None;
    }
    let expected = thegn_core::repo::canonical_common_dir(repo_root).ok()?;
    let identity = thegn_core::worktree::inspect_registered(repo_root, new_path).ok()?;
    (identity.common_dir() == &expected).then_some(identity)
}

// ── open-flag cache ──────────────────────────────────────────────────────────

/// Memory-first drawer state keyed by scope. Values are stable occupant IDs;
/// worktree `None` is persisted closed, while the legacy strings `true` and
/// `false` decode as `files` and closed respectively. The reserved global key
/// is deliberately memory-only and is never loaded from disk.
#[derive(Default)]
pub(crate) struct FlagCache {
    map: HashMap<String, Option<String>>,
}

impl FlagCache {
    /// Load persisted worktree flags from `store` — one readdir + tiny reads,
    /// only for worktrees that ever toggled a drawer. The global slot is
    /// process-local and any stale on-disk value is ignored.
    pub(crate) fn load_from(store: &Path) -> Self {
        let mut map = HashMap::new();
        let Ok(store_metadata) = std::fs::symlink_metadata(store) else {
            return FlagCache { map };
        };
        if !store_metadata.file_type().is_dir() {
            return FlagCache { map };
        }
        if let Ok(rd) = std::fs::read_dir(store) {
            for e in rd.flatten() {
                let path = e.path();
                let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                // The state directory is user-writable. Do not follow a
                // symlink, FIFO, device, or directory while warming the
                // cache: a hostile entry must not make startup read outside
                // the cache or block the event-loop owner before it starts.
                if !metadata.file_type().is_file() {
                    continue;
                }
                let key = e.file_name().to_string_lossy().into_owned();
                if key == GLOBAL_SCOPE_KEY {
                    continue;
                }
                // Values are tiny occupant ids; a large stray file in this
                // user-writable directory must not stall startup or be held
                // in memory, so only small files are read, and through a cap.
                if metadata.len() > STATE_FILE_MAX_BYTES {
                    continue;
                }
                if let Some(s) = read_capped(&path, STATE_FILE_MAX_BYTES) {
                    let value = match s.trim() {
                        "true" => Some(FILES_OCCUPANT_ID.to_string()),
                        "false" | "" => None,
                        id => Some(id.to_string()),
                    };
                    map.insert(key, value);
                }
            }
        }
        FlagCache { map }
    }
    pub(crate) fn occupant_for_key(&self, key: &str) -> Option<String> {
        self.map.get(key).cloned().flatten()
    }
    pub(crate) fn set_key(&mut self, key: &str, occupant: Option<String>) {
        self.map.insert(key.to_string(), occupant);
    }
}

/// Upper bound on one persisted drawer state value. The values are short
/// occupant ids (`files`, `tool:<name>`); anything larger is not ours.
// Configured tool names are persisted verbatim as `tool:<name>`. Keep enough
// room for long valid names while retaining a strict bound for stray files.
const STATE_FILE_MAX_BYTES: u64 = 4096;

/// Read `path` as UTF-8 if it holds at most `max` bytes. The read itself is
/// bounded, so a file that grows after its metadata was checked still cannot
/// make the caller read more than `max + 1` bytes.
fn read_capped(path: &Path, max: u64) -> Option<String> {
    use std::io::Read;
    let file = thegn_core::fsperm::open_regular_file_nofollow(path).ok()?;
    let mut buf = Vec::new();
    file.take(max.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > max {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn store_dir() -> PathBuf {
    thegn_core::util::thegn_dir().join("drawer")
}

static FLAGS: OnceLock<Mutex<FlagCache>> = OnceLock::new();

fn flags() -> &'static Mutex<FlagCache> {
    FLAGS.get_or_init(|| Mutex::new(FlagCache::load_from(&store_dir())))
}

static GENERATIONS: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();

/// Lifecycle generation of a drawer scope key. A scope starts at 0 and is bumped
/// each time its worktree is forgotten, so work requested under an older
/// generation can be recognised and dropped. Bounded by the number of
/// worktrees ever closed in this process. The global scope is never bumped.
fn scope_generation(scope_key: &str) -> u64 {
    GENERATIONS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .ok()
        .and_then(|map| map.get(scope_key).copied())
        .unwrap_or(0)
}

fn bump_scope_generation(scope_key: &str) {
    if let Ok(mut map) = GENERATIONS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
    {
        let slot = map.entry(scope_key.to_string()).or_insert(0);
        *slot = slot.saturating_add(1);
    }
}

/// Worktree dirs whose drawer state must be evicted by the loop (THE-1947).
/// Workspace removal closes groups from code with no `DrawerRuntime` in reach,
/// so it queues here and the loop drains once per iteration.
static PENDING_EVICTIONS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static EVICTION_QUEUED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const PENDING_EVICTIONS_CAP: usize = 4096;

/// Request eviction of a closed worktree's drawer state. The scope generation
/// is bumped immediately, so a cold launch still in flight is fenced even
/// before the loop drains the queue. Deduplicated and capped; never does I/O
/// under the lock.
pub(crate) fn request_worktree_eviction(dir: &Path) {
    bump_scope_generation(&drawer_scope_key(DrawerScope::Worktree, dir));
    if let Ok(mut queue) = PENDING_EVICTIONS.lock() {
        if queue.iter().any(|queued| queued == dir) {
            return;
        }
        if queue.len() >= PENDING_EVICTIONS_CAP {
            tracing::debug!(target: "thegn::drawer", "eviction queue full");
            return;
        }
        queue.push(dir.to_path_buf());
        EVICTION_QUEUED.store(true, std::sync::atomic::Ordering::Release);
    }
}

#[derive(Default)]
struct PersistOrder {
    /// Latest requested sequence per scope key. The event loop only bumps this
    /// map; no I/O happens while its mutex is held.
    latest: Mutex<HashMap<String, u64>>,
    /// Serializes off-loop writes. This mutex is never taken on the event loop.
    write: Mutex<()>,
}

impl PersistOrder {
    fn request(&self, key: &str) -> u64 {
        let mut latest = self
            .latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sequence = latest.entry(key.to_string()).or_insert(0);
        *sequence += 1;
        *sequence
    }

    /// Run a write only while its request is current, serialized with other
    /// writes. Returns false when a newer request superseded this one.
    fn write_if_latest(&self, key: &str, seq: u64, write: impl FnOnce()) -> bool {
        let _write_guard = self
            .write
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let is_latest = self
            .latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .is_some_and(|latest| *latest == seq);
        if is_latest {
            write();
        }
        is_latest
    }
}

static PERSIST_ORDER: OnceLock<PersistOrder> = OnceLock::new();

fn persist_order() -> &'static PersistOrder {
    PERSIST_ORDER.get_or_init(PersistOrder::default)
}

/// Warm the flag cache from disk. Called once at startup (sanctioned pre-loop
/// I/O); after this the loop never touches the filesystem to answer "is this
/// worktree's drawer open?".
pub(crate) fn load_flags() {
    let _ = flags(); // best-effort: warm-up read: a failure just means defaults until the next flag write
}

/// Return the desired occupant for a scope from the memory cache. This is safe
/// on the event loop: startup performs the only state-directory read.
pub(crate) fn desired_occupant(scope: DrawerScope, dir: &Path) -> Option<String> {
    flags()
        .lock()
        .ok()
        .and_then(|cache| cache.occupant_for_key(&drawer_scope_key(scope, dir)))
}

/// Update a desired occupant in the memory cache. Worktree state is persisted
/// through the same best-effort, off-loop path as the legacy files-drawer flag;
/// the global slot remains process-local and is never written.
pub(crate) fn set_desired_occupant(scope: DrawerScope, dir: &Path, occupant: Option<&str>) {
    let key = drawer_scope_key(scope, dir);
    set_desired_key(&key, occupant);
}

fn set_desired_key(key: &str, occupant: Option<&str>) {
    if let Ok(mut cache) = flags().lock() {
        cache.set_key(key, occupant.map(str::to_string));
    }
    if key == GLOBAL_SCOPE_KEY {
        return;
    }
    let seq = persist_order().request(key);
    let key_owned = key.to_string();
    let path = store_dir().join(key);
    let value = occupant.unwrap_or("false").to_string();
    let write = move || {
        if !persist_order().write_if_latest(&key_owned, seq, || {
            crate::platform::write_state_file(&path, &value);
        }) {
            tracing::trace!(key = %key_owned, seq, "skipped stale drawer state write");
        }
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::task::spawn_blocking(write);
    } else {
        write();
    }
}

fn clear_desired_if(key: &str, occupant_id: &str) {
    let matches = flags()
        .lock()
        .ok()
        .and_then(|cache| cache.occupant_for_key(key))
        .is_some_and(|current| current == occupant_id);
    if matches {
        set_desired_key(key, None);
    }
}

// ── keep-alive pane pool ─────────────────────────────────────────────────────

/// The key for a pooled drawer pane. A global occupant uses the fixed global
/// scope key, while worktree occupants use a digest of the lexically
/// normalised path (`.` and trailing separators collapsed).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct DrawerPoolKey {
    pub scope_key: String,
    pub occupant_id: String,
}

impl DrawerPoolKey {
    pub(crate) fn worktree(dir: &Path, occupant_id: impl Into<String>) -> Self {
        Self {
            scope_key: drawer_scope_key(DrawerScope::Worktree, dir),
            occupant_id: occupant_id.into(),
        }
    }

    pub(crate) fn global(occupant_id: impl Into<String>) -> Self {
        Self {
            scope_key: GLOBAL_SCOPE_KEY.to_string(),
            occupant_id: occupant_id.into(),
        }
    }
}

/// Keep-alive drawer panes, one per `(scope, occupant)` key: hiding STASHES the
/// pane (cursor position and manager state survive), showing takes it back
/// instantly, and the worktree-change detector can pre-warm the pool.
///
/// The pool is bounded by `[drawer].pool_limit`: hidden drawers are held in
/// insertion order and the oldest is evicted (its pane torn down) once the
/// limit is exceeded, so invisible manager instances cannot accumulate without
/// limit. `pool_limit = 0` disables pooling entirely (hiding kills the pane).
#[derive(Default)]
pub(crate) struct DrawerPool {
    /// `(scope/occupant key, pane-id)` in insertion order; front is oldest.
    hidden: VecDeque<(DrawerPoolKey, u32)>,
}

impl DrawerPool {
    /// Stash `id` for `dir`, enforcing `limit`. A `limit` of 0 tears the pane
    /// down immediately (no pool); otherwise the oldest entries beyond the
    /// limit are evicted and their panes dropped from the table.
    /// Stash a pane under its complete scope/occupant key.
    pub(crate) fn stash_key(
        &mut self,
        key: DrawerPoolKey,
        id: u32,
        limit: usize,
        panes: &mut Panes,
    ) {
        if limit == 0 {
            panes.table.remove(&id);
            return;
        }
        self.remove_key(&key, panes);
        self.hidden.push_back((key, id));
        while self.hidden.len() > limit {
            if let Some((_, evicted)) = self.hidden.pop_front() {
                panes.table.remove(&evicted);
            }
        }
    }
    pub(crate) fn take_key(&mut self, key: &DrawerPoolKey) -> Option<u32> {
        let idx = self.hidden.iter().position(|(k, _)| k == key)?;
        self.hidden.remove(idx).map(|(_, id)| id)
    }
    pub(crate) fn contains_key(&self, key: &DrawerPoolKey) -> bool {
        self.hidden.iter().any(|(k, _)| k == key)
    }
    pub(crate) fn key_for_id(&self, id: u32) -> Option<DrawerPoolKey> {
        self.hidden
            .iter()
            .find_map(|(key, pane)| (*pane == id).then(|| key.clone()))
    }
    /// Drop a pooled entry by pane id (e.g. its manager exited on its own).
    pub(crate) fn remove_id(&mut self, id: u32) -> bool {
        let Some(idx) = self.hidden.iter().position(|(_, hid)| *hid == id) else {
            return false;
        };
        self.hidden.remove(idx);
        true
    }
    /// Drop the pooled entry for `key`, tearing down its pane.
    fn remove_key(&mut self, key: &DrawerPoolKey, panes: &mut Panes) {
        if let Some(idx) = self.hidden.iter().position(|(k, _)| k == key)
            && let Some((_, id)) = self.hidden.remove(idx)
        {
            panes.table.remove(&id);
        }
    }
}

// ── async cold spawn ─────────────────────────────────────────────────────────

/// A resolved drawer launch, produced OFF the loop by the registry spawner's
/// blocking task and consumed by the loop's drawer drain.
pub(crate) enum DrawerLaunch {
    /// The resolved file manager with its env + OOM-containment wrapper; cwd
    /// from the seam's spawn spec.
    Manager {
        argv: Vec<String>,
        cwd: Option<PathBuf>,
        env: Vec<(String, String)>,
    },
    /// A configured `[[tools]]` drawer occupant. Unlike a file manager this
    /// always uses the command catalog and the local ephemeral PTY seam.
    Tool {
        argv: Vec<String>,
        cwd: PathBuf,
        env: Vec<(String, String)>,
    },
    /// No runnable manager (binary missing, or an empty custom command): fall
    /// back to a worktree shell pane. Rare, config-degraded; resolution
    /// retains the verified worktree cwd for the loop-side spawn.
    ShellFallback { cwd: PathBuf },
}

/// A scope-aware cold-spawn request. Both fields are required to reject a
/// result for a different occupant that raced with a picker/cycle change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DrawerRequest {
    pub scope: DrawerScope,
    pub scope_key: String,
    pub occupant_id: String,
    pub worktree: PathBuf,
    /// Exact Git authority captured off-loop for worktree-scoped launches.
    /// A missing identity prevents resolving a worktree-scoped occupant.
    pub git_identity: Option<thegn_core::worktree::GitWorktreeIdentity>,
    /// The scope's lifecycle generation when the launch was requested.
    pub generation: u64,
}

impl DrawerRequest {
    /// Build a request stamped with the scope's current generation.
    fn new(
        scope: DrawerScope,
        scope_key: String,
        occupant_id: &str,
        dir: &Path,
        git_identity: Option<thegn_core::worktree::GitWorktreeIdentity>,
    ) -> Self {
        let generation = scope_generation(&scope_key);
        DrawerRequest {
            scope,
            scope_key,
            occupant_id: occupant_id.to_string(),
            worktree: dir.to_path_buf(),
            git_identity,
            generation,
        }
    }
}

pub(crate) type DrawerRegistryMsg = (DrawerRequest, Result<DrawerLaunch, String>);

/// The off-loop half: resolve what the drawer pane should exec, through the
/// `thegn_core::file_manager` seam. The provider owns the argv/env/prepare
/// (config seeding) and the host owns the containment wrap for every kind — so
/// a custom manager is contained exactly like the default. A missing manager
/// binary (or an empty custom command) degrades to a worktree shell rather than
/// a dead pane.
fn resolve_launch(cfg: &thegn_core::config::Config, dir: &Path) -> Result<DrawerLaunch, String> {
    if !dir.is_dir() {
        return Err(format!("{}: not a directory", dir.display()));
    }
    let fm = thegn_core::file_manager::file_manager_for(cfg);
    // Seed/refresh the manager's private config (a no-op for providers without
    // config isolation). Best-effort: a failure just means the manager falls
    // back to its own defaults.
    let _ = fm.prepare();
    let spawn = fm.spawn_spec(dir);
    let Some(program) = spawn
        .argv
        .first()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return Ok(DrawerLaunch::ShellFallback {
            cwd: dir.to_path_buf(),
        });
    };
    // A manager binary that does not resolve degrades to a shell — no dead pane,
    // and the doctor probe already names what is missing.
    if !manager_available(&program) {
        return Ok(DrawerLaunch::ShellFallback {
            cwd: dir.to_path_buf(),
        });
    }
    let argv = contain_drawer_argv(cfg, spawn.argv, thegn_core::util::have("systemd-run"));
    Ok(DrawerLaunch::Manager {
        argv,
        cwd: spawn.cwd.or_else(|| Some(dir.to_path_buf())),
        env: spawn.env,
    })
}

/// Whether a resolved manager `program` (`argv[0]`) is runnable: an absolute /
/// relative path that exists, or a bare name on `PATH`.
fn manager_available(program: &str) -> bool {
    if program.contains('/') {
        Path::new(program).exists()
    } else {
        thegn_core::util::which_path(program).is_some()
    }
}

struct RegistrySpawner {
    tx: tokio_mpsc::UnboundedSender<DrawerRegistryMsg>,
    waker: Option<TerminalWaker>,
    pending: Mutex<HashSet<(String, String, u64)>>,
}

static REGISTRY_SPAWNER: OnceLock<RegistrySpawner> = OnceLock::new();

/// Install the scope-aware registry channel used by the single drawer runtime.
pub(crate) fn install_registry_spawner(
    tx: tokio_mpsc::UnboundedSender<DrawerRegistryMsg>,
    waker: TerminalWaker,
) {
    let _ = REGISTRY_SPAWNER.set(RegistrySpawner {
        tx,
        waker: Some(waker),
        pending: Mutex::new(HashSet::new()),
    });
}

/// Request a configured occupant's launch spec. Config/policy expansion and
/// all PATH/filesystem checks happen in the blocking task, never on the loop.
pub(crate) fn request_occupant_spawn(
    cfg: &thegn_core::config::Config,
    scope: DrawerScope,
    occupant_id: &str,
    dir: &Path,
    git_identity: Option<&thegn_core::worktree::GitWorktreeIdentity>,
) {
    let Some(spawner) = REGISTRY_SPAWNER.get() else {
        return;
    };
    let request = DrawerRequest::new(
        scope,
        drawer_scope_key(scope, dir),
        occupant_id,
        dir,
        git_identity
            .filter(|_| scope == DrawerScope::Worktree)
            .cloned(),
    );
    request_occupant_spawn_with(
        cfg,
        request,
        &spawner.pending,
        spawner.tx.clone(),
        spawner.waker.clone(),
        resolve_registry_launch,
    );
}

fn request_occupant_spawn_with(
    cfg: &thegn_core::config::Config,
    request: DrawerRequest,
    pending: &Mutex<HashSet<(String, String, u64)>>,
    tx: tokio_mpsc::UnboundedSender<DrawerRegistryMsg>,
    waker: Option<TerminalWaker>,
    resolve: impl FnOnce(&thegn_core::config::Config, &DrawerRequest) -> Result<DrawerLaunch, String>
    + Send
    + 'static,
) {
    let pending_key = (
        request.scope_key.clone(),
        request.occupant_id.clone(),
        request.generation,
    );
    {
        let Ok(mut pending) = pending.lock() else {
            return;
        };
        if !pending.insert(pending_key) {
            return;
        }
    }
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || {
        // Always send a result: the loop clears the dedupe entry only in
        // `apply_result`, so a panic here must still produce an Err.
        let result = resolve_catching_panics(&request, |request| resolve(&cfg, request));
        if tx.send((request, result)).is_ok()
            && let Some(waker) = waker
        {
            let _ = waker.wake(); // best-effort: wake a waiting loop to drain the result
        }
    });
}

/// Run a cold resolve, turning a panic (e.g. inside a file manager's
/// `prepare()`) into an `Err` so the caller still reports a result.
fn resolve_catching_panics(
    request: &DrawerRequest,
    resolve: impl FnOnce(&DrawerRequest) -> Result<DrawerLaunch, String>,
) -> Result<DrawerLaunch, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| resolve(request))).unwrap_or_else(
        |_| {
            Err(format!(
                "resolving drawer occupant {:?} panicked",
                request.occupant_id
            ))
        },
    )
}

pub(crate) fn request_done_occupant(request: &DrawerRequest) {
    if let Some(spawner) = REGISTRY_SPAWNER.get()
        && let Ok(mut pending) = spawner.pending.lock()
    {
        pending.remove(&(
            request.scope_key.clone(),
            request.occupant_id.clone(),
            request.generation,
        ));
    }
}

fn resolve_registry_launch(
    cfg: &thegn_core::config::Config,
    request: &DrawerRequest,
) -> Result<DrawerLaunch, String> {
    if request.scope == DrawerScope::Worktree && request.git_identity.is_none() {
        return Err("worktree identity unavailable; drawer launch refused".into());
    }
    let worktree = if let Some(captured) = request.git_identity.as_ref() {
        let registered = captured.registered_path().as_path();
        let current = thegn_core::worktree::inspect_registered(registered, registered)
            .map_err(|_| "captured worktree registration is no longer valid".to_string())?;
        if &current != captured {
            return Err("captured worktree registration changed before launch".into());
        }
        registered
    } else {
        request.worktree.as_path()
    };
    let policy = DrawerPolicy::from_config(cfg);
    let occupant = policy
        .occupant(&request.occupant_id)
        .ok_or_else(|| format!("unknown drawer occupant {:?}", request.occupant_id))?;
    if !occupant.available_in(request.scope) {
        return Err(format!(
            "{} is not available in {:?} scope",
            occupant.name, request.scope
        ));
    }
    if request.occupant_id == FILES_OCCUPANT_ID {
        return resolve_launch(cfg, worktree);
    }
    resolve_tool_launch(occupant, request.scope, worktree, cfg)
}

fn resolve_tool_launch(
    occupant: &DrawerOccupant,
    scope: DrawerScope,
    worktree: &Path,
    cfg: &thegn_core::config::Config,
) -> Result<DrawerLaunch, String> {
    let home = thegn_core::util::home();
    let cwd = resolve_drawer_cwd(scope, occupant.drawer_cwd.as_deref(), worktree, &home)?;
    if !cwd.is_dir() {
        return Err(format!("drawer cwd {} is not a directory", cwd.display()));
    }
    if scope == DrawerScope::Worktree && occupant.drawer_cwd.is_some() {
        ensure_cwd_within_worktree(&cwd, worktree)?;
    }
    let argv = crate::panes::tool_drawer_argv(&occupant.command);
    if argv.is_empty() {
        return Err(format!("{} has an empty drawer command", occupant.name));
    }
    let env = occupant
        .env
        .iter()
        .filter_map(|(key, value)| expand_env_ref(value).map(|value| (key.clone(), value)))
        .collect();
    Ok(DrawerLaunch::Tool {
        argv: contain_drawer_argv(cfg, argv, thegn_core::util::have("systemd-run")),
        cwd,
        env,
    })
}

/// A worktree-relative `drawer_cwd` is checked lexically at config time (no
/// absolute path, no `..`), but the checkout's contents are repository data: a
/// committed symlink such as `docs -> /` would still carry the tool outside the
/// worktree. Resolve both sides and require the cwd to stay beneath the
/// worktree. Runs in the off-loop resolve, never on the event loop.
fn ensure_cwd_within_worktree(cwd: &Path, worktree: &Path) -> Result<(), String> {
    let root = std::fs::canonicalize(worktree)
        .map_err(|error| format!("worktree {}: {error}", worktree.display()))?;
    let real = std::fs::canonicalize(cwd)
        .map_err(|error| format!("drawer cwd {}: {error}", cwd.display()))?;
    if real.starts_with(&root) {
        Ok(())
    } else {
        Err(format!(
            "drawer cwd {} resolves outside the worktree; refusing to launch",
            cwd.display()
        ))
    }
}

/// The loop half: openpty+exec a resolved launch — cheap and sanctioned on the
/// loop (mirrors `materialize_with_specs`' split).
pub(crate) fn open_resolved(
    panes: &mut Panes,
    launch: DrawerLaunch,
    cfg: &thegn_core::config::Config,
    dir: &Path,
    rect: Rect,
) -> Option<u32> {
    match launch {
        // The drawer is ephemeral chrome — never daemon-routed (see
        // spawn_argv_env_local).
        DrawerLaunch::Manager { argv, cwd, env } => panes
            .spawn_argv_env_local(&argv, cwd.as_deref().or(Some(dir)), &env, rect)
            .ok(),
        DrawerLaunch::Tool { argv, cwd, env } => panes
            .spawn_argv_env_local(&argv, Some(&cwd), &env, rect)
            .ok(),
        DrawerLaunch::ShellFallback { cwd } => {
            crate::run::spawn_worktree_shell_pane(panes, cfg, Some(&cwd), rect).ok()
        }
    }
}

/// Wrap a drawer manager argv in a bounded user `systemd-run --scope` so its
/// whole process tree — including any image-preview helpers such as `ueberzugpp`,
/// which can leak to tens of GB — is OOM-killed inside its own cgroup instead of
/// triggering a global OOM that takes the terminal session down. Empty limit
/// strings omit only that property. Containment is skipped when disabled, when
/// `systemd-run` is unavailable, or when the argv already launches through
/// `systemd-run` (avoids a nested scope that would escape the bound). Applies to
/// every manager kind.
fn contain_drawer_argv(
    cfg: &thegn_core::config::Config,
    cmd: Vec<String>,
    systemd_available: bool,
) -> Vec<String> {
    if !cfg.drawer.contain
        || !systemd_available
        || cmd.first().map(String::as_str) == Some("systemd-run")
    {
        return cmd;
    }
    let mut wrapped = vec![
        "systemd-run".to_string(),
        "--user".into(),
        "--scope".into(),
        "--quiet".into(),
        "--collect".into(),
    ];
    for (key, value) in [
        ("MemoryMax", cfg.drawer.memory_max.trim()),
        ("MemorySwapMax", cfg.drawer.memory_swap_max.trim()),
        ("CPUQuota", cfg.drawer.cpu_quota.trim()),
    ] {
        if !value.is_empty() {
            wrapped.push("-p".into());
            wrapped.push(format!("{key}={value}"));
        }
    }
    wrapped.push("--".into());
    wrapped.extend(cmd);
    wrapped
}

/// The currently visible drawer occupant. The pool key is authoritative for
/// reuse; `worktree` records the destination used when the pane was opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VisibleDrawer {
    pub key: DrawerPoolKey,
    pub scope: DrawerScope,
    pub worktree: PathBuf,
    pub pane_id: u32,
}

/// Scope-aware drawer lifecycle shared by keyboard actions and the loop drain.
/// It contains only in-memory state and delegates cold work to the channel
/// spawner above.
#[derive(Default)]
pub(crate) struct DrawerRuntime {
    pub visible: Option<VisibleDrawer>,
    pub pool: DrawerPool,
    /// Last remembered occupant per scope key, stamped with `last_seq` so a
    /// reopen can prefer the most recently selected or closed scope occupant.
    last: HashMap<String, LastOccupant>,
    last_seq: u64,
    prewarming: HashSet<DrawerPoolKey>,
    /// Control-channel decoder for the drawer pane whose output is being
    /// scanned, keyed by pane id so a partial `OSC 5379` carried from one
    /// drawer pane is never prepended to another's output.
    control: Option<(u32, thegn_core::file_manager::DrawerControlStream)>,
}

#[derive(Debug, Clone)]
struct LastOccupant {
    id: String,
    seq: u64,
}

impl DrawerRuntime {
    /// Decode drawer pane `id`'s output chunk for a control command, carrying
    /// an unterminated `OSC` tail across PTY reads.
    ///
    /// Only the visible built-in files occupant speaks the control channel.
    /// A configured `[[tools]]` occupant is an arbitrary program whose output
    /// may carry untrusted text (logs, remote shells), so its bytes are never
    /// scanned: otherwise it could forge `OSC 5379` and make the host open an
    /// editor on any path or close the drawer.
    pub(crate) fn decode_control(
        &mut self,
        id: u32,
        cfg: &thegn_core::config::Config,
        bytes: &[u8],
    ) -> Vec<thegn_core::file_manager::DrawerCmd> {
        let files_visible = self.visible.as_ref().is_some_and(|visible| {
            visible.pane_id == id && visible.key.occupant_id == FILES_OCCUPANT_ID
        });
        if !files_visible {
            self.control = None;
            return Vec::new();
        }
        if self.control.as_ref().map(|(pane, _)| *pane) != Some(id) {
            self.control = Some((id, Default::default()));
        }
        let Some((_, stream)) = self.control.as_mut() else {
            return Vec::new();
        };
        stream.feed(cfg, bytes)
    }

    fn reset_control(&mut self, id: u32) {
        if self.control.as_ref().is_some_and(|(pane, _)| *pane == id) {
            self.control = None;
        }
    }

    fn remember(&mut self, scope_key: String, occupant_id: &str) {
        self.last_seq = self.last_seq.wrapping_add(1);
        self.last.insert(
            scope_key,
            LastOccupant {
                id: occupant_id.to_string(),
                seq: self.last_seq,
            },
        );
    }

    /// The most recently remembered occupant that remains available under the
    /// current policy, else the built-in files occupant.
    fn reopen_occupant(&self, scope: DrawerScope, dir: &Path, policy: &DrawerPolicy) -> String {
        let scoped = self.last.get(&drawer_scope_key(scope, dir));
        let global = self.last.get(GLOBAL_SCOPE_KEY);
        let candidates = match (scoped, global) {
            (Some(a), Some(b)) => {
                if b.seq > a.seq {
                    [(Some(b), DrawerScope::Global), (Some(a), scope)]
                } else {
                    [(Some(a), scope), (Some(b), DrawerScope::Global)]
                }
            }
            (Some(one), None) => [(Some(one), scope), (None, scope)],
            (None, Some(one)) => [(Some(one), DrawerScope::Global), (None, scope)],
            (None, None) => [(None, scope), (None, scope)],
        };
        for (candidate, expected_scope) in candidates {
            if let Some(candidate) = candidate
                && ((candidate.id == FILES_OCCUPANT_ID && expected_scope == DrawerScope::Worktree)
                    || policy
                        .occupant(&candidate.id)
                        .is_some_and(|occupant| occupant.scope == Some(expected_scope)))
            {
                return candidate.id.clone();
            }
        }
        FILES_OCCUPANT_ID.into()
    }

    fn selection_scope(
        policy: &DrawerPolicy,
        requested: DrawerScope,
        occupant_id: &str,
    ) -> Option<DrawerScope> {
        policy
            .occupant(occupant_id)
            .map(|occupant| occupant.scope.unwrap_or(requested))
    }

    fn target_from_cache(
        cache: &mut FlagCache,
        dir: &Path,
        policy: &DrawerPolicy,
    ) -> Option<(DrawerScope, DrawerPoolKey, String)> {
        let worktree_key = drawer_scope_key(DrawerScope::Worktree, dir);
        if let Some(id) = cache.occupant_for_key(&worktree_key) {
            let valid = id == FILES_OCCUPANT_ID
                || policy
                    .occupant(&id)
                    .is_some_and(|occupant| occupant.scope == Some(DrawerScope::Worktree));
            if valid {
                return Some((DrawerScope::Worktree, DrawerPoolKey::worktree(dir, &id), id));
            }
            // A renamed/removed tool, or a global tool left in a legacy
            // worktree slot, must degrade to the built-in drawer rather than
            // briefly close the drawer after an "unknown occupant" result.
            cache.set_key(&worktree_key, Some(FILES_OCCUPANT_ID.to_string()));
            return Some((
                DrawerScope::Worktree,
                DrawerPoolKey::worktree(dir, FILES_OCCUPANT_ID),
                FILES_OCCUPANT_ID.to_string(),
            ));
        }
        if let Some(id) = cache.occupant_for_key(GLOBAL_SCOPE_KEY) {
            let valid = policy
                .occupant(&id)
                .is_some_and(|occupant| occupant.scope == Some(DrawerScope::Global));
            if valid {
                return Some((DrawerScope::Global, DrawerPoolKey::global(&id), id));
            }
            // The built-in files occupant is worktree-scoped; a stale global
            // record cannot be restored as a global pane.
            cache.set_key(GLOBAL_SCOPE_KEY, None);
            return Some((
                DrawerScope::Worktree,
                DrawerPoolKey::worktree(dir, FILES_OCCUPANT_ID),
                FILES_OCCUPANT_ID.to_string(),
            ));
        }
        None
    }

    fn target(
        cfg: &thegn_core::config::Config,
        dir: &Path,
    ) -> Option<(DrawerScope, DrawerPoolKey, String)> {
        let policy = DrawerPolicy::from_config(cfg);
        flags()
            .lock()
            .ok()
            .and_then(|mut cache| Self::target_from_cache(&mut cache, dir, &policy))
    }

    fn stash_visible(&mut self, cfg: &thegn_core::config::Config, panes: &mut Panes) {
        if let Some(visible) = self.visible.take() {
            self.reset_control(visible.pane_id);
            self.pool
                .stash_key(visible.key, visible.pane_id, cfg.drawer.pool_limit, panes);
        }
    }

    fn show_target(
        &mut self,
        cfg: &thegn_core::config::Config,
        scope: DrawerScope,
        key: DrawerPoolKey,
        occupant_id: String,
        dir: &Path,
        git_identity: Option<&thegn_core::worktree::GitWorktreeIdentity>,
    ) {
        if let Some(pane_id) = self.pool.take_key(&key) {
            self.reset_control(pane_id);
            self.visible = Some(VisibleDrawer {
                key,
                scope,
                worktree: dir.to_path_buf(),
                pane_id,
            });
        } else {
            request_occupant_spawn(cfg, scope, &occupant_id, dir, git_identity);
        }
    }

    /// Reconcile visibility after a worktree switch. An open worktree slot
    /// wins over an open global slot; the outgoing process is stashed by its
    /// complete scope/occupant key.
    pub(crate) fn reconcile(
        &mut self,
        cfg: &thegn_core::config::Config,
        dir: &Path,
        panes: &mut Panes,
        _rect: Rect,
    ) {
        self.reconcile_with_identity(cfg, dir, None, panes, _rect);
    }

    pub(crate) fn reconcile_with_identity(
        &mut self,
        cfg: &thegn_core::config::Config,
        dir: &Path,
        git_identity: Option<&thegn_core::worktree::GitWorktreeIdentity>,
        panes: &mut Panes,
        _rect: Rect,
    ) {
        let wanted = Self::target(cfg, dir);
        if git_identity.is_none()
            && wanted
                .as_ref()
                .is_some_and(|(scope, _, _)| *scope == DrawerScope::Worktree)
        {
            if self.visible.is_some() {
                self.stash_visible(cfg, panes);
            }
            return;
        }
        if let Some((scope, key, id)) = wanted {
            if self
                .visible
                .as_ref()
                .is_some_and(|visible| visible.key == key)
            {
                return;
            }
            if self.visible.is_some() {
                self.stash_visible(cfg, panes);
            }
            self.show_target(cfg, scope, key, id, dir, git_identity);
        } else if self.visible.is_some() {
            self.stash_visible(cfg, panes);
        }
    }

    /// Prewarm only the built-in files occupant. Configured occupants stay
    /// lazy; this preserves the existing `[drawer].prewarm` contract while
    /// ensuring the request uses the same pool and async boundary as normal
    /// selection.
    #[cfg(test)]
    pub(crate) fn prewarm_files(
        &mut self,
        cfg: &thegn_core::config::Config,
        dir: &Path,
        _panes: &mut Panes,
        _rect: Rect,
    ) {
        self.prewarm_files_with_identity(cfg, dir, None, _panes, _rect);
    }

    pub(crate) fn prewarm_files_with_identity(
        &mut self,
        cfg: &thegn_core::config::Config,
        dir: &Path,
        git_identity: Option<&thegn_core::worktree::GitWorktreeIdentity>,
        _panes: &mut Panes,
        _rect: Rect,
    ) {
        if git_identity.is_none() {
            return;
        }
        let key = DrawerPoolKey::worktree(dir, FILES_OCCUPANT_ID);
        if self.visible.is_none() && !self.pool.contains_key(&key) && cfg.drawer.pool_limit > 0 {
            self.prewarming.insert(key);
            request_occupant_spawn(
                cfg,
                DrawerScope::Worktree,
                FILES_OCCUPANT_ID,
                dir,
                git_identity,
            );
        }
    }

    /// Select an occupant from the active-worktree registry. Configured
    /// occupants persist under their declared scope, even though the picker
    /// itself is opened from worktree chrome.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn select(
        &mut self,
        cfg: &thegn_core::config::Config,
        scope: DrawerScope,
        occupant_id: &str,
        dir: &Path,
        git_identity: Option<&thegn_core::worktree::GitWorktreeIdentity>,
        panes: &mut Panes,
        rect: Rect,
    ) -> bool {
        let policy = DrawerPolicy::from_config(cfg);
        let Some(_) = policy.occupant(occupant_id) else {
            return false;
        };
        let Some(state_scope) = Self::selection_scope(&policy, scope, occupant_id) else {
            return false;
        };
        let id = occupant_id;
        self.remember(drawer_scope_key(state_scope, dir), id);
        if state_scope == DrawerScope::Global {
            // An explicit global picker/cycle choice must become visible even
            // when the active worktree has an older remembered occupant. The
            // worktree slot remains independent on later switches.
            set_desired_occupant(DrawerScope::Worktree, dir, None);
        }
        set_desired_occupant(state_scope, dir, Some(id));
        self.reconcile_with_identity(cfg, dir, git_identity, panes, rect);
        true
    }

    /// Close the active scope's desired occupant. The live pane is reconciled
    /// immediately, while any pooled pane remains available only until its
    /// persisted slot is selected again.
    pub(crate) fn close(
        &mut self,
        cfg: &thegn_core::config::Config,
        scope: DrawerScope,
        dir: &Path,
        panes: &mut Panes,
        rect: Rect,
    ) {
        let visible = self.visible.as_ref().map(|visible| {
            (
                visible.key.scope_key.clone(),
                visible.key.occupant_id.clone(),
            )
        });
        if let Some((scope_key, occupant_id)) = visible {
            self.remember(scope_key, &occupant_id);
        } else if let Some((_, key, id)) = Self::target(cfg, dir) {
            self.remember(key.scope_key, &id);
        }
        set_desired_occupant(scope, dir, None);
        self.reconcile(cfg, dir, panes, rect);
    }

    /// Close whichever occupant is currently visible, preserving the scope
    /// slot that owns it. This is the single close path for file-manager
    /// control messages and keyboard escape handling.
    pub(crate) fn close_visible(
        &mut self,
        cfg: &thegn_core::config::Config,
        dir: &Path,
        panes: &mut Panes,
        rect: Rect,
    ) {
        let scope = self
            .visible
            .as_ref()
            .map(|visible| visible.scope)
            .unwrap_or(DrawerScope::Worktree);
        self.close(cfg, scope, dir, panes, rect);
    }

    /// Toggle the last occupant in a scope. Closing remembers the occupant so
    /// reopening the compact files action restores the same tool; a fresh
    /// scope falls back to the built-in files occupant.
    pub(crate) fn toggle(
        &mut self,
        cfg: &thegn_core::config::Config,
        scope: DrawerScope,
        dir: &Path,
        git_identity: Option<&thegn_core::worktree::GitWorktreeIdentity>,
        panes: &mut Panes,
        rect: Rect,
    ) {
        if let Some(visible) = self.visible.as_ref() {
            self.close(cfg, visible.scope, dir, panes, rect);
            return;
        }
        if let Some((target_scope, _, _)) = Self::target(cfg, dir) {
            self.close(cfg, target_scope, dir, panes, rect);
            return;
        }
        let policy = DrawerPolicy::from_config(cfg);
        let id = self.reopen_occupant(scope, dir, &policy);
        let _ = self.select(cfg, scope, &id, dir, git_identity, panes, rect);
    }

    /// Cycle through the effective registry in config order. The files row is
    /// always first and remains the fallback when no configured occupant is
    /// available for the requested scope.
    pub(crate) fn cycle(
        &mut self,
        cfg: &thegn_core::config::Config,
        scope: DrawerScope,
        dir: &Path,
        git_identity: Option<&thegn_core::worktree::GitWorktreeIdentity>,
        panes: &mut Panes,
        rect: Rect,
    ) -> Option<String> {
        let policy = DrawerPolicy::from_config(cfg);
        let occupants = policy.occupants_for(scope);
        if occupants.is_empty() {
            return None;
        }
        let current = self
            .visible
            .as_ref()
            .map(|visible| visible.key.occupant_id.clone())
            .or_else(|| desired_occupant(DrawerScope::Worktree, dir))
            .or_else(|| desired_occupant(DrawerScope::Global, dir))
            .unwrap_or_else(|| FILES_OCCUPANT_ID.into());
        let index = occupants
            .iter()
            .position(|occupant| occupant.id == current)
            .unwrap_or(0);
        let next = occupants[(index + 1) % occupants.len()].id.clone();
        self.select(cfg, scope, &next, dir, git_identity, panes, rect);
        Some(next)
    }

    /// Apply one cold result. A result is opened only when both scope key and
    /// occupant still match the desired state; otherwise it is discarded.
    pub(crate) fn apply_result(
        &mut self,
        cfg: &thegn_core::config::Config,
        request: DrawerRequest,
        result: Result<DrawerLaunch, String>,
        active: (&Path, Option<&thegn_core::worktree::GitWorktreeIdentity>),
        panes: &mut Panes,
        rect: Rect,
    ) {
        self.apply_result_with_done(
            cfg,
            request,
            result,
            active,
            panes,
            rect,
            request_done_occupant,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_result_with_done(
        &mut self,
        cfg: &thegn_core::config::Config,
        request: DrawerRequest,
        result: Result<DrawerLaunch, String>,
        active: (&Path, Option<&thegn_core::worktree::GitWorktreeIdentity>),
        panes: &mut Panes,
        rect: Rect,
        on_done: impl FnOnce(&DrawerRequest),
    ) {
        let (dir, active_identity) = active;
        on_done(&request);
        if request.scope == DrawerScope::Worktree
            && request.git_identity.as_ref() != active_identity
        {
            tracing::debug!(
                target: "thegn::drawer",
                occupant = %request.occupant_id,
                "dropped a drawer result for a different worktree instance"
            );
            return;
        }
        if request.generation != scope_generation(&request.scope_key) {
            tracing::debug!(
                target: "thegn::drawer",
                occupant = %request.occupant_id,
                requested = request.generation,
                "dropped a drawer launch result from before its worktree was forgotten"
            );
            return;
        }
        let key = DrawerPoolKey {
            scope_key: request.scope_key.clone(),
            occupant_id: request.occupant_id.clone(),
        };
        let prewarming = self.prewarming.remove(&key);
        let desired = desired_occupant(request.scope, &request.worktree);
        if desired.as_deref() != Some(request.occupant_id.as_str())
            && (!prewarming || desired.is_some())
        {
            return;
        }
        let launch = match result {
            Ok(launch) => launch,
            Err(error) => {
                thegn_core::msg::warn(&format!("drawer {}: {error}", request.occupant_id));
                // Only close the slot when it still wants this occupant: a
                // failed files prewarm must not clobber another selection.
                clear_desired_if(&request.scope_key, &request.occupant_id);
                if self
                    .visible
                    .as_ref()
                    .is_some_and(|visible| visible.key == key)
                {
                    self.visible = None;
                }
                self.reconcile(cfg, dir, panes, rect);
                return;
            }
        };
        let active = (request.scope != DrawerScope::Worktree
            || request.git_identity.as_ref() == active_identity)
            && Self::target(cfg, dir).is_some_and(|(_, active_key, _)| active_key == key);
        if active && self.visible.is_none() {
            if let Some(pane_id) = open_resolved(panes, launch, cfg, &request.worktree, rect) {
                self.visible = Some(VisibleDrawer {
                    key,
                    scope: request.scope,
                    worktree: request.worktree,
                    pane_id,
                });
            } else {
                thegn_core::msg::warn(&format!("drawer {} failed to spawn", request.occupant_id));
                set_desired_key(&request.scope_key, None);
                self.reconcile(cfg, dir, panes, rect);
            }
        } else if cfg.drawer.pool_limit > 0
            && !self.pool.contains_key(&key)
            && let Some(pane_id) = open_resolved(panes, launch, cfg, &request.worktree, rect)
        {
            self.pool
                .stash_key(key, pane_id, cfg.drawer.pool_limit, panes);
        }
    }

    /// Remove a drawer pane from the visible slot or pool and clear its
    /// persisted desired occupant. This is called when the PTY exits on its
    /// own, so a dead process cannot be resurrected on the next switch.
    pub(crate) fn on_exit(&mut self, pane_id: u32, panes: &mut Panes) {
        if let Some(key) = self.pool.key_for_id(pane_id) {
            self.pool.remove_id(pane_id);
            clear_desired_if(&key.scope_key, &key.occupant_id);
            panes.table.remove(&pane_id);
        }
        if self
            .visible
            .as_ref()
            .is_some_and(|visible| visible.pane_id == pane_id)
        {
            if let Some(visible) = self.visible.take() {
                clear_desired_if(&visible.key.scope_key, &visible.key.occupant_id);
            }
            panes.table.remove(&pane_id);
        }
    }

    /// Evict every in-memory trace of a closed worktree's drawer: the visible
    /// pane, hidden pool entries, prewarm markers and the remembered occupant.
    /// A worktree re-created at the same path must not inherit any of it.
    /// Also bumps the scope's lifecycle generation, so a cold launch still in
    /// flight for the old worktree is dropped by `apply_result`.
    /// Pure in-memory (no flags, no I/O); returns whether anything was removed.
    pub(crate) fn forget_worktree_panes(&mut self, dir: &Path, panes: &mut Panes) -> bool {
        let scope_key = drawer_scope_key(DrawerScope::Worktree, dir);
        bump_scope_generation(&scope_key);
        let mut removed = false;
        if self
            .visible
            .as_ref()
            .is_some_and(|v| v.scope == DrawerScope::Worktree && v.key.scope_key == scope_key)
            && let Some(visible) = self.visible.take()
        {
            panes.table.remove(&visible.pane_id);
            removed = true;
        }
        let keys: Vec<DrawerPoolKey> = self
            .pool
            .hidden
            .iter()
            .filter(|(k, _)| k.scope_key == scope_key)
            .map(|(k, _)| k.clone())
            .collect();
        for key in &keys {
            self.pool.remove_key(key, panes);
            removed = true;
        }
        let prewarming_before = self.prewarming.len();
        self.prewarming.retain(|k| k.scope_key != scope_key);
        removed |= self.prewarming.len() != prewarming_before;
        removed |= self.last.remove(&scope_key).is_some();
        removed
    }

    /// `forget_worktree_panes` plus persisting the closed desired state
    /// (off-loop). The global slot is never touched.
    pub(crate) fn forget_worktree(&mut self, dir: &Path, panes: &mut Panes) {
        self.forget_worktree_panes(dir, panes);
        set_desired_occupant(DrawerScope::Worktree, dir, None);
    }

    /// Drain the pending workspace-removal evictions (one atomic swap when
    /// idle; no wake source). Returns whether any worktree was evicted.
    pub(crate) fn drain_evictions(&mut self, panes: &mut Panes) -> bool {
        if !EVICTION_QUEUED.swap(false, std::sync::atomic::Ordering::Acquire) {
            return false;
        }
        let dirs = match PENDING_EVICTIONS.lock() {
            Ok(mut queue) => std::mem::take(&mut *queue),
            Err(_) => return false,
        };
        for dir in &dirs {
            self.forget_worktree(dir, panes);
        }
        !dirs.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::store::WorkspaceStore;

    const TEST_PANE_EVENT_CHANNEL_CAPACITY: usize = 256;

    /// Identity capture runs on the DB writer for every group of a session.
    /// With one git inspection per group, a repository with thousands of
    /// worktrees held the writer for minutes; the per-repository batch keeps
    /// `git worktree list` at a fixed count however many groups there are.
    #[cfg(unix)]
    #[test]
    fn group_identity_capture_spawns_git_per_repository_not_per_group() {
        // Spawn stats are attributed by thread name; a named thread keeps
        // sibling tests' git spawns out of the count.
        std::thread::Builder::new()
            .name("groupidprobe".into())
            .spawn(|| {
                crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
                group_identity_capture_spawn_probe();
            })
            .expect("spawn probe thread")
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    }

    #[cfg(unix)]
    #[expect(
        clippy::disallowed_methods,
        reason = "fixture Git subprocesses run only in this unit test"
    )]
    fn group_identity_capture_spawn_probe() {
        let temp = tempfile::tempdir().expect("temporary fixture directory");
        let root = std::fs::canonicalize(temp.path())
            .expect("canonical fixture directory")
            .join("repo");
        std::fs::create_dir_all(&root).expect("create repository directory");
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "fixture@example.test"],
            &["config", "user.name", "fixture"],
            &["config", "commit.gpgsign", "false"],
            &["commit", "--allow-empty", "-q", "-m", "init"],
        ] {
            let status = thegn_core::util::git_cmd(&root)
                .args(args)
                .status()
                .expect("git command");
            assert!(status.success(), "git {args:?} failed");
        }
        let db = thegn_core::db::Db::open_memory().expect("temporary database");
        let cfg = thegn_core::config::Config::default();
        let root_s = root.to_string_lossy().into_owned();
        let mut groups = Vec::new();
        // Spawns this thread made during one capture, by git subcommand.
        let capture = |groups: &mut Vec<crate::session::WorktreeGroup>| {
            drop(thegn_core::git_spawn_stats::take_window());
            capture_group_identities(&db, &cfg, groups);
            thegn_core::git_spawn_stats::take_window()
                .into_iter()
                .filter(|(_, thread, _, _)| thread == "groupidprobe")
                .map(|(_, _, sub, count)| (sub, count))
                .collect::<Vec<_>>()
        };
        let mut observed = Vec::new();
        for count in [2_usize, 12] {
            while groups.len() < count {
                let name = format!("feature-{}", groups.len());
                let worktree = temp.path().join(&name);
                let status = thegn_core::util::git_cmd(&root)
                    .args(["worktree", "add", "-q", "-b", &name])
                    .arg(&worktree)
                    .arg("HEAD")
                    .status()
                    .expect("create linked checkout");
                assert!(status.success());
                let worktree_s = worktree.to_string_lossy().into_owned();
                let tab = format!("repo/{name}");
                db.put_worktree(&tab, &root_s, &worktree_s, &name, None, None)
                    .expect("register fixture checkout");
                groups.push(crate::session::WorktreeGroup::new(
                    tab,
                    crate::session::GroupKind::Branch,
                    worktree_s,
                ));
            }
            let spawns = capture(&mut groups);
            assert!(
                groups.iter().all(|group| group.git_identity.is_some()),
                "every local registered group keeps a verified identity"
            );
            let worktree_lists: u64 = spawns
                .iter()
                .filter(|(sub, _)| sub == "worktree")
                .map(|(_, n)| n)
                .sum();
            let total: u64 = spawns.iter().map(|(_, n)| n).sum();
            observed.push((worktree_lists, total));
        }
        assert_eq!(observed[0].0, 2, "spawns per capture: {observed:?}");
        assert_eq!(
            observed[0], observed[1],
            "git spawns must not grow with the group count"
        );
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "fixture Git subprocesses run only in this unit test"
    )]
    fn registered_snapshot_is_carried_by_request_and_changes_on_replacement() {
        let temp = tempfile::tempdir().expect("temporary fixture directory");
        let root = temp.path().join("repo");
        let worktree = temp.path().join("checkout");
        std::fs::create_dir_all(&root).expect("create repository directory");
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "fixture@example.test"],
            &["config", "user.name", "fixture"],
            &["config", "commit.gpgsign", "false"],
            &["commit", "--allow-empty", "-q", "-m", "init"],
        ] {
            let status = thegn_core::util::git_cmd(&root)
                .args(args)
                .status()
                .expect("git command");
            assert!(status.success(), "git {args:?} failed");
        }
        let status = thegn_core::util::git_cmd(&root)
            .args(["worktree", "add", "-q", "-b", "feature"])
            .arg(&worktree)
            .arg("HEAD")
            .status()
            .expect("create linked checkout");
        assert!(status.success());

        let db = thegn_core::db::Db::open_memory().expect("temporary database");
        let root_s = root.to_string_lossy();
        let worktree_s = worktree.to_string_lossy();
        db.put_worktree(
            "repo/feature",
            root_s.as_ref(),
            worktree_s.as_ref(),
            "feature",
            None,
            None,
        )
        .expect("register fixture checkout");
        let cfg = thegn_core::config::Config::default();
        let captured = capture_registered_identity(&db, &cfg, "repo/feature", &root, &worktree)
            .expect("capture registered checkout");
        let alias = temp.path().join("checkout-alias");
        std::os::unix::fs::symlink(&worktree, &alias).expect("symlink alias");
        let alias_identity =
            thegn_core::worktree::inspect_registered(&root, &alias).expect("inspect symlink alias");
        assert_eq!(captured, alias_identity);

        let request = DrawerRequest::new(
            DrawerScope::Worktree,
            drawer_scope_key(DrawerScope::Worktree, &worktree),
            FILES_OCCUPANT_ID,
            &worktree,
            Some(captured.clone()),
        );
        assert_eq!(request.git_identity.as_ref(), Some(&captured));
        assert_eq!(
            request
                .git_identity
                .as_ref()
                .map(|identity| identity.registered_path().as_path()),
            Some(worktree.as_path())
        );
        let missing_identity = DrawerRequest::new(
            DrawerScope::Worktree,
            request.scope_key.clone(),
            FILES_OCCUPANT_ID,
            &worktree,
            None,
        );
        assert!(matches!(
            resolve_registry_launch(&cfg, &missing_identity),
            Err(error) if error.contains("worktree identity unavailable")
        ));
        let status = thegn_core::util::git_cmd(&root)
            .args(["worktree", "remove", "--force"])
            .arg(&worktree)
            .status()
            .expect("remove linked checkout");
        assert!(status.success());
        let status = thegn_core::util::git_cmd(&root)
            .args(["worktree", "add", "-q", "-B", "feature"])
            .arg(&worktree)
            .arg("HEAD")
            .status()
            .expect("recreate linked checkout");
        assert!(status.success());
        let replacement = capture_registered_identity(&db, &cfg, "repo/feature", &root, &worktree)
            .expect("capture replacement checkout");
        assert_ne!(captured.generation(), replacement.generation());
        assert_ne!(captured, replacement);

        // A result can finish after a checkout was replaced at the same path.
        // Even an error from that stale resolve must not clear the new
        // registration's desired drawer state.
        let _state = crate::testenv::IsolatedState::new();
        set_desired_occupant(DrawerScope::Worktree, &worktree, Some(FILES_OCCUPANT_ID));
        let stale = DrawerRequest::new(
            DrawerScope::Worktree,
            drawer_scope_key(DrawerScope::Worktree, &worktree),
            FILES_OCCUPANT_ID,
            &worktree,
            Some(captured),
        );
        let (mut panes, mut runtime) = forget_fixture();
        runtime.apply_result(
            &cfg,
            stale,
            Err("stale resolution".into()),
            (&worktree, Some(&replacement)),
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
        );
        assert_eq!(
            desired_occupant(DrawerScope::Worktree, &worktree).as_deref(),
            Some(FILES_OCCUPANT_ID),
            "a stale result must not mutate state for the replacement instance"
        );
        let stale_success = DrawerRequest::new(
            DrawerScope::Worktree,
            drawer_scope_key(DrawerScope::Worktree, &worktree),
            FILES_OCCUPANT_ID,
            &worktree,
            Some(alias_identity),
        );
        runtime.apply_result(
            &cfg,
            stale_success,
            Ok(DrawerLaunch::ShellFallback {
                cwd: worktree.clone(),
            }),
            (&worktree, Some(&replacement)),
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
        );
        assert!(
            runtime.visible.is_none(),
            "a stale successful result is dropped"
        );

        db.put_worktree(
            "repo/feature",
            root_s.as_ref(),
            worktree_s.as_ref(),
            "feature",
            Some("remote-placement"),
            None,
        )
        .expect("mark fixture row remote");
        assert!(capture_registered_identity(&db, &cfg, "repo/feature", &root, &worktree).is_none());
    }

    #[test]
    fn drawer_alias_spellings_share_one_pool_key_and_flag_state() {
        assert_eq!(
            DrawerPoolKey::worktree(Path::new("/tmp/wt"), FILES_OCCUPANT_ID),
            DrawerPoolKey::worktree(Path::new("/tmp/wt/"), FILES_OCCUPANT_ID)
        );
        let mut c = FlagCache::default();
        c.set_key(
            &drawer_scope_key(DrawerScope::Worktree, Path::new("/r/a")),
            Some(FILES_OCCUPANT_ID.into()),
        );
        let alias = drawer_scope_key(DrawerScope::Worktree, Path::new("/r/a/"));
        assert_eq!(c.occupant_for_key(&alias), Some("files".to_string()));
    }

    #[test]
    fn flag_cache_round_trips_and_defaults_closed() {
        let mut c = FlagCache::default();
        let a = Path::new("/tmp/wt-a");
        let b = Path::new("/tmp/wt-b");
        let a_key = drawer_scope_key(DrawerScope::Worktree, a);
        let b_key = drawer_scope_key(DrawerScope::Worktree, b);
        assert_eq!(
            c.occupant_for_key(&a_key),
            None,
            "unknown dirs default to closed"
        );
        c.set_key(&a_key, Some(FILES_OCCUPANT_ID.into()));
        assert_eq!(c.occupant_for_key(&a_key), Some(FILES_OCCUPANT_ID.into()));
        assert_eq!(c.occupant_for_key(&b_key), None, "flags are per-worktree");
        c.set_key(&a_key, None);
        assert_eq!(c.occupant_for_key(&a_key), None);
    }

    #[test]
    fn flag_cache_does_not_share_state_for_slug_colliding_worktrees() {
        let mut cache = FlagCache::default();
        let first = Path::new("/r/b-c");
        let second = Path::new("/r/b_c");
        let first_key = drawer_scope_key(DrawerScope::Worktree, first);
        let second_key = drawer_scope_key(DrawerScope::Worktree, second);

        cache.set_key(&first_key, Some(FILES_OCCUPANT_ID.into()));

        assert_eq!(cache.occupant_for_key(&first_key), Some("files".into()));
        assert_eq!(cache.occupant_for_key(&second_key), None);
    }

    #[test]
    fn flag_cache_loads_persisted_files() {
        let store = std::env::temp_dir().join(format!("tg-drawer-flags-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&store); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        std::fs::create_dir_all(&store).unwrap();
        let open = Path::new("/tmp/wt-open");
        let closed = Path::new("/tmp/wt-closed");
        std::fs::write(
            store.join(drawer_scope_key(DrawerScope::Worktree, open)),
            "true\n",
        )
        .unwrap();
        std::fs::write(
            store.join(drawer_scope_key(DrawerScope::Worktree, closed)),
            "false",
        )
        .unwrap();
        std::fs::write(store.join(GLOBAL_SCOPE_KEY), "tool:db").unwrap();

        let c = FlagCache::load_from(&store);
        assert_eq!(
            c.occupant_for_key(&drawer_scope_key(DrawerScope::Worktree, open)),
            Some(FILES_OCCUPANT_ID.into()),
            "whitespace-tolerant true"
        );
        assert_eq!(
            c.occupant_for_key(&drawer_scope_key(DrawerScope::Worktree, closed)),
            None
        );
        assert_eq!(
            c.occupant_for_key(&drawer_scope_key(
                DrawerScope::Worktree,
                Path::new("/tmp/wt-never")
            )),
            None,
            "missing file = closed"
        );

        let empty = FlagCache::load_from(&store.join("nope"));
        assert_eq!(
            empty.occupant_for_key(&drawer_scope_key(DrawerScope::Worktree, open)),
            None,
            "missing store dir = all closed"
        );
        let _ = std::fs::remove_dir_all(&store); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn flag_cache_ignores_symlinked_state_entries() {
        if !crate::platform::test_symlink_supported() {
            return;
        }

        let store =
            std::env::temp_dir().join(format!("tg-drawer-symlink-state-{}", std::process::id()));
        let outside = store.with_extension("outside");
        let _ = std::fs::remove_dir_all(&store);
        let _ = std::fs::remove_file(&outside);
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(&outside, "true").unwrap();
        crate::platform::test_symlink(&outside, &store.join("linked")).unwrap();

        let cache = FlagCache::load_from(&store);
        assert_eq!(cache.occupant_for_key("linked"), None);

        let _ = std::fs::remove_dir_all(&store); // best-effort: test scratch cleanup
        let _ = std::fs::remove_file(&outside);
    }

    #[test]
    fn state_cache_write_replaces_symlink_without_touching_target() {
        if !crate::platform::test_symlink_supported() {
            return;
        }

        let store =
            std::env::temp_dir().join(format!("tg-drawer-symlink-write-{}", std::process::id()));
        let outside = store.with_extension("outside");
        let _ = std::fs::remove_dir_all(&store);
        let _ = std::fs::remove_file(&outside);
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(&outside, "keep-me").unwrap();
        let state = store.join("state");
        crate::platform::test_symlink(&outside, &state).unwrap();

        crate::platform::write_state_file(&state, "tool:db");
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep-me");
        assert_eq!(std::fs::read_to_string(&state).unwrap(), "tool:db");

        let _ = std::fs::remove_dir_all(&store); // best-effort: test scratch cleanup
        let _ = std::fs::remove_file(&outside);
    }

    #[test]
    fn state_cache_write_rejects_symlinked_parent() {
        if !crate::platform::test_symlink_supported() {
            return;
        }

        let root =
            std::env::temp_dir().join(format!("tg-drawer-symlink-parent-{}", std::process::id()));
        let outside = root.with_extension("outside");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_file(&root);
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        crate::platform::test_symlink(&outside, &root).unwrap();

        crate::platform::write_state_file(&root.join("state"), "must-not-escape");
        assert!(!outside.join("state").exists());

        let _ = std::fs::remove_file(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn flag_cache_ignores_symlinked_store_directory() {
        if !crate::platform::test_symlink_supported() {
            return;
        }

        let store =
            std::env::temp_dir().join(format!("tg-drawer-symlink-store-{}", std::process::id()));
        let outside = store.with_extension("outside");
        let _ = std::fs::remove_dir_all(&store);
        let _ = std::fs::remove_file(&store);
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("linked"), "true").unwrap();
        crate::platform::test_symlink(&outside, &store).unwrap();

        let cache = FlagCache::load_from(&store);
        assert_eq!(cache.occupant_for_key("linked"), None);

        let _ = std::fs::remove_file(&store);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn global_selection_reuses_in_process_but_not_after_restart() {
        let store =
            std::env::temp_dir().join(format!("tg-drawer-global-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&store); // best-effort: test scratch cleanup
        std::fs::create_dir_all(&store).unwrap();

        let source = Path::new("/tmp/drawer-global-source");
        let destination = Path::new("/tmp/drawer-global-destination");
        let destination_key = drawer_scope_key(DrawerScope::Worktree, destination);
        let cfg = thegn_core::config::Config {
            tools: vec![
                thegn_core::config::NamedCommand {
                    backends: Vec::new(),
                    failover: Default::default(),
                    params: Default::default(),
                    name: "db".into(),
                    command: "psql".into(),
                    hints: Vec::new(),
                    provider: None,
                    harness: None,
                    model: None,
                    env: Default::default(),
                    permissions: Vec::new(),
                    resume: false,
                    route_via_proxy: false,
                    drawer_scope: Some(DrawerScope::Global),
                    drawer_cwd: None,
                },
                thegn_core::config::NamedCommand {
                    backends: Vec::new(),
                    failover: Default::default(),
                    params: Default::default(),
                    name: "local".into(),
                    command: "atac".into(),
                    hints: Vec::new(),
                    provider: None,
                    harness: None,
                    model: None,
                    env: Default::default(),
                    permissions: Vec::new(),
                    resume: false,
                    route_via_proxy: false,
                    drawer_scope: Some(DrawerScope::Worktree),
                    drawer_cwd: None,
                },
            ],
            ..Default::default()
        };
        let policy = DrawerPolicy::from_config(&cfg);
        std::fs::write(store.join(GLOBAL_SCOPE_KEY), "tool:db").unwrap();
        std::fs::write(store.join(&destination_key), "tool:local").unwrap();

        // A newly started process ignores the stale global slot but retains
        // the persisted worktree selection.
        let mut process = FlagCache::load_from(&store);
        assert_eq!(process.occupant_for_key(GLOBAL_SCOPE_KEY), None);
        assert_eq!(
            process.occupant_for_key(&destination_key),
            Some("tool:local".into())
        );

        // Selecting a global occupant updates the process-local slot. It is
        // available while switching worktrees, and an open destination
        // worktree occupant still takes precedence.
        process.set_key(GLOBAL_SCOPE_KEY, Some("tool:db".into()));
        assert_eq!(
            DrawerRuntime::target_from_cache(&mut process, source, &policy,),
            Some((
                DrawerScope::Global,
                DrawerPoolKey::global("tool:db"),
                "tool:db".into()
            ))
        );
        assert_eq!(
            DrawerRuntime::target_from_cache(&mut process, destination, &policy,),
            Some((
                DrawerScope::Worktree,
                DrawerPoolKey::worktree(destination, "tool:local"),
                "tool:local".into()
            ))
        );

        // A fresh cache is the next process boundary: global state is not
        // restored, while worktree persistence remains intact.
        let fresh = FlagCache::load_from(&store);
        assert_eq!(fresh.occupant_for_key(GLOBAL_SCOPE_KEY), None);
        assert_eq!(
            fresh.occupant_for_key(&destination_key),
            Some("tool:local".into())
        );
        let _ = std::fs::remove_dir_all(&store); // best-effort: test scratch cleanup
    }

    #[test]
    fn state_cache_decodes_legacy_flags_and_occupant_ids() {
        let store =
            std::env::temp_dir().join(format!("tg-drawer-occupants-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&store); // best-effort: test scratch cleanup
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("legacy-open"), "true").unwrap();
        std::fs::write(store.join("legacy-closed"), "false").unwrap();
        std::fs::write(store.join("tool"), "tool:db\n").unwrap();

        let cache = FlagCache::load_from(&store);
        assert_eq!(cache.occupant_for_key("legacy-open"), Some("files".into()));
        assert_eq!(cache.occupant_for_key("legacy-closed"), None);
        assert_eq!(cache.occupant_for_key("tool"), Some("tool:db".into()));
        let _ = std::fs::remove_dir_all(&store); // best-effort: test scratch cleanup
    }

    #[test]
    fn stale_cached_occupant_falls_back_to_files() {
        let mut cache = FlagCache::default();
        let dir = Path::new("/tmp/drawer-stale");
        let key = drawer_scope_key(DrawerScope::Worktree, dir);
        cache.set_key(&key, Some("tool:renamed".into()));

        let target = DrawerRuntime::target_from_cache(
            &mut cache,
            dir,
            &DrawerPolicy::from_config(&thegn_core::config::Config::default()),
        );
        assert_eq!(
            target,
            Some((
                DrawerScope::Worktree,
                DrawerPoolKey::worktree(dir, FILES_OCCUPANT_ID),
                FILES_OCCUPANT_ID.into(),
            ))
        );
        assert_eq!(cache.occupant_for_key(&key), Some(FILES_OCCUPANT_ID.into()));
    }

    #[test]
    fn pool_keys_isolate_occupants_and_global_scope() {
        let worktree = Path::new("/tmp/wt");
        let files = DrawerPoolKey::worktree(worktree, FILES_OCCUPANT_ID);
        let tool = DrawerPoolKey::worktree(worktree, "tool:db");
        let global = DrawerPoolKey::global("tool:db");
        assert_ne!(files, tool);
        assert_ne!(tool, global);

        let (tx, _rx) = tokio_mpsc::channel(TEST_PANE_EVENT_CHANNEL_CAPACITY);
        let mut panes = Panes::new(tx);
        let mut pool = DrawerPool::default();
        pool.stash_key(tool.clone(), 7, 3, &mut panes);
        assert!(pool.contains_key(&tool));
        assert!(!pool.contains_key(&global));
        assert_eq!(pool.take_key(&tool), Some(7));
    }

    fn forget_fixture() -> (Panes, DrawerRuntime) {
        let (tx, _rx) = tokio_mpsc::channel(TEST_PANE_EVENT_CHANNEL_CAPACITY);
        (Panes::new(tx), DrawerRuntime::default())
    }

    fn drawer_tool(name: &str, scope: DrawerScope) -> thegn_core::config::NamedCommand {
        thegn_core::config::NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: name.into(),
            command: "tool-command".into(),
            hints: Vec::new(),
            provider: None,
            harness: None,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            resume: false,
            route_via_proxy: false,
            drawer_scope: Some(scope),
            drawer_cwd: None,
        }
    }

    #[test]
    fn hiding_and_restoring_a_drawer_discards_its_partial_control_frame() {
        let (mut panes, mut runtime) = forget_fixture();
        let cfg = thegn_core::config::Config::default();
        let dir = Path::new("/tmp/drawer-carry-reset");
        let key = DrawerPoolKey::worktree(dir, FILES_OCCUPANT_ID);
        runtime.visible = Some(VisibleDrawer {
            key: key.clone(),
            scope: DrawerScope::Worktree,
            worktree: dir.to_path_buf(),
            pane_id: 73,
        });

        assert!(
            runtime
                .decode_control(73, &cfg, b"\x1b]5379;clo")
                .is_empty()
        );
        runtime.stash_visible(&cfg, &mut panes);
        runtime.show_target(
            &cfg,
            DrawerScope::Worktree,
            key,
            FILES_OCCUPANT_ID.to_string(),
            dir,
            None,
        );
        assert_eq!(
            runtime.visible.as_ref().map(|visible| visible.pane_id),
            Some(73)
        );
        assert!(runtime.decode_control(73, &cfg, b"se\x07").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn worktree_drawer_cwd_symlink_cannot_escape_the_worktree() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let worktree = temp.path().join("checkout");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(worktree.join("docs")).expect("create docs");
        std::fs::create_dir_all(&outside).expect("create outside");
        // A committed symlink inside the checkout points out of it.
        std::os::unix::fs::symlink(&outside, worktree.join("escape")).expect("symlink");
        let cfg = thegn_core::config::Config::default();
        let occupant = |cwd: &str| DrawerOccupant {
            id: "tool:logs".into(),
            name: "logs".into(),
            scope: Some(DrawerScope::Worktree),
            command: "tool-command".into(),
            drawer_cwd: Some(cwd.into()),
            env: Default::default(),
        };

        let escaped =
            resolve_tool_launch(&occupant("escape"), DrawerScope::Worktree, &worktree, &cfg);
        assert!(
            escaped
                .as_ref()
                .err()
                .is_some_and(|error| error.contains("outside the worktree")),
            "a symlinked drawer_cwd must not launch outside the worktree"
        );

        let inside = resolve_tool_launch(&occupant("docs"), DrawerScope::Worktree, &worktree, &cfg)
            .expect("a real subdirectory launches");
        assert!(
            matches!(inside, DrawerLaunch::Tool { ref cwd, .. } if cwd == &worktree.join("docs"))
        );
    }

    #[test]
    fn only_the_visible_files_occupant_can_send_drawer_control_commands() {
        let (_panes, mut runtime) = forget_fixture();
        let cfg = thegn_core::config::Config::default();
        let dir = Path::new("/tmp/drawer-control-occupant");
        let close = b"\x1b]5379;close\x07";

        // A configured tool occupant prints a forged control frame (e.g. a
        // log line it is tailing): the host must not act on it.
        runtime.visible = Some(VisibleDrawer {
            key: DrawerPoolKey::worktree(dir, "tool:logs"),
            scope: DrawerScope::Worktree,
            worktree: dir.to_path_buf(),
            pane_id: 81,
        });
        assert!(runtime.decode_control(81, &cfg, close).is_empty());
        // A split frame is not carried into a later files occupant either.
        assert!(
            runtime
                .decode_control(81, &cfg, b"\x1b]5379;clo")
                .is_empty()
        );

        runtime.visible = Some(VisibleDrawer {
            key: DrawerPoolKey::worktree(dir, FILES_OCCUPANT_ID),
            scope: DrawerScope::Worktree,
            worktree: dir.to_path_buf(),
            pane_id: 82,
        });
        assert!(runtime.decode_control(82, &cfg, b"se\x07").is_empty());
        // A pane that is not the visible drawer is never scanned.
        assert!(runtime.decode_control(81, &cfg, close).is_empty());
        // The files occupant keeps its control channel.
        assert_eq!(
            runtime.decode_control(82, &cfg, close),
            vec![thegn_core::file_manager::DrawerCmd::Close]
        );
    }

    #[test]
    fn workspace_removal_queue_evicts_only_the_requested_worktrees_on_drain() {
        let a = Path::new("/tmp/drawer-wsrm-a");
        let b = Path::new("/tmp/drawer-wsrm-b");
        let (mut panes, mut runtime) = forget_fixture();
        let a_files = DrawerPoolKey::worktree(a, FILES_OCCUPANT_ID);
        let b_files = DrawerPoolKey::worktree(b, FILES_OCCUPANT_ID);
        let global = DrawerPoolKey::global("tool:db");
        runtime.pool.stash_key(a_files.clone(), 11, 8, &mut panes);
        runtime.pool.stash_key(b_files.clone(), 13, 8, &mut panes);
        runtime.pool.stash_key(global.clone(), 14, 8, &mut panes);
        let a_scope = drawer_scope_key(DrawerScope::Worktree, a);
        runtime.remember(a_scope.clone(), "tool:db");

        let before = scope_generation(&a_scope);
        request_worktree_eviction(a);
        assert!(
            scope_generation(&a_scope) > before,
            "generation is bumped before any drain"
        );
        assert!(runtime.pool.contains_key(&a_files), "not evicted yet");

        assert!(runtime.drain_evictions(&mut panes));
        assert!(!runtime.pool.contains_key(&a_files));
        assert!(runtime.pool.contains_key(&b_files));
        assert!(runtime.pool.contains_key(&global));
        assert!(!runtime.last.contains_key(&a_scope));
        assert!(!runtime.drain_evictions(&mut panes), "queue is empty again");
    }

    #[test]
    fn forget_worktree_panes_evicts_only_the_closed_worktrees_state() {
        let a = Path::new("/tmp/drawer-forget-a");
        let b = Path::new("/tmp/drawer-forget-b");
        let (mut panes, mut runtime) = forget_fixture();
        let a_files = DrawerPoolKey::worktree(a, FILES_OCCUPANT_ID);
        let a_tool = DrawerPoolKey::worktree(a, "tool:db");
        let b_files = DrawerPoolKey::worktree(b, FILES_OCCUPANT_ID);
        let global = DrawerPoolKey::global("tool:db");
        runtime.pool.stash_key(a_files.clone(), 11, 8, &mut panes);
        runtime.pool.stash_key(a_tool.clone(), 12, 8, &mut panes);
        runtime.pool.stash_key(b_files.clone(), 13, 8, &mut panes);
        runtime.pool.stash_key(global.clone(), 14, 8, &mut panes);
        runtime
            .prewarming
            .insert(DrawerPoolKey::worktree(a, "tool:x"));
        let a_scope = drawer_scope_key(DrawerScope::Worktree, a);
        let b_scope = drawer_scope_key(DrawerScope::Worktree, b);
        runtime.remember(a_scope.clone(), "tool:db");
        runtime.remember(b_scope.clone(), "tool:db");
        runtime.remember(GLOBAL_SCOPE_KEY.to_string(), "tool:db");

        assert!(runtime.forget_worktree_panes(a, &mut panes));
        assert!(!runtime.pool.contains_key(&a_files));
        assert!(!runtime.pool.contains_key(&a_tool));
        assert!(runtime.pool.contains_key(&b_files));
        assert!(runtime.pool.contains_key(&global));
        assert!(runtime.prewarming.iter().all(|k| k.scope_key != a_scope));
        assert!(!runtime.last.contains_key(&a_scope));
        assert!(runtime.last.contains_key(&b_scope));
        assert!(runtime.last.contains_key(GLOBAL_SCOPE_KEY));
        assert!(
            !runtime.forget_worktree_panes(Path::new("/tmp/drawer-forget-unknown"), &mut panes)
        );
    }

    #[test]
    fn forget_worktree_panes_clears_a_visible_worktree_drawer_but_not_a_global_one() {
        let a = Path::new("/tmp/drawer-forget-a");
        let (mut panes, mut runtime) = forget_fixture();
        runtime.visible = Some(VisibleDrawer {
            key: DrawerPoolKey::worktree(a, FILES_OCCUPANT_ID),
            scope: DrawerScope::Worktree,
            worktree: a.to_path_buf(),
            pane_id: 21,
        });
        assert!(runtime.forget_worktree_panes(a, &mut panes));
        assert!(runtime.visible.is_none());

        runtime.visible = Some(VisibleDrawer {
            key: DrawerPoolKey::global("tool:db"),
            scope: DrawerScope::Global,
            worktree: a.to_path_buf(),
            pane_id: 22,
        });
        assert!(!runtime.forget_worktree_panes(a, &mut panes));
        assert!(runtime.visible.is_some());
    }

    #[test]
    fn forget_worktree_panes_spelling_aliases_share_one_key() {
        let (mut panes, mut runtime) = forget_fixture();
        let key = DrawerPoolKey::worktree(Path::new("/tmp/drawer-forget-c"), FILES_OCCUPANT_ID);
        runtime.pool.stash_key(key.clone(), 31, 8, &mut panes);
        assert!(runtime.forget_worktree_panes(Path::new("/tmp/drawer-forget-c/"), &mut panes));
        assert!(!runtime.pool.contains_key(&key));
    }

    #[test]
    fn generation_bumps_only_the_forgotten_worktrees_scope() {
        let a = Path::new("/tmp/drawer-gen-bump-a");
        let b = Path::new("/tmp/drawer-gen-bump-b");
        let a_key = drawer_scope_key(DrawerScope::Worktree, a);
        let b_key = drawer_scope_key(DrawerScope::Worktree, b);
        let (a_before, b_before, global_before) = (
            scope_generation(&a_key),
            scope_generation(&b_key),
            scope_generation(GLOBAL_SCOPE_KEY),
        );
        let (mut panes, mut runtime) = forget_fixture();
        runtime.forget_worktree_panes(a, &mut panes);
        runtime.forget_worktree_panes(a, &mut panes);
        assert_eq!(scope_generation(&a_key), a_before + 2);
        assert_eq!(scope_generation(&b_key), b_before);
        assert_eq!(scope_generation(GLOBAL_SCOPE_KEY), global_before);
    }

    #[test]
    fn generation_stamps_new_requests_and_alias_spellings_share_it() {
        let a = Path::new("/tmp/drawer-gen-stamp");
        let key = drawer_scope_key(DrawerScope::Worktree, a);
        let first = DrawerRequest::new(
            DrawerScope::Worktree,
            key.clone(),
            FILES_OCCUPANT_ID,
            a,
            None,
        );
        assert_eq!(first.generation, scope_generation(&key));
        let (mut panes, mut runtime) = forget_fixture();
        runtime.forget_worktree_panes(Path::new("/tmp/drawer-gen-stamp/"), &mut panes);
        let second = DrawerRequest::new(DrawerScope::Worktree, key, FILES_OCCUPANT_ID, a, None);
        assert!(second.generation > first.generation);
    }

    #[test]
    fn worktree_launch_without_captured_git_identity_is_refused() {
        let path = Path::new("/tmp/drawer-unverified-worktree");
        let request = DrawerRequest::new(
            DrawerScope::Worktree,
            drawer_scope_key(DrawerScope::Worktree, path),
            FILES_OCCUPANT_ID,
            path,
            None,
        );
        let result = resolve_registry_launch(&thegn_core::config::Config::default(), &request);
        assert!(matches!(
            result,
            Err(error) if error.contains("worktree identity unavailable")
        ));
    }

    #[test]
    fn generation_stale_launch_result_is_dropped_and_keeps_the_new_prewarm_marker() {
        let p = Path::new("/tmp/drawer-gen-stale");
        let key = DrawerPoolKey::worktree(p, FILES_OCCUPANT_ID);
        let (mut panes, mut runtime) = forget_fixture();
        let old = DrawerRequest::new(
            DrawerScope::Worktree,
            drawer_scope_key(DrawerScope::Worktree, p),
            FILES_OCCUPANT_ID,
            p,
            None,
        );
        runtime.forget_worktree_panes(p, &mut panes);
        runtime.prewarming.insert(key.clone());
        runtime.apply_result(
            &thegn_core::config::Config::default(),
            old,
            Err("boom".into()),
            (p, None),
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
        );
        assert!(runtime.prewarming.contains(&key));
        assert!(runtime.visible.is_none());
        assert!(!runtime.pool.contains_key(&key));
    }

    #[test]
    fn generation_current_request_is_not_dropped_by_the_check() {
        let p = Path::new("/tmp/drawer-gen-current");
        let r = DrawerRequest::new(
            DrawerScope::Worktree,
            drawer_scope_key(DrawerScope::Worktree, p),
            FILES_OCCUPANT_ID,
            p,
            None,
        );
        assert_eq!(r.generation, scope_generation(&r.scope_key));
        let key = DrawerPoolKey::worktree(p, FILES_OCCUPANT_ID);
        let (mut panes, mut runtime) = forget_fixture();
        runtime.prewarming.insert(key.clone());
        runtime.apply_result(
            &thegn_core::config::Config::default(),
            r,
            Err("boom".into()),
            (p, None),
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
        );
        // A current request is processed, not dropped: its prewarm marker is
        // consumed (the stale-result test above shows a dropped one keeps it).
        assert!(!runtime.prewarming.contains(&key));
    }

    #[test]
    fn failed_files_prewarm_keeps_a_different_desired_occupant() {
        let _state = crate::testenv::IsolatedState::new();
        let p = Path::new("/tmp/drawer-prewarm-fail-other");
        let scope_key = drawer_scope_key(DrawerScope::Worktree, p);
        // The user selected a configured tool for this worktree; its cold
        // launch is still in flight when an unrelated files prewarm fails.
        flags()
            .lock()
            .unwrap()
            .set_key(&scope_key, Some("tool:local".into()));
        let request =
            DrawerRequest::new(DrawerScope::Worktree, scope_key, FILES_OCCUPANT_ID, p, None);
        let (mut panes, mut runtime) = forget_fixture();
        runtime
            .prewarming
            .insert(DrawerPoolKey::worktree(p, FILES_OCCUPANT_ID));
        // `tool:local` must be a configured worktree tool: an unknown occupant
        // degrades to the built-in files drawer on reconcile.
        let cfg = thegn_core::config::Config {
            tools: vec![thegn_core::config::NamedCommand {
                backends: Vec::new(),
                failover: Default::default(),
                params: Default::default(),
                name: "local".into(),
                command: "atac".into(),
                hints: Vec::new(),
                provider: None,
                harness: None,
                model: None,
                env: Default::default(),
                permissions: Vec::new(),
                resume: false,
                route_via_proxy: false,
                drawer_scope: Some(DrawerScope::Worktree),
                drawer_cwd: None,
            }],
            ..Default::default()
        };
        runtime.apply_result(
            &cfg,
            request,
            Err("boom".into()),
            (p, None),
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
        );
        assert_eq!(
            desired_occupant(DrawerScope::Worktree, p),
            Some("tool:local".into()),
            "a failed files prewarm must not close the selected tool"
        );
    }

    #[test]
    fn failed_worktree_launch_restores_pooled_global_drawer() {
        let _state = crate::testenv::IsolatedState::new();
        let worktree = tempfile::tempdir().unwrap();
        let dir = worktree.path();
        let cfg = thegn_core::config::Config {
            tools: vec![
                thegn_core::config::NamedCommand {
                    backends: Vec::new(),
                    failover: Default::default(),
                    params: Default::default(),
                    name: "db".into(),
                    command: "psql".into(),
                    hints: Vec::new(),
                    provider: None,
                    harness: None,
                    model: None,
                    env: Default::default(),
                    permissions: Vec::new(),
                    resume: false,
                    route_via_proxy: false,
                    drawer_scope: Some(DrawerScope::Global),
                    drawer_cwd: None,
                },
                thegn_core::config::NamedCommand {
                    backends: Vec::new(),
                    failover: Default::default(),
                    params: Default::default(),
                    name: "local".into(),
                    command: "atac".into(),
                    hints: Vec::new(),
                    provider: None,
                    harness: None,
                    model: None,
                    env: Default::default(),
                    permissions: Vec::new(),
                    resume: false,
                    route_via_proxy: false,
                    drawer_scope: Some(DrawerScope::Worktree),
                    drawer_cwd: Some("missing-cwd".into()),
                },
            ],
            ..Default::default()
        };
        set_desired_occupant(DrawerScope::Global, dir, Some("tool:db"));
        let (mut panes, mut runtime) = forget_fixture();
        runtime.visible = Some(VisibleDrawer {
            key: DrawerPoolKey::global("tool:db"),
            scope: DrawerScope::Global,
            worktree: dir.to_path_buf(),
            pane_id: 41,
        });

        assert!(runtime.select(
            &cfg,
            DrawerScope::Worktree,
            "tool:local",
            dir,
            None,
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
        ));
        let request = DrawerRequest::new(
            DrawerScope::Worktree,
            drawer_scope_key(DrawerScope::Worktree, dir),
            "tool:local",
            dir,
            None,
        );
        let result = resolve_registry_launch(&cfg, &request);
        assert!(result.is_err(), "the configured drawer cwd is missing");
        runtime.apply_result(
            &cfg,
            request,
            result,
            (dir, None),
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
        );

        assert_eq!(
            runtime.visible.as_ref().map(|visible| &visible.key),
            Some(&DrawerPoolKey::global("tool:db")),
            "the pooled global occupant becomes visible after the worktree launch fails"
        );
    }

    #[test]
    fn active_worktree_selection_uses_configured_global_scope() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.tools.push(thegn_core::config::NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: "db".into(),
            command: "psql".into(),
            hints: Vec::new(),
            provider: None,
            harness: None,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            resume: false,
            route_via_proxy: false,
            drawer_scope: Some(DrawerScope::Global),
            drawer_cwd: None,
        });
        let policy = DrawerPolicy::from_config(&cfg);
        assert_eq!(
            DrawerRuntime::selection_scope(&policy, DrawerScope::Worktree, "tool:db"),
            Some(DrawerScope::Global)
        );
        assert_eq!(
            DrawerRuntime::selection_scope(&policy, DrawerScope::Worktree, FILES_OCCUPANT_ID),
            Some(DrawerScope::Worktree)
        );
    }

    #[test]
    fn files_prewarm_waits_for_a_verified_worktree_identity() {
        let (tx, _rx) = tokio_mpsc::channel(TEST_PANE_EVENT_CHANNEL_CAPACITY);
        let mut panes = Panes::new(tx);
        let mut runtime = DrawerRuntime::default();
        let dir = Path::new("/tmp/drawer-prewarm");
        runtime.prewarm_files(
            &thegn_core::config::Config::default(),
            dir,
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 10,
            },
        );
        assert!(runtime.prewarming.is_empty());
        assert!(runtime.pool.hidden.is_empty());
    }

    #[test]
    fn open_worktree_drawer_selection_survives_pending_identity_capture() {
        let (tx, _rx) = tokio_mpsc::channel(TEST_PANE_EVENT_CHANNEL_CAPACITY);
        let mut panes = Panes::new(tx);
        let mut runtime = DrawerRuntime::default();
        let cfg = thegn_core::config::Config::default();
        let dir = Path::new("/tmp/drawer-open-identity-pending");
        set_desired_occupant(DrawerScope::Worktree, dir, Some(FILES_OCCUPANT_ID));
        runtime.reconcile_with_identity(
            &cfg,
            dir,
            None,
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 10,
            },
        );
        assert_eq!(
            desired_occupant(DrawerScope::Worktree, dir).as_deref(),
            Some(FILES_OCCUPANT_ID)
        );
        assert!(runtime.visible.is_none());
        set_desired_occupant(DrawerScope::Worktree, dir, None);
    }

    #[test]
    fn contain_drawer_argv_wraps_scope_with_drawer_limits() {
        let cfg = thegn_core::config::Config::default();
        let argv = contain_drawer_argv(&cfg, vec!["fm".into()], true);

        assert_eq!(argv[0], "systemd-run");
        assert!(argv.contains(&"--user".to_string()));
        assert!(argv.contains(&"--scope".to_string()));
        assert!(argv.contains(&"--collect".to_string()));
        assert!(argv.contains(&"MemoryMax=2G".to_string()));
        assert!(argv.contains(&"MemorySwapMax=512M".to_string()));
        assert!(argv.contains(&"CPUQuota=200%".to_string()));
        // The wrapped command follows the `--` separator.
        let sep = argv.iter().position(|a| a == "--").unwrap();
        assert_eq!(&argv[sep + 1..], &["fm".to_string()]);
    }

    #[test]
    fn contain_drawer_argv_omits_empty_limits_and_can_disable() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.drawer.memory_swap_max.clear();
        cfg.drawer.cpu_quota.clear();
        let argv = contain_drawer_argv(&cfg, vec!["fm".into()], true);
        assert_eq!(argv[0], "systemd-run");
        assert!(argv.contains(&"MemoryMax=2G".to_string()));
        assert!(!argv.iter().any(|a| a.starts_with("MemorySwapMax=")));
        assert!(!argv.iter().any(|a| a.starts_with("CPUQuota=")));

        // Disabled, missing systemd-run, or an already-wrapped sandbox argv all
        // pass the command through untouched.
        cfg.drawer.contain = false;
        assert_eq!(
            contain_drawer_argv(&cfg, vec!["fm".into()], true),
            vec!["fm"]
        );
        cfg.drawer.contain = true;
        assert_eq!(
            contain_drawer_argv(&cfg, vec!["fm".into()], false),
            vec!["fm"]
        );
        let nested = vec!["systemd-run".to_string(), "--user".into(), "--pty".into()];
        assert_eq!(contain_drawer_argv(&cfg, nested.clone(), true), nested);
    }

    /// Vendor-isolation guard (`file-explorer` spec): the generic drawer module
    /// names no file-manager vendor — every vendor specific lives behind the
    /// `thegn_core::file_manager` seam. The search term is assembled at runtime
    /// so this test source stays vendor-free too (it `include_str!`s itself).
    #[test]
    fn generic_drawer_code_names_no_vendor_symbol() {
        let src = include_str!("drawer_state.rs");
        let vendor = concat!("ya", "zi");
        let n = src.to_ascii_lowercase().matches(vendor).count();
        assert_eq!(
            n, 0,
            "drawer_state.rs must not name the `{vendor}` vendor — move the \
             specific behind the file_manager seam"
        );
    }

    #[test]
    fn persist_order_skips_a_stale_write_that_runs_last() {
        let order = PersistOrder::default();
        let first = order.request("k");
        let second = order.request("k");
        let log = std::cell::RefCell::new(Vec::new());

        assert!(order.write_if_latest("k", second, || log.borrow_mut().push("open")));
        assert!(!order.write_if_latest("k", first, || log.borrow_mut().push("closed")));
        assert_eq!(*log.borrow(), ["open"]);
    }

    #[test]
    fn persist_order_keys_are_independent() {
        let order = PersistOrder::default();
        let a1 = order.request("a");
        let b1 = order.request("b");
        let a2 = order.request("a");
        let b2 = order.request("b");
        let log = std::cell::RefCell::new(Vec::new());

        assert!(order.write_if_latest("a", a2, || log.borrow_mut().push("a2")));
        assert!(!order.write_if_latest("a", a1, || log.borrow_mut().push("a1")));
        assert!(order.write_if_latest("b", b2, || log.borrow_mut().push("b2")));
        assert!(!order.write_if_latest("b", b1, || log.borrow_mut().push("b1")));
        assert_eq!(*log.borrow(), ["a2", "b2"]);
    }

    #[test]
    fn persist_order_writes_the_latest_even_after_an_earlier_write_ran() {
        let order = PersistOrder::default();
        let first = order.request("k");
        let log = std::cell::RefCell::new(Vec::new());

        assert!(order.write_if_latest("k", first, || log.borrow_mut().push("open")));
        let second = order.request("k");
        assert!(order.write_if_latest("k", second, || log.borrow_mut().push("closed")));
        assert_eq!(*log.borrow(), ["open", "closed"]);
    }

    #[test]
    fn persist_order_concurrent_writers_end_at_the_latest_value() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let file = dir.path().join("drawer-state");
        let order = PersistOrder::default();
        let sequences: Vec<u64> = (0..16).map(|_| order.request("k")).collect();

        std::thread::scope(|scope| {
            let mut writers = Vec::new();
            for index in (1..=16).rev() {
                let seq = sequences[index - 1];
                let order = &order;
                let file = &file;
                writers.push(scope.spawn(move || {
                    order.write_if_latest("k", seq, || {
                        crate::platform::write_state_file(file, &format!("v{index}"));
                    });
                }));
            }
            for writer in writers {
                writer.join().unwrap();
            }
        });

        assert_eq!(std::fs::read_to_string(file).unwrap(), "v16");
    }

    #[test]
    fn flag_cache_skips_oversized_state_files() {
        let store = tempfile::tempdir_in("/tmp").unwrap();
        let store = store.path();
        let small = drawer_scope_key(DrawerScope::Worktree, Path::new("/tmp/wt-small"));
        let huge = drawer_scope_key(DrawerScope::Worktree, Path::new("/tmp/wt-huge"));
        let long_name = "x".repeat(252);
        let long_id = format!("tool:{long_name}");
        let cfg = thegn_core::config::Config {
            tools: vec![drawer_tool(&long_name, DrawerScope::Worktree)],
            ..Default::default()
        };
        assert!(DrawerPolicy::from_config(&cfg).occupant(&long_id).is_some());
        std::fs::write(store.join(&small), &long_id).unwrap();
        let mut big = "tool:x".to_string();
        big.push_str(&" ".repeat(STATE_FILE_MAX_BYTES as usize * 4));
        std::fs::write(store.join(&huge), &big).unwrap();

        let cache = FlagCache::load_from(store);
        assert_eq!(cache.occupant_for_key(&small), Some(long_id));
        assert!(
            !cache.map.contains_key(&huge),
            "a file over the cap is skipped, not read whole"
        );
        assert_eq!(read_capped(&store.join(&huge), STATE_FILE_MAX_BYTES), None);
    }

    #[test]
    fn resolve_panic_becomes_an_error_result() {
        let dir = Path::new("/tmp/drawer-resolve-panic");
        let request = DrawerRequest::new(
            DrawerScope::Worktree,
            drawer_scope_key(DrawerScope::Worktree, dir),
            FILES_OCCUPANT_ID,
            dir,
            None,
        );
        let result = resolve_catching_panics(&request, |_| panic!("prepare() exploded"));
        let Err(error) = result else {
            panic!("a panicking resolve must yield an Err result");
        };
        assert!(error.contains("panicked"), "{error}");
        let ok = resolve_catching_panics(&request, |_| {
            Ok(DrawerLaunch::ShellFallback {
                cwd: request.worktree.clone(),
            })
        });
        assert!(matches!(ok, Ok(DrawerLaunch::ShellFallback { .. })));
    }

    #[tokio::test]
    async fn dispatched_resolve_panic_clears_dedupe_and_allows_retry() {
        let dir = Path::new("/tmp/drawer-dispatch-panic");
        let request = DrawerRequest::new(
            DrawerScope::Worktree,
            drawer_scope_key(DrawerScope::Worktree, dir),
            FILES_OCCUPANT_ID,
            dir,
            None,
        );
        let cfg = thegn_core::config::Config::default();
        set_desired_occupant(DrawerScope::Worktree, dir, Some(FILES_OCCUPANT_ID));
        let (tx, mut rx) = tokio_mpsc::unbounded_channel();
        let pending = Mutex::new(HashSet::new());
        assert!(
            REGISTRY_SPAWNER
                .set(RegistrySpawner {
                    tx: tx.clone(),
                    waker: None,
                    pending,
                })
                .is_ok()
        );
        let spawner = REGISTRY_SPAWNER.get().expect("test spawner installed");
        request_occupant_spawn_with(
            &cfg,
            request.clone(),
            &spawner.pending,
            tx.clone(),
            spawner.waker.clone(),
            |_, _| panic!("prepare() exploded"),
        );
        let (failed_request, result) = rx.recv().await.expect("panic result sent");
        assert!(result.is_err());

        let (mut panes, mut runtime) = forget_fixture();
        runtime.apply_result(
            &cfg,
            failed_request,
            result,
            (dir, None),
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 20,
            },
        );
        assert!(spawner.pending.lock().unwrap().is_empty());

        request_occupant_spawn_with(
            &cfg,
            request.clone(),
            &spawner.pending,
            tx,
            spawner.waker.clone(),
            |_, request| {
                Ok(DrawerLaunch::ShellFallback {
                    cwd: request.worktree.clone(),
                })
            },
        );
        let (_, retry_result) = rx.recv().await.expect("retry request accepted");
        assert!(retry_result.is_ok());
        request_done_occupant(&request);
        assert!(spawner.pending.lock().unwrap().is_empty());
        set_desired_occupant(DrawerScope::Worktree, dir, None);
    }

    #[test]
    fn stale_prewarm_error_does_not_clear_a_new_tool_selection() {
        let dir = Path::new("/tmp/drawer-prewarm-new-selection");
        let cfg = thegn_core::config::Config {
            tools: vec![drawer_tool("local", DrawerScope::Worktree)],
            ..Default::default()
        };
        set_desired_occupant(DrawerScope::Worktree, dir, Some("tool:local"));
        let request = DrawerRequest::new(
            DrawerScope::Worktree,
            drawer_scope_key(DrawerScope::Worktree, dir),
            FILES_OCCUPANT_ID,
            dir,
            None,
        );
        let key = DrawerPoolKey::worktree(dir, FILES_OCCUPANT_ID);
        let (mut panes, mut runtime) = forget_fixture();
        runtime.prewarming.insert(key.clone());
        runtime.apply_result(
            &cfg,
            request,
            Err("prewarm failed".into()),
            (dir, None),
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 20,
            },
        );

        assert_eq!(
            desired_occupant(DrawerScope::Worktree, dir).as_deref(),
            Some("tool:local")
        );
        assert!(!runtime.prewarming.contains(&key));
        set_desired_occupant(DrawerScope::Worktree, dir, None);
    }

    /// A verified Git identity for drawer tests that reveal pooled panes:
    /// worktree drawers stay hidden until startup identity capture lands.
    #[expect(
        clippy::disallowed_methods,
        reason = "fixture Git subprocesses run only in this unit test"
    )]
    fn fixture_git_identity() -> (tempfile::TempDir, thegn_core::worktree::GitWorktreeIdentity) {
        let temp = tempfile::tempdir().expect("temporary fixture directory");
        let root = temp.path().to_path_buf();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "fixture@example.test"],
            &["config", "user.name", "fixture"],
            &["config", "commit.gpgsign", "false"],
            &["commit", "--allow-empty", "-q", "-m", "init"],
        ] {
            let status = thegn_core::util::git_cmd(&root)
                .args(args)
                .status()
                .expect("git command");
            assert!(status.success(), "git {args:?} failed");
        }
        let identity = thegn_core::worktree::inspect_registered(&root, &root)
            .expect("inspect fixture checkout");
        (temp, identity)
    }

    #[test]
    fn toggling_remembers_the_occupant_reconciled_into_the_active_worktree() {
        let (_identity_repo, identity) = fixture_git_identity();
        let mut cfg = thegn_core::config::Config {
            tools: vec![drawer_tool("db", DrawerScope::Global)],
            ..Default::default()
        };
        // Keep both pooled panes (the fixture stashes them with limit 8): the
        // default limit of 1 evicts the pooled global tool when the worktree
        // switch stashes the visible files drawer.
        cfg.drawer.pool_limit = 8;
        let a = Path::new("/tmp/drawer-toggle-transition-a");
        let b = Path::new("/tmp/drawer-toggle-transition-b");
        set_desired_occupant(DrawerScope::Worktree, a, None);
        set_desired_occupant(DrawerScope::Worktree, b, None);
        set_desired_occupant(DrawerScope::Global, a, None);
        let (mut panes, mut runtime) = forget_fixture();
        runtime.pool.stash_key(
            DrawerPoolKey::worktree(a, FILES_OCCUPANT_ID),
            61,
            8,
            &mut panes,
        );
        runtime
            .pool
            .stash_key(DrawerPoolKey::global("tool:db"), 62, 8, &mut panes);

        assert!(runtime.select(
            &cfg,
            DrawerScope::Worktree,
            FILES_OCCUPANT_ID,
            a,
            Some(&identity),
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 20
            },
        ));
        assert_eq!(
            runtime.visible.as_ref().map(|v| v.key.occupant_id.as_str()),
            Some("files")
        );

        runtime.reconcile_with_identity(
            &cfg,
            b,
            Some(&identity),
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 20,
            },
        );
        assert!(runtime.select(
            &cfg,
            DrawerScope::Worktree,
            "tool:db",
            b,
            Some(&identity),
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 20
            },
        ));
        assert_eq!(
            runtime.visible.as_ref().map(|v| v.key.occupant_id.as_str()),
            Some("tool:db")
        );
        runtime.toggle(
            &cfg,
            DrawerScope::Worktree,
            b,
            Some(&identity),
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 20,
            },
        );
        assert!(runtime.visible.is_none());
        runtime.toggle(
            &cfg,
            DrawerScope::Worktree,
            b,
            Some(&identity),
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 20,
            },
        );
        assert_eq!(
            runtime.visible.as_ref().map(|v| v.key.occupant_id.as_str()),
            Some("tool:db")
        );
        runtime.toggle(
            &cfg,
            DrawerScope::Worktree,
            b,
            Some(&identity),
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 20,
            },
        );
        assert!(runtime.visible.is_none());

        runtime.reconcile_with_identity(
            &cfg,
            a,
            Some(&identity),
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 20,
            },
        );
        assert_eq!(
            runtime.visible.as_ref().map(|v| v.key.occupant_id.as_str()),
            Some("files")
        );
        runtime.toggle(
            &cfg,
            DrawerScope::Worktree,
            a,
            Some(&identity),
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 20,
            },
        );
        assert!(runtime.visible.is_none());
        runtime.toggle(
            &cfg,
            DrawerScope::Worktree,
            a,
            Some(&identity),
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 20,
            },
        );
        assert_eq!(
            runtime.visible.as_ref().map(|v| v.key.occupant_id.as_str()),
            Some("files")
        );

        set_desired_occupant(DrawerScope::Worktree, a, None);
        set_desired_occupant(DrawerScope::Worktree, b, None);
        set_desired_occupant(DrawerScope::Global, a, None);
    }

    #[test]
    fn reopening_skips_a_removed_global_occupant_and_uses_valid_worktree_choice() {
        let (_identity_repo, identity) = fixture_git_identity();
        let cfg = thegn_core::config::Config {
            tools: vec![drawer_tool("local", DrawerScope::Worktree)],
            ..Default::default()
        };
        let dir = Path::new("/tmp/drawer-toggle-removed-global");
        set_desired_occupant(DrawerScope::Worktree, dir, None);
        set_desired_occupant(DrawerScope::Global, dir, None);
        let (mut panes, mut runtime) = forget_fixture();
        runtime.remember(drawer_scope_key(DrawerScope::Worktree, dir), "tool:local");
        runtime.remember(GLOBAL_SCOPE_KEY.to_string(), "tool:removed");
        runtime.pool.stash_key(
            DrawerPoolKey::worktree(dir, "tool:local"),
            63,
            8,
            &mut panes,
        );

        runtime.toggle(
            &cfg,
            DrawerScope::Worktree,
            dir,
            Some(&identity),
            &mut panes,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 20,
            },
        );
        assert_eq!(
            runtime.visible.as_ref().map(|v| v.key.occupant_id.as_str()),
            Some("tool:local")
        );
        set_desired_occupant(DrawerScope::Worktree, dir, None);
    }
}
