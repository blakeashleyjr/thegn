//! **ensure_ready(host)** — the blocking, single-flight driver that walks a
//! host's provisioning state machine to `Ready` and injects its assets
//! (digest-pinned image, warm volumes, remote OCI URL) into sandbox specs.
//!
//! Layering: `ensure_ready` completes BEFORE any `sandbox_lock` is taken (the
//! host is a coarser, earlier gate; locks never nest). All entry points —
//! materialize, eager, warm pool, wizard, CLI — converge here, so
//! single-flight is total by construction:
//! - the FIRST caller becomes the leader: it takes `provision_gate::host_lock`
//!   and drives the pure `host_machine` against a [`HostRunner`];
//! - concurrent callers become followers on the in-process Flight registry,
//!   forwarding every progress snapshot to their OWN tab's splash callback;
//! - cross-process arbitration rides the DB row's heartbeat (a fresh heartbeat
//!   means another process is driving — wait and re-read, don't double-drive).
//!
//! Everything here BLOCKS and must run off-loop (spawn_blocking / CLI / pool
//! threads) — exactly like the provisioning pipeline it fronts.

use std::collections::HashMap;
use std::sync::{Condvar, LazyLock, Mutex};
use std::time::Duration;

use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::host::{
    HostCaps, HostFailure, HostId, HostStep, Reach, ReadyHostSpec, RuntimeKind, apply_ready_host,
};
use thegn_core::host_config::{HostBinding, InstallConsent};
use thegn_core::host_machine::{
    HostEffect, HostEvent as MachineEvent, HostState, MachineCtx, Transition, resume, step,
};
use thegn_core::image::managed_tag;
use thegn_core::inventory::ArtifactKind;
use thegn_core::retry::{ReconnectPolicy, StepBudget, with_retry};
use thegn_core::store::{HostStore, WorkspaceStore};
use thegn_svc::host::{HostRunner, local_caps, runner_for};

use crate::agent::{ProvisionState, ProvisionStepView};

/// Injectable runner factory (tests swap in mocks; production uses
/// [`runner_for`]).
pub(crate) type RunnerFactory<'a> =
    &'a mut dyn FnMut(&Reach) -> Result<Box<dyn HostRunner>, String>;

/// How a caller wants install-consent questions handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConsentPolicy {
    /// Focused materialize / wizard: raise the confirm modal and park.
    Interactive,
    /// Eager / warm pool: never prompt, never install — defer to a focused
    /// materialize.
    BackgroundSkip,
    /// CLI: `--yes` pre-grants; without it a needed consent fails with the
    /// flag named (the CLI prompts on a tty BEFORE calling in).
    Headless { assume_yes: bool },
}

/// Outcome of [`ensure_ready`].
#[derive(Debug, Clone)]
pub(crate) enum HostOutcome {
    /// Host is Ready; its assets are registered for spec injection.
    Ready(ReadyHostSpec),
    /// The worktree's env has no explicit host binding — the status quo path.
    NotHostBacked,
    /// Background policy hit a consent question: nothing installed, nothing
    /// failed; a focused materialize will raise the ask.
    Deferred,
}

/// Host-level UI events for the loop (panel/sidebar/chip/consent modal) —
/// keyed by host, unlike the per-tab splash which rides the caller's own
/// progress callback.
#[derive(Debug)]
pub(crate) enum HostUiEvent {
    Progress {
        host: String,
        steps: Vec<ProvisionStepView>,
    },
    NeedsConsent {
        host: String,
        runtime: String,
    },
    Done {
        host: String,
        result: Result<(), HostFailure>,
    },
}

/// The loop-facing sender bundle, cloned into every provisioning closure.
#[derive(Clone)]
pub(crate) struct HostUiTx {
    pub tx: tokio::sync::mpsc::UnboundedSender<HostUiEvent>,
    pub waker: termwiz::terminal::TerminalWaker,
}

impl HostUiTx {
    fn send(&self, ev: HostUiEvent) {
        // best-effort: the loop may be gone during shutdown
        let _ = self.tx.send(ev);
        self.waker.wake().ok(); // best-effort: waker pulse: an input nudge must never fail the calling path
    }
}

// ── Flight registry: in-process single-flight with live snapshots ──────────

/// The leader's terminal snapshot: last step views plus the result.
type FlightOutcome = (Vec<ProvisionStepView>, Result<HostOutcome, HostFailure>);

#[derive(Default)]
struct Flight {
    steps: Vec<ProvisionStepView>,
    seq: u64,
    /// Shared with every follower at join time, so the result survives the
    /// leader removing this entry from the registry (which it does in the
    /// same critical section that publishes the result).
    outcome: std::sync::Arc<std::sync::OnceLock<FlightOutcome>>,
    /// A parked consent ask: `None` = not asked; `Some(None)` = awaiting;
    /// `Some(Some(granted))` = answered.
    consent: Option<Option<bool>>,
}

/// Leader-side ownership of a flight entry. Dropping it — on the normal path
/// or while unwinding from a panic in the drive — publishes an outcome to the
/// followers and removes the entry, so a dead leader can never wedge every
/// later caller for this host as a follower of a flight that never finishes.
struct FlightLease {
    key: String,
    result: Option<Result<HostOutcome, HostFailure>>,
}

impl Drop for FlightLease {
    fn drop(&mut self) {
        let result = self.result.take().unwrap_or_else(|| {
            Err(HostFailure {
                step: HostStep::Connect,
                error: "host provision aborted unexpectedly; retry".into(),
                retryable: true,
            })
        });
        let (map, cv) = &*FLIGHTS;
        let mut m = map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(f) = m.remove(&self.key) {
            let _ = f.outcome.set((f.steps, result)); // only the lease ever sets it
        }
        cv.notify_all();
    }
}

static FLIGHTS: LazyLock<(Mutex<HashMap<String, Flight>>, Condvar)> =
    LazyLock::new(|| (Mutex::new(HashMap::new()), Condvar::new()));

/// How long a parked interactive consent ask waits before counting as denied.
const CONSENT_WAIT: Duration = Duration::from_secs(600);
/// A DB heartbeat fresher than this means another PROCESS is driving: attach.
const HEARTBEAT_FRESH_SECS: i64 = 60;

/// Clear this drive's persisted heartbeat on every exit, including unwinding.
/// Constructed only after external-driver detection, so an attached caller
/// never clears another process's lease.
struct HeartbeatLease<'a> {
    db: &'a Db,
    host: &'a HostId,
}

impl Drop for HeartbeatLease<'_> {
    fn drop(&mut self) {
        let _ = self.db.host_heartbeat_clear(self.host);
    }
}

/// Resolve a parked consent ask (the loop's confirm-modal handler and the
/// panel's consent action call this).
pub(crate) fn resolve_consent(host: &str, granted: bool) -> bool {
    let (map, cv) = &*FLIGHTS;
    let mut m = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(f) = m.get_mut(host)
        && matches!(f.consent, Some(None))
    {
        f.consent = Some(Some(granted));
        cv.notify_all();
        return true;
    }
    false
}

/// Whether the named flight still has an unanswered interactive consent ask.
pub(crate) fn consent_answerable(host: &str) -> bool {
    let (map, _) = &*FLIGHTS;
    map.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(host)
        .is_some_and(|flight| {
            matches!(flight.consent, Some(None)) && flight.outcome.get().is_none()
        })
}

#[cfg(test)]
pub(crate) fn test_park_consent(host: &str) {
    let (map, _) = &*FLIGHTS;
    map.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(
            host.to_string(),
            Flight {
                consent: Some(None),
                ..Flight::default()
            },
        );
}

#[cfg(test)]
pub(crate) fn test_expire_consent(host: &str) {
    let (map, _) = &*FLIGHTS;
    if let Some(flight) = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_mut(host)
    {
        flight.consent = Some(Some(false));
    }
}

#[cfg(test)]
pub(crate) fn test_remove_flight(host: &str) {
    let (map, _) = &*FLIGHTS;
    map.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(host);
}

/// Per-worktree assets registered by a completed `ensure_ready`, consumed at
/// sandbox-spec build time by [`apply_ready`].
static READY_SPECS: LazyLock<Mutex<HashMap<String, ReadyHostSpec>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// Latest ensure attempt for each worktree. Completion may publish only while
/// it still owns the current generation, so stale eager work cannot overwrite
/// a newer binding's assets or clear its Ready entry.
static READY_GENERATIONS: LazyLock<Mutex<HashMap<String, u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn begin_ready_attempt(worktree: &str) -> u64 {
    let mut generations = READY_GENERATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let generation = generations.entry(worktree.to_string()).or_default();
    *generation = (*generation).saturating_add(1);
    *generation
}

fn finish_ready_attempt(worktree: &str, generation: u64, out: &Result<HostOutcome, HostFailure>) {
    let generations = READY_GENERATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if generations.get(worktree) != Some(&generation) {
        return;
    }
    let mut specs = READY_SPECS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match out {
        Ok(HostOutcome::Ready(spec)) => {
            specs.insert(worktree.to_string(), spec.clone());
        }
        _ => {
            specs.remove(worktree);
        }
    }
}

/// Record the pane-entry hook the per-worktree pipeline derived (e.g. eval
/// the synthesized devshell) so later spec builds inject it.
pub(crate) fn set_ready_init(worktree: &str, init: Option<String>) {
    let Some(init) = init else { return };
    let mut m = READY_SPECS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(spec) = m.get_mut(worktree) {
        spec.init_script = Some(init);
    }
}

fn clear_ready(worktree: &str) {
    READY_SPECS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(worktree);
}

/// Inject a Ready host's assets into `spec` when this worktree's env is
/// host-backed and its host reached Ready. No-op otherwise. Called from the
/// sandbox-spec build path.
pub(crate) fn apply_ready(worktree: &str, spec: &mut thegn_core::sandbox::SandboxSpec) {
    let map = READY_SPECS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(rh) = map.get(worktree) {
        apply_ready_host(spec, rh);
    }
}

/// Whether Ready-host data would select a daemon outside the CLI provider's
/// local endpoint contract. The agent checks this before choosing the provider
/// path, since `apply_ready` normally runs later during native spec creation.
pub(crate) fn has_ready_remote_oci(worktree: &str) -> bool {
    READY_SPECS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(worktree)
        .is_some_and(|spec| spec.oci_url.is_some())
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(u128::from(d.as_secs())))
        .unwrap_or(0)
}

