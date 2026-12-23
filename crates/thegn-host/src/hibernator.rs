//! The hibernator: snapshot-then-destroy for claimed provider sandboxes whose
//! compute bills while it exists (commodity VPS; any env with `hibernate = on`).
//!
//! On the hydration cadence, [`tick`] gathers per-worktree candidates and asks
//! the pure `thegn_core::lifecycle::decide_hibernate`; at most one sandbox
//! hibernates per pass, on its own thread, under the same per-sandbox lock the
//! provisioner takes. The cycle (row states in `worktree_hibernations`):
//!
//! 1. `capturing` — intent row written, then the sandbox runs
//!    `syncstate::capture_script_staged` (bundle of unpushed commits +
//!    uncommitted patch + untracked tar, with a size/sha trailer) into a
//!    private, exclusive, random staging dir that is removed on every path —
//!    no artifact ever touches a predictable `/tmp` path. The host downloads each
//!    artifact, re-hashes it, sanity-checks the bundle, and writes everything
//!    into the `[lifecycle.snapshot]` store — manifest last.
//! 2. `destroying` — snapshot verified; the instance may now die. On destroy
//!    success → `hibernated`. A crash in this window is healed by the sweep
//!    (destroy is idempotent — the provider treats 404 as already-gone).
//! 3. `hibernated` — compute gone, state durable. The next open of the
//!    worktree re-provisions and overlays the snapshot (`SnapshotRestore`).
//!
//! Capture is a PRIMARY path: any failure aborts the cycle, deletes the row,
//! and KEEPS the VM (with a warning + a retry backoff). The reverse — destroy
//! without a verified snapshot — never happens.

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context;
use sha2::{Digest, Sha256};
use thegn_core::config::Config;
use thegn_core::config_env_tables::{SnapshotBackend, SnapshotStoreConfig};
use thegn_core::lifecycle::{HibernateCandidate, decide_hibernate};
use thegn_core::remote::GitLoc;
use thegn_core::snapshot_meta::{
    ArtifactMeta, SnapshotKey, SnapshotManifest, retention_prune_keeping,
};
use thegn_core::store::{HibernationRow, HibernationStore, PoolStore};
use thegn_core::syncstate;
use thegn_svc::snapshot::{SnapshotAlreadyExists, SnapshotStore};

use crate::agent::block_on_provider;

const TICK_INTERVAL: Duration = Duration::from_secs(60);
/// Whole-capture exec budget (bundle+diff+tar on the sandbox).
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(600);
/// Per-artifact download budget.
const READ_TIMEOUT: Duration = Duration::from_secs(300);
/// `[lifecycle] hibernate_retry_secs` as of the last `tick`, in seconds; `0`
/// until the first tick (then the config default applies).
static RETRY_SECS: AtomicU64 = AtomicU64::new(0);

/// After a failed cycle, leave the worktree alone this long before retrying.
fn failure_backoff() -> Duration {
    match RETRY_SECS.load(Ordering::Relaxed) {
        0 => thegn_core::config::LifecycleConfig::default().hibernate_retry(),
        secs => Duration::from_secs(secs),
    }
}
/// Age before a crashed-`capturing` row is discarded / a `destroying` row is
/// re-driven by the healing sweep.
const HEAL_AFTER_SECS: u64 = 10 * 60;
/// Prints the attached login-session count, or a sentinel when the image has no `who`.
const ATTACHED_SESSIONS_SCRIPT: &str =
    "if command -v who >/dev/null 2>&1; then who | wc -l; else echo TG-WHO-UNAVAILABLE; fi";

/// Per-worktree failure backoff (in-memory: a restart retries, which is fine —
/// the failure will just repeat its warning if it persists).
fn failures() -> &'static Mutex<HashMap<String, Instant>> {
    static R: std::sync::OnceLock<Mutex<HashMap<String, Instant>>> = std::sync::OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

fn record_failure(worktree: &str) {
    if let Ok(mut failures) = failures().lock() {
        failures.insert(worktree.to_string(), Instant::now());
    }
}

fn is_in_failure_backoff(worktree: &str) -> bool {
    failures()
        .lock()
        .ok()
        .and_then(|failures| {
            failures
                .get(worktree)
                .map(|at| at.elapsed() < failure_backoff())
        })
        .unwrap_or(false)
}

fn healable_destroying_row(rows: Vec<HibernationRow>, now: i64) -> Option<HibernationRow> {
    // Keep the full diagnostic sweep even if an eligible row appears early.
    // The DB returns newest-first, while recovery historically chose the
    // oldest eligible row after examining every timestamp.
    for row in &rows {
        if thegn_core::time_policy::age_seconds(now, row.updated_at).is_none() {
            tracing::warn!(
                target: "thegn::hibernate",
                worktree = %row.worktree_path,
                "quarantined hibernation state with invalid/future update time; reconcile state; no destructive recovery attempted"
            );
        }
    }
    rows.into_iter()
        .filter(|row| {
            row.state == "destroying"
                && thegn_core::time_policy::age_seconds(now, row.updated_at)
                    .is_some_and(|age| age >= HEAL_AFTER_SECS)
                && !is_in_failure_backoff(&row.worktree_path)
        })
        .min_by_key(|row| row.updated_at)
}

/// One hibernation cycle at a time, process-wide.
static IN_FLIGHT: AtomicBool = AtomicBool::new(false);

enum SchedulingDecision {
    FinishDestroy(HibernationRow),
    Hibernate(String),
    None,
}

fn scheduling_decision(
    rows: Vec<HibernationRow>,
    now: i64,
    has_hibernate_enabled_env: bool,
    candidates: &[HibernateCandidate],
) -> SchedulingDecision {
    if let Some(row) = healable_destroying_row(rows, now) {
        return SchedulingDecision::FinishDestroy(row);
    }
    if !has_hibernate_enabled_env {
        return SchedulingDecision::None;
    }
    decide_hibernate(candidates)
        .into_iter()
        .next()
        .map(SchedulingDecision::Hibernate)
        .unwrap_or(SchedulingDecision::None)
}

/// Sidebar cache of worktrees currently in a hibernation cycle (any row
/// state). Refreshed on the hydration cadence; read at render time (a mutex
/// lookup — never DB I/O on the render path).
fn hibernated_cache() -> &'static Mutex<std::collections::BTreeSet<String>> {
    static R: std::sync::OnceLock<Mutex<std::collections::BTreeSet<String>>> =
        std::sync::OnceLock::new();
    R.get_or_init(|| Mutex::new(std::collections::BTreeSet::new()))
}

/// Refresh the render cache from the DB; returns the set for `SidebarStatus`
/// (whose equality diff drives the repaint when the set changes).
pub(crate) fn refresh_hibernated(db: &thegn_core::db::Db) -> std::collections::BTreeSet<String> {
    refresh_hibernated_from(db.hibernations())
}

fn refresh_hibernated_from(
    read: anyhow::Result<Vec<HibernationRow>>,
) -> std::collections::BTreeSet<String> {
    let rows = match read {
        Ok(rows) => rows,
        Err(error) => {
            tracing::debug!(
                target: "thegn::hibernate",
                error = %format!("{error:#}"),
                "keeping cached hibernation state because the database read failed"
            );
            return hibernated_cache()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
        }
    };
    let set: std::collections::BTreeSet<String> =
        rows.into_iter().map(|row| row.worktree_path).collect();
    if let Ok(mut cache) = hibernated_cache().lock() {
        *cache = set.clone();
    }
    set
}

/// Whether `worktree` is mid-hibernation-cycle (render-time lookup).
pub(crate) fn is_hibernated(worktree: &str) -> bool {
    hibernated_cache()
        .lock()
        .map(|c| c.contains(worktree))
        .unwrap_or(false)
}

/// The v2 snapshot authority binds the controller database and canonical paths.
fn snapshot_key(
    db: &thegn_core::db::Db,
    repo_root: &Path,
    worktree: &str,
    env: &str,
) -> anyhow::Result<SnapshotKey> {
    let controller = db
        .file_path()
        .ok_or_else(|| {
            anyhow::anyhow!("snapshot authority requires a file-backed controller database")
        })?
        .canonicalize()
        .context("canonicalize controller database path")?;
    let repo_identity = repo_root
        .canonicalize()
        .context("canonicalize snapshot repository path")?;
    let worktree_identity = Path::new(worktree)
        .canonicalize()
        .context("canonicalize snapshot worktree path")?;
    Ok(SnapshotKey {
        repo_slug: path_authority(&repo_identity),
        worktree_slug: path_authority(&worktree_identity),
        env: format!("{env}\0{}", path_authority(&controller)),
    })
}

fn path_authority(path: &Path) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        encode_authority(path.as_os_str().as_bytes())
    }
    #[cfg(not(unix))]
    {
        encode_authority(path.to_string_lossy().as_bytes())
    }
}

fn encode_authority(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2 + 5);
    encoded.push_str("path-");
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

/// Open the configured snapshot store with the host secret chain.
pub(crate) fn open_store(cfg: &SnapshotStoreConfig) -> anyhow::Result<Box<dyn SnapshotStore>> {
    thegn_svc::snapshot::open_store(cfg, &crate::secret::resolve_ref_for)
}

