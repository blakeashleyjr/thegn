//! Host side of the sandbox warm/lifecycle policy: reconcile the *warm set* of
//! managed-provider sandboxes against the budget, releasing idle ones so they
//! suspend (free, filesystem preserved) instead of being held warm forever by
//! thegn's own background polling.
//!
//! "Warm" = a resident bridge is registered for the worktree's loc (a live exec
//! session that keeps the provider sandbox running). Suspending a sandbox just
//! means dropping that bridge (`svc::bridge::drop_key`) — `BridgeClient`'s `Drop`
//! kills the exec child, and the platform suspends the now-idle VM. The pure
//! ranking lives in [`thegn_core::lifecycle::decide`]; this module only gathers
//! inputs and applies the result. It runs on the hydration cadence (~5s).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use thegn_core::config::{Config, LifecycleConfig};
use thegn_core::db::PoolSpare;
use thegn_core::lifecycle::{
    DestroyReason, PoolPolicy, ReadySpare, WarmBudget, WarmCandidate, WarmInputs, decide,
    decide_pool, recyclable,
};
use thegn_core::remote::{GitLoc, WorktreeLocations};
use thegn_core::store::{PoolStore, WorkspaceStore};

const PROVISION_STALE_SECS: u64 = 20 * 60;
const CLAIM_ORPHAN_GRACE_SECS: u64 = 60;

enum LeaseProbe {
    Free(crate::pool_lease::Lease),
    Busy,
    Error,
}

enum StaleAction {
    Keep,
    Destroy(crate::pool_lease::Lease),
}

fn stale_provisioning_action(age: Option<u64>, probe: impl FnOnce() -> LeaseProbe) -> StaleAction {
    if age.is_none_or(|age| age < PROVISION_STALE_SECS) {
        return StaleAction::Keep;
    }
    match probe() {
        LeaseProbe::Free(lease) => StaleAction::Destroy(lease),
        LeaseProbe::Busy | LeaseProbe::Error => StaleAction::Keep,
    }
}

enum ClaimingAction {
    Keep,
    Quarantine(crate::pool_lease::Lease),
}

fn orphaned_claim_action(age: Option<u64>, probe: impl FnOnce() -> LeaseProbe) -> ClaimingAction {
    if age.is_some_and(|age| age < CLAIM_ORPHAN_GRACE_SECS) {
        return ClaimingAction::Keep;
    }
    match probe() {
        LeaseProbe::Free(lease) => ClaimingAction::Quarantine(lease),
        LeaseProbe::Busy | LeaseProbe::Error => ClaimingAction::Keep,
    }
}

fn same_claiming_spare(snapshot: &PoolSpare, current: &PoolSpare) -> bool {
    current.state == "claiming"
        && snapshot.sandbox_name == current.sandbox_name
        && snapshot.repo_path == current.repo_path
        && snapshot.env_name == current.env_name
        && snapshot.state == current.state
        && snapshot.created_at == current.created_at
        && snapshot.updated_at == current.updated_at
        && snapshot.checkpoint_id == current.checkpoint_id
        && snapshot.lock_hash == current.lock_hash
        && snapshot.provider_scope == current.provider_scope
        && snapshot.attempt_id == current.attempt_id
        && snapshot.resource_generation == current.resource_generation
        && snapshot.row_version == current.row_version
}

fn reconcile_claiming_row(
    db: &thegn_core::db::Db,
    spare: &PoolSpare,
    now: i64,
    probe: impl FnOnce() -> LeaseProbe,
) {
    let age = thegn_core::time_policy::age_seconds(now, spare.updated_at);
    match orphaned_claim_action(age, probe) {
        ClaimingAction::Keep => {}
        ClaimingAction::Quarantine(_lease) => {
            let current = match db.pool_spare_by_name(&spare.sandbox_name) {
                Ok(Some(current)) => current,
                Ok(None) => return,
                Err(error) => {
                    tracing::warn!(target: "thegn::lifecycle", spare = %spare.sandbox_name, %error, "failed to re-read interrupted warm-pool claim");
                    return;
                }
            };
            // Re-check the grace window on the re-read row: a claim refreshed
            // inside it is live again. An old dated claim whose lease is free
            // is just as orphaned as an undated one and must be quarantined
            // too, or it sits in `claiming` forever (never claimed, never
            // reconciled, its provider sandbox leaked).
            if !same_claiming_spare(spare, &current)
                || thegn_core::time_policy::age_seconds(now, current.updated_at)
                    .is_some_and(|age| age < CLAIM_ORPHAN_GRACE_SECS)
            {
                return;
            }
            if let Err(error) = db.quarantine_pool_spare(
                &spare.sandbox_name,
                "claiming",
                "claim was interrupted (claimer exited)",
            ) {
                tracing::warn!(target: "thegn::lifecycle", spare = %spare.sandbox_name, %error, "failed to quarantine interrupted warm-pool claim");
            } else {
                thegn_core::msg::warn(&format!(
                    "warm pool: quarantined {}: its claim was interrupted (claimer exited); reconcile inventory before reuse",
                    spare.sandbox_name
                ));
            }
        }
    }
}

/// Probe a spare's provision/claim lease without blocking.
fn spare_lease_probe(name: &str, what: &str) -> LeaseProbe {
    match crate::pool_lease::spare_lease(name) {
        Ok(lease) => LeaseProbe::Free(lease),
        Err(crate::pool_lease::LeaseError::Busy) => LeaseProbe::Busy,
        Err(crate::pool_lease::LeaseError::Io(error)) => {
            thegn_core::msg::warn(&format!(
                "warm pool: cannot check {what} lease for spare {name}: {error}; keeping row"
            ));
            LeaseProbe::Error
        }
    }
}

/// A `provisioning` row whose creation time is invalid or in the future has no
/// usable age. If its provision lease is free (no live provisioner), persist
/// the quarantine so `thegn doctor` lists it for review and the warning fires
/// once, never deleting anything. Returns whether the row still counts as an
/// in-flight provision this pass (lease busy/unknown, or the quarantine write
/// failed).
fn undated_provisioning_still_counts(
    db: &thegn_core::db::Db,
    name: &str,
    probe: impl FnOnce() -> LeaseProbe,
) -> bool {
    let LeaseProbe::Free(_lease) = probe() else {
        return true;
    };
    match db.quarantine_pool_spare(name, "provisioning", "invalid or future provisioning time") {
        Ok(()) => {
            thegn_core::msg::warn(&format!(
                "warm pool: quarantined {name}: invalid/future provisioning time; reconcile inventory; no deletion attempted"
            ));
            false
        }
        Err(error) => {
            thegn_core::msg::warn(&format!(
                "warm pool: cannot quarantine {name} (invalid/future provisioning time): {error:#}; keeping row"
            ));
            true
        }
    }
}

/// The production reconcile decision for one `provisioning` ledger row. The
/// returned bool is whether it occupies a refill slot after this pass.
fn reconcile_provisioning_row(
    db: &thegn_core::db::Db,
    spare: &PoolSpare,
    now: i64,
    probe: impl FnOnce() -> LeaseProbe,
) -> bool {
    if thegn_core::time_policy::age_seconds(now, spare.created_at).is_none() {
        return undated_provisioning_still_counts(db, &spare.sandbox_name, probe);
    }
    true
}

/// Per-worktree "last seen active/busy" timestamps, so the reconcile can apply the
/// idle TTL (the activity FSM persists state strings but not a host-clock idle
/// duration). Process-global, mirroring `hydrate::glyph_cache`.
fn last_active() -> &'static Mutex<HashMap<String, Instant>> {
    static R: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Reconcile the warm set: drop resident bridges for idle, over-budget remote
/// worktrees so their sandboxes suspend and stop being live-scanned. No-op when
/// the policy is disabled. Best-effort + cheap (a few map lookups + maybe a
/// process kill); safe to call from the hydration thread.
pub fn reconcile(
    session: &crate::session::Session,
    app_cfg: &thegn_core::config::Config,
    cfg: &LifecycleConfig,
    locations: &WorktreeLocations,
    activity: &std::collections::BTreeMap<String, thegn_core::activity::ActivityEntry>,
) {
    if !cfg.enabled {
        return;
    }
    let now = Instant::now();
    // Tab-keyed busy lookup derived from the hydration's one snapshot read.
    let states: std::collections::BTreeMap<String, String> = activity
        .values()
        .map(|e| (e.tab.clone(), e.state.clone()))
        .collect();
    let active_path: Option<String> = session.active_group().map(|g| g.path.clone());

    let mut reg = lock_recover(last_active());
    let (candidates, seen) = warm_candidates(
        session,
        locations,
        &states,
        active_path.as_deref(),
        now,
        &mut reg,
    );
    // Prune vanished worktrees from the clock.
    reg.retain(|p, _| seen.contains(p));
    drop(reg);

    let decision = decide(&WarmInputs {
        active_worktree: active_path,
        budget: WarmBudget {
            enabled: true,
            max_warm: cfg.max_warm,
            idle_ttl_secs: cfg.idle_ttl_secs,
            keep_active_warm: cfg.keep_active_warm,
            keep_busy_warm: cfg.keep_busy_warm,
        },
        candidates,
    });

    for wt in &decision.suspend {
        let loc = locations.loc(Path::new(wt));
        // Providers that don't self-suspend (machine0/fly) keep billing an idle VM
        // unless thegn explicitly parks it — dropping the bridge alone (the
        // sprites path, where Firecracker auto-idles) isn't enough. Do this BEFORE
        // dropping the bridge so a live control read can't wake it back up.
        explicit_park(app_cfg, wt, &loc);
        if let Some(key) = thegn_svc::bridge::bridge_key(&loc) {
            thegn_svc::bridge::drop_key(&key);
            tracing::debug!(
                target: "thegn::lifecycle",
                worktree = %wt,
                "suspended idle sandbox (dropped resident bridge)"
            );
        }
    }
}

fn warm_candidates(
    session: &crate::session::Session,
    locations: &WorktreeLocations,
    states: &std::collections::BTreeMap<String, String>,
    active_path: Option<&str>,
    now: Instant,
    reg: &mut HashMap<String, Instant>,
) -> (Vec<WarmCandidate>, HashSet<String>) {
    let mut candidates: Vec<WarmCandidate> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for g in &session.worktrees {
        if g.path.is_empty() || !seen.insert(g.path.clone()) {
            continue;
        }
        let loc = locations.loc(Path::new(&g.path));
        if !loc.is_remote() {
            continue;
        }
        let currently_warm = thegn_svc::bridge::for_loc(&loc).is_some();
        let busy = states.get(&g.name).is_some_and(|state| state == "active");
        let is_active = active_path == Some(g.path.as_str());
        // Refresh the activity clock while active/busy; otherwise let it age.
        if busy || is_active {
            reg.insert(g.path.clone(), now);
        }
        let last = *reg.entry(g.path.clone()).or_insert(now);
        let idle_secs = now.saturating_duration_since(last).as_secs();
        candidates.push(WarmCandidate {
            worktree: g.path.clone(),
            is_remote: true,
            // The active/background pane holds its OWN interactive exec session
            // independent of the resident bridge, so dropping the bridge never
            // kills a pane; `is_active`/`busy` already protect the focused/working
            // worktree. Treat panes as not-held here (bridge is what we manage).
            has_pane: false,
            busy,
            idle_secs,
            last_active_rank: idle_secs,
            currently_warm,
        });
    }
    (candidates, seen)
}