/// Resolve the worktree's env → host binding. Two gates, in order:
///
/// 1. **Explicit pin** — an env with `host = "<name>"` binds that host (the
///    original conservative gate; implicit anonymous-host lowering for
///    inline-ssh envs stays un-engaged, and implicit cloud derivations stay
///    with the legacy provider pipeline). With the placement engine on, the
///    pin is recorded as `pinned` tenancy so capacity accounting stays
///    truthful — but the broker is never consulted.
/// 2. **Placement engine** — with `[placement] enabled = true`, an unpinned
///    implicit env is placed by the broker
///    (`crate::placement_flow::place`): `Commit` decides + reserves;
///    `Query` only reads the sticky tenancy. Engine off ⇒ byte-identical to
///    the old behavior. `Err` = a loud placement halt
///    (`on_exhaustion = "error"`).
fn resolve_binding(
    cfg: &Config,
    worktree: &str,
    intent: crate::placement_flow::PlaceIntent,
) -> Result<Option<(String, HostBinding)>, HostFailure> {
    let loc = match thegn_core::remote::GitLoc::for_worktree_op(
        std::path::Path::new(worktree),
        "host placement",
    ) {
        Ok(loc) => loc,
        Err(_)
            if !cfg.placement.enabled
                && !cfg.env.values().any(|env| !env.host.trim().is_empty()) =>
        {
            thegn_core::remote::GitLoc::Local(std::path::PathBuf::from(worktree))
        }
        Err(error) => {
            return Err(HostFailure {
                step: HostStep::Connect,
                error,
                retryable: true,
            });
        }
    };
    let repo_root = Db::open()
        .ok()
        .and_then(|db| db.repo_root_for(worktree).ok().flatten())
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| thegn_core::repo::main_worktree(std::path::Path::new(worktree)))
        .unwrap_or_else(|| std::path::PathBuf::from(worktree));
    let selection =
        crate::sandbox_profile_ui::selection_for(worktree, &repo_root).map_err(|error| {
            HostFailure {
                step: HostStep::Connect,
                retryable: true,
                error: format!("could not read worktree isolation selection: {error:#}"),
            }
        })?;
    let environment = cfg.resolve_env(&repo_root, &loc, std::path::Path::new(worktree), &selection);
    let envc = cfg.env.get(&environment.name);
    if let Some(e) = envc.filter(|e| !e.host.trim().is_empty()) {
        let Some(binding) = cfg.resolve_host_binding(&environment.name, e) else {
            return Ok(None);
        };
        // Cloud reaches engage ONLY via an explicit [host.<name>] reference
        // (the user opted the machine in); an implicit provider-placement
        // derivation stays with the legacy sprites pipeline until its
        // lowering is live-verified end to end.
        if matches!(binding.reach, Reach::Cloud(_)) && binding.id.config_name().is_none() {
            return Ok(None);
        }
        crate::placement_flow::note_pin(cfg, worktree, envc, &binding, intent);
        return Ok(Some((environment.name, binding)));
    }
    if envc.is_some_and(|env| env.placement == thegn_core::config::PlacementMode::Local) {
        clear_ready(worktree);
    }
    if let Some(binding) = crate::placement_flow::place(cfg, worktree, envc, intent)? {
        return Ok(Some((environment.name, binding)));
    }
    Ok(None)
}

/// Quick prewarm/eager gate: does this worktree target a host that is NOT yet
/// Ready-and-fresh? (Prewarm skips such tabs; materialize will drive them.)
pub(crate) fn host_pending(cfg: &Config, worktree: &str) -> bool {
    // Query intent: prewarm gates must never mint placement reservations.
    let Ok(resolved) = resolve_binding(cfg, worktree, crate::placement_flow::PlaceIntent::Query)
    else {
        return true; // a halted placement is pending by definition
    };
    let Some((_, binding)) = resolved else {
        return false;
    };
    let Ok(db) = Db::open() else {
        return true;
    };
    !ready_fresh(&db, &binding)
}

fn ready_fresh(db: &Db, binding: &HostBinding) -> bool {
    db.host_get(&binding.id).ok().flatten().is_some_and(|row| {
        row.state == HostState::Ready
            && row
                .last_probe
                .is_some_and(|t| unix_now().saturating_sub(t) <= binding.probe_ttl_secs)
    })
}

/// Drop-in wrapper for `agent::provision_worktree`: bring the env's host to
/// Ready first (streaming host steps into the SAME per-tab splash callback),
/// then delegate to the existing provider provisioning. Host failures surface
/// as [`SandboxHalt`](crate::agent::SandboxHalt) so the existing halt modal
/// renders them.
pub(crate) fn provision_worktree(
    cfg: &Config,
    worktree: &str,
    policy: ConsentPolicy,
    progress: impl FnMut(&[ProvisionStepView]),
    ui: Option<&HostUiTx>,
) -> anyhow::Result<crate::agent::ProvisionOutcome> {
    provision_worktree_with_db(cfg, worktree, policy, progress, ui, None)
}

pub(crate) fn provision_worktree_with_db(
    cfg: &Config,
    worktree: &str,
    policy: ConsentPolicy,
    mut progress: impl FnMut(&[ProvisionStepView]),
    ui: Option<&HostUiTx>,
    db: Option<&thegn_core::db::Db>,
) -> anyhow::Result<crate::agent::ProvisionOutcome> {
    match ensure_ready(cfg, worktree, policy, &mut progress, ui) {
        Ok(HostOutcome::Ready(_)) => {
            // The host is Ready: run the per-worktree pipeline (repo toolchain
            // + personal layer inside the container, best-effort) and record
            // the pane-entry hook, then fall through to the provider pipeline
            // (a no-op for host-backed ssh/local envs).
            if let Ok(Some((env_name, binding))) =
                resolve_binding(cfg, worktree, crate::placement_flow::PlaceIntent::Query)
            {
                let init = crate::host_provision::provision_worktree_on_host(
                    cfg,
                    worktree,
                    &env_name,
                    &binding,
                    &mut progress,
                );
                set_ready_init(worktree, init);
            }
            // An ssh `in_env` worktree is seeded onto its host first (a no-op
            // otherwise); its failure fails the provision like any other step.
            let out = crate::ssh_seed::seed_if_needed(cfg, worktree).and_then(|seeded| {
                crate::agent::provision_worktree_mode_with_db(
                    cfg,
                    worktree,
                    crate::agent::ProvisionMode::Foreground,
                    db,
                    progress,
                )
                .map(|mut outcome| {
                    outcome.provisioned |= seeded;
                    outcome
                })
            });
            match &out {
                Ok(_) => crate::placement_flow::mark_active(worktree),
                Err(e) => {
                    crate::placement_flow::release(worktree);
                    crate::placement_flow::note_spillover_failure(cfg, worktree, &e.to_string());
                }
            }
            out
        }
        Ok(_) => {
            let out = crate::ssh_seed::seed_if_needed(cfg, worktree).and_then(|seeded| {
                crate::agent::provision_worktree_mode_with_db(
                    cfg,
                    worktree,
                    crate::agent::ProvisionMode::Foreground,
                    db,
                    progress,
                )
                .map(|mut outcome| {
                    outcome.provisioned |= seeded;
                    outcome
                })
            });
            if let Err(e) = &out {
                // A spilled-over worktree's provider failure cools its lane.
                crate::placement_flow::note_spillover_failure(cfg, worktree, &e.to_string());
            }
            out
        }
        Err(f) => {
            // The reservation must not outlive a failed provision.
            crate::placement_flow::release(worktree);
            let (env_name, binding) =
                resolve_binding(cfg, worktree, crate::placement_flow::PlaceIntent::Query)
                    .ok()
                    .flatten()
                    .map(|(n, b)| (n, b.id.to_string()))
                    .unwrap_or_else(|| ("?".into(), "host".into()));
            Err(anyhow::Error::new(crate::agent::SandboxHalt {
                env_name,
                placement: binding,
                reason: failure_reason(&f),
                // Host (hosts-as-resources) provisioning failure — a retry/dismiss
                // halt; the "run on host" escape is provider-env-scoped.
                ask: false,
                dormant: None,
                sealed_home: false,
            }))
        }
    }
}

/// The actionable one-liner for a host failure.
pub(crate) fn failure_reason(f: &HostFailure) -> String {
    let retry = if f.retryable {
        " (retry from System ▸ Hosts or `thegn host provision`)"
    } else {
        ""
    };
    format!("host {}: {}{retry}", f.step.label(), f.error)
}

/// Bring the worktree's host to `Ready`. Instant when the DB row is Ready with
/// a fresh probe; joins an in-flight provision as a follower; otherwise drives
/// the machine as the leader. Blocking — off-loop only.
pub(crate) fn ensure_ready(
    cfg: &Config,
    worktree: &str,
    policy: ConsentPolicy,
    progress: &mut dyn FnMut(&[ProvisionStepView]),
    ui: Option<&HostUiTx>,
) -> Result<HostOutcome, HostFailure> {
    let generation = begin_ready_attempt(worktree);
    let out = resolve_binding(cfg, worktree, crate::placement_flow::PlaceIntent::Commit).and_then(
        |resolved| match resolved {
            None => Ok(HostOutcome::NotHostBacked),
            Some((_env, binding)) => {
                ensure_host_ready(&binding, policy, progress, ui, &mut |reach| {
                    runner_for(reach)
                })
            }
        },
    );
    finish_ready_attempt(worktree, generation, &out);
    out
}

/// The binding-level core (also the CLI entry): fast path → flight join →
/// leader drive. `make_runner` is injectable for tests.
pub(crate) fn ensure_host_ready(
    binding: &HostBinding,
    policy: ConsentPolicy,
    progress: &mut dyn FnMut(&[ProvisionStepView]),
    ui: Option<&HostUiTx>,
    make_runner: RunnerFactory<'_>,
) -> Result<HostOutcome, HostFailure> {
    let db = Db::open().map_err(|e| HostFailure {
        step: HostStep::Connect,
        error: format!("state db: {e}"),
        retryable: true,
    })?;
    ensure_host_ready_with(&db, binding, policy, progress, ui, make_runner)
}