/// Throttled entry, called from the hydration thread next to the reapers.
/// Cheap when nothing is eligible; the actual cycle runs on its own thread.
pub fn tick(session: &crate::session::Session, cfg: &Config) {
    RETRY_SECS.store(cfg.lifecycle.hibernate_retry().as_secs(), Ordering::Relaxed);
    let has_hibernate_enabled_env = cfg.env.values().any(|e| e.provider.hibernate_enabled());
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    {
        let mut last = LAST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if last.is_some_and(|t| t.elapsed() < TICK_INTERVAL) {
            return;
        }
        *last = Some(Instant::now());
    }
    if IN_FLIGHT.load(Ordering::SeqCst) {
        return;
    }
    let Ok(db) = thegn_core::db::Db::open() else {
        return;
    };

    // Healing sweep for rows a crash left mid-cycle (cheap DB reads; any
    // provider work happens in the spawned cycle below).
    let now = thegn_core::util::now();
    let rows = db.hibernations().unwrap_or_default();
    for row in &rows {
        // Crashed mid-capture: the VM is alive and the snapshot never
        // verified — drop the row so a later pass recaptures fresh.
        if row.state == "capturing"
            && thegn_core::time_policy::age_seconds(now, row.updated_at)
                .is_some_and(|age| age >= HEAL_AFTER_SECS)
        {
            tracing::warn!(
                target: "thegn::hibernate",
                worktree = %row.worktree_path,
                "discarding stale mid-capture hibernation intent (crash?)"
            );
            let _ = db.delete_hibernation(&row.worktree_path); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
        }
    }
    // Recovery is independent of whether any current environment can start a
    // new hibernation. Check only after stale persisted rows have been swept.
    if !has_hibernate_enabled_env {
        match scheduling_decision(rows, now, false, &[]) {
            SchedulingDecision::FinishDestroy(row) => {
                spawn_cycle(cfg.clone(), Cycle::FinishDestroy(row));
            }
            SchedulingDecision::Hibernate(_) | SchedulingDecision::None => {}
        }
        return;
    }

    let states = thegn_core::activity::read_states();
    let active_path: Option<String> = session.active_group().map(|g| g.path.clone());
    let mut cands: Vec<HibernateCandidate> = Vec::new();
    let mut envs: HashMap<String, String> = HashMap::new();
    let mut seen = std::collections::HashSet::new();
    for g in &session.worktrees {
        if g.path.is_empty() || !seen.insert(g.path.clone()) {
            continue;
        }
        let loc = GitLoc::for_worktree(Path::new(&g.path));
        if !loc.is_remote() {
            continue;
        }
        let env_name = match hibernate_selection(
            &g.path,
            crate::lifecycle::pool_context(&db, cfg, &g.path, &loc),
        ) {
            Some(env_name) => env_name,
            None => continue,
        };
        let Some(env) = cfg.env.get(&env_name) else {
            continue;
        };
        let enabled = env.provider.hibernate_enabled();
        let after = env
            .provider
            .hibernate_idle(cfg.lifecycle.hibernate_after_secs);
        let busy = states.get(&g.name).map(|s| s == "active").unwrap_or(false);
        let in_backoff = is_in_failure_backoff(&g.path);
        let Some(already_hibernated) = hibernated_state(&g.path, db.hibernation_for(&g.path))
        else {
            continue;
        };
        envs.insert(g.path.clone(), env_name);
        cands.push(HibernateCandidate {
            worktree: g.path.clone(),
            is_active: active_path.as_deref() == Some(g.path.as_str()),
            // No host-side pane registry reaches this thread; attached
            // interactive shells are caught by the sandbox-side `who`
            // preflight in the cycle instead.
            has_pane: false,
            busy,
            idle_secs: crate::lifecycle::idle_secs(&g.path).unwrap_or(0),
            hibernate_enabled: enabled && !in_backoff,
            after_secs: after,
            already_hibernated,
        });
    }
    match scheduling_decision(rows, now, true, &cands) {
        SchedulingDecision::FinishDestroy(row) => {
            spawn_cycle(cfg.clone(), Cycle::FinishDestroy(row));
        }
        SchedulingDecision::Hibernate(worktree) => {
            let env_name = envs.remove(&worktree).unwrap_or_default();
            spawn_cycle(cfg.clone(), Cycle::Hibernate { worktree, env_name });
        }
        SchedulingDecision::None => {}
    }
}

fn hibernated_state(worktree: &str, read: anyhow::Result<Option<HibernationRow>>) -> Option<bool> {
    match read {
        Ok(row) => Some(row.is_some()),
        Err(error) => {
            tracing::warn!(target: "thegn::lifecycle", worktree = %worktree, error = %format!("{error:#}"), "hibernation skipped: hibernation record could not be read");
            None
        }
    }
}

fn hibernate_selection(
    worktree: &str,
    context: anyhow::Result<(std::path::PathBuf, String, String)>,
) -> Option<String> {
    match context {
        Ok((_, _, env_name)) => Some(env_name),
        Err(error) => {
            tracing::warn!(target: "thegn::lifecycle", worktree = %worktree, error = %format!("{error:#}"), "hibernation skipped: environment selection could not be read");
            None
        }
    }
}

enum Cycle {
    Hibernate { worktree: String, env_name: String },
    FinishDestroy(HibernationRow),
}

fn note_cycle_failure(worktree: &str, backend: SnapshotBackend, error: &anyhow::Error) -> String {
    let collision = error.downcast_ref::<SnapshotAlreadyExists>().is_some();
    let warning = match (collision, backend) {
        // `conditional_create` only exists for S3: a store that rejects
        // `If-None-Match` can surface as a spurious conflict.
        (true, SnapshotBackend::S3) => format!(
            "hibernate {worktree}: {error}; the sandbox is kept (snapshot object already exists; if this store rejects conditional writes set [lifecycle.snapshot] conditional_create = false)"
        ),
        (true, SnapshotBackend::Local) => format!(
            "hibernate {worktree}: {error}; the sandbox is kept (snapshot object already exists in the local snapshot directory; will retry later with a new generation)"
        ),
        (false, _) => {
            format!("hibernate {worktree}: {error}; the sandbox is kept (will retry later)")
        }
    };
    record_failure(worktree);
    warning
}

fn note_finish_destroy_failure(worktree: &str, warning: String) {
    record_failure(worktree);
    thegn_core::msg::warn(&warning);
}

/// Holds the process-wide `IN_FLIGHT` claim; dropping it releases the claim,
/// so a cycle that panics (or a thread that fails to spawn) cannot leave
/// hibernation disabled for the rest of the process.
struct InFlight;

impl InFlight {
    fn claim() -> Option<Self> {
        IN_FLIGHT
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        IN_FLIGHT.store(false, Ordering::SeqCst);
    }
}

fn spawn_cycle(cfg: Config, cycle: Cycle) {
    let Some(claim) = InFlight::claim() else {
        return;
    };
    let spawned = thegn_core::thread_name::try_spawn_named("thegn-hibernate", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background); // Background: idle hibernation housekeeping.
        let _claim = claim;
        match cycle {
            Cycle::Hibernate { worktree, env_name } => {
                if let Err(e) = hibernate_one(&cfg, &worktree, &env_name) {
                    thegn_core::msg::warn(&note_cycle_failure(
                        &worktree,
                        cfg.lifecycle.snapshot.backend,
                        &e,
                    ));
                    // The intent row must not outlive a failed capture: the VM
                    // is alive and the snapshot is not trustworthy.
                    if let Ok(db) = thegn_core::db::Db::open()
                        && db
                            .hibernation_for(&worktree)
                            .ok()
                            .flatten()
                            .is_some_and(|r| r.state == "capturing")
                    {
                        let _ = db.delete_hibernation(&worktree); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                    }
                }
            }
            Cycle::FinishDestroy(row) => finish_destroy(&cfg, &row),
        }
    });
    // A refused spawn drops the closure, and with it the claim.
    if let Err(error) = spawned {
        tracing::warn!(target: "thegn::hibernate", %error, "hibernation pass skipped: could not start its thread");
    }
}

/// Complete a `destroying` row: the snapshot already verified, only the
/// instance teardown is outstanding. Destroy is idempotent (404 = gone).
fn finish_destroy(cfg: &Config, row: &HibernationRow) {
    let Some(env) = cfg.env.get(&row.env_name) else {
        note_finish_destroy_failure(
            &row.worktree_path,
            format!(
                "hibernate: cannot finish destroying {} for {}: env {} is no longer configured; will retry after backoff",
                row.sandbox_name, row.worktree_path, row.env_name
            ),
        );
        return;
    };
    let Some(provider) = crate::agent::provider_for_named(&env.provider, &row.sandbox_name) else {
        note_finish_destroy_failure(
            &row.worktree_path,
            format!(
                "hibernate: cannot finish destroying {} for {}: provider is not configured or credentials are unavailable; will retry after backoff",
                row.sandbox_name, row.worktree_path
            ),
        );
        return;
    };
    if let Err(error) = crate::remote_enqueue_auth::revoke_for_sandbox(
        &env.provider,
        &row.sandbox_name,
        Some(&row.worktree_path),
    ) {
        note_finish_destroy_failure(
            &row.worktree_path,
            format!(
                "hibernate: refusing to destroy {} because route-to-host credential revocation failed: {error:#}; will retry after backoff",
                row.sandbox_name
            ),
        );
        return;
    }
    match block_on_provider(|| async { provider.destroy(&row.sandbox_name).await }) {
        Ok(()) => {
            if let Ok(mut failures) = failures().lock() {
                failures.remove(&row.worktree_path);
            }
            if let Ok(db) = thegn_core::db::Db::open() {
                let _ = db.set_hibernation_state(&row.worktree_path, "hibernated", None); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                // best-effort: a claimed spare's pool row must not linger.
                let _ = db.delete_pool_spare(&row.sandbox_name);
            }
            match GitLoc::for_worktree_op(
                Path::new(&row.worktree_path),
                "hibernation bridge-key drop",
            ) {
                Ok(loc) => {
                    if let Some(key) = thegn_svc::bridge::bridge_key(&loc) {
                        thegn_svc::bridge::drop_key(&key);
                    }
                }
                Err(error) => thegn_core::msg::warn(&format!(
                    "{error}; the sandbox's bridge key was not dropped"
                )),
            }
            thegn_core::msg::info(&format!(
                "hibernated {}: compute destroyed, state snapshotted ({})",
                row.worktree_path, row.snapshot_id
            ));
        }
        Err(e) => note_finish_destroy_failure(
            &row.worktree_path,
            format!(
                "hibernate: destroy {} failed: {e}; will retry after backoff",
                row.sandbox_name
            ),
        ),
    }
}