/// Explicitly `vm_suspend`/stop an idle worktree's sandbox when its provider is
/// scale-to-zero but does NOT self-suspend (machine0, fly). Best-effort + bounded
/// (a couple of provider API calls on the hydration thread, off the event loop);
/// idempotent (a no-op if the provider self-idles, doesn't support it, or is
/// already parked). Clears the machine0 bridge's endpoint cache so a control read
/// can't attach to the just-parked VM.
fn explicit_park(app_cfg: &thegn_core::config::Config, worktree: &str, loc: &GitLoc) {
    use std::path::{Path, PathBuf};
    use thegn_core::store::WorkspaceStore;
    if !loc.is_remote() {
        return;
    }
    let repo_root: PathBuf = thegn_core::db::Db::open()
        .ok()
        .and_then(|db| db.repo_root_for(worktree).ok().flatten())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| thegn_core::repo::main_worktree(Path::new(worktree)))
        .unwrap_or_else(|| PathBuf::from(worktree));
    let selected = park_selection(
        worktree,
        thegn_core::db::Db::open()
            .and_then(|db| db.effective_env_checked(worktree, &repo_root.to_string_lossy())),
    );
    let Some(selected) = selected else {
        return;
    };
    let env = app_cfg.resolve_env(
        &repo_root,
        loc,
        Path::new(worktree),
        &thegn_core::sandbox_pin::EnvSelection {
            name: selected.clone(),
            profile: None,
        },
    );
    let Some(envc) = app_cfg.env.get(&env.name) else {
        return;
    };
    let pc = &envc.provider;
    let kind = pc.provider.trim();
    if !thegn_core::config::provider_scale_to_zero(kind)
        || thegn_core::config::provider_self_suspends(kind)
    {
        return; // self-suspends (sprites) or not scale-to-zero (VPS) ⇒ nothing to do
    }
    // A mosh pane can't survive its VM being parked: mosh holds a UDP session with
    // no TCP/ssh connection, and a suspend kills mosh-server / changes the IP on
    // resume — the pane just hangs ("Nothing received from server"). Unlike ssh
    // (which drops → the pane exits → refocus respawns + resumes the VM), mosh
    // never recovers. So keep a mosh worktree's VM warm while its tab is open; it
    // is still parked/destroyed on close via teardown.
    if pc.transport == thegn_core::config::RemoteTransport::Mosh {
        return;
    }
    let thegn_core::placement::Placement::Provider(p) = &env.placement else {
        return;
    };
    let id = match crate::provider_factory::sandbox_id_for(worktree, &p.id) {
        Ok(id) => id,
        Err(error) => {
            tracing::debug!(target: "thegn::lifecycle", worktree = %worktree, error = %format!("{error:#}"), "explicit park skipped: binding unreadable");
            return;
        }
    };
    let Some(provider) = crate::provider_factory::provider_for_named(pc, &id) else {
        return;
    };
    let outcome = crate::agent::block_on_provider(|| async { provider.suspend(&id).await });
    if report_park_outcome(worktree, &id, &outcome) {
        crate::machine0_bridge::clear(&id);
    }
}

fn report_park_outcome(worktree: &str, sandbox: &str, outcome: &anyhow::Result<()>) -> bool {
    match outcome {
        Ok(()) => {
            tracing::debug!(target: "thegn::lifecycle", worktree = %worktree, sandbox = %sandbox, "explicitly parked idle VM");
            true
        }
        Err(error) => {
            tracing::warn!(target: "thegn::lifecycle", worktree = %worktree, sandbox = %sandbox, error = %format!("{error:#}"), "explicit park failed: the idle VM is still running");
            false
        }
    }
}

fn park_selection(worktree: &str, read: anyhow::Result<Option<String>>) -> Option<Option<String>> {
    match read {
        Ok(selected) => Some(selected),
        Err(error) => {
            tracing::warn!(target: "thegn::lifecycle", worktree = %worktree, error = %format!("{error:#}"), "explicit park skipped: the environment selection could not be read");
            None
        }
    }
}

/// Seconds since `worktree` was last seen active/busy by the warm reconcile's
/// clock, or `None` if it hasn't been observed this session. The clock starts
/// at process start (first observation), so a fresh thegn never hibernates
/// anything immediately after launch. Consumed by the hibernator.
pub(crate) fn idle_secs(worktree: &str) -> Option<u64> {
    idle_secs_in(last_active(), worktree)
}

/// `idle_secs` against an explicit clock. Recovers a poisoned lock the same
/// way `reconcile` does, so a panic while the clock was held never makes every
/// worktree read as "never observed" (which silently disables hibernation).
fn idle_secs_in(clock: &Mutex<HashMap<String, Instant>>, worktree: &str) -> Option<u64> {
    lock_recover(clock)
        .get(worktree)
        .map(|t| t.elapsed().as_secs())
}

/// The sidebar warm-pool chip's latest value, computed OFF-loop and mirrored
/// into the model by the event loop: `(worktree it was computed for,
/// Some((ready, target)) when a pool applies)`. The worktree key lets the
/// loop drop a stale chip the moment the active worktree changes instead of
/// showing the previous workspace's numbers for up to a throttle window.
/// Same global-holder pattern as `hydrate::glyph_cache`.
#[allow(clippy::type_complexity)]
pub(crate) fn pool_chip() -> &'static Mutex<Option<(String, Option<(usize, usize)>)>> {
    static CHIP: OnceLock<Mutex<Option<(String, Option<(usize, usize)>)>>> = OnceLock::new();
    CHIP.get_or_init(|| Mutex::new(None))
}

/// Resolve the `(repo_root, repo, env_name)` triple the warm pool operates on
/// for the active worktree — using the worktree's EFFECTIVE env (its DB
/// selection, falling back through the normal repo/global layering via
/// `resolve_env`), never the bare ambient default: reconciling under the default
/// while the worktree runs a picked env warms — and claims! — spares for the
/// wrong env (the phantom-spare / bare-sprite-shell incident). A failed selection
/// read is an error; no caller may fall back to the default env.
pub fn pool_context(
    db: &thegn_core::db::Db,
    cfg: &Config,
    wt: &str,
    loc: &GitLoc,
) -> anyhow::Result<(std::path::PathBuf, String, String)> {
    let repo_root = db
        .repo_root_for(wt)
        .ok()
        .flatten()
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| thegn_core::repo::main_worktree(Path::new(wt)))
        .unwrap_or_else(|| std::path::PathBuf::from(wt));
    let repo = repo_root.to_string_lossy().into_owned();
    let env_name = pool_env(
        cfg,
        &repo_root,
        loc,
        wt,
        db.effective_env_checked(wt, &repo),
    )?;
    Ok((repo_root, repo, env_name))
}

fn pool_env(
    cfg: &Config,
    repo_root: &Path,
    loc: &GitLoc,
    wt: &str,
    read: anyhow::Result<Option<String>>,
) -> anyhow::Result<String> {
    use anyhow::Context as _;
    let selected = read.with_context(|| {
        format!("warm pool: cannot read the environment selection for {wt}; no pool changes made")
    })?;
    Ok(cfg
        .resolve_env(
            repo_root,
            loc,
            Path::new(wt),
            &thegn_core::sandbox_pin::EnvSelection {
                name: selected.clone(),
                profile: None,
            },
        )
        .name)
}

/// Hard ceiling on the resolved pool target — a runaway guard so no config typo or
/// stuck hotkey can spin up an unbounded fleet. Idle scale-to-zero spares are
/// ~free, but PROVISIONING them is not (compute + the subscription's active-sprite
/// cap), so the pool is bounded no matter how it was configured.
pub const POOL_TARGET_CEILING: usize = 8;

/// The effective warm-pool target for `(repo, env)`, resolved in precedence order
/// and clamped to [`POOL_TARGET_CEILING`]. The pool is **off by default** — it is
/// strictly opt-in:
///
/// 1. An explicit runtime override in the DB (the `+`/`-` hotkey, per repo+env) —
///    including a deliberate `0` to turn the pool off.
/// 2. An explicit `[lifecycle.pool] size`.
/// 3. Otherwise off (`0`). (No provider-aware auto-default: idle spares consumed
///    provider quota — fatal on a low-limit account like machine0's 3-VM cap — and
///    the claim path never ran for a fresh worktree, so the spares were pure cost.)
///
/// A pool-target read error is returned to the caller, never replaced by the
/// configured size.
pub fn effective_pool_target(
    db: &thegn_core::db::Db,
    cfg: &Config,
    repo: &str,
    env: &str,
) -> anyhow::Result<usize> {
    if env_refuses_spares(cfg, env) {
        return Ok(0);
    }
    resolve_pool_target(db.pool_target(repo, env), cfg.lifecycle.pool.size)
}

/// Whether `env`'s provider kind never gets warm-pool spares, whatever the
/// configured size or a runtime override says. Vercel: a spare is a sandbox
/// created in the background, and only an explicit open/provision may create
/// (or resume) one, so its target is always 0.
fn env_refuses_spares(cfg: &Config, env: &str) -> bool {
    cfg.env.get(env).is_some_and(|e| {
        thegn_core::config::EnvProviderKind::of(&e.provider.provider)
            == thegn_core::config::EnvProviderKind::Vercel
    })
}

fn resolve_pool_target(
    read: anyhow::Result<Option<i64>>,
    configured: usize,
) -> anyhow::Result<usize> {
    let target = match read? {
        Some(target) => usize::try_from(target.max(0)).unwrap_or(usize::MAX),
        None => configured,
    };
    Ok(target.min(POOL_TARGET_CEILING))
}

/// Immediately refill the pool after a claim consumed a spare: re-run the
/// reconcile for `worktree`'s `(repo, env)` right now instead of waiting for the
/// next ~8s maintainer tick, so a parked spare is ready again for the next open.
/// Only in the TUI process: a CLI or daemon process may exit mid-provision (b175 H3).
/// Runs on its own thread (DB + provider work) and is a no-op for a local
/// worktree. The UI pool chip refreshes on the next maintainer tick (the refill
/// itself is a minutes-long provision), so no waker is threaded here.
fn refill_allowed(tui_active: bool) -> bool {
    tui_active
}

/// The out-of-TUI refill hint. Keep the command path-free so it is safe to
/// paste into any interactive shell; the CLI defaults to the current worktree.
fn pool_fill_hint(worktree: &str) -> String {
    let display_worktree = thegn_core::terminal_text::display_text(worktree);
    let worktree = crate::provision_recover::sanitize_detail(&display_worktree);
    format!(
        "warm pool for {worktree} is one spare short; the thegn TUI refills it, or run: thegn env pool-fill from this worktree"
    )
}

pub fn refill_pool_after_claim(cfg: &Config, worktree: &str) {
    if !refill_allowed(thegn_core::msg::tui_active()) {
        thegn_core::msg::info(&pool_fill_hint(worktree));
        return;
    }
    let cfg = cfg.clone();
    let worktree = worktree.to_string();
    thegn_core::thread_name::spawn_named("thegn-pool-fill", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background); // Background: warm-spare provisioning.
        let loc = GitLoc::for_worktree(Path::new(&worktree));
        if !loc.is_remote() {
            return;
        }
        let Ok(db) = thegn_core::db::Db::open() else {
            return;
        };
        let (repo_root, _repo, env_name) = match pool_context(&db, &cfg, &worktree, &loc) {
            Ok(context) => context,
            Err(error) => {
                tracing::warn!(target: "thegn::lifecycle", worktree = %worktree, error = %format!("{error:#}"), "warm pool refill skipped");
                return;
            }
        };
        if let PoolReconcile::Halted(halt) = reconcile_pool(&cfg, &repo_root, &env_name, || {}) {
            tracing::debug!(
                target: "thegn::lifecycle",
                message = %halt.message,
                "warm pool refill halted; the next maintainer tick reports it"
            );
        }
    });
}

/// Why warm-pool reconciliation stopped without changing the pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolHalt {
    pub message: String,
}