pub(crate) fn ensure_host_ready_with(
    db: &Db,
    binding: &HostBinding,
    policy: ConsentPolicy,
    progress: &mut dyn FnMut(&[ProvisionStepView]),
    ui: Option<&HostUiTx>,
    make_runner: RunnerFactory<'_>,
) -> Result<HostOutcome, HostFailure> {
    if let Reach::Cloud(cloud) = &binding.reach {
        db.host_migrate_legacy_cloud_drain(&cloud.provider, &binding.id)
            .map_err(|error| HostFailure {
                step: HostStep::Connect,
                error: format!("could not migrate legacy cloud drain: {error}"),
                retryable: true,
            })?;
    }
    let key = binding.id.to_string();
    // A draining host accepts no new placements/provisions — only its
    // existing sandboxes run out (finalized by `host rm` at zero tenants).
    if let Ok(Some(row)) = db.host_get(&binding.id)
        && row.state == HostState::Draining
    {
        return Err(HostFailure {
            step: HostStep::Connect,
            error: "host is draining (de-registration in progress)".into(),
            retryable: false,
        });
    }
    // Golden fast path: one SQLite read, zero network.
    if ready_fresh(db, binding) {
        let _ = db.host_touch_used(&binding.id, unix_now()); // best-effort: cache write: last-used bookkeeping
        if let Some(spec) = spec_from_inventory(db, binding) {
            return Ok(HostOutcome::Ready(spec));
        }
        // Ready but no usable inventory (pruned?): fall through and re-drive.
    }

    // Join or start the in-process flight.
    let mut lease = {
        let (map, _cv) = &*FLIGHTS;
        let mut m = map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(f) = m.get(&key) {
            let outcome = std::sync::Arc::clone(&f.outcome);
            drop(m);
            let followed = follow_flight(&key, &outcome, progress);
            if matches!(&followed, Ok(HostOutcome::Deferred))
                && policy != ConsentPolicy::BackgroundSkip
            {
                // A background leader intentionally stopped at consent. Re-enter
                // after its flight is gone so this caller's policy can answer it.
                return ensure_host_ready_with(db, binding, policy, progress, ui, make_runner);
            }
            return followed;
        }
        m.insert(key.clone(), Flight::default());
        FlightLease {
            key: key.clone(),
            result: None,
        }
    };

    // Leader. The gate lock is belt-and-braces vs a racing CLI thread in the
    // same process that bypassed the flight map.
    let _gate = crate::provision_gate::host_lock(&key);
    let result = drive(db, binding, policy, progress, ui, make_runner);

    // Publish the terminal state and remove the flight.
    lease.result = Some(result.clone());
    drop(lease);

    if let Some(ui) = ui {
        ui.send(HostUiEvent::Done {
            host: key,
            result: match &result {
                Ok(_) => Ok(()),
                Err(e) => Err(e.clone()),
            },
        });
    }
    result
}

/// Follower: forward each snapshot to OUR caller's splash until the leader
/// finishes.
fn follow_flight(
    key: &str,
    outcome: &std::sync::OnceLock<FlightOutcome>,
    progress: &mut dyn FnMut(&[ProvisionStepView]),
) -> Result<HostOutcome, HostFailure> {
    let (map, cv) = &*FLIGHTS;
    let mut m = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut seen = 0u64;
    loop {
        // The leader publishes into the shared slot and removes the registry
        // entry in one critical section, so check the slot first: a woken
        // follower always finds the entry already gone.
        if let Some((steps, done)) = outcome.get() {
            drop(m);
            progress(steps);
            return done.clone();
        }
        let Some(f) = m
            .get(key)
            .filter(|f| std::ptr::eq(std::sync::Arc::as_ptr(&f.outcome), outcome))
        else {
            // Unreachable while the lease publishes before removing; never
            // follow a different (newer) flight's entry.
            return Err(HostFailure {
                step: HostStep::Connect,
                error: "host provision finished elsewhere; retry".into(),
                retryable: true,
            });
        };
        if f.seq != seen {
            seen = f.seq;
            let steps = f.steps.clone();
            drop(m);
            progress(&steps);
            m = map
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            continue;
        }
        m = cv
            .wait_timeout(m, Duration::from_secs(2))
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
    }
}

/// Rebuild the fast-path spec from persisted inventory (newest image for the
/// host's arch) — no runner, no network.
fn spec_from_inventory(db: &Db, binding: &HostBinding) -> Option<ReadyHostSpec> {
    let row = db.host_get(&binding.id).ok().flatten()?;
    let arch = row.caps.as_ref().map(|c| c.arch).or(row.arch)?;
    let inv = db.host_inventory(&binding.id).ok()?;
    let image = inv
        .iter()
        .filter(|e| e.key.kind == ArtifactKind::Image && e.key.arch == arch)
        .max_by_key(|e| e.present_at)?;
    Some(ReadyHostSpec {
        image: managed_tag(&image.key.digest),
        oci_url: oci_url_for(&binding.reach, row.caps.as_ref()),
        volumes: binding
            .volumes
            .iter()
            .map(|v| (v.name.clone(), v.dest.clone()))
            .collect(),
        // The per-worktree pipeline fills the pane-entry hook after it runs
        // (see set_ready_init); the host-level spec has none of its own.
        init_script: None,
    })
}

/// The remote OCI daemon URL for spec pinning, derived purely from reach +
/// probed caps (`None` ⇒ the placement transport wraps the argv, as today).
fn oci_url_for(reach: &Reach, caps: Option<&HostCaps>) -> Option<String> {
    match reach {
        Reach::Ssh(p) => {
            let socket = caps?.runtime.as_ref()?.socket.as_deref()?;
            Some(format!("ssh://{}:{}{}", p.host, p.port, socket))
        }
        _ => None,
    }
}

// ── The step board: machine progress → splash step views ───────────────────

/// Fixed display rows for a host provision. Labels never equal "shell", so
/// the loading.rs splash arbitration (`is_shell_wait`, `provision_owns_tab`)
/// treats a host-provisioning tab as owned for its whole duration.
struct StepBoard {
    rows: Vec<ProvisionStepView>,
}

impl StepBoard {
    fn new(host: &str) -> StepBoard {
        let mk = |label: &str| ProvisionStepView {
            label: label.to_string(),
            state: ProvisionState::Pending,
            detail: None,
        };
        StepBoard {
            rows: vec![
                mk(&format!("host {host}")),
                mk("connect"),
                mk("probe runtime"),
                mk("image"),
                mk("warm volumes"),
            ],
        }
    }

    fn row_for(&mut self, step: HostStep) -> &mut ProvisionStepView {
        let i = match step {
            HostStep::Connect => 1,
            HostStep::Probe => 2,
            HostStep::Consent | HostStep::Install => {
                // Install surfaces as a detail on the probe row (it only exists
                // when the probe found no runtime).
                2
            }
            HostStep::ResolveImage | HostStep::Deliver | HostStep::Verify => 3,
            HostStep::SeedVolume => 4,
        };
        &mut self.rows[i]
    }

    fn start(&mut self, step: HostStep, detail: Option<String>) {
        // Header row shows overall liveness.
        self.rows[0].state = ProvisionState::Active;
        let row = self.row_for(step);
        row.state = ProvisionState::Active;
        row.detail = detail;
    }

    fn finish(&mut self, step: HostStep, detail: Option<String>) {
        let row = self.row_for(step);
        row.state = ProvisionState::Done;
        row.detail = detail;
    }

    fn fail(&mut self, step: HostStep, error: &str) {
        let row = self.row_for(step);
        row.state = ProvisionState::Failed;
        row.detail = Some(error.to_string());
        self.rows[0].state = ProvisionState::Failed;
    }

    fn all_done(&mut self) {
        for r in &mut self.rows {
            if r.state != ProvisionState::Failed {
                r.state = ProvisionState::Done;
            }
        }
    }

    fn views(&self) -> Vec<ProvisionStepView> {
        self.rows.clone()
    }
}