/// One full hibernation cycle for `worktree`. Every error KEEPS the VM.
fn hibernate_one(cfg: &Config, worktree: &str, env_name: &str) -> anyhow::Result<()> {
    let env = cfg
        .env
        .get(env_name)
        .ok_or_else(|| anyhow::anyhow!("env {env_name} not configured"))?;
    let name = crate::agent::provider_sandbox_name(cfg, worktree, env_name)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("no sandbox name resolved"))?;

    // Same lock the provisioner takes: never capture under a provision, and
    // never provision under a capture.
    let _guard = crate::provision_gate::sandbox_lock(&name);

    // Re-check the volatile gates now that we hold the lock (the decision ran
    // up to a minute ago).
    if crate::lifecycle::idle_secs(worktree).unwrap_or(0)
        < env
            .provider
            .hibernate_idle(cfg.lifecycle.hibernate_after_secs)
    {
        return Ok(()); // woke up in the meantime — not an error
    }

    let provider = crate::agent::provider_for_named(&env.provider, &name)
        .ok_or_else(|| anyhow::anyhow!("provider unavailable (token unset?)"))?;
    if !provider.caps().files {
        anyhow::bail!("provider has no file API; capture impossible");
    }

    if sleeps(thegn_core::config::EnvProviderKind::of(
        &env.provider.provider,
    )) {
        let state = block_on_provider(|| async { provider.inventory().await })
            .ok()
            .and_then(|r| listed_state(&r, &name));
        if !listed_awake(state.as_deref()) {
            tracing::debug!(
                target: "thegn::hibernate",
                worktree,
                sandbox = %name,
                ?state,
                "hibernation skipped: the listing does not show the sandbox awake; a background pass never wakes a sandbox to decide"
            );
            return Ok(());
        }
    }

    // Sandbox-side pane guard: an attached interactive shell (an ssh pts
    // session on a VPS) means someone may be mid-something — skip quietly.
    // An unknown count fails the cycle, so the caller keeps the sandbox,
    // warns and backs off instead of treating uncertainty as an empty sandbox.
    // (`who` misses exotic attach paths; VPS panes are ssh and do show up.)
    let who = exec_capture(
        &provider,
        &name,
        ATTACHED_SESSIONS_SCRIPT,
        Duration::from_secs(30),
    )?;
    match attached_sessions(&who) {
        Ok(0) => {}
        Ok(_) => return Ok(()),
        Err(why) => {
            anyhow::bail!("cannot tell whether a shell is attached ({why}); hibernation skipped")
        }
    }

    let db = thegn_core::db::Db::open()?;
    let loc =
        GitLoc::for_worktree_op(Path::new(worktree), "hibernate").map_err(anyhow::Error::msg)?;
    let (repo_root, _repo, _env) = crate::lifecycle::pool_context(&db, cfg, worktree, &loc)?;
    let key = snapshot_key(&db, &repo_root, worktree, env_name)?;
    let store = open_store(&cfg.lifecycle.snapshot)?;

    // Intent row BEFORE any capture work (the crash-healing anchor).
    db.put_hibernation(&HibernationRow {
        worktree_path: worktree.to_string(),
        repo_path: repo_root.to_string_lossy().into_owned(),
        env_name: env_name.to_string(),
        sandbox_name: name.clone(),
        snapshot_id: String::new(),
        head: String::new(),
        state: "capturing".into(),
        created_at: 0,
        updated_at: 0,
    })?;

    let workdir = crate::provider_workdir::resolve(&env.provider, &name);
    let manifest = capture_to_store(
        &provider,
        &name,
        &workdir,
        &key,
        store.as_ref(),
        &cfg.lifecycle.snapshot,
    )?;

    // Snapshot verified — the instance may now die.
    let mut row = db
        .hibernation_for(worktree)?
        .ok_or_else(|| anyhow::anyhow!("hibernation row vanished mid-cycle"))?;
    row.snapshot_id = manifest.id.clone();
    row.head = manifest.head.clone();
    row.state = "destroying".into();
    db.put_hibernation(&row)?;
    finish_destroy(cfg, &row);
    Ok(())
}

/// Provider kinds whose exec wakes a sleeping sandbox.
fn sleeps(kind: thegn_core::config::EnvProviderKind) -> bool {
    matches!(
        kind,
        thegn_core::config::EnvProviderKind::Sprites
            | thegn_core::config::EnvProviderKind::Fly
            | thegn_core::config::EnvProviderKind::Machine0
    )
}

/// A listed state that is awake (`running`, `started`, `active`; trimmed, ASCII case-insensitive).
fn listed_awake(state: Option<&str>) -> bool {
    state.is_some_and(|state| {
        matches!(
            state.trim().to_ascii_lowercase().as_str(),
            "running" | "started" | "active"
        )
    })
}

fn listed_state(report: &thegn_svc::provider::InventoryReport, id: &str) -> Option<String> {
    let matches =
        |info: &thegn_svc::provider::SandboxInfo| info.id == id || info.name.as_deref() == Some(id);
    match report {
        thegn_svc::provider::InventoryReport::Complete(rows)
        | thegn_svc::provider::InventoryReport::Partial { rows, .. } => rows
            .iter()
            .find(|info| matches(info))
            .and_then(|info| info.state.clone()),
    }
}

/// Attached interactive sessions from [`ATTACHED_SESSIONS_SCRIPT`]'s output:
/// the last non-empty line must be a decimal count. `Err` names why the count
/// is unknown (no `who` in the sandbox, no output, or an unrecognised line).
fn attached_sessions(output: &str) -> Result<u64, String> {
    let Some(line) = output.lines().map(str::trim).rfind(|line| !line.is_empty()) else {
        return Err("the attached-session check printed nothing".into());
    };

    if line == "TG-WHO-UNAVAILABLE" {
        return Err("`who` is not available in the sandbox".into());
    }

    line.parse::<u64>()
        .map_err(|_| format!("unrecognised attached-session count {line:?}"))
}

/// The snapshot a re-provision must overlay, from an already-performed record
/// read. An unreadable record is an error when hibernation is on for the env
/// (provisioning a fresh clone would hide the user's snapshot), and "nothing
/// to restore" (with a warning) when it is off.
fn restore_snapshot_id(
    worktree: &str,
    hibernation_enabled: bool,
    read: anyhow::Result<Option<HibernationRow>>,
) -> anyhow::Result<Option<String>> {
    match read {
        Ok(Some(row)) if row.state != "capturing" && !row.snapshot_id.is_empty() => {
            Ok(Some(row.snapshot_id))
        }
        Ok(_) => Ok(None),
        Err(error) if hibernation_enabled => Err(error.context(format!(
            "cannot read the hibernation record for {worktree}; refusing to provision a fresh sandbox that would hide its snapshot (retry once the state DB is readable)"
        ))),
        Err(error) => {
            tracing::warn!(target: "thegn::hibernate", worktree = %worktree, error = %format!("{error:#}"), "hibernation record unreadable; hibernation is off for this env, provisioning without a restore");
            Ok(None)
        }
    }
}

/// Read the snapshot id the provision plan should overlay. `capturing` rows
/// are not restorable (their snapshot never verified). An unreadable record
/// is an error while hibernation is enabled for this environment.
pub(crate) fn begin_restore(
    worktree: &str,
    hibernation_enabled: bool,
) -> anyhow::Result<Option<String>> {
    let db = thegn_core::db::Db::open();
    let read = match &db {
        Ok(db) => db.hibernation_for(worktree),
        Err(error) => Err(anyhow::anyhow!("open the state DB: {error:#}")),
    };
    restore_snapshot_id(worktree, hibernation_enabled, read)
}

/// Mark a worktree as restoring once its restore plan is actually being built.
/// This is a best-effort cache write; git/forge stays the source of truth.
pub(crate) fn mark_restoring(worktree: &str) {
    match thegn_core::db::Db::open() {
        Ok(db) => {
            if let Err(error) = db.set_hibernation_state(worktree, "restoring", None) {
                tracing::debug!(target: "thegn::hibernate", worktree = %worktree, error = %format!("{error:#}"), "could not mark hibernation record as restoring");
            }
        }
        Err(error) => {
            tracing::debug!(target: "thegn::hibernate", worktree = %worktree, error = %format!("{error:#}"), "could not open state DB to mark hibernation record as restoring");
        }
    }
}

/// Apply the `snapshot_restore` plan step: fetch the snapshot's artifacts from
/// the store, verify them against the manifest, upload them into the fresh
/// sandbox, and replay (fetch bundle + `reset --hard` + apply patch + untar).
/// NOT best-effort: on failure the row returns to `hibernated` so the next
/// open retries; the snapshot is retained either way (retention prunes it
/// naturally later). On success the row is deleted and — durability bonus —
/// the commit bundle is also fetched into the HOST worktree under
/// `refs/thegn/hibernate/<id>`, so the commits survive even a lost store.
pub(crate) fn apply_snapshot_restore(
    provider: &thegn_svc::provider::Provider,
    id: &str,
    cfg: &Config,
    worktree: &str,
    workdir: &str,
    snapshot_id: &str,
    exec_env: &[(String, String)],
) -> anyhow::Result<()> {
    let db = thegn_core::db::Db::open()?;
    let res = restore_into_sandbox(
        provider,
        id,
        cfg,
        &db,
        worktree,
        workdir,
        snapshot_id,
        exec_env,
    );
    match &res {
        Ok(()) => {
            let _ = db.delete_hibernation(worktree); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
            thegn_core::msg::info(&format!(
                "restored hibernated work into {worktree}'s fresh sandbox ({snapshot_id})"
            ));
        }
        Err(e) => {
            let _ = db.set_hibernation_state(worktree, "hibernated", None); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
            thegn_core::msg::warn(&format!(
                "snapshot restore for {worktree} failed: {e}; will retry on next open"
            ));
        }
    }
    res
}