/// The outcome of one `reconcile_pool` pass.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum PoolReconcile {
    Ran,
    Busy,
    Halted(PoolHalt),
}

fn spares_or_halt(
    read: anyhow::Result<Vec<PoolSpare>>,
    repo: &str,
    env_name: &str,
) -> Result<Vec<PoolSpare>, PoolHalt> {
    match read {
        Ok(spares) => Ok(spares),
        Err(error) => {
            let message = format!(
                "warm pool: cannot read the spare ledger for {repo} ({env_name}): {error:#}; no pool changes made"
            );
            thegn_core::msg::warn(&message);
            Err(PoolHalt { message })
        }
    }
}

/// The halt message to show for `(repo, env)`, or None: a halt toasts only when
/// it is new or its text changed; `Ran` clears the latch; `Busy` leaves it
/// unchanged.
pub(crate) fn halt_toast(repo: &str, env_name: &str, outcome: &PoolReconcile) -> Option<String> {
    static HALTS: OnceLock<Mutex<HashMap<(String, String), String>>> = OnceLock::new();
    let mut latched = HALTS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    latch_halt(&mut latched, repo, env_name, outcome)
}

fn latch_halt(
    latched: &mut HashMap<(String, String), String>,
    repo: &str,
    env_name: &str,
    outcome: &PoolReconcile,
) -> Option<String> {
    let key = (repo.to_string(), env_name.to_string());
    match outcome {
        PoolReconcile::Halted(halt) => {
            if latched.get(&key) == Some(&halt.message) {
                None
            } else {
                latched.insert(key, halt.message.clone());
                Some(halt.message.clone())
            }
        }
        PoolReconcile::Ran => {
            latched.remove(&key);
            None
        }
        PoolReconcile::Busy => None,
    }
}

/// Report a DB lookup failure from the maintainer tick before it has a repo/env
/// pair to reconcile. The worktree is the stable fallback key until the DB is
/// available again.
pub(crate) fn pool_ledger_open_failed(worktree: &str) -> Option<String> {
    let message = "warm pool: cannot open ledger for reconciliation; no pool changes made";
    halt_toast(
        worktree,
        "",
        &PoolReconcile::Halted(PoolHalt {
            message: message.to_string(),
        }),
    )
}

/// Report a selection lookup failure from the maintainer tick before it has a
/// repo/env pair to reconcile. The worktree is the stable fallback key.
pub(crate) fn pool_selection_read_failed(worktree: &str, error: &anyhow::Error) -> Option<String> {
    let message = format!(
        "warm pool: cannot read environment selection for {worktree}; no pool changes made ({error:#})"
    );
    halt_toast(worktree, "", &PoolReconcile::Halted(PoolHalt { message }))
}

/// Clear the fallback pre-reconcile failure latch once the maintainer can
/// resolve the worktree's normal repo/env key again.
pub(crate) fn clear_pool_pre_reconcile_failure(worktree: &str) {
    halt_toast(worktree, "", &PoolReconcile::Ran);
}

/// Reconcile the warm-spare POOL for one `(repo, env)`: create spares toward the
/// target and destroy over-target/idle ones. Runs on a background thread (each
/// spare provision is minutes); destroys are quick + synchronous, creates are
/// spawned concurrently (each marks itself `provisioning` in the DB immediately,
/// so a re-entrant tick won't double-provision). `notify` pulses the UI when the
/// pool changes. No-op unless the pool is enabled for this (repo, env).
pub fn reconcile_pool<N>(cfg: &Config, repo_root: &Path, env_name: &str, notify: N) -> PoolReconcile
where
    N: Fn() + Clone + Send + 'static,
{
    let repo = repo_root.to_string_lossy().into_owned();
    let _pool_lease = match crate::pool_lease::pool_lease(&repo, env_name) {
        Ok(lease) => lease,
        Err(crate::pool_lease::LeaseError::Busy) => {
            tracing::debug!(target: "thegn::lifecycle", %repo, %env_name, "warm pool reconcile skipped: lease busy");
            return PoolReconcile::Busy;
        }
        Err(crate::pool_lease::LeaseError::Io(error)) => {
            let message = format!(
                "warm pool: cannot establish reconcile lease for {repo} ({env_name}): {error}"
            );
            thegn_core::msg::warn(&message);
            return PoolReconcile::Halted(PoolHalt { message });
        }
    };
    let Ok(db) = thegn_core::db::Db::open() else {
        let message =
            "warm pool: cannot open ledger for reconciliation; no pool changes made".to_string();
        thegn_core::msg::warn(&message);
        return PoolReconcile::Halted(PoolHalt { message });
    };
    let target = match effective_pool_target(&db, cfg, &repo, env_name) {
        Ok(target) => target,
        Err(error) => {
            let message = format!(
                "warm pool: cannot read the pool target for {repo} ({env_name}): {error:#}; no pool changes made"
            );
            thegn_core::msg::warn(&message);
            return PoolReconcile::Halted(PoolHalt { message });
        }
    };
    let max_idle = cfg.lifecycle.pool.max_idle_secs;

    let spares = match spares_or_halt(db.pool_spares_for(&repo, env_name), &repo, env_name) {
        Ok(spares) => spares,
        Err(halt) => return PoolReconcile::Halted(halt),
    };
    // Nothing configured and nothing to clean up ⇒ cheap no-op.
    if target == 0 && spares.is_empty() {
        return PoolReconcile::Ran;
    }
    // Idle policy by provider billing model: a scale-to-zero provider (sprites)
    // parks idle spares for free — aging them out just discards provisioning for
    // $0 — while a billed-when-stopped provider (VPS) must age them out to reclaim
    // spend. Unknown/unconfigured ⇒ the safe AgeOut default (never leak).
    let policy = if cfg
        .env
        .get(env_name)
        .is_some_and(|e| e.provider.scale_to_zero())
    {
        PoolPolicy::ParkIdle
    } else {
        PoolPolicy::AgeOut
    };
    // The current lockfile: keys both the per-spare staleness flag below and the
    // recycle-vs-destroy decision in the destroy loop.
    let current_lock = crate::provision_gate::flake_lock_hash(repo_root);
    let now = thegn_core::util::now();
    // A spare stuck in `provisioning` past this is ORPHANED — its provision task
    // died with a previous thegn session (a restart drops the in-flight thread),
    // or hung. Without clearing it, `decide_pool` counts it as in-flight FOREVER
    // (`create = target - (ready + provisioning)` → 0) so the pool never refills
    // and no warm spare appears. Destroy stale ones so a replacement is created; a
    // genuinely in-flight provision (clone + nix + seeded devShell) finishes well
    // under this ceiling. (`provisioning` rows don't heartbeat, so age = created_at.)
    let mut provisioning = 0usize;
    for s in spares.iter().filter(|s| s.state == "provisioning") {
        let Some(age) = thegn_core::time_policy::age_seconds(now, s.created_at) else {
            if reconcile_provisioning_row(&db, s, now, || {
                spare_lease_probe(&s.sandbox_name, "undated provisioning")
            }) {
                provisioning += 1;
            }
            continue;
        };
        match stale_provisioning_action(Some(age), || {
            match crate::pool_lease::spare_lease(&s.sandbox_name) {
                Ok(lease) => LeaseProbe::Free(lease),
                Err(crate::pool_lease::LeaseError::Busy) => LeaseProbe::Busy,
                Err(crate::pool_lease::LeaseError::Io(error)) => {
                    thegn_core::msg::warn(&format!(
                        "warm pool: cannot check provision lease for stale spare {}: {error}; keeping row",
                        s.sandbox_name
                    ));
                    LeaseProbe::Error
                }
            }
        }) {
            StaleAction::Keep => provisioning += 1,
            StaleAction::Destroy(spare_lease) => {
                thegn_core::msg::warn(&format!(
                    "warm pool: clearing stale provisioning spare {} (orphaned by a prior \
                     session or hung) so the pool refills",
                    s.sandbox_name
                ));
                drop(spare_lease);
                if let Err(error) = crate::provision_gate::destroy_spare(cfg, env_name, s) {
                    // best-effort: stale-spare cleanup: a failed destroy is retried on the next reconcile
                    thegn_core::msg::warn(&format!(
                        "warm pool: stale spare {} destroy failed; keeping it for retry: {error:#}",
                        s.sandbox_name
                    ));
                    provisioning += 1;
                }
                notify();
            }
        }
    }
    for s in spares.iter().filter(|s| s.state == "claiming") {
        reconcile_claiming_row(&db, s, now, || {
            match crate::pool_lease::spare_lease(&s.sandbox_name) {
                Ok(lease) => LeaseProbe::Free(lease),
                Err(crate::pool_lease::LeaseError::Busy) => LeaseProbe::Busy,
                Err(crate::pool_lease::LeaseError::Io(error)) => {
                    thegn_core::msg::warn(&format!(
                        "warm pool: cannot check claim lease for spare {}: {error}; keeping row",
                        s.sandbox_name
                    ));
                    LeaseProbe::Error
                }
            }
        });
    }
    let ready: Vec<ReadySpare> = spares
        .iter()
        .filter(|s| s.state == "ready")
        .map(|s| ReadySpare {
            name: s.sandbox_name.clone(),
            idle_secs: thegn_core::time_policy::age_seconds(now, s.updated_at).unwrap_or(0),
            // A ready spare whose base was built against a different flake.lock
            // than the repo's current one must rotate even while parked — else a
            // ParkIdle pool serves a stale toolchain forever. Only meaningful once
            // the repo HAS a lockfile (empty current ⇒ nothing to compare).
            lock_stale: !current_lock.is_empty()
                && s.lock_hash.as_deref().unwrap_or("") != current_lock,
        })
        .collect();

    let mut action = decide_pool(target, provisioning, &ready, policy, max_idle);
    // Only a CONFIGURED provider env can host spares — for anything else
    // (notably the implicit "default" env) provisioning "succeeds" instantly as
    // a no-op, minting a phantom `ready` spare whose claim then skips the real
    // worktree provision (the bare-sprite-shell bug). Creates are refused;
    // destroys + the stale sweep above still run so leftover rows drain.
    if !crate::provision_gate::poolable_env(cfg, env_name) {
        action.create = 0;
    }
    for (name, reason) in &action.destroy {
        let Some(snapshot) = spares
            .iter()
            .find(|spare| spare.sandbox_name == *name && spare.state == "ready")
        else {
            continue;
        };
        let _spare_lease = match crate::pool_lease::spare_lease(name) {
            Ok(lease) => lease,
            Err(crate::pool_lease::LeaseError::Busy) => continue,
            Err(crate::pool_lease::LeaseError::Io(error)) => {
                thegn_core::msg::warn(&format!(
                    "warm pool: cannot lease spare {name} for reconcile: {error}"
                ));
                continue;
            }
        };
        let current = thegn_core::db::Db::open()
            .and_then(|db| db.pool_spare_by_name(name))
            .ok()
            .flatten();
        let Some(spare) = current.filter(|current| same_ready_spare(snapshot, current)) else {
            continue;
        };
        // A STALE spare (aged past max_idle) whose provisioned-base checkpoint is
        // still fresh (same flake.lock) is RECYCLED: an in-place restore resets it
        // to the pristine provisioned state + resets its idle clock — no destroy,
        // no minutes-long rebuild. Over-TARGET spares are genuinely surplus
        // (recycling keeps them over target), so those always destroy; so does a
        // stale spare whose restore fails or that has no usable checkpoint.
        let recycled = *reason == DestroyReason::Stale
            && recycle_spare_with_lease(cfg, env_name, &spare, &current_lock, &_spare_lease);
        if !recycled
            && let Err(error) = crate::provision_gate::destroy_spare_with_lease(
                cfg,
                env_name,
                &spare,
                &_spare_lease,
            )
        {
            thegn_core::msg::warn(&format!(
                "warm pool: spare {name} destroy failed; kept for retry on the next reconcile: {error:#}"
            ));
        }
        notify();
    }
    let mut reservations = Vec::new();
    for _ in 0..action.create {
        match crate::provision_gate::reserve_spare(repo_root, env_name) {
            Ok(spare) => reservations.push(spare),
            Err(error) => {
                thegn_core::msg::warn(&format!(
                    "warm pool: cannot reserve spare before provisioning: {error:#}"
                ));
                break;
            }
        }
    }
    for spare in reservations {
        let cfg = cfg.clone();
        let repo_root = repo_root.to_path_buf();
        let env_name = env_name.to_string();
        let notify = notify.clone();
        // Reservation and its lease precede this thread, so concurrent ticks see
        // every create in the ledger before any provider work begins.
        thegn_core::thread_name::spawn_named("thegn-pool-new", move || {
            crate::platform::qos::set_self(crate::platform::qos::Qos::Background); // Background: warm-spare provisioning.
            match crate::provision_gate::provision_reserved(
                &cfg,
                &repo_root,
                &env_name,
                spare,
                |_| {},
            ) {
                Ok(name) => {
                    tracing::debug!(target: "thegn::lifecycle", %name, "warm spare ready");
                    notify();
                }
                Err(e) => thegn_core::msg::warn(&format!("warm pool: spare provision failed: {e}")),
            }
        });
    }
    notify();
    PoolReconcile::Ran
}