/// Human-readable byte count for transfer progress.
fn fmt_bytes(n: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

// ── The leader drive loop ───────────────────────────────────────────────────

/// Marker for the background-defer control flow inside the drive loop.
enum DriveFlow {
    Event(MachineEvent),
    Deferred,
}

#[expect(clippy::too_many_arguments)]
fn run_effect(
    db: &Db,
    binding: &HostBinding,
    policy: ConsentPolicy,
    runner: &mut dyn HostRunner,
    ctx: &MachineCtx,
    board: &mut StepBoard,
    publish: &mut dyn FnMut(&StepBoard),
    ui: Option<&HostUiTx>,
    effect: HostEffect,
) -> Option<DriveFlow> {
    let now = unix_now();
    let key = binding.id.to_string();
    let ev = match effect {
        HostEffect::Connect => {
            let _ = db.host_heartbeat(&binding.id, "connect", now); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
            board.start(HostStep::Connect, None);
            publish(board);
            // Transient transport failures retry with backoff — a single flap
            // must not checkpoint the host to Failed (the sticky-state bug).
            let res = with_retry(
                "connect",
                &StepBudget::new(ReconnectPolicy::control_plane(), Duration::from_secs(120)),
                &mut |s| {
                    board.start(HostStep::Connect, Some(s));
                    publish(board);
                    let _ = db.host_heartbeat(&binding.id, "connect", unix_now()); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
                },
                &mut || {},
                &mut || runner.connect(),
            );
            match res {
                Ok(()) => {
                    board.finish(HostStep::Connect, None);
                    MachineEvent::Connected
                }
                Err(error) => MachineEvent::ConnectFailed { error: error.msg },
            }
        }
        HostEffect::Probe => {
            let _ = db.host_heartbeat(&binding.id, "probe", now); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
            board.start(HostStep::Probe, None);
            publish(board);
            let res = with_retry(
                "probe",
                &StepBudget::new(ReconnectPolicy::probe(), Duration::from_secs(180)),
                &mut |s| {
                    board.start(HostStep::Probe, Some(s));
                    publish(board);
                    let _ = db.host_heartbeat(&binding.id, "probe", unix_now()); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
                },
                &mut || {},
                &mut || runner.probe(),
            );
            match res {
                Ok(caps) => {
                    let _ = db.host_touch_probe(&binding.id, unix_now()); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
                    let detail = caps
                        .runtime
                        .as_ref()
                        .map(|r| format!("{} {}", r.kind.as_str(), r.version));
                    board.finish(HostStep::Probe, detail);
                    MachineEvent::Probed(caps)
                }
                Err(error) => MachineEvent::ProbeFailed { error: error.msg },
            }
        }
        HostEffect::AskConsent { runtime } => {
            board.start(
                HostStep::Consent,
                Some("awaiting install consent".to_string()),
            );
            publish(board);
            match consent_answer(db, binding, policy, runtime, ui) {
                Some(true) => {
                    let _ = db.host_set_consent(&binding.id, true, unix_now()); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
                    MachineEvent::ConsentGranted
                }
                Some(false) => {
                    let _ = db.host_set_consent(&binding.id, false, unix_now()); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
                    MachineEvent::ConsentDenied
                }
                None => return Some(DriveFlow::Deferred),
            }
        }
        HostEffect::Install { runtime } => {
            let _ = db.host_heartbeat(&binding.id, "install", now); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
            board.start(
                HostStep::Install,
                Some(format!("installing {}", runtime.as_str())),
            );
            publish(board);
            let mut note = |s: String| {
                report_install_progress(db, binding, board, publish, s);
            };
            // No retry: a package install is not idempotent enough to blindly
            // re-run on a flap — the background healer re-drives a failed
            // install as a whole step instead.
            match runner.install_runtime(runtime, &mut note) {
                Ok(rt) => MachineEvent::Installed(rt),
                Err(error) => MachineEvent::InstallFailed { error: error.msg },
            }
        }
        HostEffect::ResolveImage { reference } => {
            let _ = db.host_heartbeat(&binding.id, "resolve_image", now); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
            board.start(HostStep::ResolveImage, Some(format!("resolve {reference}")));
            publish(board);
            let res = with_retry(
                "resolve image",
                &StepBudget::new(ReconnectPolicy::probe(), Duration::from_secs(120)),
                &mut |s| {
                    board.start(HostStep::ResolveImage, Some(s));
                    publish(board);
                    let _ = db.host_heartbeat(&binding.id, "resolve_image", unix_now()); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
                },
                &mut || {},
                &mut || runner.resolve_image(&reference),
            );
            match res {
                Ok(r) => MachineEvent::ImageResolved(r),
                Err(error) => MachineEvent::ResolveFailed { error: error.msg },
            }
        }
        HostEffect::CheckImage { digest } => {
            let _ = db.host_heartbeat(&binding.id, "verify", now); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
            board.start(HostStep::Verify, Some(format!("check {}", digest.short())));
            publish(board);
            let res = with_retry(
                "image check",
                &StepBudget::new(ReconnectPolicy::probe(), Duration::from_secs(120)),
                &mut |s| {
                    board.start(HostStep::Verify, Some(s));
                    publish(board);
                    let _ = db.host_heartbeat(&binding.id, "verify", unix_now()); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
                },
                &mut || {},
                &mut || runner.image_present(&binding.image, &digest),
            );
            match res {
                Ok(true) => {
                    record_image(db, binding, ctx, &digest, true);
                    board.finish(HostStep::Deliver, Some("image present".into()));
                    MachineEvent::ImagePresent
                }
                Ok(false) => MachineEvent::ImageAbsent,
                Err(error) => MachineEvent::ResolveFailed { error: error.msg },
            }
        }
        HostEffect::Deliver { strategy, digest } => {
            let _ = db.host_heartbeat(&binding.id, "deliver", now); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
            board.start(
                HostStep::Deliver,
                Some(format!("via {}", strategy.as_str())),
            );
            publish(board);
            // Byte progress, throttled to ~4 Hz so a fast transfer can't storm
            // the channel/loop.
            let mut last = std::time::Instant::now() - Duration::from_secs(1);
            let mut on_bytes = |done: u64, total: Option<u64>| {
                if last.elapsed() < Duration::from_millis(250) {
                    return;
                }
                last = std::time::Instant::now();
                let detail = match total {
                    Some(t) => format!("{} / {}", fmt_bytes(done), fmt_bytes(t)),
                    None => fmt_bytes(done),
                };
                board.start(HostStep::Deliver, Some(detail));
                publish(board);
                let _ = db.host_heartbeat(&binding.id, "deliver", unix_now()); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
            };
            // Same-strategy retry on transient transport failures: resume
            // offsets make a second pass cheap, and the machine's strategy
            // ladder only demotes on a real (or exhausted) failure. Retry
            // notes go to host_events (the board is owned by the byte
            // progress callback).
            let res = with_retry(
                "deliver",
                &StepBudget::new(
                    ReconnectPolicy {
                        max_attempts: 2,
                        base_delay_ms: 2_000,
                        max_delay_ms: 10_000,
                    },
                    Duration::from_secs(3600),
                ),
                &mut |s| {
                    let _ = db.host_event(&binding.id, HostStep::Deliver.as_str(), &s, unix_now()); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
                },
                &mut || {},
                &mut || runner.deliver(strategy, &binding.image, &digest, &mut on_bytes),
            );
            match res {
                Ok(verified) => {
                    record_image(db, binding, ctx, &verified, false);
                    let _ = db.host_event(
                        // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
                        &binding.id,
                        HostStep::Deliver.as_str(),
                        &format!("delivered {} via {}", verified.short(), strategy.as_str()),
                        unix_now(),
                    );
                    board.finish(HostStep::Deliver, Some(strategy.as_str().to_string()));
                    MachineEvent::Delivered {
                        verified_digest: verified,
                    }
                }
                Err(error) => MachineEvent::DeliverFailed { error: error.msg },
            }
        }
        HostEffect::SeedVolume { spec } => {
            let _ = db.host_heartbeat(&binding.id, "seed_volume", now); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
            board.start(HostStep::SeedVolume, Some(format!("seed {}", spec.name)));
            publish(board);
            let digest = ctx
                .resolved
                .as_ref()
                .and_then(|r| {
                    ctx.caps
                        .as_ref()
                        .and_then(|c| r.digest_for(c.arch).cloned())
                })
                .unwrap_or_else(|| {
                    // unreachable by machine construction; a junk digest just
                    // fails the seed with a clear error
                    thegn_core::image::Digest::from_hex(&"0".repeat(64)).expect("static")
                });
            let res = with_retry(
                "volume seed",
                &StepBudget::new(
                    ReconnectPolicy {
                        max_attempts: 2,
                        base_delay_ms: 2_000,
                        max_delay_ms: 10_000,
                    },
                    Duration::from_secs(3600),
                ),
                &mut |s| {
                    board.start(HostStep::SeedVolume, Some(s));
                    publish(board);
                    let _ = db.host_heartbeat(&binding.id, "seed_volume", unix_now()); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
                },
                &mut || {},
                &mut || runner.seed_volume(&spec, &binding.image, &digest),
            );
            match res {
                Ok(()) => {
                    record_volume(db, binding, ctx, &spec.name, &digest);
                    MachineEvent::VolumeSeeded { volume: spec.name }
                }
                Err(error) => MachineEvent::VolumeSeedFailed {
                    volume: spec.name,
                    error: error.msg,
                },
            }
        }
        HostEffect::Checkpoint { state } => {
            let name = binding.id.config_name().unwrap_or("").to_string();
            let _ = db.host_checkpoint(
                // best-effort: checkpoint cache: the row seeds UPDATE-based helpers and the UI board
                &binding.id,
                &name,
                binding.reach.kind(),
                &state,
                ctx.caps.as_ref(),
                unix_now(),
            );
            if matches!(state, HostState::Ready | HostState::Failed(_)) {
                let _ = db.host_heartbeat_clear(&binding.id); // best-effort: cache write: stale-heartbeat cleanup
            }
            return None;
        }
        HostEffect::Emit { step, detail } => {
            let _ = db.host_event(&binding.id, step.as_str(), &detail, unix_now()); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
            if let Some(ui) = ui {
                ui.send(HostUiEvent::Progress {
                    host: key,
                    steps: board.views(),
                });
            }
            return None;
        }
    };
    Some(DriveFlow::Event(ev))
}

fn report_install_progress(
    db: &Db,
    binding: &HostBinding,
    board: &mut StepBoard,
    publish: &mut dyn FnMut(&StepBoard),
    detail: String,
) {
    board.start(HostStep::Install, Some(detail));
    publish(board);
    let _ = db.host_heartbeat(&binding.id, "install", unix_now()); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
}

fn refresh_consent_heartbeat(db: &Db, binding: &HostBinding) {
    let _ = db.host_heartbeat(&binding.id, "consent", unix_now()); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome
}

fn record_image(
    db: &Db,
    binding: &HostBinding,
    ctx: &MachineCtx,
    digest: &thegn_core::image::Digest,
    verified_now: bool,
) {
    let Some(arch) = ctx.caps.as_ref().map(|c| c.arch) else {
        return;
    };
    let now = unix_now();
    let entry = thegn_core::inventory::InventoryEntry {
        key: thegn_core::inventory::InventoryKey {
            host: binding.id.clone(),
            kind: ArtifactKind::Image,
            digest: digest.clone(),
            arch,
        },
        ref_name: binding.image.name_tag(),
        present_at: now,
        verified_at: verified_now.then_some(now),
        size_bytes: None,
    };
    let _ = db.host_inventory_put(&entry); // best-effort: inventory cache: a missed row just costs a re-probe
    if verified_now {
        let _ = db.host_inventory_verify(&entry.key, now); // best-effort: inventory cache: a missed row just costs a re-probe
    }
}

fn record_volume(
    db: &Db,
    binding: &HostBinding,
    ctx: &MachineCtx,
    name: &str,
    digest: &thegn_core::image::Digest,
) {
    let Some(arch) = ctx.caps.as_ref().map(|c| c.arch) else {
        return;
    };
    let _ = db.host_inventory_put(&thegn_core::inventory::InventoryEntry {
        // best-effort: inventory cache: a missed row just costs a re-probe
        key: thegn_core::inventory::InventoryKey {
            host: binding.id.clone(),
            kind: ArtifactKind::Volume,
            digest: digest.clone(),
            arch,
        },
        ref_name: name.to_string(),
        present_at: unix_now(),
        verified_at: None,
        size_bytes: None,
    });
}

/// Answer an install-consent ask per policy: config pre-grant (`auto` never
/// reaches here — the machine skips the ask), persisted DB grant, interactive
/// park on the flight, or headless flag. `None` ⇒ defer (background).
fn consent_answer(
    db: &Db,
    binding: &HostBinding,
    policy: ConsentPolicy,
    runtime: RuntimeKind,
    ui: Option<&HostUiTx>,
) -> Option<bool> {
    if binding.consent == InstallConsent::Never {
        return Some(false);
    }
    if let Ok(Some(row)) = db.host_get(&binding.id)
        && let Some(granted) = row.install_consent
    {
        // A persisted decline is re-askable only via an explicit user action
        // (the panel consent row), never spontaneously.
        return Some(granted);
    }
    match policy {
        ConsentPolicy::Headless { assume_yes } => Some(assume_yes),
        ConsentPolicy::BackgroundSkip => None,
        ConsentPolicy::Interactive => {
            let key = binding.id.to_string();
            {
                let (map, _) = &*FLIGHTS;
                let mut m = map
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(f) = m.get_mut(&key) {
                    f.consent = Some(None);
                }
            }
            if let Some(ui) = ui {
                ui.send(HostUiEvent::NeedsConsent {
                    host: key.clone(),
                    runtime: runtime.as_str().to_string(),
                });
            } else {
                // No UI to ask: treat as declined rather than hanging forever.
                return Some(false);
            }
            let (map, cv) = &*FLIGHTS;
            wait_for_consent(db, binding, &key, map, cv)
        }
    }
}

fn wait_for_consent(
    db: &Db,
    binding: &HostBinding,
    key: &str,
    map: &Mutex<HashMap<String, Flight>>,
    cv: &Condvar,
) -> Option<bool> {
    let deadline = std::time::Instant::now() + CONSENT_WAIT;
    // The probe before consent can consume nearly its full budget. Stamp the
    // interactive wait before taking the flight lock, then refresh on wakes.
    refresh_consent_heartbeat(db, binding);
    let mut m = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    loop {
        match m.get(key).and_then(|f| f.consent) {
            Some(Some(granted)) => return Some(granted),
            _ if std::time::Instant::now() >= deadline => {
                // Record the timeout as a decline so a late UI answer and any
                // follower waiting on this flight see the same outcome.
                if let Some(flight) = m.get_mut(key)
                    && matches!(flight.consent, Some(None))
                {
                    flight.consent = Some(Some(false));
                    cv.notify_all();
                }
                return Some(false);
            }
            _ => {
                let (guard, _) = cv
                    .wait_timeout(m, Duration::from_secs(5))
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                m = guard;
                drop(m);
                refresh_consent_heartbeat(db, binding);
                m = map
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
    }
}

/// The leader's drive loop: resume from the DB, execute effects, feed events
/// to the pure machine, publish snapshots, persist checkpoints.
fn drive(
    db: &Db,
    binding: &HostBinding,
    policy: ConsentPolicy,
    progress: &mut dyn FnMut(&[ProvisionStepView]),
    ui: Option<&HostUiTx>,
    make_runner: RunnerFactory<'_>,
) -> Result<HostOutcome, HostFailure> {
    // Cross-process arbitration: a fresh heartbeat means another process is
    // mid-drive — wait for it instead of double-driving.
    if let Ok(Some(row)) = db.host_get(&binding.id)
        && let Some(hb) = row.heartbeat
        && unix_now().saturating_sub(hb) < HEARTBEAT_FRESH_SECS
    {
        return attach_external(db, binding, progress);
    }
    let _heartbeat = HeartbeatLease {
        db,
        host: &binding.id,
    };

    let host_label = binding
        .id
        .config_name()
        .unwrap_or(binding.id.as_str())
        .to_string();
    let mut board = StepBoard::new(&host_label);
    let key = binding.id.to_string();
    let mut publish = {
        let ui = ui.cloned_opt();
        move |board: &StepBoard| {
            let views = board.views();
            progress(&views);
            if let Some(ui) = &ui {
                ui.send(HostUiEvent::Progress {
                    host: key.clone(),
                    steps: views.clone(),
                });
            }
            // Update the in-process flight snapshot for followers.
            let (map, cv) = &*FLIGHTS;
            let mut m = map
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(f) = m.get_mut(&key) {
                f.steps = views;
                f.seq += 1;
                cv.notify_all();
            }
        }
    };

    let mut runner = make_runner(&binding.reach).map_err(|error| HostFailure {
        step: HostStep::Connect,
        error,
        retryable: false,
    })?;

    let mut ctx = MachineCtx::new(
        binding.consent,
        local_caps(),
        binding.image.clone(),
        binding.volumes.clone(),
        binding.delivery_prefs.clone(),
    );

    let row = db.host_get(&binding.id).ok().flatten();
    if row.is_none() {
        // Seed the row so UPDATE-based helpers (heartbeat, touch_probe,
        // set_consent) have something to land on from the first step.
        let name = binding.id.config_name().unwrap_or("").to_string();
        let _ = db.host_checkpoint(
            // best-effort: checkpoint cache: seeds the row so UPDATE-based helpers land from the first step
            &binding.id,
            &name,
            binding.reach.kind(),
            &HostState::Unknown,
            None,
            unix_now(),
        );
    }
    let persisted = row.map(|r| r.state).unwrap_or(HostState::Unknown);
    let (mut state, mut pending) = resume(
        persisted,
        db.host_get(&binding.id)
            .ok()
            .flatten()
            .and_then(|r| r.last_probe),
        unix_now(),
        binding.probe_ttl_secs,
    );
    if state == HostState::Ready && pending.is_empty() {
        return spec_from_inventory(db, binding)
            .map(HostOutcome::Ready)
            .ok_or_else(|| HostFailure {
                step: HostStep::Verify,
                error: "ready host has no recorded image (run rm-cache + provision)".into(),
                retryable: true,
            });
    }
    // A retryable failed row re-enters: also clear a stale heartbeat.
    let _ = db.host_heartbeat(&binding.id, "resume", unix_now()); // best-effort: host board bookkeeping: the row feeds the UI board; the drive's own events carry the outcome

    loop {
        let mut event: Option<MachineEvent> = None;
        for effect in pending.drain(..) {
            if event.is_some() {
                // The machine emits at most one actionable effect per
                // transition; trailing Checkpoint/Emit still run.
                if matches!(
                    effect,
                    HostEffect::Checkpoint { .. } | HostEffect::Emit { .. }
                ) {
                    let _ = run_effect(
                        // best-effort: effect outcome is advisory here: the drive reports its own progress events; the effect re-runs on the next reconcile
                        db,
                        binding,
                        policy,
                        runner.as_mut(),
                        &ctx,
                        &mut board,
                        &mut publish,
                        ui,
                        effect,
                    );
                }
                continue;
            }
            match run_effect(
                db,
                binding,
                policy,
                runner.as_mut(),
                &ctx,
                &mut board,
                &mut publish,
                ui,
                effect,
            ) {
                None => {}
                Some(DriveFlow::Event(ev)) => event = Some(ev),
                Some(DriveFlow::Deferred) => {
                    let _ = db.host_heartbeat_clear(&binding.id); // best-effort: cache write: stale-heartbeat cleanup
                    return Ok(HostOutcome::Deferred);
                }
            }
        }
        let Some(ev) = event else {
            // No actionable effect ran: the machine has settled.
            break;
        };
        let Transition { next, effects } = step(&state, &mut ctx, ev);
        state = next;
        pending = effects;
        match &state {
            HostState::Ready => {
                // Drain trailing checkpoints/emits, then finish.
                for effect in pending.drain(..) {
                    let _ = run_effect(
                        // best-effort: drain effect is advisory here: the drive has already reached Ready; the effect re-runs on the next reconcile
                        db,
                        binding,
                        policy,
                        runner.as_mut(),
                        &ctx,
                        &mut board,
                        &mut publish,
                        ui,
                        effect,
                    );
                }
                board.all_done();
                publish(&board);
                let _ = db.host_touch_used(&binding.id, unix_now()); // best-effort: cache write: last-used bookkeeping
                return spec_from_inventory(db, binding)
                    .map(HostOutcome::Ready)
                    .ok_or_else(|| HostFailure {
                        step: HostStep::Verify,
                        error: "provisioned but no image recorded (driver bug)".into(),
                        retryable: true,
                    });
            }
            HostState::Failed(f) => {
                for effect in pending.drain(..) {
                    let _ = run_effect(
                        // best-effort: drain effect is advisory here: the drive has already failed with its own report; the effect re-runs on the next reconcile
                        db,
                        binding,
                        policy,
                        runner.as_mut(),
                        &ctx,
                        &mut board,
                        &mut publish,
                        ui,
                        effect,
                    );
                }
                board.fail(f.step, &f.error);
                publish(&board);
                return Err(f.clone());
            }
            _ => {}
        }
    }
    let _ = db.host_heartbeat_clear(&binding.id); // best-effort: cache write: stale-heartbeat cleanup
    Err(HostFailure {
        step: HostStep::Connect,
        error: "host machine settled without reaching Ready (driver bug)".into(),
        retryable: true,
    })
}

/// Another process is driving (fresh heartbeat): poll the row, render its
/// persisted step, and return when it reaches a terminal state.
fn attach_external(
    db: &Db,
    binding: &HostBinding,
    progress: &mut dyn FnMut(&[ProvisionStepView]),
) -> Result<HostOutcome, HostFailure> {
    let host_label = binding
        .id
        .config_name()
        .unwrap_or(binding.id.as_str())
        .to_string();
    loop {
        let Ok(Some(row)) = db.host_get(&binding.id) else {
            return Err(HostFailure {
                step: HostStep::Connect,
                error: "host row vanished while attached".into(),
                retryable: true,
            });
        };
        match &row.state {
            HostState::Ready => {
                return spec_from_inventory(db, binding)
                    .map(HostOutcome::Ready)
                    .ok_or_else(|| HostFailure {
                        step: HostStep::Verify,
                        error: "ready host has no recorded image".into(),
                        retryable: true,
                    });
            }
            HostState::Failed(f) => return Err(f.clone()),
            _ => {}
        }
        let stale = row
            .heartbeat
            .is_none_or(|hb| unix_now().saturating_sub(hb) >= 2 * HEARTBEAT_FRESH_SECS);
        if stale {
            // The external driver died: report retryable so our caller can
            // take over on the next attempt.
            return Err(HostFailure {
                step: HostStep::Connect,
                error: "external provisioner died mid-run; retry to take over".into(),
                retryable: true,
            });
        }
        let step_label = row.active_step.unwrap_or_else(|| "working".into());
        progress(&[
            ProvisionStepView {
                label: format!("host {host_label}"),
                state: ProvisionState::Active,
                detail: Some("provisioning in another thegn process".into()),
            },
            ProvisionStepView {
                label: step_label,
                state: ProvisionState::Active,
                detail: None,
            },
        ]);
        std::thread::sleep(Duration::from_secs(2));
    }
}

trait ClonedOpt {
    fn cloned_opt(&self) -> Option<HostUiTx>;
}
impl ClonedOpt for Option<&HostUiTx> {
    fn cloned_opt(&self) -> Option<HostUiTx> {
        self.cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::host::{Arch, CloudReach, HostId, RuntimeInfo, VolumeSpec};
    use thegn_core::image::{DeliveryStrategy, Digest, ImageRef, ResolvedImage};
    use thegn_core::transport_error::ClassifiedErr;

    const D_AMD: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
    const D_LIST: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    /// A scripted runner: counts calls; image present on the Nth check.
    struct MockRunner {
        probes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        delivers: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        present_after_deliver: std::cell::Cell<bool>,
        report_install_note: bool,
        stale_install_heartbeat: Option<(std::path::PathBuf, HostId, i64)>,
    }

    impl MockRunner {
        fn new(
            probes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
            delivers: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        ) -> Self {
            MockRunner {
                probes,
                delivers,
                present_after_deliver: std::cell::Cell::new(false),
                report_install_note: false,
                stale_install_heartbeat: None,
            }
        }
    }

    impl HostRunner for MockRunner {
        fn connect(&mut self) -> Result<(), ClassifiedErr> {
            Ok(())
        }
        fn probe(&mut self) -> Result<HostCaps, ClassifiedErr> {
            self.probes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            HostCaps::parse_probe("ARCH=x86_64\nOS=linux\nPODMAN=5.0\nPKGMGR=apt\nEGRESS=full\n")
                .map_err(ClassifiedErr::from)
        }
        fn install_runtime(
            &mut self,
            _kind: RuntimeKind,
            note: &mut dyn FnMut(String),
        ) -> Result<RuntimeInfo, ClassifiedErr> {
            if self.report_install_note {
                if let Some((path, host, heartbeat)) = &self.stale_install_heartbeat {
                    let db = Db::open_at(path).unwrap();
                    db.host_heartbeat(host, "install", *heartbeat).unwrap();
                }
                note("installing runtime".into());
                if let Some((path, host, heartbeat)) = &self.stale_install_heartbeat {
                    let db = Db::open_at(path).unwrap();
                    db.host_heartbeat(host, "install", *heartbeat).unwrap();
                }
                note("package manager still running".into());
                return Err(ClassifiedErr::permanent("install intentionally stopped"));
            }
            unreachable!("runtime present in mock probe")
        }
        fn resolve_image(&mut self, reference: &ImageRef) -> Result<ResolvedImage, ClassifiedErr> {
            Ok(ResolvedImage {
                reference: reference.clone(),
                list_digest: Digest::parse(D_LIST).unwrap(),
                per_arch: [(Arch::Amd64, Digest::parse(D_AMD).unwrap())]
                    .into_iter()
                    .collect(),
            })
        }
        fn image_present(
            &mut self,
            _image: &ImageRef,
            _digest: &Digest,
        ) -> Result<bool, ClassifiedErr> {
            Ok(self.present_after_deliver.get())
        }
        fn deliver(
            &mut self,
            _strategy: DeliveryStrategy,
            _image: &ImageRef,
            digest: &Digest,
            progress: &mut dyn FnMut(u64, Option<u64>),
        ) -> Result<Digest, ClassifiedErr> {
            self.delivers
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            progress(512, Some(1024));
            progress(1024, Some(1024));
            self.present_after_deliver.set(true);
            Ok(digest.clone())
        }
        fn seed_volume(
            &mut self,
            _spec: &VolumeSpec,
            _image: &ImageRef,
            _digest: &Digest,
        ) -> Result<(), ClassifiedErr> {
            Ok(())
        }
        fn oci_url(&self) -> Option<String> {
            None
        }
    }

    fn binding(name: &str) -> HostBinding {
        HostBinding {
            id: HostId::named(name),
            reach: Reach::Local,
            consent: InstallConsent::Ask,
            image: ImageRef::parse("ghcr.io/x/base:v1").unwrap(),
            volumes: vec![VolumeSpec::by_name("nix-store").unwrap()],
            delivery_prefs: Vec::new(),
            probe_ttl_secs: 900,
            declared_spec: None,
        }
    }

    fn cloud_binding(provider: &str, template: &str, api_key_env: &str) -> HostBinding {
        HostBinding {
            id: HostId::cloud(provider, template),
            reach: Reach::Cloud(CloudReach {
                provider: provider.into(),
                api_base: String::new(),
                api_key_env: api_key_env.into(),
                template: template.into(),
            }),
            consent: InstallConsent::Never,
            image: ImageRef::parse("ghcr.io/x/base:v1").unwrap(),
            volumes: Vec::new(),
            delivery_prefs: Vec::new(),
            probe_ttl_secs: 900,
            declared_spec: None,
        }
    }

    #[test]
    fn drive_provisions_then_second_call_is_a_db_only_no_op() {
        let db = Db::open_memory().unwrap();
        let probes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let delivers = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let b = binding("golden");
        let seen_steps = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen_in_cb = std::sync::Arc::clone(&seen_steps);
        let mut progress = move |views: &[ProvisionStepView]| {
            seen_in_cb.store(views.len(), std::sync::atomic::Ordering::SeqCst);
        };
        let mut mk = |_reach: &Reach| -> Result<Box<dyn HostRunner>, String> {
            Ok(Box::new(MockRunner::new(
                std::sync::Arc::clone(&probes),
                std::sync::Arc::clone(&delivers),
            )))
        };

        let out = ensure_host_ready_with(
            &db,
            &b,
            ConsentPolicy::Interactive,
            &mut progress,
            None,
            &mut mk,
        )
        .expect("provisions");
        let HostOutcome::Ready(spec) = out else {
            panic!("expected Ready");
        };
        assert_eq!(spec.image, managed_tag(&Digest::parse(D_AMD).unwrap()));
        assert_eq!(
            spec.volumes,
            vec![("thegn-nix-store".into(), "/nix".into())]
        );
        assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(delivers.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(
            seen_steps.load(std::sync::atomic::Ordering::SeqCst) >= 4,
            "splash steps published"
        );

        // Persisted state is Ready with inventory + events.
        let row = db.host_get(&b.id).unwrap().unwrap();
        assert_eq!(row.state, HostState::Ready);
        assert!(!db.host_inventory(&b.id).unwrap().is_empty());
        assert!(!db.host_events_recent(&b.id, 10).unwrap().is_empty());

        // GOLDEN PATH: the second call performs zero probes, zero delivers —
        // one DB read.
        let out2 = ensure_host_ready_with(
            &db,
            &b,
            ConsentPolicy::Interactive,
            &mut progress,
            None,
            &mut |_reach| panic!("no runner may be built on the fast path"),
        )
        .expect("fast path");
        assert!(matches!(out2, HostOutcome::Ready(_)));
        assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(delivers.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn legacy_empty_template_drain_migrates_and_refuses_provisioning() {
        let db = Db::open_memory().unwrap();
        let b = cloud_binding("sprites", "default", "SPRITES_TOKEN");
        db.host_checkpoint(&b.id, "canonical", "cloud", &HostState::Ready, None, 9)
            .unwrap();
        let legacy = HostId::cloud("sprites", "");
        db.host_checkpoint(
            &legacy,
            "sprites-old",
            "cloud",
            &HostState::Draining,
            None,
            10,
        )
        .unwrap();
        let mut runner_calls = 0;
        let mut mk = |_reach: &Reach| -> Result<Box<dyn HostRunner>, String> {
            runner_calls += 1;
            Err("runner must not be constructed".into())
        };
        let mut progress = |_views: &[ProvisionStepView]| {};

        let err = ensure_host_ready_with(
            &db,
            &b,
            ConsentPolicy::Interactive,
            &mut progress,
            None,
            &mut mk,
        )
        .unwrap_err();

        assert!(err.error.contains("host is draining"));
        assert_eq!(runner_calls, 0);
        assert_eq!(
            db.host_get(&b.id).unwrap().unwrap().state,
            HostState::Draining
        );
    }

    #[test]
    fn consent_denied_is_fatal_and_persisted() {
        let db = Db::open_memory().unwrap();
        let mut b = binding("ask-box");
        b.consent = InstallConsent::Ask;
        // A probe with NO runtime + pkgmgr present → the machine parks on
        // consent; Headless{assume_yes:false} answers no.
        struct BareRunner;
        impl HostRunner for BareRunner {
            fn connect(&mut self) -> Result<(), ClassifiedErr> {
                Ok(())
            }
            fn probe(&mut self) -> Result<HostCaps, ClassifiedErr> {
                HostCaps::parse_probe("ARCH=x86_64\nOS=linux\nPKGMGR=apt\n")
                    .map_err(ClassifiedErr::from)
            }
            fn install_runtime(
                &mut self,
                _k: RuntimeKind,
                _n: &mut dyn FnMut(String),
            ) -> Result<RuntimeInfo, ClassifiedErr> {
                panic!("must not install without consent")
            }
            fn resolve_image(&mut self, _r: &ImageRef) -> Result<ResolvedImage, ClassifiedErr> {
                unreachable!()
            }
            fn image_present(&mut self, _i: &ImageRef, _d: &Digest) -> Result<bool, ClassifiedErr> {
                unreachable!()
            }
            fn deliver(
                &mut self,
                _s: DeliveryStrategy,
                _i: &ImageRef,
                _d: &Digest,
                _p: &mut dyn FnMut(u64, Option<u64>),
            ) -> Result<Digest, ClassifiedErr> {
                unreachable!()
            }
            fn seed_volume(
                &mut self,
                _s: &VolumeSpec,
                _i: &ImageRef,
                _d: &Digest,
            ) -> Result<(), ClassifiedErr> {
                unreachable!()
            }
            fn oci_url(&self) -> Option<String> {
                None
            }
        }
        let err = ensure_host_ready_with(
            &db,
            &b,
            ConsentPolicy::Headless { assume_yes: false },
            &mut |_| {},
            None,
            &mut |_| Ok(Box::new(BareRunner)),
        )
        .unwrap_err();
        assert_eq!(err.step, HostStep::Consent);
        assert!(!err.retryable);
        let row = db.host_get(&b.id).unwrap().unwrap();
        assert_eq!(row.install_consent, Some(false), "decline persisted");
        assert!(matches!(row.state, HostState::Failed(_)));
    }

    #[test]
    fn background_policy_defers_instead_of_asking() {
        let db = Db::open_memory().unwrap();
        let b = binding("bg-box");
        struct BareRunner;
        impl HostRunner for BareRunner {
            fn connect(&mut self) -> Result<(), ClassifiedErr> {
                Ok(())
            }
            fn probe(&mut self) -> Result<HostCaps, ClassifiedErr> {
                HostCaps::parse_probe("ARCH=x86_64\nOS=linux\nPKGMGR=apt\n")
                    .map_err(ClassifiedErr::from)
            }
            fn install_runtime(
                &mut self,
                _k: RuntimeKind,
                _n: &mut dyn FnMut(String),
            ) -> Result<RuntimeInfo, ClassifiedErr> {
                panic!("background must never install")
            }
            fn resolve_image(&mut self, _r: &ImageRef) -> Result<ResolvedImage, ClassifiedErr> {
                unreachable!()
            }
            fn image_present(&mut self, _i: &ImageRef, _d: &Digest) -> Result<bool, ClassifiedErr> {
                unreachable!()
            }
            fn deliver(
                &mut self,
                _s: DeliveryStrategy,
                _i: &ImageRef,
                _d: &Digest,
                _p: &mut dyn FnMut(u64, Option<u64>),
            ) -> Result<Digest, ClassifiedErr> {
                unreachable!()
            }
            fn seed_volume(
                &mut self,
                _s: &VolumeSpec,
                _i: &ImageRef,
                _d: &Digest,
            ) -> Result<(), ClassifiedErr> {
                unreachable!()
            }
            fn oci_url(&self) -> Option<String> {
                None
            }
        }
        let out = ensure_host_ready_with(
            &db,
            &b,
            ConsentPolicy::BackgroundSkip,
            &mut |_| {},
            None,
            &mut |_| Ok(Box::new(BareRunner)),
        )
        .expect("deferred, not failed");
        assert!(matches!(out, HostOutcome::Deferred));
        // Nothing persisted as failed; no consent recorded.
        let row = db.host_get(&b.id).unwrap();
        assert!(
            row.map(|r| !matches!(r.state, HostState::Failed(_)))
                .unwrap_or(true)
        );
    }

    #[test]
    fn consent_wait_refreshes_host_heartbeat_while_answer_pending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("consent-heartbeat.sqlite");
        let db = Db::open_at(&path).unwrap();
        let b = binding("consent-heartbeat");
        let old_heartbeat = unix_now() - 2 * HEARTBEAT_FRESH_SECS;
        db.host_checkpoint(
            &b.id,
            "consent-heartbeat",
            "local",
            &HostState::Unknown,
            None,
            old_heartbeat,
        )
        .unwrap();
        db.host_heartbeat(&b.id, "resume", old_heartbeat).unwrap();

        let key = b.id.to_string();
        let (map, cv) = &*FLIGHTS;
        map.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                key.clone(),
                Flight {
                    consent: Some(None),
                    ..Flight::default()
                },
            );
        let answer_key = key.clone();
        let answer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(5) + Duration::from_millis(100));
            resolve_consent(&answer_key, true);
        });
        let waiter_path = path.clone();
        let waiter_binding = b.clone();
        let waiter_key = key.clone();
        let waiter = std::thread::spawn(move || {
            let waiter_db = Db::open_at(&waiter_path).unwrap();
            wait_for_consent(&waiter_db, &waiter_binding, &waiter_key, map, cv)
        });

        let pending_deadline = std::time::Instant::now() + Duration::from_secs(1);
        let mut heartbeat_while_pending = None;
        while std::time::Instant::now() < pending_deadline {
            let row = db.host_get(&b.id).unwrap().unwrap();
            let consent_pending = map
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&key)
                .is_some_and(|flight| flight.consent == Some(None));
            if consent_pending
                && row
                    .heartbeat
                    .is_some_and(|heartbeat| heartbeat > old_heartbeat)
            {
                heartbeat_while_pending = row.heartbeat;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let heartbeat_while_pending =
            heartbeat_while_pending.expect("consent heartbeat refreshed before the answer");
        assert_eq!(waiter.join().unwrap(), Some(true));
        answer.join().unwrap();

        let row = db.host_get(&b.id).unwrap().unwrap();
        assert_eq!(row.active_step.as_deref(), Some("consent"));
        assert!(row.heartbeat.unwrap() > old_heartbeat);
        assert!(row.heartbeat.unwrap() > heartbeat_while_pending);
        map.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&key);
    }

    #[test]
    fn install_progress_ticks_refresh_host_heartbeat_while_pending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("install-heartbeat.sqlite");
        let db = Db::open_at(&path).unwrap();
        let b = binding("install-heartbeat");
        let old_heartbeat = unix_now() - 2 * HEARTBEAT_FRESH_SECS;
        db.host_checkpoint(
            &b.id,
            "install-heartbeat",
            "local",
            &HostState::Unknown,
            None,
            old_heartbeat,
        )
        .unwrap();
        db.host_heartbeat(&b.id, "install", old_heartbeat).unwrap();
        let mut runner = MockRunner::new(
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        runner.report_install_note = true;
        runner.stale_install_heartbeat = Some((path, b.id.clone(), old_heartbeat));
        let mut board = StepBoard::new("install-heartbeat");
        let mut publish = |_board: &StepBoard| {};

        let result = run_effect(
            &db,
            &b,
            ConsentPolicy::Interactive,
            &mut runner,
            &MachineCtx::new(
                b.consent,
                local_caps(),
                b.image.clone(),
                b.volumes.clone(),
                b.delivery_prefs.clone(),
            ),
            &mut board,
            &mut publish,
            None,
            HostEffect::Install {
                runtime: RuntimeKind::Podman,
            },
        );

        assert!(matches!(
            result,
            Some(DriveFlow::Event(MachineEvent::InstallFailed { .. }))
        ));
        let row = db.host_get(&b.id).unwrap().unwrap();
        assert_eq!(row.active_step.as_deref(), Some("install"));
        assert!(row.heartbeat.unwrap() > old_heartbeat);
    }

    #[test]
    fn settled_driver_error_clears_its_resume_heartbeat() {
        let db = Db::open_memory().unwrap();
        let b = binding("settled-heartbeat");
        let old_heartbeat = unix_now() - 2 * HEARTBEAT_FRESH_SECS;
        db.host_checkpoint(
            &b.id,
            "settled-heartbeat",
            "local",
            &HostState::Draining,
            None,
            old_heartbeat,
        )
        .unwrap();
        db.host_heartbeat(&b.id, "old-step", old_heartbeat).unwrap();
        let probes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let delivers = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut progress = |_views: &[ProvisionStepView]| {};
        let mut make_runner = |_reach: &Reach| -> Result<Box<dyn HostRunner>, String> {
            Ok(Box::new(MockRunner::new(
                std::sync::Arc::clone(&probes),
                std::sync::Arc::clone(&delivers),
            )))
        };

        let error = drive(
            &db,
            &b,
            ConsentPolicy::Interactive,
            &mut progress,
            None,
            &mut make_runner,
        )
        .unwrap_err();

        assert!(error.error.contains("settled without reaching Ready"));
        assert_eq!(db.host_get(&b.id).unwrap().unwrap().heartbeat, None);
    }

    #[test]
    fn concurrent_callers_single_flight_through_one_drive() {
        // Two threads target the same host id; the flight registry must ensure
        // only one drive runs. (Each thread gets its own in-memory DB, so the
        // assertion rides the runner-build counter, not the DB.)
        let builds = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let b = binding("flight-box");
        let mut handles = Vec::new();
        for _ in 0..2 {
            let builds = std::sync::Arc::clone(&builds);
            let b = b.clone();
            handles.push(std::thread::spawn(move || {
                let db = Db::open_memory().unwrap();
                let probes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let delivers = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let mut mk = |_reach: &Reach| -> Result<Box<dyn HostRunner>, String> {
                    builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    // Slow the drive slightly so the second thread overlaps.
                    std::thread::sleep(Duration::from_millis(100));
                    Ok(Box::new(MockRunner::new(
                        std::sync::Arc::clone(&probes),
                        std::sync::Arc::clone(&delivers),
                    )))
                };
                ensure_host_ready_with(
                    &db,
                    &b,
                    ConsentPolicy::Interactive,
                    &mut |_| {},
                    None,
                    &mut mk,
                )
            }));
        }
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        // One leader drove, and one caller observed a successful outcome.
        assert_eq!(
            builds.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "exactly one runner built ⇒ single-flight held"
        );
        assert!(results.iter().any(|r| r.is_ok()));
    }

    /// Delegates to [`MockRunner`] but blocks in `connect` until released.
    struct GatedRunner {
        inner: MockRunner,
        gate: std::sync::mpsc::Receiver<()>,
        panic_on_connect: bool,
    }

    impl HostRunner for GatedRunner {
        fn connect(&mut self) -> Result<(), ClassifiedErr> {
            self.gate.recv().ok();
            assert!(
                !self.panic_on_connect,
                "connect panicked after heartbeat stamp"
            );
            self.inner.connect()
        }
        fn probe(&mut self) -> Result<HostCaps, ClassifiedErr> {
            self.inner.probe()
        }
        fn install_runtime(
            &mut self,
            kind: RuntimeKind,
            note: &mut dyn FnMut(String),
        ) -> Result<RuntimeInfo, ClassifiedErr> {
            self.inner.install_runtime(kind, note)
        }
        fn resolve_image(&mut self, reference: &ImageRef) -> Result<ResolvedImage, ClassifiedErr> {
            self.inner.resolve_image(reference)
        }
        fn image_present(
            &mut self,
            image: &ImageRef,
            digest: &Digest,
        ) -> Result<bool, ClassifiedErr> {
            self.inner.image_present(image, digest)
        }
        fn deliver(
            &mut self,
            strategy: DeliveryStrategy,
            image: &ImageRef,
            digest: &Digest,
            progress: &mut dyn FnMut(u64, Option<u64>),
        ) -> Result<Digest, ClassifiedErr> {
            self.inner.deliver(strategy, image, digest, progress)
        }
        fn seed_volume(
            &mut self,
            spec: &VolumeSpec,
            image: &ImageRef,
            digest: &Digest,
        ) -> Result<(), ClassifiedErr> {
            self.inner.seed_volume(spec, image, digest)
        }
        fn oci_url(&self) -> Option<String> {
            None
        }
    }

    #[test]
    fn follower_receives_the_leaders_ready_result() {
        let b = binding("follower-box");
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (joined_tx, joined_rx) = std::sync::mpsc::channel::<()>();
        let (built_tx, built_rx) = std::sync::mpsc::channel::<()>();

        let leader_binding = b.clone();
        let leader = std::thread::spawn(move || {
            let db = Db::open_memory().unwrap();
            let mut gate = Some(release_rx);
            let mut mk = |_reach: &Reach| -> Result<Box<dyn HostRunner>, String> {
                built_tx.send(()).ok();
                Ok(Box::new(GatedRunner {
                    inner: MockRunner::new(Default::default(), Default::default()),
                    gate: gate.take().expect("one runner"),
                    panic_on_connect: false,
                }))
            };
            ensure_host_ready_with(
                &db,
                &leader_binding,
                ConsentPolicy::Interactive,
                &mut |_| {},
                None,
                &mut mk,
            )
        });
        // The leader owns the flight once it builds its runner.
        built_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("leader must start its runner");

        let follower_binding = b.clone();
        let follower = std::thread::spawn(move || {
            let db = Db::open_memory().unwrap();
            let mut joined = Some(joined_tx);
            ensure_host_ready_with(
                &db,
                &follower_binding,
                ConsentPolicy::Interactive,
                &mut |_| {
                    if let Some(tx) = joined.take() {
                        tx.send(()).ok();
                    }
                },
                None,
                &mut |_| panic!("a follower must not build a runner"),
            )
        });
        // The follower forwarded the leader's connect snapshot: it is attached.
        joined_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("follower must attach to the leader flight");
        release_tx.send(()).unwrap();

        assert!(matches!(leader.join().unwrap(), Ok(HostOutcome::Ready(_))));
        match follower.join().unwrap() {
            Ok(HostOutcome::Ready(spec)) => {
                assert_eq!(spec.image, managed_tag(&Digest::parse(D_AMD).unwrap()));
            }
            other => panic!("follower must receive the leader's Ready result, got {other:?}"),
        }
    }

    #[test]
    fn focused_follower_takes_over_after_background_consent_deferral() {
        struct BareRunner {
            gate: Option<std::sync::mpsc::Receiver<()>>,
        }
        impl HostRunner for BareRunner {
            fn connect(&mut self) -> Result<(), ClassifiedErr> {
                if let Some(gate) = self.gate.take() {
                    gate.recv().ok();
                }
                Ok(())
            }
            fn probe(&mut self) -> Result<HostCaps, ClassifiedErr> {
                HostCaps::parse_probe("ARCH=x86_64\nOS=linux\nPKGMGR=apt\n")
                    .map_err(ClassifiedErr::from)
            }
            fn install_runtime(
                &mut self,
                _kind: RuntimeKind,
                _note: &mut dyn FnMut(String),
            ) -> Result<RuntimeInfo, ClassifiedErr> {
                panic!("the interactive caller has no UI and must decline consent")
            }
            fn resolve_image(
                &mut self,
                _reference: &ImageRef,
            ) -> Result<ResolvedImage, ClassifiedErr> {
                unreachable!()
            }
            fn image_present(
                &mut self,
                _image: &ImageRef,
                _digest: &Digest,
            ) -> Result<bool, ClassifiedErr> {
                unreachable!()
            }
            fn deliver(
                &mut self,
                _strategy: DeliveryStrategy,
                _image: &ImageRef,
                _digest: &Digest,
                _progress: &mut dyn FnMut(u64, Option<u64>),
            ) -> Result<Digest, ClassifiedErr> {
                unreachable!()
            }
            fn seed_volume(
                &mut self,
                _spec: &VolumeSpec,
                _image: &ImageRef,
                _digest: &Digest,
            ) -> Result<(), ClassifiedErr> {
                unreachable!()
            }
            fn oci_url(&self) -> Option<String> {
                None
            }
        }

        let b = binding("deferred-follower-box");
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (leader_started_tx, leader_started_rx) = std::sync::mpsc::channel();
        let (follower_joined_tx, follower_joined_rx) = std::sync::mpsc::channel();
        let leader_binding = b.clone();
        let leader = std::thread::spawn(move || {
            let db = Db::open_memory().unwrap();
            let mut gate = Some(release_rx);
            let mut runner = |_reach: &Reach| -> Result<Box<dyn HostRunner>, String> {
                leader_started_tx.send(()).ok();
                Ok(Box::new(BareRunner { gate: gate.take() }))
            };
            ensure_host_ready_with(
                &db,
                &leader_binding,
                ConsentPolicy::BackgroundSkip,
                &mut |_| {},
                None,
                &mut runner,
            )
        });
        leader_started_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("background leader must enter its drive");

        let follower_binding = b.clone();
        let follower = std::thread::spawn(move || {
            let db = Db::open_memory().unwrap();
            let mut joined = Some(follower_joined_tx);
            let mut runner = |_reach: &Reach| -> Result<Box<dyn HostRunner>, String> {
                Ok(Box::new(BareRunner { gate: None }))
            };
            ensure_host_ready_with(
                &db,
                &follower_binding,
                ConsentPolicy::Interactive,
                &mut |_| {
                    if let Some(tx) = joined.take() {
                        tx.send(()).ok();
                    }
                },
                None,
                &mut runner,
            )
        });
        follower_joined_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("focused follower must attach to the background flight");
        release_tx.send(()).unwrap();

        assert!(matches!(leader.join().unwrap(), Ok(HostOutcome::Deferred)));
        let err = follower.join().unwrap().unwrap_err();
        assert_eq!(err.step, HostStep::Consent);
        assert!(!err.retryable);
    }

    #[test]
    fn panicking_leader_does_not_wedge_later_callers() {
        let db = Db::open_memory().unwrap();
        let b = binding("panic-box");
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        release_tx.send(()).unwrap();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut gate = Some(release_rx);
            let mut mk = |_reach: &Reach| -> Result<Box<dyn HostRunner>, String> {
                Ok(Box::new(GatedRunner {
                    inner: MockRunner::new(Default::default(), Default::default()),
                    gate: gate.take().expect("one runner"),
                    panic_on_connect: true,
                }))
            };
            ensure_host_ready_with(
                &db,
                &b,
                ConsentPolicy::Interactive,
                &mut |_| {},
                None,
                &mut mk,
            )
        }));
        assert!(
            panicked.is_err(),
            "connect panicked after stamping heartbeat"
        );
        let row = db.host_get(&b.id).unwrap().unwrap();
        assert!(
            row.heartbeat.is_none(),
            "unwinding clears the drive heartbeat"
        );

        // The immediate retry uses the same DB and can become leader instead
        // of attaching to the abandoned persisted heartbeat.
        let mut retry = |_reach: &Reach| -> Result<Box<dyn HostRunner>, String> {
            Ok(Box::new(MockRunner::new(
                Default::default(),
                Default::default(),
            )))
        };
        assert!(matches!(
            ensure_host_ready_with(
                &db,
                &b,
                ConsentPolicy::Interactive,
                &mut |_| {},
                None,
                &mut retry,
            ),
            Ok(HostOutcome::Ready(_))
        ));
    }

    #[test]
    fn step_board_shapes_are_splash_safe() {
        let mut b = StepBoard::new("box");
        b.start(HostStep::Connect, None);
        b.finish(HostStep::Connect, None);
        b.start(HostStep::Deliver, Some("412 MiB / 1.9 GiB".into()));
        let views = b.views();
        assert!(views.iter().all(|v| v.label != "shell"), "never shell-wait");
        assert_eq!(views[0].label, "host box");
        b.fail(HostStep::Deliver, "stalled");
        assert_eq!(b.views()[3].state, ProvisionState::Failed);
        b.all_done();
        assert_eq!(b.views()[3].state, ProvisionState::Failed, "failure sticks");
    }

    #[test]
    fn fmt_bytes_is_humane() {
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(2048), "2.0 KiB");
        assert_eq!(fmt_bytes(3 * 1024 * 1024), "3.0 MiB");
        assert_eq!(fmt_bytes(5_368_709_120), "5.0 GiB");
    }

    #[test]
    fn failure_reason_names_the_remedy() {
        let f = HostFailure {
            step: HostStep::Deliver,
            error: "registry unreachable".into(),
            retryable: true,
        };
        let s = failure_reason(&f);
        assert!(s.contains("transfer image"));
        assert!(s.contains("thegn host provision"));
        let fatal = HostFailure {
            step: HostStep::Consent,
            error: "declined".into(),
            retryable: false,
        };
        assert!(!failure_reason(&fatal).contains("retry from"));
    }

    #[test]
    fn resolve_binding_refuses_an_unreadable_location_when_a_host_may_apply() {
        use thegn_core::store::WorkspaceStore;

        let _state = thegn_core::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().to_string_lossy().into_owned();
        let db = Db::open().unwrap();
        db.put_worktree("app/wt", &wt, &wt, "main", Some("garbage"), None)
            .unwrap();
        drop(db);
        let cfg = Config {
            env: [(
                "remote".into(),
                thegn_core::config::EnvConfig {
                    host: "builder".into(),
                    ..Default::default()
                },
            )]
            .into(),
            ..Config::default()
        };

        match resolve_binding(&cfg, &wt, crate::placement_flow::PlaceIntent::Query) {
            Err(failure) => {
                assert_eq!(failure.step, HostStep::Connect);
                assert!(failure.error.contains("host placement refused"));
            }
            Ok(_) => panic!("unreadable worktree location must refuse host placement"),
        }
    }

    #[test]
    fn ensure_ready_drops_assets_when_the_worktree_is_no_longer_host_backed() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().to_string_lossy().into_owned();
        READY_SPECS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                wt.clone(),
                ReadyHostSpec {
                    image: managed_tag(&Digest::parse(D_AMD).unwrap()),
                    oci_url: None,
                    volumes: vec![("thegn-nix-store".into(), "/nix".into())],
                    init_script: None,
                },
            );

        let out = ensure_ready(
            &Config::default(),
            &wt,
            ConsentPolicy::BackgroundSkip,
            &mut |_| {},
            None,
        );

        assert!(matches!(out, Ok(HostOutcome::NotHostBacked)));
        assert!(
            !READY_SPECS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(&wt),
            "a stale host's image must not keep pinning this worktree's spec"
        );
    }

    #[test]
    fn stale_ready_completion_cannot_publish_or_clear_current_worktree_assets() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().to_string_lossy().into_owned();
        let older = begin_ready_attempt(&wt);
        let current = begin_ready_attempt(&wt);
        let current_spec = ReadyHostSpec {
            image: "image-b@sha256:current".into(),
            oci_url: Some("ssh://build-host-1".into()),
            volumes: vec![("current-volume".into(), "/current".into())],
            init_script: None,
        };
        finish_ready_attempt(&wt, current, &Ok(HostOutcome::Ready(current_spec)));

        finish_ready_attempt(
            &wt,
            older,
            &Ok(HostOutcome::Ready(ReadyHostSpec {
                image: "image-a@sha256:stale".into(),
                oci_url: Some("ssh://old-host".into()),
                volumes: vec![("stale-volume".into(), "/stale".into())],
                init_script: None,
            })),
        );
        finish_ready_attempt(
            &wt,
            older,
            &Err(HostFailure {
                step: HostStep::Connect,
                error: "stale failure".into(),
                retryable: true,
            }),
        );

        let mut spec = thegn_core::sandbox::SandboxSpec::default();
        apply_ready(&wt, &mut spec);
        assert_eq!(spec.image.as_deref(), Some("image-b@sha256:current"));
        assert_eq!(spec.oci_host.as_deref(), Some("ssh://build-host-1"));
        assert_eq!(
            spec.volumes,
            vec![("current-volume".into(), "/current".into())]
        );
    }

    #[test]
    fn resolve_binding_keeps_local_only_config_on_an_unreadable_location() {
        use thegn_core::store::WorkspaceStore;

        let _state = thegn_core::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().to_string_lossy().into_owned();
        let db = Db::open().unwrap();
        db.put_worktree("app/wt", &wt, &wt, "main", Some("garbage"), None)
            .unwrap();
        drop(db);

        assert!(matches!(
            resolve_binding(
                &Config::default(),
                &wt,
                crate::placement_flow::PlaceIntent::Query
            ),
            Ok(None)
        ));
    }

    #[test]
    fn reopening_local_worktree_clears_cached_ready_host_assets() {
        use thegn_core::store::WorkspaceStore;

        let _state = thegn_core::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().to_string_lossy().into_owned();
        let db = Db::open().unwrap();
        db.put_worktree("app/wt", &wt, &wt, "main", None, None)
            .unwrap();
        drop(db);
        READY_SPECS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                wt.clone(),
                ReadyHostSpec {
                    image: "example/image:latest".into(),
                    oci_url: Some("tcp://build-host-1:2376".into()),
                    volumes: Vec::new(),
                    init_script: None,
                },
            );
        assert!(has_ready_remote_oci(&wt));

        let outcome = ensure_ready(
            &Config::default(),
            &wt,
            ConsentPolicy::BackgroundSkip,
            &mut |_| {},
            None,
        )
        .unwrap();

        assert!(matches!(outcome, HostOutcome::NotHostBacked));
        assert!(!has_ready_remote_oci(&wt));
    }
}