#[allow(clippy::too_many_arguments)]
fn restore_into_sandbox(
    provider: &thegn_svc::provider::Provider,
    id: &str,
    cfg: &Config,
    db: &thegn_core::db::Db,
    worktree: &str,
    workdir: &str,
    snapshot_id: &str,
    exec_env: &[(String, String)],
) -> anyhow::Result<()> {
    let _ = exec_env; // replay runs under the login shell defaults, like parity
    let row = db
        .hibernation_for(worktree)?
        .ok_or_else(|| anyhow::anyhow!("no hibernation row for {worktree}"))?;
    let key = snapshot_key(db, Path::new(&row.repo_path), worktree, &row.env_name)?;
    let store = open_store(&cfg.lifecycle.snapshot)?;
    // Legacy prefixes were derived from lossy slugs and cannot be attributed
    // safely to this controller. Keep them quarantined from v2 restores.
    let restore_key = &key;
    let manifest = store.get_manifest(&key, snapshot_id)?;

    let replay_manifest = syncstate::manifest_for_snapshot(&manifest.artifacts);
    let mut names = Vec::new();
    for artifact in &replay_manifest {
        if !syncstate::ARTIFACT_NAMES.contains(&artifact.name.as_str()) {
            anyhow::bail!(
                "snapshot manifest contains unknown artifact {}",
                artifact.name
            );
        }
        if names.iter().any(|name| name == &artifact.name) {
            anyhow::bail!(
                "snapshot manifest contains duplicate artifact {}",
                artifact.name
            );
        }
        names.push(artifact.name.clone());
    }

    let dir = crate::parity::random_staging_dir()?;
    exec_capture(
        provider,
        id,
        &syncstate::stage_dir_script(&dir),
        Duration::from_secs(30),
    )?;

    let restore = (|| -> anyhow::Result<Option<Vec<u8>>> {
        let mut bundle_data: Option<Vec<u8>> = None;
        for a in &manifest.artifacts {
            let data = store.get(restore_key, snapshot_id, &a.name)?;
            // Same integrity bar as capture: what the store returns must be what
            // the manifest published.
            if data.len() as u64 != a.bytes || !hex_sha256(&data).eq_ignore_ascii_case(&a.sha256) {
                anyhow::bail!("artifact {} corrupt in the snapshot store", a.name);
            }
            let path = syncstate::staged_artifact_path(&dir, &a.name);
            block_on_provider(|| async {
                tokio::time::timeout(READ_TIMEOUT, provider.write(id, &path, &data))
                    .await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("upload of {path} timed out")))
            })
            .with_context(|| format!("upload of {path} timed out or failed"))?;
            if a.name == "bundle" {
                bundle_data = Some(data);
            }
        }

        let has_bundle = replay_manifest.iter().any(|a| a.name == "bundle");
        let script = syncstate::replay_script_verified(
            workdir,
            &dir,
            &replay_manifest,
            (has_bundle && !manifest.head.is_empty()).then_some(manifest.head.as_str()),
            replay_manifest.iter().any(|a| a.name == "patch"),
            replay_manifest.iter().any(|a| a.name == "tar"),
            "snapshot restored",
        );
        replay_capture(provider, id, &script, CAPTURE_TIMEOUT)?;

        // Keep the HEAD check as a belt-and-braces final check after verified
        // replay has completed.
        if has_bundle && !manifest.head.is_empty() {
            let head = exec_capture(
                provider,
                id,
                &format!(
                    "cd {} && git rev-parse HEAD",
                    thegn_core::util::sh_quote(workdir)
                ),
                Duration::from_secs(30),
            )?;
            let got = head.trim().lines().last().unwrap_or("").trim().to_string();
            if got != manifest.head {
                anyhow::bail!(
                    "replay did not land on the captured head (got {got}, want {})",
                    manifest.head
                );
            }
        }
        Ok(bundle_data)
    })();

    let cleanup = exec_capture(
        provider,
        id,
        &staging_cleanup_script(&dir),
        Duration::from_secs(30),
    )
    .map(|_| ());
    let bundle_data = match (restore, cleanup) {
        (Ok(bundle_data), Ok(())) => bundle_data,
        (Err(error), Ok(())) => return Err(error),
        (Ok(_), Err(error)) => {
            return Err(error.context(format!("could not clean restore staging directory {dir}")));
        }
        (Err(error), Err(cleanup)) => {
            return Err(error.context(format!(
                "could not clean restore staging directory {dir}: {cleanup:#}"
            )));
        }
    };

    // Durability bonus, best-effort: park the carried commits in the HOST
    // worktree under a hibernate ref (prerequisite commits may be absent
    // locally, in which case the fetch just fails quietly — the store copy
    // remains the source).
    if let Some(data) = bundle_data {
        backup_bundle_to_host(worktree, snapshot_id, &data);
    }
    Ok(())
}

#[derive(Debug)]
struct RestoreReplayFailure {
    stage: syncstate::ReplayStage,
    detail: String,
}

impl std::fmt::Display for RestoreReplayFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "snapshot restore replay failed at {}: {}",
            self.stage, self.detail
        )
    }
}

impl std::error::Error for RestoreReplayFailure {}

fn replay_result(code: i32, output: &str) -> anyhow::Result<()> {
    if code == 0 {
        return Ok(());
    }
    Err(anyhow::Error::new(RestoreReplayFailure {
        stage: syncstate::ReplayStage::from_marker(output).unwrap_or(syncstate::ReplayStage::Exec),
        detail: output.trim().to_string(),
    }))
}

fn replay_capture(
    provider: &thegn_svc::provider::Provider,
    id: &str,
    script: &str,
    timeout: Duration,
) -> anyhow::Result<()> {
    let argv = vec!["/bin/sh".to_string(), "-lc".to_string(), script.to_string()];
    let (code, output) = block_on_provider(|| async {
        tokio::time::timeout(timeout, provider.run_exec(id, &argv, None, &[]))
            .await
            .unwrap_or_else(|_| {
                Err(anyhow::anyhow!(
                    "sandbox replay timed out after {}s",
                    timeout.as_secs()
                ))
            })
    })?;
    replay_result(code, &output)
}

// off-loop: provision worker thread only.
#[expect(clippy::disallowed_methods)]
fn backup_bundle_to_host(worktree: &str, snapshot_id: &str, data: &[u8]) {
    let Ok(mut tmp) = tempfile::Builder::new()
        .prefix("tg-hib-restore-")
        .suffix(".bundle")
        .tempfile()
    else {
        return;
    };
    if tmp.write_all(data).is_ok() {
        let refname = format!("HEAD:refs/thegn/hibernate/{snapshot_id}");
        // best-effort: the snapshot store keeps the authoritative copy.
        let _ = thegn_core::util::git_cmd(Path::new(worktree))
            .args(["fetch", "--quiet"])
            .arg(tmp.path())
            .arg(&refname)
            .output();
    }
}

/// Run `script` in the sandbox and return its combined output; non-zero exit
/// is an error.
fn exec_capture(
    provider: &thegn_svc::provider::Provider,
    id: &str,
    script: &str,
    timeout: Duration,
) -> anyhow::Result<String> {
    // remote/sandbox target is Linux; POSIX sh is correct here
    let argv = vec!["/bin/sh".to_string(), "-lc".to_string(), script.to_string()];
    let (code, out) = block_on_provider(|| async {
        tokio::time::timeout(timeout, provider.run_exec(id, &argv, None, &[]))
            .await
            .unwrap_or_else(|_| {
                Err(anyhow::anyhow!(
                    "sandbox exec timed out after {}s",
                    timeout.as_secs()
                ))
            })
    })?;
    if code != 0 {
        anyhow::bail!("sandbox exec exited {code}: {}", out.trim());
    }
    Ok(out)
}

/// The sandbox command that removes a per-operation staging dir (capture and
/// restore alike). `--` plus sh-quoting keep a hostile dir name inert.
fn staging_cleanup_script(dir: &str) -> String {
    format!("rm -rf -- {}", thegn_core::util::sh_quote(dir))
}

/// Combine a capture outcome with its staging-dir cleanup. A cleanup failure
/// after a successful publish is only logged (the snapshot is durable and the
/// sandbox is about to be destroyed); after a failed capture it is chained
/// into the error so the kept VM's leftover dir is visible.
fn finish_capture<T>(
    capture: anyhow::Result<T>,
    cleanup: anyhow::Result<()>,
    dir: &str,
) -> anyhow::Result<T> {
    match (capture, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Ok(value), Err(error)) => {
            // best-effort: the snapshot is published and verified; a leftover
            // private staging dir dies with the sandbox.
            tracing::debug!(
                target: "thegn::hibernate",
                error = %format!("{error:#}"),
                dir,
                "could not clean capture staging directory"
            );
            Ok(value)
        }
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(cleanup)) => Err(error.context(format!(
            "could not clean capture staging directory {dir}: {cleanup:#}"
        ))),
    }
}