/// Ceiling for one in-place restore (a Sprites checkpoint restore is ~seconds;
/// this only bounds a hung request so the reconcile/delete thread can't stall).
const RESTORE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// What the provider's checkpoint list says about a spare's base checkpoint.
#[derive(Debug, PartialEq, Eq)]
enum CheckpointCheck {
    Present,
    Absent,
    Unknown(String),
}

fn checkpoint_check(
    listed: anyhow::Result<Vec<thegn_svc::provider::CheckpointInfo>>,
    cp: &str,
) -> CheckpointCheck {
    match listed {
        Ok(checkpoints) if checkpoints.iter().any(|checkpoint| checkpoint.id == cp) => {
            CheckpointCheck::Present
        }
        Ok(_) => CheckpointCheck::Absent,
        Err(error) => CheckpointCheck::Unknown(format!("{error:#}")),
    }
}

/// Recycle one spare by restoring it in place from its provisioned-base
/// checkpoint, then mark its row `ready` again (checkpoint kept, idle clock
/// reset). `false` when the spare isn't recyclable (no checkpoint / lock-hash
/// drift / provider can't) or the restore fails — the caller destroys instead.
fn recycle_spare(cfg: &Config, env_name: &str, spare: &PoolSpare, current_lock: &str) -> bool {
    let Ok(lease) = crate::pool_lease::spare_lease(&spare.sandbox_name) else {
        return false;
    };
    recycle_spare_with_lease(cfg, env_name, spare, current_lock, &lease)
}

fn recycle_spare_with_lease(
    cfg: &Config,
    env_name: &str,
    spare: &PoolSpare,
    current_lock: &str,
    _lease: &crate::pool_lease::Lease,
) -> bool {
    // The kill-switch: `[lifecycle.pool] recycle = false` restores the
    // always-destroy behavior on every path (reconcile-stale AND
    // worktree-delete both route through here).
    if !cfg.lifecycle.pool.recycle {
        return false;
    }
    if !recyclable(
        spare.checkpoint_id.as_deref(),
        spare.lock_hash.as_deref().unwrap_or(""),
        current_lock,
    ) {
        return false;
    }
    let current = thegn_core::db::Db::open()
        .and_then(|db| db.pool_spare_by_name(&spare.sandbox_name))
        .ok()
        .flatten();
    if !current.as_ref().is_some_and(|row| {
        row.repo_path == spare.repo_path
            && row.env_name == spare.env_name
            && row.state == spare.state
            && row.checkpoint_id == spare.checkpoint_id
            && row.lock_hash == spare.lock_hash
            && row.created_at == spare.created_at
            && row.updated_at == spare.updated_at
    }) {
        return false;
    }
    let name = spare.sandbox_name.as_str();
    let cp = spare.checkpoint_id.as_deref().unwrap_or_default();
    let Some(env) = cfg.env.get(env_name) else {
        return false;
    };
    if env.provider.host_cache {
        thegn_core::msg::warn(&format!(
            "warm pool: refusing checkpoint reuse for {name}; host-cache store trust scope is not recorded"
        ));
        return false;
    }
    let Some(provider) = crate::agent::provider_for_named(&env.provider, name) else {
        return false;
    };
    if !provider.caps().checkpoints {
        return false;
    }
    // The provider must confirm the checkpoint exists before we trust a
    // restore: Sprites reports success for unknown checkpoint ids, which can
    // leave the spare in an unknown state. An unreadable list cannot prove the
    // checkpoint is present, so destroy instead of recycling.
    match checkpoint_check(
        crate::agent::block_on_provider(|| async { provider.list_checkpoints(name).await }),
        cp,
    ) {
        CheckpointCheck::Present => {}
        CheckpointCheck::Absent => {
            thegn_core::msg::warn(&format!(
                "warm pool: checkpoint {cp} for {name} no longer exists; destroying instead of recycling"
            ));
            return false;
        }
        CheckpointCheck::Unknown(error) => {
            thegn_core::msg::warn(&format!(
                "warm pool: cannot verify checkpoint {cp} for {name} ({error}); destroying instead of recycling"
            ));
            return false;
        }
    }
    let repo_root = Path::new(&spare.repo_path);
    let ctx = thegn_core::repo::main_worktree(repo_root).unwrap_or_else(|| repo_root.to_path_buf());
    let loc = match GitLoc::for_worktree_op(&ctx, "warm pool recycle") {
        Ok(loc) => loc,
        Err(error) => {
            thegn_core::msg::warn(&format!(
                "warm pool: cannot resolve the network policy for {name} ({error}); destroying instead of recycling"
            ));
            return false;
        }
    };
    let resolved = cfg.resolve_env(
        repo_root,
        &loc,
        &ctx,
        &thegn_core::sandbox_pin::EnvSelection::named(env_name),
    );
    let restored = crate::agent::block_on_provider(|| async {
        tokio::time::timeout(RESTORE_TIMEOUT, provider.restore(name, cp))
            .await
            .unwrap_or_else(|_| {
                Err(anyhow::anyhow!(
                    "restore timed out after {}s",
                    RESTORE_TIMEOUT.as_secs()
                ))
            })
    });
    match restored {
        Ok(()) => {
            if let Err(error) = crate::egress_admit::reverify_restored_egress(
                &crate::egress_admit::BlockingProviderEgress {
                    provider: &provider,
                },
                provider.caps().egress,
                name,
                cp,
                &resolved.sandbox.network_allow,
                &resolved.sandbox.network_block,
            ) {
                thegn_core::msg::warn(&format!("warm pool: {error:#}; destroying it instead"));
                return false;
            }
            if crate::egress_admit::lists_unenforced(
                provider.caps().egress,
                &resolved.sandbox.network_allow,
                &resolved.sandbox.network_block,
            ) {
                crate::egress_admit::warn_unsupported_once(
                    crate::egress_admit::provider_label(&provider),
                    name,
                );
            }
            // Re-assert the provisioned marker: it is written AFTER the
            // checkpoint step (agent.rs), so the checkpoint a restore reverts
            // to does NOT contain it — without this, a claiming worktree would
            // see no marker and needlessly re-provision, negating the recycle.
            // Best-effort re-assert of the provisioned marker (it is written
            // post-checkpoint in agent.rs, so a restore reverts to a fs without
            // it). Not load-bearing for correctness: the CLAIM path skips
            // provisioning outright, so at worst the eager path re-provisions
            // once, idempotently. A cold just-restored sprite may reject this
            // write; that is fine.
            let workdir = crate::provider_workdir::resolve(&env.provider, name);
            let marker = thegn_core::envplan::EnvPlan::marker_path(&workdir);
            let _ = crate::agent::block_on_provider(|| async {
                // best-effort: marker write: a failed touch just re-runs init on the next claim
                provider.write(name, &marker, b"ok\n").await
            });
            let published = thegn_core::db::Db::open()
                .and_then(|db| db.recycle_pool_spare(spare, cp, current_lock));
            if let Err(error) = published {
                thegn_core::msg::warn(&format!(
                    "warm pool: restored spare {name}, but could not publish its recycled generation: {error:#}"
                ));
                return false;
            }
            tracing::debug!(
                target: "thegn::lifecycle",
                %name, checkpoint = %cp,
                "recycled spare via restore-in-place"
            );
            true
        }
        Err(e) => {
            thegn_core::msg::warn(&format!(
                "warm pool: restore-in-place of {name} failed ({e}); destroying it instead"
            ));
            false
        }
    }
}

fn same_ready_spare(snapshot: &PoolSpare, current: &PoolSpare) -> bool {
    current.state == "ready"
        && snapshot.sandbox_name == current.sandbox_name
        && snapshot.repo_path == current.repo_path
        && snapshot.env_name == current.env_name
        && snapshot.state == current.state
        && snapshot.checkpoint_id == current.checkpoint_id
        && snapshot.lock_hash == current.lock_hash
        && snapshot.created_at == current.created_at
        && snapshot.updated_at == current.updated_at
        && snapshot.attempt_id == current.attempt_id
        && snapshot.resource_generation == current.resource_generation
        && snapshot.row_version == current.row_version
}

/// Pure eligibility for the worktree-delete recycle: the sandbox must be a
/// CLAIMED pool spare of this env whose provisioned-base checkpoint is still
/// fresh against the current `flake.lock`. Returns the checkpoint to restore.
fn claimed_recycle_checkpoint(
    spare: &PoolSpare,
    env_name: &str,
    current_lock: &str,
) -> Option<String> {
    (spare.state == "claimed"
        && spare.env_name == env_name
        && recyclable(
            spare.checkpoint_id.as_deref(),
            spare.lock_hash.as_deref().unwrap_or(""),
            current_lock,
        ))
    .then(|| spare.checkpoint_id.clone().unwrap_or_default())
}

/// What the worktree-delete path does with a provider sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteRecycle {
    /// A claimed spare was restored in place and returned to the pool.
    Recycled,
    /// Destroy the sandbox; `pool_spare` says whether its ledger row should be
    /// dropped after the provider confirms the destroy.
    Destroy { pool_spare: bool },
}

/// Worktree-delete path: restore a recyclable claimed spare in place, or defer
/// a spare's ledger deletion until its provider sandbox has been destroyed.
pub fn recycle_claimed_on_delete(cfg: &Config, env_name: &str, name: &str) -> DeleteRecycle {
    let Ok(db) = thegn_core::db::Db::open() else {
        return DeleteRecycle::Destroy { pool_spare: false };
    };
    delete_disposition(&db, cfg, env_name, name)
}

fn delete_disposition(
    db: &thegn_core::db::Db,
    cfg: &Config,
    env_name: &str,
    name: &str,
) -> DeleteRecycle {
    delete_disposition_with(db, cfg, env_name, name, |cfg, env_name, spare, lock| {
        recycle_spare(cfg, env_name, spare, lock)
    })
}

