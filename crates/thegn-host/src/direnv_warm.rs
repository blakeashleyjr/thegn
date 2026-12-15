//! Compatibility wrappers for the removed host-side `direnv` warm path.
//!
//! The old public helper names remain so lifecycle/materialize callers do not
//! need a flag-day API change. They perform no removed direnv warming,
//! approval, or cache write; the normal launch resolver may still perform its
//! ordinary sandbox/provider probes and provisioning.
//!
//! These are the seams a "skip the pane's per-spawn `.envrc` load" feature would
//! be tempted to fill with a host `direnv export` (the callers live in
//! `handlers/materialize.rs` and `handlers/tracker.rs`). They must not: the
//! sandbox spec forbids evaluating a repository environment on the host during
//! launch, and the launch-safety regressions in `agent_tests.rs` assert no
//! `direnv` process is ever spawned from spec resolution. `thegn_core::direnv`
//! documents the explicit-action alternative.

use crate::agent::LaunchSpec;
use thegn_core::config::Config;

/// Resolve a launch spec through the normal policy path. The historical name
/// no longer implies that a repository environment is warmed or approved.
pub(crate) fn launch_spec_synced_with(
    cfg: &Config,
    worktree: &str,
    branch: Option<&str>,
    choice: &str,
    extras: crate::agent::LaunchExtras<'_>,
) -> anyhow::Result<LaunchSpec> {
    let daemon_persistent = crate::handlers::startup::daemon_active(cfg);
    crate::agent::launch_spec_full(cfg, worktree, branch, choice, daemon_persistent, extras)
}

/// Resolve a launch spec through the normal policy path using a worker's
/// already-open state database handle.
pub(crate) fn launch_spec_synced_with_db(
    cfg: &Config,
    worktree: &str,
    branch: Option<&str>,
    choice: &str,
    extras: crate::agent::LaunchExtras<'_>,
    db: &thegn_core::db::Db,
) -> anyhow::Result<LaunchSpec> {
    let daemon_persistent = crate::handlers::startup::daemon_active(cfg);
    crate::agent::launch_spec_full_with_db(
        cfg,
        worktree,
        branch,
        choice,
        daemon_persistent,
        extras,
        db,
    )
}