/// Capture the worktree's state from the sandbox into the snapshot store.
/// Verifies sizes + sha256 across the transport hop and sanity-checks the git
/// bundle before anything is trusted; the manifest is written last. Returns
/// the published manifest.
///
/// Artifacts are staged in a fresh random dir created private and exclusive
/// (`umask 077; mkdir`); a mkdir failure aborts before any capture runs, and
/// the dir is removed afterwards on every path.
fn capture_to_store(
    provider: &thegn_svc::provider::Provider,
    id: &str,
    workdir: &str,
    key: &SnapshotKey,
    store: &dyn SnapshotStore,
    snap_cfg: &SnapshotStoreConfig,
) -> anyhow::Result<SnapshotManifest> {
    let dir = crate::parity::random_staging_dir()?;
    exec_capture(
        provider,
        id,
        &syncstate::stage_dir_script(&dir),
        Duration::from_secs(30),
    )
    .context("could not create a private capture staging directory")?;

    let mut attempted_generation = None;
    let capture = (|| -> anyhow::Result<SnapshotManifest> {
        let out = exec_capture(
            provider,
            id,
            &syncstate::capture_script_staged(workdir, &dir),
            CAPTURE_TIMEOUT,
        )?;
        let report = syncstate::parse_capture_output(&out)
            .map_err(|e| anyhow::anyhow!("capture report: {e}"))?;

        // Enforce the artifact ceiling BEFORE downloading anything.
        if let Some(max) = snap_cfg.max_artifact_bytes()
            && let Some(a) = report.artifacts.iter().find(|a| a.bytes > max)
        {
            anyhow::bail!(
                "artifact {} is {} MiB (max_artifact_mb = {}); not hibernating",
                a.name,
                a.bytes / (1024 * 1024),
                snap_cfg.max_artifact_mb
            );
        }

        let created_at = thegn_core::util::now();
        let head = report.head.as_deref();
        // Artifacts land under one random generation before its manifest publishes.
        let mut generation = [0_u8; 16];
        getrandom::fill(&mut generation)
            .map_err(|error| anyhow::anyhow!("generate snapshot generation: {error}"))?;
        let generation = generation_hex(generation);
        // The id depends only on head, time and generation, never on artifacts.
        attempted_generation = Some(
            SnapshotManifest::new(head, &report.branch, created_at, Vec::new())
                .with_generation(&generation)
                .id,
        );
        let manifest = publish_generation(
            store,
            key,
            &report.artifacts,
            |artifacts| {
                SnapshotManifest::new(head, &report.branch, created_at, artifacts)
                    .with_generation(&generation)
            },
            |a| {
                let path = syncstate::staged_artifact_path(&dir, &a.name);
                let data = block_on_provider(|| async {
                    tokio::time::timeout(READ_TIMEOUT, provider.read(id, &path))
                        .await
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("download of {path} timed out")))
                })?;
                if data.len() as u64 != a.bytes {
                    anyhow::bail!(
                        "artifact {}: downloaded {} bytes, sandbox reported {}",
                        a.name,
                        data.len(),
                        a.bytes
                    );
                }
                let sha = hex_sha256(&data);
                if !sha.eq_ignore_ascii_case(&a.sha256) {
                    anyhow::bail!("artifact {}: checksum mismatch across transport", a.name);
                }
                if a.name == "bundle" {
                    verify_bundle_shape(&data)?;
                }
                Ok((data, sha))
            },
        )?;

        // Retention: prune older snapshots only after this one reads back intact.
        match store.list(key) {
            Ok(all) => {
                for stale in retention_prune_keeping(&all, snap_cfg.keep_clamped(), &manifest.id) {
                    if stale == manifest.id {
                        continue;
                    }
                    let _ = store.delete(key, &stale); // best-effort: GC only
                }
            }
            Err(error) => {
                tracing::warn!(
                    target: "thegn::hibernate",
                    error = %format!("{error:#}"),
                    "snapshot retention pruning skipped because the manifest list could not be read"
                );
            }
        }
        Ok(manifest)
    })();

    // A generation id that was already occupied is someone else's: never
    // delete it on our failure.
    if capture
        .as_ref()
        .err()
        .is_some_and(|error| !is_occupied_generation_error(error))
        && let Some(generation) = attempted_generation.as_deref()
    {
        match store.list(key) {
            Ok(published) if published.iter().all(|manifest| manifest.id != generation) => {
                if let Err(cleanup) = store.delete(key, generation) {
                    tracing::warn!(
                        target: "thegn::hibernate",
                        %cleanup,
                        id = %generation,
                        "could not clean up an interrupted snapshot generation"
                    );
                }
            }
            Ok(_) => tracing::warn!(
                target: "thegn::hibernate",
                id = %generation,
                "leaving a visible failed snapshot generation intact"
            ),
            Err(error) => tracing::warn!(
                target: "thegn::hibernate",
                %error,
                id = %generation,
                "could not determine whether a failed snapshot generation is committed"
            ),
        }
    }

    let cleanup = exec_capture(
        provider,
        id,
        &staging_cleanup_script(&dir),
        Duration::from_secs(30),
    )
    .map(|_| ());
    finish_capture(capture, cleanup, &dir)
}

/// Write one snapshot generation: every artifact `fetch` returns (verified
/// bytes plus their sha256), then the manifest `manifest_for` builds from the
/// artifact metadata, then a read-back. Any failure deletes the whole
/// generation — artifacts already written included — because `list` only sees
/// manifests, so retention could never prune a manifest-less generation.
fn publish_generation(
    store: &dyn SnapshotStore,
    key: &SnapshotKey,
    artifacts: &[syncstate::CaptureArtifact],
    manifest_for: impl Fn(Vec<ArtifactMeta>) -> SnapshotManifest,
    mut fetch: impl FnMut(&syncstate::CaptureArtifact) -> anyhow::Result<(Vec<u8>, String)>,
) -> anyhow::Result<SnapshotManifest> {
    // The id depends only on head, time and generation, never on artifacts.
    let id = manifest_for(Vec::new()).id;
    let publish = (|| -> anyhow::Result<SnapshotManifest> {
        let mut metas: Vec<ArtifactMeta> = Vec::new();
        for a in artifacts {
            let (data, sha) = fetch(a)?;
            store.put(key, &id, &a.name, &data)?;
            metas.push(ArtifactMeta {
                name: a.name.clone(),
                bytes: a.bytes,
                sha256: sha,
            });
        }
        let manifest = manifest_for(metas);
        anyhow::ensure!(
            manifest.id == id,
            "snapshot id changed while publishing ({id} -> {})",
            manifest.id
        );
        store.put_manifest(key, &manifest)?;
        verify_published(store, key, &manifest)?;
        Ok(manifest)
    })();
    let occupied = publish
        .as_ref()
        .err()
        .is_some_and(is_occupied_generation_error);
    if publish.is_err()
        && !occupied
        && let Err(cleanup) = store.delete(key, &id)
    {
        tracing::debug!(
            target: "thegn::hibernate",
            %cleanup,
            id = %id,
            "could not delete an unpublished snapshot generation"
        );
    }
    publish
}

fn is_occupied_generation_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<SnapshotAlreadyExists>().is_some()
        || error
            .chain()
            .any(|cause| cause.to_string().contains("already exists"))
}

fn hex_sha256(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    let out = h.finalize();
    let mut s = String::with_capacity(64);
    for b in out {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}"); // best-effort: String formatting cannot fail
    }
    s
}