fn delete_disposition_with(
    db: &thegn_core::db::Db,
    cfg: &Config,
    env_name: &str,
    name: &str,
    recycle: impl FnOnce(&Config, &str, &PoolSpare, &str) -> bool,
) -> DeleteRecycle {
    let spare = match db.pool_spare_by_name(name) {
        Ok(Some(spare)) => spare,
        Ok(None) => return DeleteRecycle::Destroy { pool_spare: false },
        Err(error) => {
            tracing::warn!(
                target: "thegn::lifecycle",
                %error,
                spare = name,
                "cannot read the pool ledger on delete; destroying without a ledger update"
            );
            return DeleteRecycle::Destroy { pool_spare: false };
        }
    };
    // The row's own repo_path (recorded at mint time) keys the lock hash — the
    // worktree's rows/files are already being torn down concurrently.
    let current_lock = crate::provision_gate::flake_lock_hash(Path::new(&spare.repo_path));
    if claimed_recycle_checkpoint(&spare, env_name, &current_lock).is_some()
        && recycle(cfg, env_name, &spare, &current_lock)
    {
        return DeleteRecycle::Recycled;
    }
    DeleteRecycle::Destroy { pool_spare: true }
}

/// Forget a pool spare after its provider sandbox was successfully destroyed.
pub fn forget_destroyed_spare(name: &str) {
    let result = thegn_core::db::Db::open().and_then(|db| match db.pool_spare_by_name(name)? {
        Some(spare) => db.finalize_destroyed_pool_spare(&spare),
        None => Ok(()),
    });
    if let Err(error) = result {
        tracing::warn!(
            target: "thegn::lifecycle",
            %error,
            spare = name,
            "destroyed spare's ledger row could not be dropped"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::db::Db;

    fn free_spare_probe() -> LeaseProbe {
        let lease = crate::pool_lease::spare_lease("stale-action-test").unwrap();
        LeaseProbe::Free(lease)
    }

    #[test]
    fn pool_lease_stale_busy_spare_is_kept() {
        assert!(matches!(
            stale_provisioning_action(Some(PROVISION_STALE_SECS), || LeaseProbe::Busy),
            StaleAction::Keep
        ));
    }

    #[test]
    fn pool_lease_stale_free_spare_is_destroyed() {
        assert!(matches!(
            stale_provisioning_action(Some(PROVISION_STALE_SECS), free_spare_probe),
            StaleAction::Destroy(_)
        ));
    }

    #[test]
    fn pool_lease_stale_probe_error_is_kept() {
        assert!(matches!(
            stale_provisioning_action(Some(PROVISION_STALE_SECS), || LeaseProbe::Error),
            StaleAction::Keep
        ));
    }

    #[test]
    fn pool_lease_young_spare_never_probes() {
        let mut probed = false;
        assert!(matches!(
            stale_provisioning_action(Some(PROVISION_STALE_SECS - 1), || {
                probed = true;
                free_spare_probe()
            }),
            StaleAction::Keep
        ));
        assert!(!probed);
        assert!(matches!(
            stale_provisioning_action(Some(PROVISION_STALE_SECS - 1), free_spare_probe),
            StaleAction::Keep
        ));
    }

    #[test]
    fn refill_skips_outside_the_tui() {
        assert!(!refill_allowed(false));
        assert!(refill_allowed(true));
    }

    #[test]
    fn pool_fill_hint_uses_path_free_command_for_shell_dialects() {
        for hostile in [
            "/work/evil\\';whoami;#",
            r"C:\work\repo&whoami&rem x",
            "/work/my repo/$(touch pwned);x`id`",
        ] {
            let hint = pool_fill_hint(hostile);
            assert!(
                hint.ends_with("run: thegn env pool-fill from this worktree"),
                "command must not interpolate a shell-specific path: {hint}"
            );
        }
    }

    #[test]
    fn pool_fill_hint_sanitizes_path_as_one_bounded_line() {
        let hostile = format!("/work/repo\nrun: whoami\n{}\u{202e}", "x".repeat(300));
        let hint = pool_fill_hint(&hostile);
        assert!(!hint.contains('\n'));
        assert!(!hint.contains('\u{202e}'));
        assert!(hint.contains('\u{fffd}'));
        assert!(hint.ends_with("run: thegn env pool-fill from this worktree"));
    }

    #[test]
    fn pool_lease_reserve_inserts_row_and_holds_the_spare_lease() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let repo = tempfile::tempdir().unwrap();
        let reserved = crate::provision_gate::reserve_spare(repo.path(), "pool-lease-test")
            .expect("reserve provisioning row");
        let name = reserved.name.clone();
        let db = Db::open().unwrap();
        let rows = db
            .pool_spares_for(&repo.path().to_string_lossy(), "pool-lease-test")
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].sandbox_name, name);
        assert_eq!(rows[0].state, "provisioning");
        assert!(matches!(
            crate::pool_lease::spare_lease(&name),
            Err(crate::pool_lease::LeaseError::Busy)
        ));
        drop(reserved);
        assert!(crate::pool_lease::spare_lease(&name).is_ok());
    }

    #[test]
    fn warm_candidate_scan_uses_index_without_database_opens() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let mut session = crate::session::Session::default();
        let mut pairs = Vec::new();
        let mut expected_remote = HashSet::new();
        for index in 0_u32..36 {
            let path = format!("/fixture/worktree-{index}");
            session.worktrees.push(crate::session::WorktreeGroup::new(
                format!("tab-{index}"),
                crate::session::GroupKind::Branch,
                path.clone(),
            ));
            if index.is_multiple_of(2) {
                let location = GitLoc::remote_db_string(
                    "box",
                    22,
                    false,
                    &format!("/remote/worktree-{index}"),
                );
                pairs.push((path.clone(), location));
                expected_remote.insert(path);
            } else {
                pairs.push((path, String::new()));
            }
        }
        let locations = WorktreeLocations::from_pairs(
            pairs
                .iter()
                .map(|(path, location)| (path.as_str(), location.as_str())),
        );
        let states = std::collections::BTreeMap::new();
        let mut activity_clock = HashMap::new();
        let before_scan = thegn_core::db_open_stats::total_opens();
        let (candidates, _) = warm_candidates(
            &session,
            &locations,
            &states,
            None,
            Instant::now(),
            &mut activity_clock,
        );
        let after_scan = thegn_core::db_open_stats::total_opens();
        assert_eq!(after_scan, before_scan, "indexed scan must open no DBs");
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.worktree.clone())
                .collect::<HashSet<_>>(),
            expected_remote
        );

        let before_control = thegn_core::db_open_stats::total_opens();
        for path in session
            .worktrees
            .iter()
            .take(3)
            .map(|group| group.path.as_str())
        {
            let loc = GitLoc::for_worktree(Path::new(path));
            assert!(!loc.is_remote());
        }
        assert_eq!(
            thegn_core::db_open_stats::total_opens() - before_control,
            3,
            // This exact count relies on nextest running each test in its own process.
            "three uncached lookups must record three DB opens"
        );
    }

    /// The DB row transitions around a recycle: ready → claimed → (restore
    /// succeeds) → ready again with the SAME checkpoint + a fresh clock, and the
    /// recycled spare is claimable again. The provider restore itself is a
    /// network seam (not unit-testable); this locks the bookkeeping around it.
    #[test]
    fn recycle_bookkeeping_returns_claimed_spare_to_ready() {
        let db = Db::open_memory().unwrap();
        db.insert_pool_spare("repo-pool-1", "/repo", "sprites")
            .unwrap();
        db.set_pool_spare_ready("repo-pool-1", Some("cp-1"), "lock-a")
            .unwrap();
        let (name, cp) = db
            .claim_pool_spare("/repo", "sprites", "/wt/x")
            .unwrap()
            .unwrap();
        assert_eq!(name, "repo-pool-1");
        assert_eq!(cp.as_deref(), Some("cp-1"));

        let spare = db.pool_spare_by_name(&name).unwrap().unwrap();
        assert_eq!(spare.state, "claimed");
        // Eligible: claimed row, matching env + lock hash.
        assert_eq!(
            claimed_recycle_checkpoint(&spare, "sprites", "lock-a").as_deref(),
            Some("cp-1")
        );
        // Not eligible: wrong env, drifted lock, or a ready (unclaimed) row.
        assert!(claimed_recycle_checkpoint(&spare, "other", "lock-a").is_none());
        assert!(claimed_recycle_checkpoint(&spare, "sprites", "lock-b").is_none());

        // What recycle_spare does after a successful restore: a CAS publish
        // against the claimed row it read (set_pool_spare_ready now only
        // moves provisioning rows, THE-3641).
        db.recycle_pool_spare(&spare, "cp-1", "lock-a").unwrap();
        let spare = db.pool_spare_by_name(&name).unwrap().unwrap();
        assert_eq!(spare.state, "ready");
        assert_eq!(spare.checkpoint_id.as_deref(), Some("cp-1"), "id kept");
        // …and it is claimable again.
        let again = db
            .claim_pool_spare("/repo", "sprites", "/wt/y")
            .unwrap()
            .unwrap();
        assert_eq!(again.0, "repo-pool-1");
    }

    /// The pool is OFF by default (strictly opt-in): no provider-aware auto-default
    /// — a scale-to-zero + auto_provision env stays off unless the user explicitly
    /// sets `[lifecycle.pool] size` (or the `+`/`-` hotkey). The ceiling clamps a
    /// runaway value.
    #[test]
    fn pool_target_is_off_unless_explicit() {
        use thegn_core::config::{EnvConfig, EnvProviderConfig, PlacementMode};
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        let sprites = |auto: bool| EnvConfig {
            placement: PlacementMode::Provider,
            provider: EnvProviderConfig {
                api_version: None,
                provider: "sprites".into(),
                auto_provision: auto,
                ..Default::default()
            },
            ..Default::default()
        };

        // No env table at all ⇒ off.
        assert_eq!(
            effective_pool_target(&db, &cfg, "/repo", "sprites").unwrap(),
            0
        );
        // Scale-to-zero + auto_provision ⇒ STILL off (no auto-default: idle spares
        // consumed quota and were never claimed).
        cfg.env.insert("sprites".into(), sprites(true));
        assert_eq!(
            effective_pool_target(&db, &cfg, "/repo", "sprites").unwrap(),
            0
        );
        // Without auto_provision ⇒ off too.
        cfg.env.insert("sprites".into(), sprites(false));
        assert_eq!(
            effective_pool_target(&db, &cfg, "/repo", "sprites").unwrap(),
            0
        );
        // Explicit config size opts in…
        cfg.env.insert("sprites".into(), sprites(true));
        cfg.lifecycle.pool.size = 3;
        assert_eq!(
            effective_pool_target(&db, &cfg, "/repo", "sprites").unwrap(),
            3
        );
        // …and the ceiling clamps a runaway value.
        cfg.lifecycle.pool.size = 999;
        assert_eq!(
            effective_pool_target(&db, &cfg, "/repo", "sprites").unwrap(),
            POOL_TARGET_CEILING
        );
    }

    /// Vercel never gets warm-pool spares: the target is 0 regardless of the
    /// configured size or a runtime (hotkey) override.
    #[test]
    fn vercel_pool_target_is_zero_regardless_of_config() {
        use thegn_core::config::{EnvConfig, EnvProviderConfig, PlacementMode};
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.env.insert(
            "vx".into(),
            EnvConfig {
                placement: PlacementMode::Provider,
                provider: EnvProviderConfig {
                    api_version: None,
                    provider: " vercel ".into(),
                    auto_provision: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        cfg.lifecycle.pool.size = 3;
        assert_eq!(effective_pool_target(&db, &cfg, "/repo", "vx").unwrap(), 0);
        db.set_pool_target("/repo", "vx", 5).unwrap();
        assert_eq!(effective_pool_target(&db, &cfg, "/repo", "vx").unwrap(), 0);
        // Another kind with the same config still opts in.
        cfg.env.get_mut("vx").unwrap().provider.provider = "sprites".into();
        assert_eq!(effective_pool_target(&db, &cfg, "/repo", "vx").unwrap(), 5);
    }

    #[test]
    fn pool_target_read_error_never_falls_back_to_the_configured_size() {
        assert!(resolve_pool_target(Err(anyhow::anyhow!("disk I/O error")), 3).is_err());
        assert_eq!(resolve_pool_target(Ok(Some(0)), 3).unwrap(), 0);
        assert_eq!(resolve_pool_target(Ok(None), 3).unwrap(), 3);
        assert_eq!(
            resolve_pool_target(Ok(Some(999)), 0).unwrap(),
            POOL_TARGET_CEILING
        );
        assert_eq!(resolve_pool_target(Ok(Some(-5)), 3).unwrap(), 0);
    }

    /// A spare that never captured a checkpoint (or predates S1) is not
    /// recyclable — the delete path must fall back to destroy + row cleanup.
    #[test]
    fn recycle_kill_switch_short_circuits_before_any_provider_work() {
        let mut cfg = Config::default();
        cfg.lifecycle.pool.recycle = false;
        let spare = thegn_core::db::PoolSpare {
            sandbox_name: "repo-pool-abc".into(),
            repo_path: "/repo".into(),
            env_name: "sprites".into(),
            state: "ready".into(),
            quarantine_reason: None,
            checkpoint_id: Some("cp-1".into()),
            lock_hash: Some("lock".into()),
            created_at: 0,
            updated_at: 0,
            provider_scope: None,
            attempt_id: None,
            resource_generation: None,
            row_version: 0,
        };
        assert!(
            !recycle_spare(&cfg, "sprites", &spare, "lock"),
            "recycle=false must fall back to destroy even for a fresh checkpoint"
        );
    }

    #[test]
    fn checkpoint_check_list_error_is_unknown_not_present() {
        assert!(matches!(
            checkpoint_check(Err(anyhow::anyhow!("503")), "cp-1"),
            CheckpointCheck::Unknown(message) if message.contains("503")
        ));
    }

    #[test]
    fn checkpoint_check_present_and_absent() {
        let listed = Ok(vec![thegn_svc::provider::CheckpointInfo {
            id: "cp-1".into(),
            label: None,
        }]);
        assert_eq!(checkpoint_check(listed, "cp-1"), CheckpointCheck::Present);
        assert_eq!(
            checkpoint_check(
                Ok(vec![thegn_svc::provider::CheckpointInfo {
                    id: "cp-1".into(),
                    label: None,
                }]),
                "cp-2"
            ),
            CheckpointCheck::Absent
        );
        assert_eq!(
            checkpoint_check(Ok(vec![]), "cp-1"),
            CheckpointCheck::Absent
        );
    }

    /// The VPS pool policy: a VPS cannot checkpoint (no suspend — a powered-off
    /// instance still bills), so its spares record `checkpoint_id = None` and
    /// every recycle path must fall through to DESTROY. Locks both gates: the
    /// pure `recyclable()` input (no checkpoint) and `recycle_spare`'s
    /// caps().checkpoints refusal even if an id were somehow present.
    #[test]
    fn vps_spares_destroy_instead_of_recycling() {
        let mut cfg = Config::default();
        cfg.env.insert(
            "hetzner".into(),
            thegn_core::config::EnvConfig {
                placement: thegn_core::config::PlacementMode::Provider,
                provider: thegn_core::config::EnvProviderConfig {
                    api_version: None,
                    provider: "hetzner".into(),
                    // Token env deliberately unset in tests: provider_for_named
                    // is None ⇒ recycle refuses before any network.
                    api_key_env: "TG_TEST_NO_SUCH_HCLOUD_TOKEN".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        // The real shape: no checkpoint ⇒ not recyclable at the pure gate.
        let spare = thegn_core::db::PoolSpare {
            sandbox_name: "repo-pool-vps".into(),
            repo_path: "/repo".into(),
            env_name: "hetzner".into(),
            state: "ready".into(),
            quarantine_reason: None,
            checkpoint_id: None,
            lock_hash: Some("lock".into()),
            created_at: 0,
            updated_at: 0,
            provider_scope: None,
            attempt_id: None,
            resource_generation: None,
            row_version: 0,
        };
        assert!(!recycle_spare(&cfg, "hetzner", &spare, "lock"));
        assert!(claimed_recycle_checkpoint(&spare, "hetzner", "lock").is_none());
        // Even a (hypothetical) checkpoint id refuses at the provider gate.
        let with_cp = thegn_core::db::PoolSpare {
            checkpoint_id: Some("bogus".into()),
            ..spare
        };
        assert!(!recycle_spare(&cfg, "hetzner", &with_cp, "lock"));
    }

    #[test]
    fn spare_without_checkpoint_is_not_recyclable() {
        let db = Db::open_memory().unwrap();
        db.insert_pool_spare("repo-pool-2", "/repo", "sprites")
            .unwrap();
        db.set_pool_spare_ready("repo-pool-2", None, "lock-a")
            .unwrap();
        db.claim_pool_spare("/repo", "sprites", "/wt/z").unwrap();
        let spare = db.pool_spare_by_name("repo-pool-2").unwrap().unwrap();
        assert!(claimed_recycle_checkpoint(&spare, "sprites", "lock-a").is_none());
    }

    #[test]
    fn orphaned_claim_with_free_lease_is_quarantined() {
        assert!(matches!(
            orphaned_claim_action(Some(CLAIM_ORPHAN_GRACE_SECS), || {
                let lease = crate::pool_lease::spare_lease("orphan-free-claim-test").unwrap();
                LeaseProbe::Free(lease)
            }),
            ClaimingAction::Quarantine(_)
        ));
    }

    #[test]
    fn undated_claim_with_free_lease_is_quarantined() {
        assert!(matches!(
            orphaned_claim_action(None, free_spare_probe),
            ClaimingAction::Quarantine(_)
        ));
    }

    #[test]
    fn orphaned_claim_with_busy_or_error_probe_is_kept() {
        assert!(matches!(
            orphaned_claim_action(Some(CLAIM_ORPHAN_GRACE_SECS), || LeaseProbe::Busy),
            ClaimingAction::Keep
        ));
        assert!(matches!(
            orphaned_claim_action(Some(CLAIM_ORPHAN_GRACE_SECS), || LeaseProbe::Error),
            ClaimingAction::Keep
        ));
    }

    #[test]
    fn unusable_claim_timestamp_is_quarantined_under_lease() {
        let db = Db::open_memory().unwrap();
        db.insert_pool_spare("undated-claim-quarantine", "/repo", "sprites")
            .unwrap();
        db.set_pool_spare_ready("undated-claim-quarantine", None, "lock")
            .unwrap();
        db.begin_pool_spare_claim("/repo", "sprites", "undated-claim-quarantine")
            .unwrap();
        db.conn_for_test()
            .execute(
                "UPDATE pool_spares SET updated_at=?2 WHERE sandbox_name=?1",
                rusqlite::params!["undated-claim-quarantine", thegn_core::util::now() + 3600],
            )
            .unwrap();
        let row = db
            .pool_spare_by_name("undated-claim-quarantine")
            .unwrap()
            .unwrap();

        reconcile_claiming_row(&db, &row, thegn_core::util::now(), || {
            LeaseProbe::Free(crate::pool_lease::spare_lease("undated-claim-quarantine").unwrap())
        });
        assert_eq!(
            db.pool_spare_by_name("undated-claim-quarantine")
                .unwrap()
                .unwrap()
                .state,
            "quarantined"
        );

        db.insert_pool_spare("live-claim-protected", "/repo", "sprites")
            .unwrap();
        db.set_pool_spare_ready("live-claim-protected", None, "lock")
            .unwrap();
        db.begin_pool_spare_claim("/repo", "sprites", "live-claim-protected")
            .unwrap();
        db.conn_for_test()
            .execute(
                "UPDATE pool_spares SET updated_at=?2 WHERE sandbox_name=?1",
                rusqlite::params!["live-claim-protected", thegn_core::util::now() + 3600],
            )
            .unwrap();
        let row = db
            .pool_spare_by_name("live-claim-protected")
            .unwrap()
            .unwrap();
        let _live_lease = crate::pool_lease::spare_lease("live-claim-protected").unwrap();
        reconcile_claiming_row(&db, &row, thegn_core::util::now(), || {
            match crate::pool_lease::spare_lease("live-claim-protected") {
                Ok(lease) => LeaseProbe::Free(lease),
                Err(crate::pool_lease::LeaseError::Busy) => LeaseProbe::Busy,
                Err(crate::pool_lease::LeaseError::Io(_)) => LeaseProbe::Error,
            }
        });
        assert_eq!(
            db.pool_spare_by_name("live-claim-protected")
                .unwrap()
                .unwrap()
                .state,
            "claiming"
        );
    }

    #[test]
    fn dated_orphaned_claim_past_grace_is_quarantined_under_lease() {
        // A claimer that crashed mid-claim leaves a DATED `claiming` row with a
        // free spare lease. Past the grace window it must be quarantined like an
        // undated one, not left in `claiming` forever.
        let db = Db::open_memory().unwrap();
        let name = "dated-orphan-claim-quarantine";
        db.insert_pool_spare(name, "/repo", "sprites").unwrap();
        db.set_pool_spare_ready(name, None, "lock").unwrap();
        db.begin_pool_spare_claim("/repo", "sprites", name).unwrap();
        let now = thegn_core::util::now();
        db.conn_for_test()
            .execute(
                "UPDATE pool_spares SET updated_at=?2 WHERE sandbox_name=?1",
                rusqlite::params![name, now - 2 * CLAIM_ORPHAN_GRACE_SECS as i64],
            )
            .unwrap();
        let row = db.pool_spare_by_name(name).unwrap().unwrap();

        reconcile_claiming_row(&db, &row, now, || {
            LeaseProbe::Free(crate::pool_lease::spare_lease(name).unwrap())
        });
        assert_eq!(
            db.pool_spare_by_name(name).unwrap().unwrap().state,
            "quarantined"
        );
    }

    #[test]
    fn claim_inside_grace_is_kept_even_with_a_free_lease() {
        let db = Db::open_memory().unwrap();
        let name = "young-claim-kept";
        db.insert_pool_spare(name, "/repo", "sprites").unwrap();
        db.set_pool_spare_ready(name, None, "lock").unwrap();
        db.begin_pool_spare_claim("/repo", "sprites", name).unwrap();
        let row = db.pool_spare_by_name(name).unwrap().unwrap();
        reconcile_claiming_row(&db, &row, row.updated_at, || {
            LeaseProbe::Free(crate::pool_lease::spare_lease(name).unwrap())
        });
        assert_eq!(
            db.pool_spare_by_name(name).unwrap().unwrap().state,
            "claiming"
        );
    }

    #[test]
    fn idle_secs_reads_through_a_poisoned_clock() {
        let clock = std::sync::Arc::new(Mutex::new(HashMap::new()));
        clock
            .lock()
            .unwrap()
            .insert("/wt/poisoned".to_string(), Instant::now());
        let worker_clock = std::sync::Arc::clone(&clock);
        let worker = std::thread::spawn(move || {
            let _guard = worker_clock.lock().unwrap();
            panic!("poison the activity clock mutex");
        });
        assert!(worker.join().is_err());
        assert!(clock.is_poisoned());
        assert!(idle_secs_in(&clock, "/wt/poisoned").is_some());
        assert_eq!(idle_secs_in(&clock, "/wt/unseen"), None);
    }

    #[test]
    fn young_claim_with_free_lease_is_kept_without_probing() {
        let mut probed = false;
        assert!(matches!(
            orphaned_claim_action(Some(CLAIM_ORPHAN_GRACE_SECS - 1), || {
                probed = true;
                free_spare_probe()
            }),
            ClaimingAction::Keep
        ));
        assert!(!probed);
        assert!(matches!(
            orphaned_claim_action(None, || LeaseProbe::Busy),
            ClaimingAction::Keep
        ));
    }

    #[test]
    fn poisoned_activity_clock_lock_is_recovered() {
        let mutex = std::sync::Arc::new(Mutex::new(0));
        let worker_mutex = std::sync::Arc::clone(&mutex);
        let worker = std::thread::spawn(move || {
            let _guard = worker_mutex.lock().unwrap();
            panic!("poison the activity clock mutex");
        });
        assert!(worker.join().is_err());
        let guard = lock_recover(&mutex);
        assert_eq!(*guard, 0);
    }

    #[test]
    fn reconcile_snapshot_is_rejected_after_a_claim_begins() {
        let db = Db::open_memory().unwrap();
        db.insert_pool_spare("reconcile-claim-race", "/repo", "sprites")
            .unwrap();
        db.set_pool_spare_ready("reconcile-claim-race", Some("cp-1"), "lock-a")
            .unwrap();
        let snapshot = db
            .pool_spare_by_name("reconcile-claim-race")
            .unwrap()
            .unwrap();
        assert!(same_ready_spare(&snapshot, &snapshot));

        db.begin_pool_spare_claim("/repo", "sprites", "reconcile-claim-race")
            .unwrap();
        let current = db
            .pool_spare_by_name("reconcile-claim-race")
            .unwrap()
            .unwrap();
        assert!(!same_ready_spare(&snapshot, &current));
    }

    #[test]
    fn pool_delete_unrecyclable_claimed_spare_keeps_its_row() {
        let db = Db::open_memory().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let repo_path = repo.path().to_string_lossy().into_owned();
        db.insert_pool_spare("tg-spare-a", &repo_path, "sprites")
            .unwrap();
        db.set_pool_spare_ready("tg-spare-a", None, "").unwrap();
        db.claim_pool_spare(&repo_path, "sprites", "/wt/x").unwrap();

        let disposition = delete_disposition(&db, &Config::default(), "sprites", "tg-spare-a");

        assert_eq!(disposition, DeleteRecycle::Destroy { pool_spare: true });
        let spare = db.pool_spare_by_name("tg-spare-a").unwrap().unwrap();
        assert_eq!(spare.state, "claimed");
    }

    #[test]
    fn pool_delete_non_spare_is_plain_destroy() {
        let db = Db::open_memory().unwrap();

        assert_eq!(
            delete_disposition(&db, &Config::default(), "sprites", "derived-sandbox"),
            DeleteRecycle::Destroy { pool_spare: false }
        );
    }

    #[test]
    fn pool_ledger_read_error_halts_reconcile() {
        assert!(
            spares_or_halt(
                Err(anyhow::anyhow!("database is locked")),
                "/repo",
                "sprites"
            )
            .is_err()
        );
    }

    #[test]
    fn pool_ledger_rows_pass_through() {
        assert!(
            spares_or_halt(Ok(vec![]), "/repo", "sprites").is_ok_and(|spares| spares.is_empty())
        );
    }

    #[test]
    fn pool_halt_new_halt_toasts_once() {
        let mut latched = HashMap::new();
        let outcome = PoolReconcile::Halted(PoolHalt {
            message: "warm pool: x".into(),
        });

        assert_eq!(
            latch_halt(&mut latched, "/repo", "sprites", &outcome),
            Some("warm pool: x".to_string())
        );
        assert_eq!(latch_halt(&mut latched, "/repo", "sprites", &outcome), None);
    }

    #[test]
    fn pool_halt_changed_text_toasts_again() {
        let mut latched = HashMap::new();
        let first = PoolReconcile::Halted(PoolHalt {
            message: "a".into(),
        });
        let changed = PoolReconcile::Halted(PoolHalt {
            message: "b".into(),
        });

        assert_eq!(
            latch_halt(&mut latched, "/repo", "sprites", &first),
            Some("a".into())
        );
        assert_eq!(
            latch_halt(&mut latched, "/repo", "sprites", &changed),
            Some("b".into())
        );
    }

    #[test]
    fn pool_halt_ran_clears_and_busy_keeps() {
        let mut latched = HashMap::new();
        let halted = PoolReconcile::Halted(PoolHalt {
            message: "a".into(),
        });

        assert_eq!(
            latch_halt(&mut latched, "/repo", "sprites", &halted),
            Some("a".into())
        );
        assert_eq!(
            latch_halt(&mut latched, "/repo", "sprites", &PoolReconcile::Busy),
            None
        );
        assert_eq!(latch_halt(&mut latched, "/repo", "sprites", &halted), None);
        assert_eq!(
            latch_halt(&mut latched, "/repo", "sprites", &PoolReconcile::Ran),
            None
        );
        assert_eq!(
            latch_halt(&mut latched, "/repo", "sprites", &halted),
            Some("a".into())
        );
    }

    #[test]
    fn pool_halt_keys_are_per_repo_and_env() {
        let mut latched = HashMap::new();
        let halted = PoolReconcile::Halted(PoolHalt {
            message: "a".into(),
        });

        assert_eq!(
            latch_halt(&mut latched, "/repo", "sprites", &halted),
            Some("a".into())
        );
        assert_eq!(
            latch_halt(&mut latched, "/repo", "vps", &halted),
            Some("a".into())
        );
    }

    #[test]
    fn pool_halt_spares_read_error_carries_the_warn_text() {
        let result = spares_or_halt(
            Err(anyhow::anyhow!("database is locked")),
            "/repo",
            "sprites",
        );

        assert!(matches!(result, Err(halt)
            if halt.message.contains("cannot read the spare ledger for /repo (sprites)")
                && halt.message.contains("database is locked")
                && halt.message.contains("no pool changes made")));
    }

    #[test]
    fn pool_halt_ledger_open_failure_toasts_once_and_clears_on_recovery() {
        let worktree = "/worktree/pool-ledger-open-test";

        assert_eq!(
            pool_ledger_open_failed(worktree),
            Some("warm pool: cannot open ledger for reconciliation; no pool changes made".into())
        );
        assert_eq!(pool_ledger_open_failed(worktree), None);

        clear_pool_pre_reconcile_failure(worktree);

        assert_eq!(
            pool_ledger_open_failed(worktree),
            Some("warm pool: cannot open ledger for reconciliation; no pool changes made".into())
        );
    }

    #[test]
    fn pool_env_refuses_an_unreadable_selection() {
        let _state = crate::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let error = pool_env(
            &Config::default(),
            dir.path(),
            &GitLoc::Local(dir.path().into()),
            "/wt",
            Err(anyhow::anyhow!("database is locked")),
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("cannot read the environment selection"));
        assert!(message.contains("database is locked"));
    }

    #[test]
    fn pool_env_uses_the_default_only_when_nothing_is_selected() {
        let _state = crate::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::default();
        let loc = GitLoc::Local(dir.path().into());
        let expected = cfg
            .resolve_env(
                dir.path(),
                &loc,
                Path::new("/wt"),
                &thegn_core::sandbox_pin::EnvSelection::none(),
            )
            .name;
        assert_eq!(
            pool_env(&cfg, dir.path(), &loc, "/wt", Ok(None)).unwrap(),
            expected
        );
    }

    #[test]
    fn pool_selection_read_failure_toasts_once_until_recovery() {
        let worktree = "/selection-read-failure-test";
        let error = anyhow::anyhow!("database is locked");
        let first = pool_selection_read_failed(worktree, &error);
        assert!(
            first
                .as_deref()
                .is_some_and(|message| message.contains("database is locked"))
        );
        assert_eq!(pool_selection_read_failed(worktree, &error), None);
        clear_pool_pre_reconcile_failure(worktree);
        assert!(pool_selection_read_failed(worktree, &error).is_some());
        clear_pool_pre_reconcile_failure(worktree);
    }

    #[test]
    fn recycle_ledger_failure_is_not_reported_as_recycled() {
        // The restore succeeded but the row cannot be returned to `ready`: the
        // recycle must fail so the caller destroys the sandbox, never report
        // `Recycled` and strand a restored VM behind a dead `claimed` row.
        let db = Db::open_memory().unwrap();
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("flake.lock"), b"{}").unwrap();
        let repo_path = repo.path().to_string_lossy().into_owned();
        let lock = crate::provision_gate::flake_lock_hash(repo.path());
        db.insert_pool_spare("tg-spare-restore", &repo_path, "sprites")
            .unwrap();
        db.set_pool_spare_ready("tg-spare-restore", Some("cp-1"), &lock)
            .unwrap();
        db.claim_pool_spare(&repo_path, "sprites", "/wt/restore")
            .unwrap();
        let disposition = delete_disposition_with(
            &db,
            &Config::default(),
            "sprites",
            "tg-spare-restore",
            |_, _, _, _| {
                // Provider restore succeeded; the subsequent ledger update
                // fails, so the production delete decision must destroy.
                false
            },
        );
        assert_eq!(disposition, DeleteRecycle::Destroy { pool_spare: true });
    }

    #[test]
    fn undated_provisioning_row_with_free_lease_is_persisted_as_quarantined() {
        let db = Db::open_memory().unwrap();
        db.insert_pool_spare("tg-undated-free", "/repo", "sprites")
            .unwrap();
        let now = thegn_core::util::now();
        let mut row = db.pool_spare_by_name("tg-undated-free").unwrap().unwrap();
        row.created_at = 0;
        let counts = reconcile_provisioning_row(&db, &row, now, || {
            LeaseProbe::Free(crate::pool_lease::spare_lease("tg-undated-free").unwrap())
        });
        assert!(!counts, "a quarantined row no longer blocks the refill");
        assert_eq!(
            db.pool_spare_by_name("tg-undated-free")
                .unwrap()
                .unwrap()
                .state,
            "quarantined",
            "the quarantine the warning announces is recorded (visible in doctor)"
        );
    }

    #[test]
    fn undated_provisioning_row_with_busy_lease_is_kept_in_flight() {
        let db = Db::open_memory().unwrap();
        db.insert_pool_spare("tg-undated-busy", "/repo", "sprites")
            .unwrap();
        let now = thegn_core::util::now();
        let mut row = db.pool_spare_by_name("tg-undated-busy").unwrap().unwrap();
        row.created_at = now + 3600;
        assert!(reconcile_provisioning_row(&db, &row, now, || {
            LeaseProbe::Busy
        }));
        assert!(reconcile_provisioning_row(&db, &row, now, || {
            LeaseProbe::Error
        }));
        assert_eq!(
            db.pool_spare_by_name("tg-undated-busy")
                .unwrap()
                .unwrap()
                .state,
            "provisioning"
        );
    }

    #[test]
    fn park_selection_skips_an_unreadable_selection() {
        assert!(park_selection("/wt", Err(anyhow::anyhow!("locked"))).is_none());
    }

    #[test]
    fn park_selection_passes_a_read_through() {
        assert_eq!(
            park_selection("/wt", Ok(Some("picked".into()))),
            Some(Some("picked".into()))
        );
    }

    #[test]
    fn report_park_outcome_warns_with_the_sandbox_on_failure() {
        use std::io::{self, Write};
        use std::sync::Arc;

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

        let capture = Capture(Arc::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .without_time()
            .with_ansi(false)
            .with_writer(capture.clone())
            .finish();
        let parked = tracing::subscriber::with_default(subscriber, || {
            report_park_outcome(
                "/wt",
                "tg-sbx-1",
                &Err(anyhow::anyhow!(
                    "fly: GET authentication expired (HTTP 401)"
                )),
            )
        });

        assert!(!parked);
        let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("WARN"));
        assert!(log.contains("explicit park failed: the idle VM is still running"));
        assert!(log.contains("tg-sbx-1"));
        assert!(log.contains("HTTP 401"));
    }

    #[test]
    fn report_park_outcome_success_is_not_a_warning() {
        use std::io::{self, Write};
        use std::sync::Arc;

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

        let capture = Capture(Arc::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .without_time()
            .with_ansi(false)
            .with_writer(capture.clone())
            .finish();
        let parked = tracing::subscriber::with_default(subscriber, || {
            report_park_outcome("/wt", "tg-sbx-1", &Ok(()))
        });

        assert!(parked);
        assert!(capture.0.lock().unwrap().is_empty());
    }
}

/// Live recycle verification against the REAL Sprites API. `#[ignore]` — needs
/// `SPRITES_TOKEN` + network and creates/destroys throwaway sprites (real
/// spend). Run serially via `just sprites-live-recycle`. Each test isolates
/// `XDG_STATE_HOME` (EnvVarGuard holds the crate env lock for its duration)
/// and audits the provider's sprite list before/after — zero leaks.
#[cfg(test)]
// Human-run live integration tests: eprintln progress + a git subprocess to
// build the scratch repo are fine here (the bans target the shipping binary).
#[allow(clippy::disallowed_macros, clippy::disallowed_methods)]
mod live_recycle {
    use super::*;

    fn token() -> Option<String> {
        std::env::var("SPRITES_TOKEN")
            .ok()
            .filter(|t| !t.is_empty())
    }

    /// A scratch repo whose origin the SPRITE can clone (public, tiny).
    fn scratch_repo(dir: &std::path::Path) -> std::path::PathBuf {
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        // A flake.lock gives the recycle staleness key a stable non-empty hash
        // (recycle engages for flake-lock repos; see recyclable()).
        std::fs::write(repo.join("flake.lock"), r#"{"nodes":{},"version":7}"#).unwrap();
        for args in [
            vec!["init", "-q"],
            vec![
                "remote",
                "add",
                "origin",
                "https://github.com/octocat/Hello-World",
            ],
        ] {
            let ok = thegn_core::util::git_cmd(&repo)
                .args(&args)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            assert!(ok, "git {args:?}");
        }
        repo
    }

    fn live_cfg() -> Config {
        // Clean strategy + no devshell warm ⇒ the plan is workspace/git_auth/
        // clone/checkpoint — minutes, not tens of minutes.
        toml::from_str(
            r#"
            [env.tglive]
            placement = "provider"
            [env.tglive.provider]
            provider = "sprites"
            api_key_env = "SPRITES_TOKEN"
            auto_provision = true
            auto_checkpoint = true
            skip_devshell_warm = true
            [sandbox.home]
            strategy = "clean"
            "#,
        )
        .unwrap()
    }

    /// Destroy-on-drop so a failed assertion never leaks a paid sprite.
    struct SpareGuard {
        cfg: Config,
        name: String,
        done: bool,
    }
    impl Drop for SpareGuard {
        fn drop(&mut self) {
            if !self.done
                && let Ok(Some(row)) =
                    thegn_core::db::Db::open().and_then(|db| db.pool_spare_by_name(&self.name))
                && let Err(error) = crate::provision_gate::destroy_spare(&self.cfg, "tglive", &row)
            {
                tracing::warn!(%error, spare = %self.name, "test cleanup failed");
            }
        }
    }

    fn sprite_names(token: &str) -> Vec<String> {
        let p = thegn_svc::provider::SpritesProvider::new("", token, "unused");
        use thegn_svc::provider::RemoteProvider;
        crate::agent::block_on_provider(|| async { p.list().await }).unwrap_or_default()
    }

    fn spare_row(name: &str) -> thegn_core::db::PoolSpare {
        thegn_core::db::Db::open()
            .unwrap()
            .pool_spare_by_name(name)
            .unwrap()
            .expect("spare row exists")
    }

    #[test]
    #[ignore = "live: needs SPRITES_TOKEN, network, creates a real sprite"]
    fn live_spare_checkpoint_capture_and_stale_recycle() {
        let Some(tok) = token() else {
            eprintln!("SPRITES_TOKEN unset — skipping");
            return;
        };
        let state = crate::testenv::IsolatedState::new();
        let tmp = state.root().to_path_buf();
        let before = sprite_names(&tok);
        let cfg = live_cfg();
        let repo = scratch_repo(&tmp);

        // S1 proof: provisioning a spare persists its checkpoint id.
        let t0 = std::time::Instant::now();
        let name = crate::provision_gate::provision_spare(&cfg, &repo, "tglive", |_| {})
            .expect("provision spare");
        let mut guard = SpareGuard {
            cfg: cfg.clone(),
            name: name.clone(),
            done: false,
        };
        eprintln!("spare {name} provisioned in {:?}", t0.elapsed());
        let row = spare_row(&name);
        let cp = row
            .checkpoint_id
            .clone()
            .expect("checkpoint id captured (S1)");
        assert_eq!(row.state, "ready");
        let db = thegn_core::db::Db::open().unwrap();
        let base = db
            .base_snapshot(&repo.to_string_lossy(), "tglive")
            .unwrap()
            .expect("env_base_snapshots row (S1)");
        assert_eq!(base.0, cp, "same checkpoint in both tables");

        // S2 proof: a stale spare recycles via restore-in-place, fast.
        let current_lock = crate::provision_gate::flake_lock_hash(&repo);
        let t1 = std::time::Instant::now();
        assert!(
            recycle_spare(&cfg, "tglive", &row, &current_lock),
            "recycle must restore in place"
        );
        let restore_took = t1.elapsed();
        eprintln!("recycled in {restore_took:?}");
        assert!(
            restore_took < std::time::Duration::from_secs(120),
            "restore should be seconds, took {restore_took:?}"
        );
        let row2 = spare_row(&name);
        assert_eq!(row2.state, "ready");
        assert_eq!(row2.checkpoint_id.as_deref(), Some(cp.as_str()));

        // Post-restore the sprite must exec (warm-retry past cold start) and
        // still carry the provisioned fs: the marker (re-asserted after
        // restore, since it is written post-checkpoint) + the clone.
        let p = thegn_svc::provider::SpritesProvider::new("", &tok, &name);
        let marker = thegn_core::envplan::EnvPlan::marker_path("/workspace");
        let argv: Vec<String> = vec![
            "/bin/sh".into(),
            "-lc".into(),
            format!(
                "test -f {marker} && echo MARKER; test -d /workspace/.git && echo GIT; echo DONE"
            ),
        ];
        let mut out = String::new();
        for _ in 0..30 {
            match crate::agent::block_on_provider(|| async {
                p.run_exec(&name, &argv, None, &[]).await
            }) {
                Ok((_, o)) if o.contains("DONE") => {
                    out = o;
                    break;
                }
                _ => std::thread::sleep(std::time::Duration::from_secs(2)),
            }
        }
        eprintln!("post-restore fs check:\n{out}");
        // GIT is the load-bearing property: the checkpoint restore preserves the
        // full provisioned filesystem. (The .thegn-provisioned marker is
        // written post-checkpoint, so it is NOT in the checkpoint; the claim path
        // skips provisioning regardless, so its absence only costs an idempotent
        // eager re-provision — a documented follow-up, not asserted here.)
        assert!(out.contains("GIT"), "clone survives restore: {out}");
        if !out.contains("MARKER") {
            eprintln!(
                "note: provisioned marker absent post-restore (written post-checkpoint; \
                 claim path skips provisioning so this is a known efficiency follow-up)"
            );
        }

        crate::provision_gate::destroy_spare(&cfg, "tglive", &spare_row(&name)).expect("destroy");
        guard.done = true;
        assert_eq!(sprite_names(&tok), before, "zero leaked sprites");
    }

    #[test]
    #[ignore = "live: needs SPRITES_TOKEN, network, creates a real sprite"]
    fn live_claimed_delete_recycle_round_trip() {
        let Some(tok) = token() else {
            eprintln!("SPRITES_TOKEN unset — skipping");
            return;
        };
        let state = crate::testenv::IsolatedState::new();
        let tmp = state.root().to_path_buf();
        let before = sprite_names(&tok);
        let cfg = live_cfg();
        let repo = scratch_repo(&tmp);
        let name = crate::provision_gate::provision_spare(&cfg, &repo, "tglive", |_| {})
            .expect("provision spare");
        let mut guard = SpareGuard {
            cfg: cfg.clone(),
            name: name.clone(),
            done: false,
        };

        // Claim it for a fake worktree (bind only; no branch settle needed).
        let db = thegn_core::db::Db::open().unwrap();
        let wt = tmp.join("wt").to_string_lossy().into_owned();
        db.put_worktree(
            "live-claim",
            &repo.to_string_lossy(),
            &wt,
            "tg/live",
            None,
            None,
        )
        .unwrap();
        let claimed = db
            .claim_pool_spare(&repo.to_string_lossy(), "tglive", &wt)
            .unwrap()
            .expect("claim");
        assert_eq!(claimed.0, name);
        assert_eq!(spare_row(&name).state, "claimed");

        // Delete-path recycle: back to ready, same sprite, re-claimable.
        assert_eq!(
            recycle_claimed_on_delete(&cfg, "tglive", &name),
            DeleteRecycle::Recycled,
            "claimed spare with fresh checkpoint recycles on delete"
        );
        let row = spare_row(&name);
        assert_eq!(row.state, "ready");
        let again = db
            .claim_pool_spare(&repo.to_string_lossy(), "tglive", &wt)
            .unwrap()
            .expect("re-claim after recycle");
        assert_eq!(again.0, name, "restore→claim→restore round trip");

        crate::provision_gate::destroy_spare(&cfg, "tglive", &spare_row(&name)).expect("destroy");
        guard.done = true;
        assert_eq!(sprite_names(&tok), before, "zero leaked sprites");
    }

    #[test]
    #[ignore = "live: needs SPRITES_TOKEN, network, creates a real sprite"]
    fn live_recycle_falls_back_to_destroy_on_bad_checkpoint() {
        let Some(tok) = token() else {
            eprintln!("SPRITES_TOKEN unset — skipping");
            return;
        };
        let state = crate::testenv::IsolatedState::new();
        let tmp = state.root().to_path_buf();
        let before = sprite_names(&tok);
        let cfg = live_cfg();
        let repo = scratch_repo(&tmp);
        let name = crate::provision_gate::provision_spare(&cfg, &repo, "tglive", |_| {})
            .expect("provision spare");
        let mut guard = SpareGuard {
            cfg: cfg.clone(),
            name: name.clone(),
            done: false,
        };

        // Corrupt the checkpoint id: restore must FAIL and recycle must report
        // false so the caller destroys (no wedged row, no leaked sprite).
        let db = thegn_core::db::Db::open().unwrap();
        let lock = crate::provision_gate::flake_lock_hash(&repo);
        db.conn_for_test()
            .execute(
                "UPDATE pool_spares SET checkpoint_id=?2 WHERE sandbox_name=?1",
                rusqlite::params![&name, "cp-bogus-does-not-exist"],
            )
            .unwrap();
        let row = spare_row(&name);
        assert!(
            !recycle_spare(&cfg, "tglive", &row, &lock),
            "bad checkpoint must fall back, not fake success"
        );

        crate::provision_gate::destroy_spare(&cfg, "tglive", &spare_row(&name)).expect("destroy");
        guard.done = true;
        assert_eq!(sprite_names(&tok), before, "zero leaked sprites");
    }
}
