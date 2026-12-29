//! The focused lazy-materialize kick: request launch specs off-thread (the
//! sandbox ensure inside `launch_spec` can block on podman for seconds to
//! minutes) and spawn panes when they land. Extracted from the `run.rs` event
//! loop (god-file ratchet); the spec/provision channel handling lives in
//! `super::provision`.
//!
//! New here relative to the historical run.rs block: the worker thread
//! installs a scoped [`thegn_core::progress`] sink around spec resolution, so
//! the core's sandbox bring-up phases (connect / image probe / pull progress /
//! build / container create) stream through a
//! [`MaterializeObserver`](crate::loading::observe::MaterializeObserver) into
//! the tab's loading splash instead of leaving the generic three-step seed
//! frozen. The sink is deliberately NOT installed around
//! `provision_worktree` — the provider provisioner already streams its own
//! richer step views over the same channel, and two writers on one splash key
//! flicker.

use std::collections::{HashMap, HashSet};

use tokio::task;

use crate::handlers::provision::{ProvisionTx, SpecBatch, SpecError, spec_err};
use crate::loading::{SpecOrigin, provision_load_steps, seed_materialize_steps};
use crate::spawn_progress::SpawnProgress;

type Key = (String, usize);

fn halt_after_pending_connect_failures(
    cfg: &thegn_core::config::Config,
    worktree: &str,
    missing: &[u32],
    failures: &[crate::pty_drain::PendingConnectFailure],
) -> Option<crate::agent::SandboxHalt> {
    for failure in failures {
        if missing.contains(&failure.leaf_id)
            && failure.worktree == worktree
            && let Err(error) = failure.report_done.recv()
        {
            tracing::warn!(
                target: "thegn::sandbox",
                worktree,
                %error,
                "pane connect-failure report worker ended before completion"
            );
        }
    }
    crate::agent::env_halt_reason_off_loop(cfg, worktree)
}

/// The event-loop locals the materialize kick mutates, borrowed for one call.
pub(crate) struct MaterializeCtx<'a> {
    pub materialize_inflight: &'a mut HashSet<Key>,
    pub materialize_failed: &'a HashSet<Key>,
    pub creating_tabs: &'a HashSet<Key>,
    pub loading_retired: &'a mut HashSet<Key>,
    pub loading_remote: &'a mut HashMap<Key, bool>,
    pub loading_state: &'a mut crate::loading::track::LoadingTracker,
    /// Per-leaf spawn-progress trackers (THE-213), keyed by `(group, tab,
    /// still-missing leaf id)`: seeded here at the kick, re-keyed to the
    /// pane id at the fork.
    pub spawn_pending: &'a mut HashMap<crate::spawn_progress::PendingKey, SpawnProgress>,
    /// Fast pane failures whose off-loop health report must finish before their
    /// matching respawn worker checks whether to halt.
    pub pending_connect_failures: &'a mut HashMap<u32, crate::pty_drain::PendingConnectFailure>,
    pub leaf_request_ids: &'a HashMap<u32, crate::perf_timing::PaneRequestId>,
    pub dirty: &'a mut bool,
}

/// Channel endpoints the worker reports back through.
#[derive(Clone)]
pub(crate) struct MaterializeTx {
    pub spec_tx: tokio::sync::mpsc::UnboundedSender<SpecBatch>,
    pub provision_tx: ProvisionTx,
    pub waker: termwiz::terminal::TerminalWaker,
    pub host_ui: crate::host_flow::HostUiTx,
    /// The compositor's runtime handle, captured on the loop (which runs
    /// inside `rt.block_on`): the worker's `spawn_blocking` thread uses it to
    /// `block_on` the attach probe (`worktree_attach::probe`) beside the spec
    /// resolve. Infallible at the construction site.
    pub rt: tokio::runtime::Handle,
}