fn generation_hex(bytes: [u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

/// Re-read a just-published generation from the store and prove it is what was captured: the
/// manifest reads back identical and every artifact has the recorded size and SHA-256. The
/// hibernator destroys compute only after this passes.
fn verify_published(
    store: &dyn SnapshotStore,
    key: &SnapshotKey,
    manifest: &SnapshotManifest,
) -> anyhow::Result<()> {
    let read = store.get_manifest(key, &manifest.id).map_err(|error| {
        anyhow::anyhow!(
            "snapshot {} read-back: manifest unreadable: {error:#}",
            manifest.id
        )
    })?;
    anyhow::ensure!(
        &read == manifest,
        "snapshot {} read-back: manifest differs from the one published",
        manifest.id
    );

    for artifact in &manifest.artifacts {
        let data = store
            .get(key, &manifest.id, &artifact.name)
            .map_err(|error| {
                anyhow::anyhow!(
                    "snapshot {} read-back: artifact {} unreadable: {error:#}",
                    manifest.id,
                    artifact.name
                )
            })?;
        anyhow::ensure!(
            data.len() as u64 == artifact.bytes
                && hex_sha256(&data).eq_ignore_ascii_case(&artifact.sha256),
            "snapshot {} read-back: artifact {} does not match its recorded size and sha256",
            manifest.id,
            artifact.name
        );
        drop(data);
    }

    Ok(())
}

/// Structural sanity for a downloaded bundle: `git bundle list-heads` reads
/// the header without needing a repository (a prerequisite check would need
/// the SANDBOX's remote tips, which the host may not have).
// off-loop: hibernator worker thread only.
fn verify_bundle_shape(data: &[u8]) -> anyhow::Result<()> {
    verify_bundle_shape_in(&std::env::temp_dir(), data)
}

fn verify_bundle_shape_in(scratch_root: &Path, data: &[u8]) -> anyhow::Result<()> {
    let scratch_root = scratch_root.canonicalize()?;
    let scratch = tempfile::Builder::new()
        .prefix("tg-hib-verify-")
        .tempdir_in(&scratch_root)?;
    let mut tmp = tempfile::Builder::new()
        .suffix(".bundle")
        .tempfile_in(scratch.path())?;
    tmp.write_all(data)?;

    // off-loop: hibernator worker thread only.
    #[expect(clippy::disallowed_methods)]
    let output = bundle_list_heads_command(scratch.path(), tmp.path(), &scratch_root).output();
    match output {
        Ok(output) if output.status.success() && !output.stdout.is_empty() => Ok(()),
        Ok(output) => anyhow::bail!(
            "captured bundle failed list-heads verification: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        Err(error) => anyhow::bail!("captured bundle failed list-heads verification: {error}"),
    }
}

fn bundle_list_heads_command(
    scratch: &Path,
    bundle: &Path,
    ceiling: &Path,
) -> std::process::Command {
    let mut cmd = thegn_core::util::git_cmd(scratch);
    cmd.env("GIT_CEILING_DIRECTORIES", ceiling)
        .args(["bundle", "list-heads"])
        .arg(bundle);
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::store::WorkspaceStore;

    #[test]
    fn snapshot_key_uses_controller_and_canonical_paths() {
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().join("repo");
        let worktree = scratch.path().join("wt/tg-fox");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        let db = thegn_core::db::Db::open_at(&scratch.path().join("controller.sqlite")).unwrap();
        let k = snapshot_key(&db, &repo, worktree.to_str().unwrap(), "hetzner").unwrap();
        assert_eq!(k.repo_slug, path_authority(&repo.canonicalize().unwrap()));
        assert_eq!(
            k.worktree_slug,
            path_authority(&worktree.canonicalize().unwrap())
        );
        assert!(k.env.starts_with("hetzner\0"));
        assert!(k.prefix().starts_with("v2/"));

        let other_db =
            thegn_core::db::Db::open_at(&scratch.path().join("other-controller.sqlite")).unwrap();
        let other = snapshot_key(&other_db, &repo, worktree.to_str().unwrap(), "hetzner").unwrap();
        assert_ne!(k.prefix(), other.prefix());
    }

    #[test]
    fn snapshot_key_refuses_unresolved_slug() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("db.sqlite");
        let db = thegn_core::db::Db::open_at(&path).unwrap();
        assert_eq!(
            db.slug_for_repo("/elsewhere/same-name", "same-name")
                .unwrap(),
            "same-name"
        );
        let ro = thegn_core::db::Db::open_read_only_wal_at(&path)
            .unwrap()
            .expect("db file exists");

        assert!(
            snapshot_key(
                &ro,
                Path::new("/home/me/code/same-name"),
                "/wt/x",
                "hetzner",
            )
            .is_err()
        );
    }

    #[test]
    fn sha256_hex_matches_known_vector() {
        assert_eq!(
            hex_sha256(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn generation_hex_is_thirty_two_lowercase_hex_digits() {
        let generation = generation_hex([
            0x00, 0x01, 0x0a, 0x10, 0x7f, 0x80, 0xfe, 0xff, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66,
            0x77, 0x88,
        ]);
        assert_eq!(generation, "00010a107f80feff1122334455667788");
        assert_eq!(generation.len(), 32);
        assert!(
            generation
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
    }

    #[test]
    fn cycle_failures_warn_and_back_off_for_collisions_and_other_errors() {
        let collision_worktree = format!("/wt/hibernator-collision-{}", std::process::id());
        let collision = anyhow::Error::new(SnapshotAlreadyExists {
            object: "repo/gen/manifest.json".into(),
        });
        let warning = note_cycle_failure(&collision_worktree, SnapshotBackend::S3, &collision);
        assert!(warning.contains("snapshot object already exists"));
        assert!(warning.contains("conditional_create = false"));
        assert!(failures().lock().unwrap().contains_key(&collision_worktree));
        failures().lock().unwrap().remove(&collision_worktree);

        // The S3-only knob is never suggested for a local-store collision.
        let warning = note_cycle_failure(&collision_worktree, SnapshotBackend::Local, &collision);
        assert!(warning.contains("snapshot object already exists"));
        assert!(!warning.contains("conditional_create"));
        assert!(failures().lock().unwrap().contains_key(&collision_worktree));
        failures().lock().unwrap().remove(&collision_worktree);

        let ordinary_worktree = format!("/wt/hibernator-ordinary-{}", std::process::id());
        let ordinary = anyhow::anyhow!("network failure");
        let warning = note_cycle_failure(&ordinary_worktree, SnapshotBackend::Local, &ordinary);
        assert!(warning.contains("will retry later"));
        assert!(failures().lock().unwrap().contains_key(&ordinary_worktree));
        failures().lock().unwrap().remove(&ordinary_worktree);
    }

    #[test]
    fn heal_selection_skips_backed_off_rows_and_keeps_scanning() {
        let first = format!("/wt/hibernator-heal-backed-off-{}", std::process::id());
        let second = format!("/wt/hibernator-heal-ready-{}", std::process::id());
        record_failure(&first);
        let mut backed_off = row("destroying", "snapshot-1");
        backed_off.worktree_path = first.clone();
        backed_off.updated_at = 1;
        let mut ready = row("destroying", "snapshot-2");
        ready.worktree_path = second.clone();
        ready.updated_at = 1;

        let selected = healable_destroying_row(vec![backed_off.clone(), ready], i64::MAX);
        assert_eq!(selected.map(|r| r.worktree_path), Some(second.clone()));
        assert!(healable_destroying_row(vec![backed_off], i64::MAX).is_none());

        failures().lock().unwrap().remove(&first);
    }

    #[test]
    fn missing_environment_recovery_backs_off_then_scheduling_selects_other_worktree() {
        let failed_worktree = format!("/wt/hibernator-missing-env-{}", std::process::id());
        let eligible_worktree = format!("/wt/hibernator-eligible-{}", std::process::id());
        let mut failed = row("destroying", "snapshot-missing-env");
        failed.worktree_path = failed_worktree.clone();
        failed.updated_at = 1;

        let recovery = scheduling_decision(vec![failed.clone()], i64::MAX, false, &[]);
        assert!(matches!(recovery, SchedulingDecision::FinishDestroy(_)));

        // This is the production recovery path: an absent configured env must
        // warn and record failure instead of leaving the row silently stuck.
        finish_destroy(&Config::default(), &failed);
        assert!(is_in_failure_backoff(&failed_worktree));

        // The next scheduler pass sees the persisted destroying row, skips it
        // during backoff, and still runs ordinary candidate selection.
        let decision = scheduling_decision(
            vec![failed],
            i64::MAX,
            true,
            &[HibernateCandidate {
                worktree: eligible_worktree.clone(),
                is_active: false,
                has_pane: false,
                busy: false,
                idle_secs: 60,
                hibernate_enabled: true,
                after_secs: 30,
                already_hibernated: false,
            }],
        );
        assert!(matches!(
            decision,
            SchedulingDecision::Hibernate(worktree) if worktree == eligible_worktree
        ));
        failures().lock().unwrap().remove(&failed_worktree);
    }

    #[test]
    fn heal_selection_keeps_oldest_eligible_row_order() {
        let mut newer = row("destroying", "snapshot-newer");
        newer.worktree_path = "/wt/newer".into();
        newer.updated_at = 20;
        let mut older = row("destroying", "snapshot-older");
        older.worktree_path = "/wt/older".into();
        older.updated_at = 10;

        let selected = healable_destroying_row(vec![newer, older], i64::MAX);

        assert_eq!(
            selected.map(|row| row.worktree_path),
            Some("/wt/older".into())
        );
    }

    #[test]
    fn hibernated_cache_survives_a_transient_database_read_error() {
        let original = hibernated_cache().lock().unwrap().clone();
        let cached = std::collections::BTreeSet::from(["/wt/hibernated".to_string()]);
        *hibernated_cache().lock().unwrap() = cached.clone();

        let refreshed = refresh_hibernated_from(Err(anyhow::anyhow!("database is locked")));

        assert_eq!(refreshed, cached);
        assert_eq!(*hibernated_cache().lock().unwrap(), cached);
        *hibernated_cache().lock().unwrap() = original;
    }

    #[test]
    fn failure_backoff_uses_configured_retry() {
        assert_eq!(failure_backoff(), Duration::from_secs(30 * 60));
        RETRY_SECS.store(120, Ordering::Relaxed);
        assert_eq!(failure_backoff(), Duration::from_secs(120));
        RETRY_SECS.store(0, Ordering::Relaxed);
    }

    #[test]
    fn failed_heal_records_a_retry_backoff() {
        let worktree = format!("/wt/hibernator-destroy-failure-{}", std::process::id());

        note_finish_destroy_failure(&worktree, "destroy failed".to_string());

        assert!(is_in_failure_backoff(&worktree));
        failures().lock().unwrap().remove(&worktree);
    }

    #[test]
    fn verify_bundle_shape_does_not_follow_legacy_temp_path_symlink() {
        let temp_dir = std::env::temp_dir();
        let link = temp_dir.join(format!("tg-hib-verify-{}.bundle", std::process::id()));
        let mut victim = tempfile::NamedTempFile::new().unwrap();
        victim.write_all(b"keep this content").unwrap();
        victim.flush().unwrap();

        match std::fs::remove_file(&link) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("could not clear stale test link: {error}"),
        }

        match thegn_core::fsperm::create_symlink(victim.path(), &link, false) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                return;
            }
            Err(error) => panic!("could not plant test symlink: {error}"),
        }

        let result = verify_bundle_shape(b"not a bundle");
        let content = std::fs::read(victim.path()).unwrap();
        std::fs::remove_file(link).unwrap();
        assert!(result.is_err());
        assert_eq!(content, b"keep this content");
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture waits for its git child"
    )]
    fn git_output(command: &mut std::process::Command) -> std::process::Output {
        command
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap()
    }

    #[test]
    fn verify_bundle_shape_in_ignores_a_broken_repository_above_its_scratch_dir() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join(".git"),
            format!("gitdir: {}\n", root.path().join("missing-gitdir").display()),
        )
        .unwrap();

        let repo = tempfile::tempdir().unwrap();
        assert!(
            git_output(thegn_core::util::git_cmd(repo.path()).args(["init", "-q"]))
                .status
                .success()
        );
        assert!(
            git_output(thegn_core::util::git_cmd(repo.path()).args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "x",
            ]))
            .status
            .success()
        );
        let bundle = repo.path().join("b.bundle");
        assert!(
            git_output(
                thegn_core::util::git_cmd(repo.path())
                    .args(["bundle", "create"])
                    .arg(&bundle)
                    .arg("--all")
            )
            .status
            .success()
        );
        let bytes = std::fs::read(bundle).unwrap();

        verify_bundle_shape_in(root.path(), &bytes).unwrap();
    }

    #[test]
    fn verify_bundle_shape_command_sets_a_ceiling_above_its_scratch_dir() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let scratch = root.join("s");
        let bundle = scratch.join("b.bundle");
        let command = bundle_list_heads_command(&scratch, &bundle, &root);

        assert!(command.get_envs().any(|(key, value)| {
            key == "GIT_CEILING_DIRECTORIES" && value == Some(root.as_os_str())
        }));
        let args: Vec<_> = command.get_args().collect();
        let git_cwd = args.iter().position(|arg| *arg == "-C").unwrap();
        assert_eq!(args.get(git_cwd + 1), Some(&scratch.as_os_str()));
    }

    #[test]
    fn verify_bundle_shape_in_rejects_garbage() {
        let root = tempfile::tempdir().unwrap();

        assert!(verify_bundle_shape_in(root.path(), b"not a bundle").is_err());
        assert!(std::fs::read_dir(root.path()).unwrap().next().is_none());
    }

    #[derive(Clone, Copy)]
    enum Tamper {
        None,
        FlipByte,
        Truncate,
        DropArtifact,
        AlterManifest,
    }

    struct ReadbackStore {
        objects: std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>,
        manifests: std::sync::Mutex<std::collections::HashMap<String, SnapshotManifest>>,
        tamper: Tamper,
    }

    impl ReadbackStore {
        fn new(tamper: Tamper) -> Self {
            Self {
                objects: std::sync::Mutex::new(std::collections::HashMap::new()),
                manifests: std::sync::Mutex::new(std::collections::HashMap::new()),
                tamper,
            }
        }

        fn object_key(id: &str, name: &str) -> String {
            format!("{id}/{name}")
        }
    }

    impl SnapshotStore for ReadbackStore {
        fn put(&self, _key: &SnapshotKey, id: &str, name: &str, data: &[u8]) -> anyhow::Result<()> {
            let mut objects = self
                .objects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let key = Self::object_key(id, name);
            if objects.contains_key(&key) {
                anyhow::bail!("snapshot object {key} already exists");
            }
            objects.insert(key, data.to_vec());
            Ok(())
        }

        fn get(&self, _key: &SnapshotKey, id: &str, name: &str) -> anyhow::Result<Vec<u8>> {
            let mut data = self
                .objects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&Self::object_key(id, name))
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("artifact {name} is missing from the fake store"))?;
            match self.tamper {
                Tamper::None | Tamper::AlterManifest => {}
                Tamper::FlipByte => {
                    if let Some(byte) = data.first_mut() {
                        *byte ^= 0xff;
                    }
                }
                Tamper::Truncate => {
                    data.pop();
                }
                Tamper::DropArtifact => {
                    anyhow::bail!("artifact {name} is missing from the fake store");
                }
            }
            Ok(data)
        }

        fn put_manifest(
            &self,
            _key: &SnapshotKey,
            manifest: &SnapshotManifest,
        ) -> anyhow::Result<()> {
            self.manifests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(manifest.id.clone(), manifest.clone());
            Ok(())
        }

        fn get_manifest(&self, _key: &SnapshotKey, id: &str) -> anyhow::Result<SnapshotManifest> {
            let mut manifest = self
                .manifests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("manifest {id} is missing from the fake store"))?;
            if matches!(self.tamper, Tamper::AlterManifest) {
                manifest.branch.push_str("-altered");
            }
            Ok(manifest)
        }

        fn list(&self, _key: &SnapshotKey) -> anyhow::Result<Vec<SnapshotManifest>> {
            Ok(self
                .manifests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .values()
                .cloned()
                .collect())
        }

        fn delete(&self, _key: &SnapshotKey, id: &str) -> anyhow::Result<()> {
            self.manifests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(id);
            self.objects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|object, _| !object.starts_with(&format!("{id}/")));
            Ok(())
        }
    }

    fn readback_fixture(tamper: Tamper) -> (ReadbackStore, SnapshotKey, SnapshotManifest) {
        let key = SnapshotKey {
            repo_slug: "repo".into(),
            worktree_slug: "worktree".into(),
            env: "env".into(),
        };
        let store = ReadbackStore::new(tamper);
        let artifacts = [
            ("bundle", b"bundle-bytes".as_slice()),
            ("patch", b"patch-bytes"),
        ];
        let mut metas = Vec::new();
        for (name, data) in artifacts {
            store
                .put(
                    &key,
                    "00000000000000000001-abc-0011223344556677",
                    name,
                    data,
                )
                .unwrap();
            metas.push(ArtifactMeta {
                name: name.into(),
                bytes: data.len() as u64,
                sha256: hex_sha256(data),
            });
        }
        let manifest = SnapshotManifest::new(Some("abc"), "main", 1, metas)
            .with_generation("0011223344556677");
        store.put_manifest(&key, &manifest).unwrap();
        (store, key, manifest)
    }

    #[test]
    fn published_snapshot_readback_accepts_an_intact_generation() {
        let (store, key, manifest) = readback_fixture(Tamper::None);
        assert!(verify_published(&store, &key, &manifest).is_ok());
    }

    #[test]
    fn snapshot_generation_encodes_128_random_bits() {
        let first = generation_hex([0x01; 16]);
        let second = generation_hex([0x02; 16]);

        assert_eq!(first.len(), 32);
        assert_ne!(first, second);
    }

    #[test]
    fn published_snapshot_readback_refuses_a_corrupted_artifact() {
        let (store, key, manifest) = readback_fixture(Tamper::FlipByte);
        let error = verify_published(&store, &key, &manifest).unwrap_err();
        assert!(error.to_string().contains("bundle"));
        assert!(error.to_string().contains("read-back"));
    }

    #[test]
    fn published_snapshot_readback_refuses_a_truncated_artifact() {
        let (store, key, manifest) = readback_fixture(Tamper::Truncate);
        let error = verify_published(&store, &key, &manifest).unwrap_err();
        assert!(error.to_string().contains("bundle"));
        assert!(error.to_string().contains("read-back"));
    }

    #[test]
    fn published_snapshot_readback_refuses_a_missing_artifact() {
        let (store, key, manifest) = readback_fixture(Tamper::DropArtifact);
        let error = verify_published(&store, &key, &manifest).unwrap_err();
        assert!(error.to_string().contains("bundle"));
        assert!(error.to_string().contains("missing from the fake store"));
    }

    #[test]
    fn published_snapshot_readback_refuses_a_manifest_that_reads_back_differently() {
        let (store, key, manifest) = readback_fixture(Tamper::AlterManifest);
        let error = verify_published(&store, &key, &manifest).unwrap_err();
        assert!(error.to_string().contains("manifest differs"));
        assert!(error.to_string().contains("read-back"));
    }

    fn capture_artifacts() -> Vec<syncstate::CaptureArtifact> {
        [
            ("bundle", b"bundle-bytes".as_slice()),
            ("patch", b"patch-bytes"),
        ]
        .into_iter()
        .map(|(name, data)| syncstate::CaptureArtifact {
            name: name.into(),
            bytes: data.len() as u64,
            sha256: hex_sha256(data),
        })
        .collect()
    }

    fn fixture_manifest(artifacts: Vec<ArtifactMeta>) -> SnapshotManifest {
        SnapshotManifest::new(Some("abc"), "main", 1, artifacts).with_generation("00112233")
    }

    /// An artifact failing after an earlier one was written used to leave
    /// that earlier object in the store under a generation with no manifest:
    /// `list` never reports it, so retention could never prune it.
    #[test]
    fn failed_publish_removes_artifacts_already_written() {
        let key = readback_fixture(Tamper::None).1;
        let store = ReadbackStore::new(Tamper::None);
        let error = publish_generation(&store, &key, &capture_artifacts(), fixture_manifest, |a| {
            if a.name == "patch" {
                anyhow::bail!("download of patch timed out");
            }
            Ok((b"bundle-bytes".to_vec(), a.sha256.clone()))
        })
        .unwrap_err();
        assert!(error.to_string().contains("patch"), "{error:#}");
        assert!(
            store.objects.lock().unwrap().is_empty(),
            "orphaned artifacts: {:?}",
            store.objects.lock().unwrap().keys().collect::<Vec<_>>()
        );
        assert!(store.manifests.lock().unwrap().is_empty());
    }

    #[test]
    fn failed_readback_removes_the_whole_generation() {
        let key = readback_fixture(Tamper::None).1;
        let store = ReadbackStore::new(Tamper::FlipByte);
        let data = |a: &syncstate::CaptureArtifact| -> Vec<u8> {
            if a.name == "bundle" {
                b"bundle-bytes".to_vec()
            } else {
                b"patch-bytes".to_vec()
            }
        };
        assert!(
            publish_generation(&store, &key, &capture_artifacts(), fixture_manifest, |a| {
                Ok((data(a), a.sha256.clone()))
            })
            .is_err()
        );
        assert!(store.objects.lock().unwrap().is_empty());
        assert!(store.manifests.lock().unwrap().is_empty());
    }

    #[test]
    fn occupied_generation_survives_publish_conflict() {
        let key = readback_fixture(Tamper::None).1;
        let store = ReadbackStore::new(Tamper::None);
        let manifest = fixture_manifest(vec![ArtifactMeta {
            name: "bundle".into(),
            bytes: b"original-data".len() as u64,
            sha256: hex_sha256(b"original-data"),
        }]);
        store
            .put(&key, &manifest.id, "bundle", b"original-data")
            .unwrap();
        store.put_manifest(&key, &manifest).unwrap();

        let error = publish_generation(&store, &key, &capture_artifacts(), fixture_manifest, |a| {
            let data = if a.name == "bundle" {
                b"bundle-bytes".to_vec()
            } else {
                b"patch-bytes".to_vec()
            };
            Ok((data, a.sha256.clone()))
        })
        .unwrap_err();

        assert!(is_occupied_generation_error(&error));
        let bundle_key = format!("{}/bundle", manifest.id);
        assert_eq!(
            store
                .objects
                .lock()
                .unwrap()
                .get(&bundle_key)
                .map(Vec::as_slice),
            Some(b"original-data".as_slice())
        );
        assert_eq!(
            store.manifests.lock().unwrap().get(&manifest.id),
            Some(&manifest)
        );
    }

    #[test]
    fn successful_publish_keeps_every_artifact_and_the_manifest() {
        let key = readback_fixture(Tamper::None).1;
        let store = ReadbackStore::new(Tamper::None);
        let manifest =
            publish_generation(&store, &key, &capture_artifacts(), fixture_manifest, |a| {
                let data = if a.name == "bundle" {
                    b"bundle-bytes".to_vec()
                } else {
                    b"patch-bytes".to_vec()
                };
                Ok((data, a.sha256.clone()))
            })
            .unwrap();
        assert_eq!(manifest.id, fixture_manifest(Vec::new()).id);
        assert_eq!(manifest.artifacts.len(), 2);
        assert_eq!(store.objects.lock().unwrap().len(), 2);
        assert!(store.manifests.lock().unwrap().contains_key(&manifest.id));
    }

    /// A cycle that panicked used to skip its `IN_FLIGHT` reset, so every
    /// later `tick` returned early and hibernation (and the healing sweep)
    /// stopped for the life of the process.
    #[test]
    fn a_panicking_cycle_releases_the_in_flight_claim() {
        let claim = InFlight::claim().expect("no cycle in flight in tests");
        assert!(InFlight::claim().is_none(), "the claim is exclusive");
        assert!(
            InFlight::claim().is_none(),
            "a competing claim must not clear the claim"
        );
        let worker = std::thread::spawn(move || {
            let _claim = claim;
            panic!("provider blew up mid-cycle");
        });
        assert!(worker.join().is_err());
        assert!(
            InFlight::claim().is_some(),
            "a later pass can start a cycle"
        );
    }

    #[test]
    fn hibernate_selection_skips_an_unreadable_selection() {
        assert!(hibernate_selection("/wt", Err(anyhow::anyhow!("locked"))).is_none());
    }

    #[test]
    fn hibernate_selection_passes_a_read_through() {
        assert_eq!(
            hibernate_selection(
                "/wt",
                Ok((std::path::PathBuf::new(), "repo".into(), "picked".into()))
            ),
            Some("picked".into())
        );
    }

    fn row(state: &str, snapshot_id: &str) -> HibernationRow {
        HibernationRow {
            worktree_path: "/wt".into(),
            repo_path: "/repo".into(),
            env_name: "e".into(),
            sandbox_name: "s".into(),
            snapshot_id: snapshot_id.into(),
            head: String::new(),
            state: state.into(),
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn restore_snapshot_id_refuses_an_unreadable_record_when_hibernation_is_on() {
        let result = restore_snapshot_id("/wt", true, Err(anyhow::anyhow!("database is locked")));
        let Err(error) = result else {
            panic!("unreadable hibernation record must refuse restore");
        };
        let message = format!("{error:#}");
        assert!(message.contains("cannot read the hibernation record for /wt"));
        assert!(message.contains("database is locked"));
    }

    #[test]
    fn restore_snapshot_id_skips_an_unreadable_record_when_hibernation_is_off() {
        assert_eq!(
            restore_snapshot_id("/wt", false, Err(anyhow::anyhow!("database is locked"))).unwrap(),
            None
        );
    }

    #[test]
    fn restore_snapshot_id_returns_the_hibernated_snapshot() {
        for state in ["hibernated", "restoring"] {
            for enabled in [true, false] {
                assert_eq!(
                    restore_snapshot_id("/wt", enabled, Ok(Some(row(state, "0009-abcd")))).unwrap(),
                    Some("0009-abcd".into())
                );
            }
        }
    }

    #[test]
    fn restore_snapshot_id_ignores_capturing_and_empty_rows() {
        assert_eq!(
            restore_snapshot_id("/wt", true, Ok(Some(row("capturing", "0009-abcd")))).unwrap(),
            None
        );
        assert_eq!(
            restore_snapshot_id("/wt", true, Ok(Some(row("hibernated", "")))).unwrap(),
            None
        );
    }

    #[test]
    fn restore_snapshot_id_is_none_without_a_record() {
        for enabled in [true, false] {
            assert_eq!(restore_snapshot_id("/wt", enabled, Ok(None)).unwrap(), None);
        }
    }

    #[test]
    fn patch_replay_failure_is_not_hidden_by_a_matching_head() {
        let error = replay_result(70, "HEAD abc123\nTG-PARITY-ERROR:patch\n").unwrap_err();
        let failure = error
            .downcast_ref::<RestoreReplayFailure>()
            .expect("replay output should become a typed restore error");
        assert_eq!(failure.stage, syncstate::ReplayStage::Patch);
        assert!(failure.to_string().contains("Patch"));
    }

    #[test]
    fn restore_operations_use_distinct_private_staging_dirs() {
        let first = crate::parity::random_staging_dir().unwrap();
        let second = crate::parity::random_staging_dir().unwrap();
        assert_ne!(first, second);
        assert!(first.starts_with("/tmp/tg-parity-"));
        assert!(second.starts_with("/tmp/tg-parity-"));
    }

    #[test]
    fn capture_operations_use_distinct_private_staging_dirs() {
        let first = crate::parity::random_staging_dir().unwrap();
        let second = crate::parity::random_staging_dir().unwrap();
        assert_ne!(first, second);
        for dir in [&first, &second] {
            assert!(dir.starts_with("/tmp/tg-parity-"));
            assert_eq!(dir.len(), "/tmp/tg-parity-".len() + 32);
            // The capture script stages only under the private dir and never
            // falls back to the old predictable `/tmp/tg-hib.*` stem.
            let script = syncstate::capture_script_staged("/wd", dir);
            assert!(script.contains(&format!("{dir}/bundle")));
            assert!(!script.contains("tg-hib"));
            assert_eq!(
                syncstate::stage_dir_script(dir),
                format!("umask 077; mkdir -- {dir}")
            );
        }
    }

    #[test]
    fn staging_cleanup_removes_exactly_the_generated_dir() {
        let dir = crate::parity::random_staging_dir().unwrap();
        // The generated name is all shell-safe chars, so sh_quote leaves it
        // bare; anything else is single-quoted.
        assert_eq!(staging_cleanup_script(&dir), format!("rm -rf -- {dir}"));
        assert_eq!(
            staging_cleanup_script("/tmp/a dir;rm -rf /"),
            "rm -rf -- '/tmp/a dir;rm -rf /'"
        );
    }

    #[test]
    fn capture_cleanup_failure_is_logged_after_publish_and_chained_after_failure() {
        let dir = "/tmp/tg-parity-x";
        assert_eq!(finish_capture(Ok(7), Ok(()), dir).unwrap(), 7);
        // A published snapshot survives a cleanup failure.
        assert_eq!(
            finish_capture(Ok(7), Err(anyhow::anyhow!("rm failed")), dir).unwrap(),
            7
        );
        let plain =
            finish_capture::<()>(Err(anyhow::anyhow!("capture broke")), Ok(()), dir).unwrap_err();
        assert_eq!(format!("{plain:#}"), "capture broke");
        let both = finish_capture::<()>(
            Err(anyhow::anyhow!("capture broke")),
            Err(anyhow::anyhow!("rm failed")),
            dir,
        )
        .unwrap_err();
        let text = format!("{both:#}");
        assert!(text.contains("capture broke"), "{text}");
        assert!(text.contains("rm failed"), "{text}");
        assert!(text.contains(dir), "{text}");
    }

    #[test]
    fn hibernated_state_skips_an_unreadable_record() {
        assert_eq!(
            hibernated_state("/wt", Err(anyhow::anyhow!("locked"))),
            None
        );
    }

    #[test]
    fn hibernated_state_reports_whether_a_row_exists() {
        assert_eq!(hibernated_state("/wt", Ok(None)), Some(false));
        assert_eq!(
            hibernated_state("/wt", Ok(Some(row("hibernated", "x")))),
            Some(true)
        );
    }

    #[test]
    fn attached_sessions_reads_a_count() {
        assert_eq!(attached_sessions("0\n").unwrap(), 0);
        assert_eq!(attached_sessions("2\n").unwrap(), 2);
    }

    #[test]
    fn attached_sessions_skips_profile_noise_before_the_count() {
        assert_eq!(attached_sessions("Welcome to box\n\n 0 \n").unwrap(), 0);
    }

    #[test]
    fn attached_sessions_is_unknown_without_who() {
        assert!(
            attached_sessions("TG-WHO-UNAVAILABLE\n")
                .unwrap_err()
                .contains("who")
        );
    }

    #[test]
    fn attached_sessions_is_unknown_for_empty_or_garbled_output() {
        assert!(attached_sessions("").unwrap_err().contains("nothing"));
        assert!(
            attached_sessions("zero\n")
                .unwrap_err()
                .contains("unrecognised")
        );
    }

    #[test]
    fn attached_sessions_script_checks_for_who() {
        assert!(ATTACHED_SESSIONS_SCRIPT.contains("command -v who"));
        assert!(ATTACHED_SESSIONS_SCRIPT.contains("TG-WHO-UNAVAILABLE"));
    }

    #[test]
    fn sleeping_provider_kinds_need_an_awake_listing() {
        use thegn_core::config::EnvProviderKind;

        assert!(sleeps(EnvProviderKind::Sprites));
        assert!(sleeps(EnvProviderKind::Fly));
        assert!(sleeps(EnvProviderKind::Machine0));
        assert!(!sleeps(EnvProviderKind::Hetzner));
    }

    #[test]
    fn listed_awake_accepts_known_states_case_insensitively() {
        assert!(listed_awake(Some(" running ")));
        assert!(listed_awake(Some("STARTED")));
        assert!(listed_awake(Some("Active")));
        assert!(!listed_awake(Some("stopped")));
        assert!(!listed_awake(None));
    }

    #[test]
    fn listed_state_reads_ids_and_names_from_complete_and_partial_reports() {
        use thegn_svc::provider::{InventoryReport, SandboxInfo};

        let complete = InventoryReport::Complete(vec![SandboxInfo {
            id: "id-1".into(),
            name: Some("name-1".into()),
            state: Some("running".into()),
            ..SandboxInfo::default()
        }]);
        assert_eq!(listed_state(&complete, "id-1"), Some("running".into()));
        assert_eq!(listed_state(&complete, "name-1"), Some("running".into()));

        let partial = InventoryReport::Partial {
            rows: vec![SandboxInfo {
                id: "id-2".into(),
                name: Some("name-2".into()),
                state: Some("started".into()),
                ..SandboxInfo::default()
            }],
            reason: "page 2 failed".into(),
        };
        assert_eq!(listed_state(&partial, "name-2"), Some("started".into()));
        assert_eq!(listed_state(&partial, "missing"), None);
    }
}