/// Whether `(name, ti)` would be kicked at all: it has missing leaves and no
/// in-flight, failed or creating owner. Cheap and allocation-free when nothing
/// is missing (the steady state), so the loop calls it on every turn BEFORE
/// building the launch inputs (sidebar override scan, leaf walks, channel
/// handle clones) that `maybe_materialize` would otherwise discard.
pub(crate) fn needs_kick(
    materialize_inflight: &HashSet<Key>,
    materialize_failed: &HashSet<Key>,
    creating_tabs: &HashSet<Key>,
    name: &str,
    ti: usize,
    missing: &[u32],
) -> bool {
    if missing.is_empty() {
        return false;
    }
    let key = (name.to_string(), ti);
    !(materialize_inflight.contains(&key)
        || materialize_failed.contains(&key)
        // A worktree mid-creation owns its splash; don't race it.
        || creating_tabs.contains(&key))
}

/// The launches of a tab's missing leaves when a remote server is selected: the
/// server's own shell in its worktree `wt`, one per leaf. A terminal tab has no
/// worktree there, and must not quietly open on this machine instead.
fn server_specs(
    is_terminal: bool,
    wt: &str,
    missing: &[u32],
) -> Result<Vec<(u32, crate::agent::LaunchSpec)>, SpecError> {
    if is_terminal || wt.is_empty() {
        return Err(SpecError::Other(
            "terminal tabs are not available on a remote server; open one of its worktrees"
                .to_string(),
        ));
    }
    let spec = crate::agent::LaunchSpec::for_server("shell", wt);
    Ok(missing.iter().map(|id| (*id, spec.clone())).collect())
}

/// Kick a two-phase materialize for `(name, ti)` when its tab has missing
/// leaves and nothing else owns the bring-up. One request per (group, tab) at
/// a time, keyed by the unique group name. Mirrors the historical run.rs
/// block verbatim, plus the observer sink.
#[allow(clippy::too_many_arguments)]
pub(crate) fn maybe_materialize(
    ctx: &mut MaterializeCtx<'_>,
    cfg: &thegn_core::config::Config,
    tx: &MaterializeTx,
    missing: Vec<u32>,
    target_leaves: Vec<u32>,
    name: &str,
    path: &str,
    ti: usize,
    is_terminal: bool,
    quiet: bool,
    sandbox_override: Option<&str>,
) -> Option<crate::perf_timing::PaneRequestId> {
    if !needs_kick(
        ctx.materialize_inflight,
        ctx.materialize_failed,
        ctx.creating_tabs,
        name,
        ti,
        &missing,
    ) {
        return None;
    }
    let key = (name.to_string(), ti);
    let connect_failures: Vec<_> = missing
        .iter()
        .filter_map(|leaf_id| ctx.pending_connect_failures.remove(leaf_id))
        .filter(|failure| failure.worktree == path)
        .collect();
    ctx.materialize_inflight.insert(key.clone());
    let request_ids: Vec<_> = missing
        .iter()
        .filter_map(|leaf| {
            ctx.leaf_request_ids
                .get(leaf)
                .copied()
                .map(|id| (*leaf, id))
        })
        .collect();
    let request_id = request_ids
        .first()
        .map(|(_, request_id)| *request_id)
        .unwrap_or_else(crate::perf_timing::PaneRequestId::next);
    if request_ids.is_empty() {
        crate::perf_timing::pane_request_phase(request_id, "gesture_materialize", None);
    }
    // A `quiet` materialize is a split/add into a tab that already has a live
    // pane: the sandbox is already up, so raising the fullscreen provisioning
    // splash would only flash over the existing pane(s). Skip every
    // splash-raising side effect — the shell still forks off-thread below, so
    // the new leaf opens as an ordinary empty card and fills in on first output.
    // A fresh (re)bring-up (quiet == false) is un-retired so its splash shows.
    if !quiet {
        ctx.loading_retired.remove(&key);
    }
    // NOTE: remoteness is NOT resolved here. `GitLoc::for_worktree` opens+reads
    // SQLite, and this runs on the compositor loop — a busy DB writer (gate run
    // / bulk hydration) could stall the frame. The seed below is chosen as if
    // LOCAL (the common case, and where the rich backend-aware rows matter):
    // for a remote worktree the provider provisioner streams its own richer
    // step views over this same key almost immediately, correcting the shape.
    // `loading_remote` is seeded to the safe long (remote) window rather than
    // resolved from the DB here — `drain_provision`/`drain_specs` overwrite it
    // with the authoritative per-tab value the moment the first event lands
    // (which is when the startup-shell watchdog, gated on the shell-wait step
    // shape, actually starts caring). This matches `active_watchdog_deadline`'s
    // own missing-entry default, so no local tab is under-guarded.
    ctx.loading_remote.entry(key.clone()).or_insert(true);
    let seed = match crate::loading::catalog::seed_target(cfg, false, sandbox_override) {
        Some(t) => crate::loading::catalog::plan_for(&t).into_steps(),
        None => crate::loading::catalog::generic_seed(),
    };
    // Seed the splash — but never overwrite LIVE provisioning steps (an eager
    // stream may already own this key; the seed's shell-wait shape would
    // briefly misclassify the tab). Skipped entirely for a quiet split: no seed,
    // no ticker, no dirty churn — the existing pane keeps rendering.
    if !quiet {
        if seed_materialize_steps(ctx.loading_state.get(&key).map(Vec::as_slice)) {
            ctx.loading_state.set(key, seed.clone());
        }
        *ctx.dirty = true;
    }
    // Seed a spawn-progress tracker (THE-213) for each missing leaf: the
    // pre-fork card (phase + elapsed). The fork (`materialize_with_specs`)
    // moves these into `panes.spawn_progress` pane-keyed; the pane's first
    // output retires them. A re-kick after a failure overwrites the tracker,
    // so a retry never inherits the old phase. Seeded for quiet splits too —
    // an empty new card is exactly the blank pane this card explains — and
    // the kick dirties so the very next frame's derive can raise the ticker.
    let kicked = std::time::Instant::now();
    for leaf in &missing {
        ctx.spawn_pending
            .insert((name.to_string(), ti, *leaf), SpawnProgress::kicked(kicked));
    }
    *ctx.dirty = true;
    let cfg = cfg.clone();
    let tx = tx.clone();
    let wt = path.to_string();
    let gname = name.to_string();
    task::spawn_blocking(move || {
        if request_ids.is_empty() {
            crate::perf_timing::pane_request_phase(request_id, "spec_worker_start", None);
        } else {
            for (_, request_id) in &request_ids {
                crate::perf_timing::pane_request_phase(*request_id, "spec_worker_start", None);
            }
        }
        let MaterializeTx {
            spec_tx,
            provision_tx: ptx,
            waker: wk,
            host_ui,
            rt,
        } = tx;
        let hui = Some(host_ui);
        let mut handoff: Option<crate::agent::DeferredHandoff> = None;
        // The worktree launch and the two state rows carried back to the
        // compositor share one connection for this open. A selected remote
        // server resolves its own launches, so none of this machine's state is
        // read for one.
        let server = crate::cmd::session::selected_control_addr();
        let launch_db = if server.is_some() {
            None
        } else {
            thegn_core::db::Db::open().ok()
        };
        // Wrap a spec-resolution stage with the scoped core-progress sink:
        // sandbox phases → observer → the tab's splash. Installed per-stage
        // (not thread-wide) so `provision_worktree`'s own step stream never
        // has a second writer.
        let observed = |f: &dyn Fn() -> anyhow::Result<crate::agent::LaunchSpec>| {
            let mut observer = crate::loading::observe::MaterializeObserver::from_steps(&seed);
            let ptx = ptx.clone();
            let wk = wk.clone();
            let gname = gname.clone();
            // A quiet split never streams sandbox phases: the tab has no splash
            // to update, and a stray step would re-raise the fullscreen takeover.
            let _sink = thegn_core::progress::scoped(Box::new(move |ev| {
                let steps = observer.on_event(ev);
                if !quiet {
                    let _ = ptx.send((gname.clone(), ti, steps)); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                    let _ = wk.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
                }
            }));
            f()
        };
        let (specs, attach, relaunch) = if let Some(addr) = server.clone() {
            // `launch.open` resolves the shell in the server's worktree with
            // the server's config, sandbox and credentials. Its live agent
            // sessions still attach first; which agent it remembers is not in
            // its listing, so nothing is relaunched from here.
            let specs = server_specs(is_terminal, &wt, &missing);
            let attach = if specs.is_ok() {
                rt.block_on(crate::handlers::worktree_attach::probe(
                    &cfg.daemon,
                    Some(addr),
                    &wt,
                    Vec::new(),
                ))
            } else {
                Vec::new()
            };
            (
                specs,
                attach,
                crate::handlers::worktree_launch::RelaunchOutcome::NotAttempted,
            )
        } else if is_terminal {
            // Prefer this session's wizard-submitted choice (registry) over the
            // DB row: a failed best-effort persist must not silently downgrade
            // what spawns in the live session.
            let (conn, sandbox) = crate::handlers::terminal::live_choice(&gname)
                .unwrap_or_else(|| crate::run::terminal_launch_for(&gname));
            // Honor a host pin (the splash Esc-cancel, keyed by terminal group
            // name or worktree path): drop the sandbox wrap so the retry opens a
            // plain host shell instead of re-entering the bring-up the user
            // bailed on.
            let sandbox = if crate::agent::force_host_name_requested(&gname)
                || (!wt.is_empty() && crate::agent::force_host_requested(&wt))
            {
                String::new()
            } else {
                sandbox
            };
            // Resolve the sandbox-wrapping spec UNDER the progress sink: backend
            // probing (`pick_backend_with` → `available` subprocess probes) runs
            // synchronously in `terminal_launch_spec` on THIS thread and can
            // stall for seconds on a wedged runtime, so its resolve phases must
            // stream to the tab's splash instead of leaving the seed frozen.
            // The Lead group (THE-2187) launches its sandboxed agent instead
            // of a shell, ignoring the connection, the sandbox choice and any
            // host pin: it fails closed (no bwrap, no Lead), never a host shell.
            let spec_result = if crate::lead::group::is_lead_group(&gname) {
                observed(&|| crate::lead::launch::launch_spec(&cfg, &gname, ti))
            } else {
                observed(&|| {
                    crate::panes::terminal_launch_spec_for_group(&cfg, &conn, &sandbox, &gname)
                })
            };
            let spec_result = spec_result
                .map(|spec| {
                    // Record what actually got entered, not what was picked:
                    // `spec.backend` is argv-derived, so the chip can never
                    // claim a container this shell is not in.
                    crate::handlers::terminal::record_observed(&gname, &spec.backend);
                    missing.iter().map(|id| (*id, spec.clone())).collect()
                })
                .map_err(spec_err);
            // Terminal groups host no agent sessions to attach.
            (
                spec_result,
                Vec::new(),
                crate::handlers::worktree_launch::RelaunchOutcome::NotAttempted,
            )
        } else if let Some(halt) =
            halt_after_pending_connect_failures(&cfg, &wt, &missing, &connect_failures)
        {
            // Non-local env, failover off, known-down (token unset / exec
            // cooldown): halt rather than degrade to host.
            (
                Err(SpecError::Halt(Box::new(halt))),
                Vec::new(),
                crate::handlers::worktree_launch::RelaunchOutcome::NotAttempted,
            )
        } else {
            // FAST PATH: claim a pre-provisioned warm spare for this
            // (repo, env) — an instant hand-over (bind + branch checkout)
            // instead of a from-scratch provision. Skipped while a provision
            // for this worktree is already in flight (eager) — the claim
            // would clear the live splash and flip the binding under it.
            // Falls through to a full provision when no spare is ready (which
            // serializes on the per-sandbox lock and marker-short-circuits).
            let mut specs = if crate::provision_gate::try_claim_spare(&cfg, &wt) {
                // Bound to a ready spare — clear any loading lock and open the
                // pane straight against it (no provisioning).
                tracing::debug!(
                    target: "thegn::loading",
                    worktree = %gname,
                    "splash cleared: warm spare claimed (no provisioning)"
                );
                let _ = ptx.send((gname.clone(), ti, Vec::new())); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                let _ = wk.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
                observed(&|| {
                    let extras = crate::agent::LaunchExtras {
                        suppress_agent_record: true,
                        ..Default::default()
                    };
                    match launch_db.as_ref() {
                        Some(db) => crate::direnv_warm::launch_spec_synced_with_db(
                            &cfg, &wt, None, "shell", extras, db,
                        ),
                        None => crate::direnv_warm::launch_spec_synced_with(
                            &cfg, &wt, None, "shell", extras,
                        ),
                    }
                })
                .map(|spec| missing.iter().map(|id| (*id, spec.clone())).collect())
                .map_err(spec_err)
            } else {
                // Provision the env first (provider only; no-op otherwise):
                // clone the repo + reproduce the declared toolchain + personal
                // layer, streaming live steps to the splash. Then resolve the
                // pane's launch spec so the pane only attaches once the env is
                // ready.
                let gname_p = gname.clone();
                let ptx_p = ptx.clone();
                let wk_p = wk.clone();
                let prov = crate::host_flow::provision_worktree_with_db(
                    &cfg,
                    &wt,
                    crate::host_flow::ConsentPolicy::Interactive,
                    |views| {
                        // Quiet split: swallow provider progress so it can't
                        // re-raise the splash over the already-live tab.
                        if !quiet {
                            let _ = ptx_p.send((gname_p.clone(), ti, provision_load_steps(views))); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                            let _ = wk_p.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
                        }
                    },
                    hui.as_ref(),
                    launch_db.as_ref(),
                );
                match prov {
                    Ok(outcome) => {
                        handoff = outcome.deferred;
                        if !quiet
                            && handoff.as_ref().is_some_and(|h| {
                                thegn_core::provision_journal::agent_gate(
                                    thegn_core::provision_journal::read(&h.sandbox).as_ref(),
                                ) == thegn_core::provision_journal::AgentGate::Wait
                            })
                            && crate::handlers::worktree_launch::remembered_agent(&cfg, &wt)
                                .is_some()
                        {
                            let deferred = handoff.take().expect("handoff checked above");
                            let gname_p = gname.clone();
                            let ptx_p = ptx.clone();
                            let wk_p = wk.clone();
                            if let Err(error) = crate::provision_bg::finish_blocking(
                                &cfg,
                                &wt,
                                deferred,
                                &mut |views| {
                                    if !ptx_p.send((
                                        gname_p.clone(),
                                        ti,
                                        provision_load_steps(views),
                                    )) {
                                        tracing::debug!(
                                            target: "thegn::loading",
                                            worktree = %wt,
                                            "relaunch provisioning splash receiver closed"
                                        );
                                    }
                                    if wk_p.wake().is_err() {
                                        tracing::debug!(
                                            target: "thegn::loading",
                                            worktree = %wt,
                                            "relaunch provisioning wake failed"
                                        );
                                    }
                                },
                            ) {
                                tracing::warn!(
                                    target: "thegn::provider",
                                    worktree = %wt,
                                    %error,
                                    "remembered-agent deferred provisioning failed; opening shell"
                                );
                            }
                        }
                        observed(&|| {
                            let extras = crate::agent::LaunchExtras {
                                suppress_agent_record: true,
                                ..Default::default()
                            };
                            match launch_db.as_ref() {
                                Some(db) => crate::direnv_warm::launch_spec_synced_with_db(
                                    &cfg, &wt, None, "shell", extras, db,
                                ),
                                None => crate::direnv_warm::launch_spec_synced_with(
                                    &cfg, &wt, None, "shell", extras,
                                ),
                            }
                        })
                        .map(|spec| missing.iter().map(|id| (*id, spec.clone())).collect())
                        .map_err(spec_err)
                    }
                    Err(e) => {
                        if let Some(h) = crate::handlers::provision::sandbox_halt_in(&e) {
                            Err(SpecError::Halt(Box::new(h.clone())))
                        } else if let Some(prompt) =
                            crate::handlers::provision::model_credential_consent_in(&e)
                        {
                            Err(SpecError::Consent(Box::new(prompt.clone())))
                        } else {
                            // `{e:#}` keeps the full cause chain (see `ensure sandbox`
                            // in agent.rs) so the provider's real failure is shown.
                            Err(SpecError::Other(format!("environment setup failed: {e:#}")))
                        }
                    }
                }
            };
            // Attach-on-open (THE-85): list the worktree's LIVE daemon agent
            // sessions beside the resolved specs — connect-only (never
            // `ensure_daemon`; a probe must not spawn a daemon), any failure
            // degrades to empty (shells are the honest fallback). Which
            // sessions this process's panes ALREADY show is not knowable
            // off-thread, so the probe passes an empty `shown`; the drain-side
            // plan re-dedups against `panes.table`. The shell resolutions
            // above suppress the agent record (D4): a shell materialize is not
            // a choice of agent and must not clobber `worktrees.agent`.
            let attach = if specs.is_ok() && crate::handlers::startup::daemon_active(&cfg) {
                rt.block_on(crate::handlers::worktree_attach::probe(
                    &cfg.daemon,
                    crate::cmd::session::selected_control_addr(),
                    &wt,
                    Vec::new(),
                ))
            } else {
                Vec::new()
            };
            // THE-84: no live daemon session and a fresh (re)bring-up ⇒ the
            // worktree's remembered agent relaunches as the first missing
            // leaf's process (resume-aware, record-preserving — see
            // `worktree_launch`). A live session still wins (never doubled);
            // a quiet split/add is a shell gesture and stays a shell.
            let relaunch = crate::handlers::worktree_launch::apply_relaunch(
                &mut specs,
                &cfg,
                &wt,
                missing.first().copied(),
                attach.is_empty(),
                quiet,
            );
            (specs, attach, relaunch)
        };
        // The spawn's per-worktree state reads ride back with the specs, so the
        // compositor loop never opens SQLite to spawn a pane: its placement
        // (the `loading_remote` watchdog window) and each leaf's provider
        // launch decision (ssh / native exec / neither).
        let remote = server.is_some()
            || launch_db.as_ref().map_or_else(
                || crate::handlers::provision::worktree_is_remote(&wt),
                |db| crate::handlers::provision::worktree_is_remote_in(db, &wt),
            );
        let provider_routes = if server.is_some() {
            crate::provider_route::ProviderPaneRoutes::default()
        } else {
            crate::provider_route::ProviderPaneRoutes::resolve_for_specs(
                &cfg,
                &wt,
                &specs,
                launch_db.as_ref(),
            )
        };
        if request_ids.is_empty() {
            crate::perf_timing::pane_request_phase(request_id, "spec_worker_complete", None);
        } else {
            for (_, request_id) in &request_ids {
                crate::perf_timing::pane_request_phase(*request_id, "spec_worker_complete", None);
            }
        }
        if spec_tx
            .send(SpecBatch {
                request_id,
                request_ids: request_ids
                    .iter()
                    .map(|(_, request_id)| *request_id)
                    .collect(),
                group: gname,
                worktree: wt.clone(),
                tab: ti,
                target_leaves,
                origin: SpecOrigin::Materialize,
                specs,
                relaunch,
                attach,
                remote,
                provider_routes,
            })
            .is_ok()
            && wk.wake().is_err()
        {
            tracing::debug!(target: "thegn::loading", "materialize spec wake failed");
        }
        if let Some(handoff) = handoff {
            crate::provision_bg::finish_in_background(&cfg, &wt, handoff);
        }
    });
    Some(request_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::store::WorkspaceStore;

    #[test]
    fn needs_kick_gates_on_missing_leaves_and_owners() {
        let none = HashSet::new();
        let owned: HashSet<Key> = [("app".to_string(), 0)].into_iter().collect();
        // Steady state: nothing missing ⇒ no kick, so the loop skips building
        // the launch inputs entirely.
        assert!(!needs_kick(&none, &none, &none, "app", 0, &[]));
        assert!(needs_kick(&none, &none, &none, "app", 0, &[7]));
        // Any owner of (group, tab) blocks the kick; other tabs are unaffected.
        assert!(!needs_kick(&owned, &none, &none, "app", 0, &[7]));
        assert!(!needs_kick(&none, &owned, &none, "app", 0, &[7]));
        assert!(!needs_kick(&none, &none, &owned, "app", 0, &[7]));
        assert!(needs_kick(&owned, &owned, &owned, "app", 1, &[7]));
    }

    /// THE-4605: with a remote server selected a leaf names only the server's
    /// shell and worktree, and a terminal tab is refused rather than opened
    /// here.
    #[test]
    fn a_remote_server_resolves_worktree_leaves_and_refuses_terminals() {
        let specs = server_specs(false, "/srv/app/wt", &[3, 7]).unwrap_or_default();
        assert_eq!(specs.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [3, 7]);
        for (_, spec) in &specs {
            assert_eq!(spec.server_launch_id(), Some("shell"));
            assert_eq!(
                spec.cwd.as_deref(),
                Some(std::path::Path::new("/srv/app/wt"))
            );
            assert!(spec.env.is_empty() && spec.secret_env_file.is_none());
        }
        assert!(matches!(
            server_specs(true, "/srv/app/wt", &[3]),
            Err(SpecError::Other(_))
        ));
        assert!(matches!(
            server_specs(false, "", &[3]),
            Err(SpecError::Other(_))
        ));
    }

    #[test]
    fn fast_failure_is_applied_before_the_respawn_halt_check() {
        let state =
            thegn_core::testenv::IsolatedState::with_env(&[("TG_TEST_THE_2001_TOKEN", "present")]);
        let cfg: thegn_core::config::Config = toml::from_str(
            "[sandbox]\nprofile = \"standard\"\nnetwork = \"nat\"\n\
             [env.m0c]\nplacement = \"provider\"\n\
             [env.m0c.provider]\nprovider = \"machine0\"\n\
             api_key_env = \"TG_TEST_THE_2001_TOKEN\"\n",
        )
        .expect("parse test provider config");
        let worktree = state.root().join("worktree").to_string_lossy().into_owned();
        let db = thegn_core::db::Db::open().expect("open isolated database");
        db.put_worktree(
            "app/the-2001",
            "/fixture/repo",
            &worktree,
            "tg/the-2001",
            None,
            None,
        )
        .expect("record test worktree");
        db.set_worktree_env(&worktree, "m0c")
            .expect("select provider env");

        crate::agent::native_exec_report("machine0", true);
        let (report_tx, report_rx) = std::sync::mpsc::channel();
        let failure = crate::pty_drain::PendingConnectFailure {
            leaf_id: 41,
            worktree: worktree.clone(),
            report_done: report_rx,
        };
        assert!(
            halt_after_pending_connect_failures(
                &cfg,
                &worktree,
                &[42],
                std::slice::from_ref(&failure)
            )
            .is_none()
        );
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).expect("signal worker start");
            let halt = halt_after_pending_connect_failures(
                &cfg,
                &worktree,
                &[41],
                std::slice::from_ref(&failure),
            );
            result_tx
                .send(halt.is_some())
                .expect("report halt decision");
        });
        started_rx
            .recv()
            .expect("wait for materialize worker start");
        assert!(
            result_rx
                .recv_timeout(std::time::Duration::from_millis(50))
                .is_err()
        );
        crate::agent::native_exec_report("machine0", false);
        report_tx
            .send(std::thread::current().id())
            .expect("release materialize worker");
        assert!(
            result_rx
                .recv()
                .expect("materialize worker returns after its report")
        );
        worker.join().expect("materialize worker completes");
    }
}
