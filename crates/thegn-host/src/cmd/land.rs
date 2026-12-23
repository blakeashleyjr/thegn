//! `thegn land` — land the current worktree's branch onto the repo's target
//! branch (`main`) through the fold-actor, without the merge-queue machinery.
//!
//! This is the blessed one-shot alternative to `git checkout main && git merge`
//! or a hand-rolled `git update-ref`: the fold runs in the object DB (no target
//! checkout) and advances the target ref by compare-and-swap, so it lands even
//! when the main checkout's working tree is read-only to the caller (a sandboxed
//! agent). On a successful advance it fast-forwards every worktree that has the
//! target checked out — main or linked — and prints the exact resync command for
//! any it had to leave alone (see `thegn_core::util::resync_branch_checkouts`).
//! A running instance also self-heals on the ref move (see
//! `crate::git_watch::spawn_main_checkout_heal`), but that is a belt-and-braces
//! second path: the CLI must not depend on an instance being up.
//!
//! Unlike `thegn merge land`, this neither requires `[merge_queue] enabled`
//! nor uses the queue to select work; it shares the fold/gate/CAS core
//! (`crate::integrate::attempt_land`) and records its final landed projection
//! so the normal sweep lifecycle can collect the worktree. A linked worktree
//! with no registry row (a plain `git worktree add`) lands the same way but
//! records no landed row.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use thegn_core::config::Config;
use thegn_core::db::{CompatibleDb, Db, SchemaOperation};
use thegn_core::merge_lifecycle::{LifecycleAction, LifecycleEvent, decide};
use thegn_core::outln;
use thegn_core::store::{
    LandedProvenance, MergeFinalOutcome, MergeFinalStatus, MergeOutcomeObservation,
    MergeOutcomeOperation, MergeOutcomeWrite, WorkspaceStore, WorktreeAuxStore,
};

use crate::integrate::{self, AttemptOutcome};

fn gate_error_message(
    branch: &str,
    reason: &str,
    phase: integrate::GatePhase,
    class: integrate::GateErrorClass,
) -> String {
    let context = crate::cmd::integrate::gate_error_context(Some(phase), Some(class));
    format!(
        "{branch} was NOT gated{context} — {reason}. The branch was not judged; \
         fix the gate environment (see `[merge_queue] gate_setup_command`) \
         and re-run."
    )
}

fn integration_tracking_outcome(
    non_root: bool,
    outcome: &AttemptOutcome,
) -> Option<crate::cmd::session_track::IntegrationOutcome> {
    if !non_root {
        return None;
    }
    match outcome {
        AttemptOutcome::Landed { .. } | AttemptOutcome::UpToDate { .. } => {
            Some(crate::cmd::session_track::IntegrationOutcome::Landed)
        }
        AttemptOutcome::GateFailed { .. } | AttemptOutcome::GateError { .. } => {
            Some(crate::cmd::session_track::IntegrationOutcome::RefusedGate)
        }
        _ => None,
    }
}

#[cfg(test)]
/// Fold `worktree`'s current branch via the shared land helper without queue pinning.
pub(crate) fn land_branch(
    cfg: &Config,
    worktree: &Path,
) -> Result<(String, String, AttemptOutcome)> {
    let (branch, target, outcome, _) =
        land_branch_pinned_with_options(cfg, worktree, None, None, false, None, false)?;
    Ok((branch, target, outcome))
}

/// Fold `worktree`'s current branch onto the repo target via the fold-actor's
/// CAS land, forcing the land regardless of the configured `auto_land`. Returns
/// `(branch, target, outcome)`. Queue bookkeeping is intentionally left to the
/// caller because this helper is also used by `thegn merge land` and the TUI.
/// This shared helper must not install process-wide signal handlers.
#[cfg(test)]
pub(crate) fn land_branch_pinned(
    cfg: &Config,
    worktree: &Path,
    expected_tip: Option<&str>,
) -> Result<(String, String, AttemptOutcome)> {
    let (branch, target, outcome, _) =
        land_branch_pinned_with_options(cfg, worktree, expected_tip, None, false, None, false)?;
    Ok((branch, target, outcome))
}

/// What a queue land did, with the lines to show (CLI prints, TUI appends).
pub(crate) struct PulledLand {
    pub branch: String,
    pub target: String,
    pub outcome: AttemptOutcome,
    pub notes: Vec<String>,
}

struct TrustedGateAudit {
    attestation_id: String,
    source_oid: String,
    target_base_oid: String,
}

/// Pure: the refusal when a pull moved the branch past the queued candidate.
fn stale_candidate(
    pre: &crate::provider_git::PreLand,
    expected_tip: Option<&str>,
) -> Option<String> {
    expected_tip?;
    let crate::provider_git::PreLand::Ready {
        report: Some(report),
    } = pre
    else {
        return None;
    };
    let crate::provider_git::PullOutcome::FastForwarded { commits, .. } = &report.outcome else {
        return None;
    };
    Some(format!(
        "pulled {commits} commit(s) from the sandbox into {}; the queued candidate is stale — re-queue it (`thegn merge add`) or land it with `thegn land`",
        report.branch
    ))
}

/// `land_branch_pinned` after `pull_before_land`, as `thegn land` does (THE-2477 Q3).
/// This is the queue-aware landing path (`thegn merge land` and the panel/sidebar
/// Land action), so it enforces the actual repository's effective queue policy
/// before any provider pull, gate or ref write. Manual `thegn land` calls
/// `land_branch_pinned_with_options` directly and keeps its independence from
/// queue enablement.
pub(crate) fn land_branch_pinned_pulled(
    cfg: &Config,
    worktree: &Path,
    expected_tip: Option<&str>,
) -> Result<PulledLand> {
    let root = integrate::main_checkout(worktree).context("not inside a git repository")?;
    if let Some(refusal) = integrate::repo_queue_refusal(cfg, &root) {
        bail!("{refusal}");
    }
    let pre = crate::provider_git::pull_before_land(cfg, &worktree.to_string_lossy())?;
    let (provider_land, line) = pre_land_quiet(&pre)?;
    if let Some(refusal) = stale_candidate(&pre, expected_tip) {
        bail!("{refusal}");
    }
    let branch_loc_override = provider_land
        .is_some()
        .then(|| thegn_core::remote::GitLoc::Local(worktree.to_path_buf()));
    let (branch, target, outcome, _) = land_branch_pinned_with_options(
        cfg,
        worktree,
        expected_tip,
        None,
        false,
        branch_loc_override,
        true,
    )?;
    Ok(PulledLand {
        branch,
        target,
        outcome,
        notes: line.into_iter().collect(),
    })
}

/// The loc `attempt_land` folds from. `thegn land` lands the branch checked
/// out in `worktree`; its stored loc tells attempt_land whether that worktree is
/// on this host (no ingest) or remote. An override (a provider worktree whose
/// sandbox commits `crate::provider_git::pull_before_land` already brought
/// home) skips the lookup.
fn branch_loc_for(
    worktree: &Path,
    branch_loc_override: Option<thegn_core::remote::GitLoc>,
) -> Result<thegn_core::remote::GitLoc> {
    match branch_loc_override {
        Some(loc) => Ok(loc),
        None => thegn_core::remote::GitLoc::for_worktree_op(worktree, "land")
            .map_err(anyhow::Error::msg),
    }
}

#[allow(clippy::too_many_arguments)]
fn land_branch_pinned_with_options(
    cfg: &Config,
    worktree: &Path,
    expected_tip: Option<&str>,
    db: Option<&Db>,
    trust_gate: bool,
    branch_loc_override: Option<thegn_core::remote::GitLoc>,
    require_queue_enabled: bool,
) -> Result<(String, String, AttemptOutcome, Option<TrustedGateAudit>)> {
    let root = integrate::main_checkout(worktree).context("not inside a git repository")?;
    // Queue-aware landing enforces the actual repo's effective policy at the
    // root this fold will use, so a changed preliminary resolution cannot slip a
    // disabled or ambiguous repository past the gate. Manual `thegn land` keeps
    // only the ambiguous-overlay refusal.
    if require_queue_enabled {
        if let Some(refusal) = integrate::repo_queue_refusal(cfg, &root) {
            bail!("{refusal}");
        }
    } else if let Some(refusal) = cfg.workspace_overlay_refusal(&root) {
        // THE-515: a refused (ambiguous) trusted overlay must not degrade to the
        // global gate on the one path that forces auto_land on below.
        anyhow::bail!("{}: {refusal}", root.display());
    }
    let branch = match crate::merge_ops::branch_of(worktree) {
        Ok(Some(branch)) => branch,
        Ok(None) => anyhow::bail!("{}: not on a branch (detached HEAD?)", worktree.display()),
        Err(reason) => anyhow::bail!("{}: branch could not be read: {reason}", worktree.display()),
    };
    // Both manual `thegn land` and the explicit queue-aware land force the
    // fold to land regardless of the configured `auto_land`.
    let mut mq = cfg.repo_merge_queue(&root);
    mq.auto_land = true;
    let target = integrate::resolve_target_checked(&mq, &root).map_err(anyhow::Error::msg)?;
    let trusted = if trust_gate {
        let is_root = std::fs::canonicalize(worktree).ok().as_deref() == Some(root.as_path());
        let trusted = if is_root {
            Err("nothing to attest".to_string())
        } else if let Some(db) = db {
            let folded_commit = integrate::resolve_commit_oid(&root, &branch)
                .map_err(|error| format!("could not bind land commit: {error}"));
            let target_tip = integrate::resolve_commit_oid(&root, &target)
                .map_err(|error| format!("could not bind target tip: {error}"));
            match (folded_commit, target_tip) {
                (Ok(folded_commit), Ok(target_tip)) => {
                    crate::cmd::dispatch::gate::trusted_land_gate_id(
                        db,
                        &worktree.to_string_lossy(),
                        &folded_commit,
                        &target_tip,
                        &root,
                    )
                    .and_then(|id| {
                        if let Some(expected) = expected_tip
                            && !expected.eq_ignore_ascii_case(&folded_commit)
                        {
                            Err(format!(
                                "queue pin binding is {expected} but trusted land commit is {folded_commit}"
                            ))
                        } else {
                            Ok((id, folded_commit, target_tip))
                        }
                    })
                }
                (Err(error), _) | (_, Err(error)) => Err(error),
            }
        } else {
            Err("trust-gate database is unavailable".to_string())
        };
        match trusted {
            Ok(bound) => Some(bound),
            Err(reason) => {
                outln!("Gate trust refused: {reason}; running the normal gate");
                None
            }
        }
    } else {
        None
    };
    let trusted_audit = trusted
        .as_ref()
        .map(|(id, source, target)| TrustedGateAudit {
            attestation_id: id.to_string(),
            source_oid: source.clone(),
            target_base_oid: target.clone(),
        });
    let branch_loc = branch_loc_for(worktree, branch_loc_override)?;
    let outcome = if let Some((attestation_id, folded_commit, target_tip)) = trusted {
        let outcome = integrate::attempt_land_trusted(
            &mq,
            &root,
            &branch,
            &branch_loc,
            &folded_commit,
            &target_tip,
        )?;
        if matches!(&outcome, AttemptOutcome::Landed { .. }) {
            outln!(
                "Gate skipped: trusted attestation {attestation_id} bound to {folded_commit} and target tip {target_tip}"
            );
        }
        outcome
    } else {
        match expected_tip {
            Some(tip) => integrate::attempt_land_pinned(&mq, &root, &branch, &branch_loc, tip)?,
            None => integrate::attempt_land(&mq, &root, &branch, &branch_loc)?,
        }
    };
    Ok((branch, target, outcome, trusted_audit))
}

/// Find the existing registry spelling for a worktree by canonical filesystem
/// identity. The registry may intentionally retain a symlinked `worktrees_dir`
/// spelling, while Git reports the real path. Several rows are ambiguous and
/// cannot safely be used for bookkeeping. With no row, the caller lands under
/// the canonical path and skips row bookkeeping.
fn land_worktree_key(db: &Db, root: &Path, wt: &Path) -> Result<Option<PathBuf>> {
    let requested = wt
        .canonicalize()
        .context("resolving land worktree filesystem identity")?;
    let repo_root = root
        .canonicalize()
        .context("resolving land repository filesystem identity")?;
    let matches = db
        .worktrees()?
        .into_iter()
        .filter(|row| {
            std::fs::canonicalize(&row.worktree).is_ok_and(|path| path == requested)
                && std::fs::canonicalize(&row.repo_root).is_ok_and(|path| path == repo_root)
        })
        .map(|row| PathBuf::from(row.worktree))
        .take(2)
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [key] => Ok(Some(key.clone())),
        [] => Ok(None),
        _ => bail!(
            "worktree path {} matches multiple registry rows",
            wt.display()
        ),
    }
}

/// `release_sandbox` (`--release-sandbox`): destroy a provider worktree's
/// proven sandbox after a successful land. Off by default: a sandbox holds
/// gitignored state that exists nowhere else, so landing alone never deletes it.
///
/// A provider worktree first pulls its sandbox commits home
/// (`crate::provider_git::pull_before_land`) and then lands the **local**
/// branch; a sandbox head kept in a scratch ref refuses the land.
/// `--release-sandbox` on a worktree with no provider sandbox prints why nothing was released.
pub fn run(
    cfg: &Config,
    worktree: Option<String>,
    trust_gate: bool,
    release_sandbox: bool,
) -> Result<()> {
    let requested = super::resolve_worktree(worktree);
    let root = integrate::main_checkout(&requested).context("not inside a git repository")?;
    let requested_canonical = requested
        .canonicalize()
        .context("resolving land worktree filesystem identity")?;
    let root_canonical = root
        .canonicalize()
        .context("resolving land repository filesystem identity")?;
    let non_root = requested_canonical != root_canonical;
    let mq = cfg.repo_merge_queue(&root);
    let lifecycle_required = non_root
        && !matches!(
            decide(&mq, LifecycleEvent::LandedInPlace),
            LifecycleAction::Noop
        );
    // A manual land must record its final queue row even when sidebar filing is
    // disabled. Root lands remain the explicit no-row path.
    let operation = if non_root {
        SchemaOperation::LandLifecycleBookkeeping
    } else {
        SchemaOperation::LandRemoteTargetGuard
    };
    // Keep the compatibility handle (and therefore its shared schema lease)
    // through the git fold and the post-land write. A controller can migrate
    // either before this preflight or after the operation, never in between.
    let db = open_land_db(operation)?;
    let (wt, unregistered) = if non_root {
        match land_worktree_key(db.db(), &root, &requested)? {
            Some(key) => (key, false),
            None => (requested_canonical.clone(), true),
        }
    } else {
        (root.clone(), false)
    };
    if let Some(msg) = crate::merge_ops::remote_target_guard(db.db(), &root)? {
        anyhow::bail!("{msg}");
    }
    // A provider worktree lands its local branch once the sandbox's commits
    // are home. The pull is explicit here: it may wake or resume the sandbox.
    let pre_land = if non_root {
        crate::provider_git::pull_before_land(cfg, &wt.to_string_lossy())?
    } else {
        crate::provider_git::PreLand::NotProvider
    };
    let provider_land = pre_land_plan(&pre_land)?;
    let (release_sandbox, dropped) = release_flag(&pre_land, release_sandbox);
    if let Some(line) = dropped {
        outln!("{line}");
    }
    let branch_loc_override = provider_land
        .is_some()
        .then(|| thegn_core::remote::GitLoc::Local(wt.clone()));
    // Capture the registry/queue identity before any fold, gate, or CAS work.
    // A later reassignment must degrade bookkeeping rather than overwrite the
    // new owner. Root lands intentionally do not observe or write a row.
    let observed = if non_root && !unregistered {
        Some(
            db.db()
                .observe_merge_outcome(&wt.to_string_lossy())
                .context("capturing merge outcome observation")?,
        )
    } else {
        None
    };
    let guard = crate::platform::InterruptGuard::install();
    let _scope = crate::fold_cancel::scope(move || guard.fired());
    let (branch, target, outcome, trusted_audit) = land_branch_pinned_with_options(
        cfg,
        &wt,
        None,
        Some(db.db()),
        trust_gate,
        branch_loc_override,
        false,
    )?;
    let tracking_outcome = integration_tracking_outcome(non_root, &outcome);
    if let Some(tracking_outcome) = tracking_outcome
        && let Some(label) = Path::new(&wt).file_name().and_then(|name| name.to_str())
        && let Err(error) = crate::cmd::session_track::track_integration(
            db.db(),
            wt.to_string_lossy().as_ref(),
            label,
            "land",
            tracking_outcome,
        )
    {
        // Land is authoritative for Git; roster tracking is best effort and
        // must not turn a landed or refused fold into an ambiguous retry.
        outln!("! integration tracking unavailable: {error}");
    }
    // On a successful land, file the worktree into the Merged folder — the same
    // destination a queue land reaches under `move`/`expire`. `thegn land` shares
    // the fold/gate/CAS core with the queue but deliberately leaves the worktree
    // in place (no worktree/branch removal); its landed queue row starts the
    // same grace-period lifecycle as a queue land, so
    // `LandedInPlace` (file, never remove) is the deliberate event: it degrades
    // the destructive `remove`/`detach` arms to a plain filing because a scripted
    // `thegn land` is typically run from *inside* the worktree being landed and
    // must not delete the caller's cwd. Under `on_landed = "off"` it instead
    // clears any stale "Merging"/"Needs attention" membership its enqueue left, so
    // a fold-actor land never strands the worktree — the sidebar/queue de-sync.
    // The schema/feature preflight above means an older compatible DB cannot
    // silently skip this write. A later I/O failure occurs after git has already
    // landed, so report an explicit degraded result rather than returning an
    // ambiguous non-zero status that encourages a destructive retry.
    let file_landed = |branch: &str| -> Option<String> {
        if !lifecycle_required || unregistered {
            return None;
        }
        crate::merge_lifecycle::apply_landed_in_place_checked(
            // Repo-resolved, so a `[workspace.<slug>]` folder setting is
            // honored here as well as on the land itself.
            &mq,
            db.db(),
            &root,
            &wt.to_string_lossy(),
            branch,
        )
        .err()
        .map(|error| {
            format!(
                "sidebar lifecycle bookkeeping unavailable: {}",
                crate::merge_sweep::safe_display(&error.to_string())
            )
        })
    };
    let record_landed = |commit: &str| {
        record_manual_landed_row(
            &wt,
            &root,
            db.db(),
            observed.as_ref(),
            &branch,
            &target,
            commit,
            trusted_audit.as_ref(),
        )
    };
    match outcome {
        AttemptOutcome::Landed {
            commit, resyncs, ..
        } => {
            // Persist first. If this post-CAS write is degraded, do not run the
            // row-dependent lifecycle filing against an untrusted observation.
            let degraded = if unregistered {
                None
            } else {
                record_landed(&commit).or_else(|| file_landed(&branch))
            };
            outln!(
                "✓ landed {branch} → {target} @ {}",
                &commit[..commit.len().min(12)]
            );
            if unregistered {
                outln!("{}", unregistered_land_note(&wt));
            }
            if mq.gate_on
                && !mq.gate_command.trim().is_empty()
                && !integrate::gate_isolated(mq.gate_sandbox)
            {
                outln!("{}", integrate::UNTRUSTED_GATE_LABEL);
            }
            if let Some(detail) = degraded {
                thegn_core::msg::warn(&format!("{branch} landed, but {detail}"));
                outln!("! {detail}");
            }
            crate::integrate::report_resyncs(&target, &resyncs);
            if let Some(sandbox_gone) = provider_land {
                let ops = LiveRelease { cfg, db: db.db() };
                release_after_land(&ops, &wt.to_string_lossy(), release_sandbox, sandbox_gone);
            }
        }
        AttemptOutcome::UpToDate { commit } => {
            // UpToDate has the same verified commit identity and must repair
            // the missing-row case without refreshing an existing landed row.
            let degraded = if unregistered {
                None
            } else {
                record_landed(&commit).or_else(|| file_landed(&branch))
            };
            outln!("{branch} already in {target}.");
            if unregistered {
                outln!("{}", unregistered_land_note(&wt));
            }
            if let Some(detail) = degraded {
                thegn_core::msg::warn(&format!("{branch} is up to date, but {detail}"));
                outln!("! {detail}");
            }
            if let Some(sandbox_gone) = provider_land {
                let ops = LiveRelease { cfg, db: db.db() };
                release_after_land(&ops, &wt.to_string_lossy(), release_sandbox, sandbox_gone);
            }
        }
        // A failed land must exit non-zero: `thegn land` is scripted (CI, the
        // fold-actor, git aliases), so an exit-0 conflict/gate-red would look
        // like a success. The message rides the returned error (anyhow prints it).
        AttemptOutcome::Conflict {
            paths,
            submodule_conflicts,
            driver_refusal,
            ..
        } => {
            let detail =
                crate::integrate::conflict_details(&paths, &submodule_conflicts).join(", ");
            anyhow::bail!(
                "{branch} conflicts with {target}: {detail}{}",
                driver_refusal
                    .map(|reason| format!("\n{reason}"))
                    .unwrap_or_default()
            );
        }
        AttemptOutcome::GateFailed { log, .. } => {
            // Name what failed. The gate already captured its log; discarding it
            // meant every gate-red land sent the operator to re-run the suite by
            // hand in the gate worktree just to learn which test broke — which
            // happened for THE-11, THE-19, THE-7, THE-22 and THE-51 in one drain.
            let failures = gate_failure_digest(&log);
            let label = if integrate::gate_isolated(mq.gate_sandbox) {
                String::new()
            } else {
                format!(" — {}", integrate::UNTRUSTED_GATE_LABEL)
            };
            if failures.is_empty() {
                anyhow::bail!("{branch} breaks the build (gate red){label}; not landed.");
            }
            anyhow::bail!("{branch} breaks the build (gate red){label}; not landed:\n{failures}");
        }
        AttemptOutcome::GateError {
            reason,
            phase,
            class,
            ..
        } => {
            // The gate never ran, so this says nothing about the branch. Naming
            // it "breaks the build" would be a false accusation.
            anyhow::bail!("{}", gate_error_message(&branch, &reason, phase, class));
        }
        AttemptOutcome::Unreachable { detail } => {
            anyhow::bail!("{branch}: {detail}");
        }
        AttemptOutcome::Ready { .. } => {
            // Unreachable with auto_land forced on, but handle for completeness.
            anyhow::bail!("{branch} is ready but was not landed.");
        }
    }
    Ok(())
}

/// Whether `worktree` names the main checkout `root`. `--worktree .`, a
/// symlinked path or a non-canonical `$THEGN_WORKTREE` spells the main checkout
/// differently from `git worktree list`; a raw path comparison treated such a
/// root land as a linked worktree (pulling, writing a landed queue row for the
/// main checkout and filing it into the Merged folder). Compared canonically,
/// as `land_branch_pinned_with_options` already does for the trust gate.
fn is_main_checkout(worktree: &Path, root: &Path) -> bool {
    let canon = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    worktree == root || canon(worktree) == canon(root)
}

/// Persist the manual-land queue projection only for linked worktrees. A
/// symlink or other alias of the main checkout must stay on the no-row path.
#[allow(clippy::too_many_arguments)]
fn record_manual_landed_row(
    worktree: &Path,
    root: &Path,
    db: &Db,
    observed: Option<&MergeOutcomeObservation>,
    branch: &str,
    target: &str,
    commit: &str,
    trusted_audit: Option<&TrustedGateAudit>,
) -> Option<String> {
    if is_main_checkout(worktree, root) {
        return None;
    }
    let Some(observed) = observed else {
        return Some("landed row observation unavailable".into());
    };
    persist_landed_row(
        db,
        observed,
        LandedRowFacts {
            worktree,
            branch,
            repo_root: root,
            target_branch: target,
            result_oid: commit,
            trusted_audit,
        },
    )
    .err()
    .map(|error| format!("landed-row bookkeeping unavailable: {error}"))
}

/// The line `thegn land` prints after landing a linked worktree with no
/// registry row (a plain `git worktree add` checkout): the fold ran, but there
/// is no row to record the landed projection or file into Merged.
fn unregistered_land_note(worktree: &Path) -> String {
    format!(
        "note: {} is not registered; landed row not recorded",
        crate::merge_sweep::safe_display(&worktree.to_string_lossy())
    )
}

/// Print the pre-land pull and decide how to land. `None` = not a provider
/// worktree (land from its stored loc); `Some(sandbox_gone)` = land the local
/// branch. A kept sandbox head is an error.
fn pre_land_plan(pre: &crate::provider_git::PreLand) -> Result<Option<bool>> {
    let (provider_land, line) = pre_land_quiet(pre)?;
    if let Some(line) = line {
        outln!("{line}");
    }
    Ok(provider_land)
}

fn pre_land_quiet(pre: &crate::provider_git::PreLand) -> Result<(Option<bool>, Option<String>)> {
    use crate::provider_git::PreLand;
    match pre {
        PreLand::NotProvider => Ok((None, None)),
        PreLand::Ready { report } => {
            let line = report
                .as_ref()
                .map(|report| format!("pulled {}: {}", report.branch, report.summary()));
            Ok((Some(false), line))
        }
        PreLand::SandboxGone => Ok((
            Some(true),
            Some("sandbox gone; landing the local branch".to_owned()),
        )),
        PreLand::Refused(message) => bail!("{message}"),
    }
}

/// Whether `--release-sandbox` can act after this pre-land result, and the
/// line to print when it cannot. Never silent: a dropped flag always says so.
fn release_flag(pre: &crate::provider_git::PreLand, asked: bool) -> (bool, Option<&'static str>) {
    use crate::provider_git::PreLand;
    if !asked {
        return (false, None);
    }
    match pre {
        PreLand::NotProvider => (
            false,
            Some(
                "! --release-sandbox ignored: this worktree has no provider sandbox (its env is not provider-placed, or a complete provider listing lacks it); nothing was released",
            ),
        ),
        PreLand::Ready { report: None } => (
            false,
            Some(
                "! --release-sandbox ignored: no pull ran for this worktree (read-only git policy, or not a provider env); the sandbox is kept",
            ),
        ),
        PreLand::Ready { report: Some(_) } | PreLand::SandboxGone => (true, None),
        PreLand::Refused(_) => (asked, None),
    }
}

/// The I/O the post-land sandbox release needs, as a seam for tests.
trait SandboxRelease {
    /// `(env, sandbox name)` of the worktree's provider sandbox.
    fn target(&self, worktree: &str) -> std::result::Result<(String, String), String>;
    /// Destroy it: `Destroyed` only once a complete inventory no longer lists it.
    fn destroy(
        &self,
        worktree: &str,
        env: &str,
    ) -> std::result::Result<crate::agent_teardown::Teardown, String>;
    /// Point the worktree's stored location back at the local checkout.
    fn clear_location(&self, worktree: &str) -> std::result::Result<(), String>;
    /// Print one user-facing line (a seam so tests can read what was said).
    fn say(&self, line: &str) {
        outln!("{}", release_line(line));
    }
}

/// A release line as it reaches stdout. The lines carry provider text (a
/// sandbox name from an inventory, an API error from a failed destroy), which
/// is remote input: its control characters are made inert first.
fn release_line(line: &str) -> std::borrow::Cow<'_, str> {
    thegn_core::msg::terminal_safe(line)
}

struct LiveRelease<'a> {
    cfg: &'a Config,
    db: &'a Db,
}

impl SandboxRelease for LiveRelease<'_> {
    fn target(&self, worktree: &str) -> std::result::Result<(String, String), String> {
        let env = crate::cmd::env::resolve_for(self.cfg, Some(worktree.to_string()))
            .map_err(|error| format!("resolve the worktree's env: {error:#}"))?;
        let name =
            crate::provider_factory::provider_sandbox_name_checked(self.cfg, worktree, &env.name)
                .map_err(|error| format!("resolve the worktree's provider sandbox: {error:#}"))?
                .filter(|name| !name.is_empty())
                .ok_or_else(|| format!("env {} has no sandbox for {worktree}", env.name))?;
        Ok((env.name, name))
    }

    // off-loop: `thegn land` is a CLI; the destroy blocks on the provider.
    // The helper owns the usable-provider check and the inventory proof.
    fn destroy(
        &self,
        worktree: &str,
        env: &str,
    ) -> std::result::Result<crate::agent_teardown::Teardown, String> {
        if !self.cfg.env.contains_key(env) {
            return Err(format!("env {env} is not configured"));
        }
        let sandbox = self
            .target(worktree)
            .map(|(_, name)| name)
            .unwrap_or_else(|_| "of this worktree".into());
        let notes = crate::provider_git::destroy_guard(
            crate::provider_git::pull_before_destroy(self.cfg, worktree),
            &sandbox,
            false,
        )?;
        for note in &notes {
            self.say(&note.text);
        }
        crate::agent_teardown::destroy_provider_sandbox_with(self.cfg, worktree, env)
    }

    fn clear_location(&self, worktree: &str) -> std::result::Result<(), String> {
        use thegn_core::store::WorkspaceStore;
        self.db
            .restore_worktree_location(worktree, None)
            .map_err(|error| format!("clear the stored provider location: {error:#}"))
    }
}

/// What the post-land release did.
#[derive(Debug, PartialEq, Eq)]
enum Release {
    /// `--release-sandbox` not given: the sandbox stays.
    Kept,
    /// The sandbox was destroyed (proven absent), recycled into the warm pool,
    /// or already gone, and the location cleared.
    Released,
    /// The sandbox was already gone and no release was asked for.
    Gone,
    /// The release failed after the land; reported as a warning only.
    Failed,
}

/// After a successful provider land: keep the sandbox (the default: it holds
/// gitignored state that exists nowhere else) or, with `--release-sandbox`,
/// destroy it and clear the worktree's provider location. Runs after the
/// landed line and its bookkeeping; never an error (the land already happened).
fn release_after_land(
    ops: &dyn SandboxRelease,
    worktree: &str,
    release_sandbox: bool,
    sandbox_gone: bool,
) -> Release {
    use crate::agent_teardown::Teardown;
    if !release_sandbox {
        if sandbox_gone {
            return Release::Gone;
        }
        match ops.target(worktree) {
            Ok((_, name)) => ops.say(&format!(
                "sandbox {name} kept (thegn land --release-sandbox, or env reap, removes it)"
            )),
            Err(_) => {
                ops.say("sandbox kept (thegn land --release-sandbox, or env reap, removes it)")
            }
        }
        return Release::Kept;
    }
    let kept = |name: &str, error: String| {
        thegn_core::msg::warn(&format!(
            "landed, but sandbox {name} was not released: {error}"
        ));
        ops.say(&format!("! sandbox {name} kept: {error}"));
        Release::Failed
    };
    let (env, name) = match ops.target(worktree) {
        Ok(target) => target,
        Err(error) => return kept("of this worktree", error),
    };
    // The location is cleared only on proof: an inventory that no longer
    // lists the sandbox (`sandbox_gone` from the pre-land pull, or a confirmed
    // destroy), or a spare reset into the warm pool.
    let (name, done) = if sandbox_gone {
        let done = format!("released sandbox {name}");
        (name, done)
    } else {
        match ops.destroy(worktree, &env) {
            Ok(Teardown::Destroyed { name }) => {
                let done = format!("released sandbox {name}");
                (name, done)
            }
            Ok(Teardown::Recycled { name }) => {
                let done = format!("returned sandbox {name} to the warm pool");
                (name, done)
            }
            Ok(Teardown::NoSandbox) => {
                ops.say("! no sandbox resolved for this worktree; its location is kept");
                return Release::Failed;
            }
            Err(error) => return kept(&name, error),
        }
    };
    if let Err(error) = ops.clear_location(worktree) {
        let detail = if sandbox_gone {
            format!("sandbox {name} is gone, but {error}")
        } else {
            format!("{done}, but {error}")
        };
        thegn_core::msg::warn(&format!("landed; {detail}"));
        ops.say(&format!("! {detail}"));
        return Release::Failed;
    }
    ops.say(&done);
    Release::Released
}

struct LandedRowFacts<'a> {
    worktree: &'a Path,
    branch: &'a str,
    repo_root: &'a Path,
    target_branch: &'a str,
    result_oid: &'a str,
    trusted_audit: Option<&'a TrustedGateAudit>,
}

/// Persist the final landed projection for a non-root manual land. The caller
/// has already established the Git outcome; this function only uses the
/// validated observation-aware writer and never hand-rolls queue SQL.
fn persist_landed_row(
    db: &Db,
    observed: &MergeOutcomeObservation,
    facts: LandedRowFacts<'_>,
) -> Result<()> {
    let LandedRowFacts {
        worktree,
        branch,
        repo_root,
        target_branch,
        result_oid,
        trusted_audit,
    } = facts;
    let worktree = worktree
        .to_str()
        .context("manual land worktree path is not UTF-8")?;
    let repo_root = repo_root
        .to_str()
        .context("manual land repository path is not UTF-8")?;
    let trusted_detail = trusted_audit.map(|audit| {
        format!(
            "trusted gate attestation {} matched source {} and target {}",
            audit.attestation_id, audit.source_oid, audit.target_base_oid
        )
    });
    let outcome = MergeFinalOutcome {
        worktree,
        branch,
        repo_root,
        target_branch,
        location: "",
        status: MergeFinalStatus::Landed,
        operation: MergeOutcomeOperation::RawLand,
        result_oid: Some(result_oid),
        conflict_paths: None,
        error_detail: trusted_detail.as_deref(),
        isolated: false,
        provenance: trusted_audit.map(|audit| LandedProvenance {
            source_oid: audit.source_oid.as_str(),
            target_base_oid: Some(audit.target_base_oid.as_str()),
        }),
    };
    match db.persist_merge_outcome(observed, &outcome)? {
        MergeOutcomeWrite::Written => Ok(()),
        MergeOutcomeWrite::RegistryChanged => {
            bail!("worktree registry changed after Git land; landed row not recorded")
        }
        MergeOutcomeWrite::QueueChanged => {
            bail!("merge queue changed after Git land; landed row not recorded")
        }
        MergeOutcomeWrite::Claimed => {
            bail!("merge row is claimed by an active drain; landed row not recorded")
        }
    }
}

/// Compatibility access itself never creates or migrates. On a truly fresh
/// install, bootstrap is an explicit, separately-authorized normal open; the
/// retry then returns the same declared no-migration handle as every other
/// `land` invocation.
fn open_land_db(operation: SchemaOperation) -> Result<CompatibleDb> {
    if let Some(db) = Db::open_compatible(operation)? {
        return Ok(db);
    }
    drop(Db::open().context("initializing state DB for land")?);
    Db::open_compatible(operation)?
        .with_context(|| "state DB disappeared while preparing land compatibility access")
}

/// Pull the actionable lines out of a gate log: nextest `FAIL [...]` rows,
/// compiler `error[EXXXX]` lines, and panic sites. Bounded, because a gate log
/// can be tens of thousands of lines and the point is to name the failure, not
/// to reprint the run.
fn gate_failure_digest(log: &str) -> String {
    const MAX: usize = 12;
    let mut seen: Vec<&str> = Vec::new();
    for line in log.lines() {
        let t = line.trim();
        let interesting = t.starts_with("FAIL [")
            || t.starts_with("error[")
            || (t.starts_with("error:") && !t.contains("test run failed"))
            || t.contains("panicked at");
        if interesting && !seen.contains(&t) {
            seen.push(t);
            if seen.len() == MAX {
                break;
            }
        }
    }
    seen.iter()
        .map(|l| format!("  {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod land_digest_tests {
    use super::gate_failure_digest;
    use std::fmt::Write as _;

    #[test]
    fn digest_names_failing_tests_and_skips_the_noise() {
        let log = "\
   Compiling thegn-core v0.1.0
        PASS [   0.01s] (1/2) thegn-core a::b
        FAIL [   0.03s] (2/2) thegn-core notification::tests::as_str_matches_serde_snake_case
    thread 'x' panicked at crates/thegn-core/src/notification.rs:440:9:
     Summary [  9.2s] 2 tests run: 1 passed, 1 failed
error: test run failed
";
        let d = gate_failure_digest(log);
        assert!(d.contains("as_str_matches_serde_snake_case"), "{d}");
        assert!(d.contains("panicked at"), "{d}");
        // "test run failed" is the exit banner, not the cause — it would push a
        // real failure out of a bounded digest.
        assert!(!d.contains("test run failed"), "{d}");
        assert!(!d.contains("PASS ["), "{d}");
        assert!(!d.contains("Compiling"), "{d}");
    }

    #[test]
    fn digest_is_bounded_and_deduplicated() {
        let mut log = String::new();
        for _ in 0..50 {
            log.push_str("        FAIL [ 0.01s] (1/1) same::test\n");
        }
        for i in 0..50 {
            writeln!(log, "error[E0{i:03}]: distinct compile error {i}")
                .expect("writing to String cannot fail");
        }
        let d = gate_failure_digest(&log);
        assert_eq!(d.lines().count(), 12, "digest must stay bounded: {d}");
        assert_eq!(
            d.matches("same::test").count(),
            1,
            "duplicates collapse: {d}"
        );
    }

    #[test]
    fn an_empty_or_clean_log_yields_nothing_to_report() {
        assert!(gate_failure_digest("").is_empty());
        assert!(gate_failure_digest("     Summary [ 1s] 10 tests run: 10 passed\n").is_empty());
    }
}

#[cfg(test)]
mod land_tracking_tests {
    use super::{AttemptOutcome, integration_tracking_outcome};

    #[test]
    fn root_land_writes_no_tracking_row() {
        let outcome = AttemptOutcome::GateFailed {
            base: "target-base".into(),
            log: String::new(),
        };
        assert!(integration_tracking_outcome(false, &outcome).is_none());
    }
}

#[cfg(test)]
mod landed_row_tests {
    use super::{LandedRowFacts, TrustedGateAudit, persist_landed_row};
    use std::path::Path;
    use thegn_core::db::Db;
    use thegn_core::store::{WorkspaceStore, WorktreeAuxStore};

    const ROOT: &str = "/repo";
    const WORKTREE: &str = "/repo/feature";

    fn fixture() -> Db {
        let db = Db::open_memory().unwrap();
        db.put_worktree("repo-feature", ROOT, WORKTREE, "feature", None, None)
            .unwrap();
        db
    }

    #[test]
    fn manual_land_persists_the_exact_fold_identity_for_a_new_row() {
        let db = fixture();
        let observed = db.observe_merge_outcome(WORKTREE).unwrap();
        persist_landed_row(
            &db,
            &observed,
            LandedRowFacts {
                worktree: Path::new(WORKTREE),
                branch: "feature",
                repo_root: Path::new(ROOT),
                target_branch: "main",
                result_oid: "folded-commit",
                trusted_audit: None,
            },
        )
        .unwrap();
        let row = db.list_merge_queue().unwrap().pop().unwrap();
        assert_eq!(row.status, "landed");
        assert_eq!(row.target_branch, "main");
        assert_eq!(row.result_oid.as_deref(), Some("folded-commit"));
    }

    #[test]
    fn trusted_gate_skip_is_retained_in_landed_audit_fields() {
        let db = fixture();
        let observed = db.observe_merge_outcome(WORKTREE).unwrap();
        let trusted = TrustedGateAudit {
            attestation_id: "attestation-17".to_owned(),
            source_oid: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
            target_base_oid: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
        };

        persist_landed_row(
            &db,
            &observed,
            LandedRowFacts {
                worktree: Path::new(WORKTREE),
                branch: "feature",
                repo_root: Path::new(ROOT),
                target_branch: "main",
                result_oid: "landed-commit",
                trusted_audit: Some(&trusted),
            },
        )
        .unwrap();

        let row = db.list_merge_queue().unwrap().pop().unwrap();
        assert!(
            row.error_detail
                .as_deref()
                .is_some_and(|detail| detail.contains("attestation-17"))
        );
        let provenance = db
            .merge_landed_provenance(WORKTREE)
            .unwrap()
            .expect("trusted land stores its source and target binding");
        assert_eq!(
            provenance.source_oid.as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(
            provenance.target_base_oid.as_deref(),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
    }

    #[test]
    fn manual_land_reports_a_changed_queue_without_overwriting_it() {
        let db = fixture();
        let observed = db.observe_merge_outcome(WORKTREE).unwrap();
        db.enqueue_merge(WORKTREE, "replacement", "release")
            .unwrap();
        let error = persist_landed_row(
            &db,
            &observed,
            LandedRowFacts {
                worktree: Path::new(WORKTREE),
                branch: "feature",
                repo_root: Path::new(ROOT),
                target_branch: "main",
                result_oid: "folded-commit",
                trusted_audit: None,
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("merge queue changed"));
        let row = db.list_merge_queue().unwrap().pop().unwrap();
        assert_eq!(row.branch, "replacement");
        assert_eq!(row.status, "queued");
        assert!(row.result_oid.is_none());
    }

    #[test]
    fn manual_land_projection_keeps_an_existing_landed_row_unchanged() {
        let db = fixture();
        let observed = db.observe_merge_outcome(WORKTREE).unwrap();
        persist_landed_row(
            &db,
            &observed,
            LandedRowFacts {
                worktree: Path::new(WORKTREE),
                branch: "feature",
                repo_root: Path::new(ROOT),
                target_branch: "main",
                result_oid: "first-fold",
                trusted_audit: None,
            },
        )
        .unwrap();
        // Put a THE-596-style cleanup hold on the row through the public writer.
        // `Db::conn` is private to thegn-core, so reaching for it here did not
        // compile. This also asserts the case that actually matters: a second land
        // must not wipe an `error_detail` hold a previous collection recorded.
        db.update_merge_status(
            WORKTREE,
            "landed",
            Some("first-fold"),
            None,
            Some("keep-me"),
        )
        .unwrap();
        let before = db.list_merge_queue().unwrap().pop().unwrap();
        assert_eq!(before.error_detail.as_deref(), Some("keep-me"));

        let observed = db.observe_merge_outcome(WORKTREE).unwrap();
        persist_landed_row(
            &db,
            &observed,
            LandedRowFacts {
                worktree: Path::new(WORKTREE),
                branch: "feature",
                repo_root: Path::new(ROOT),
                target_branch: "main",
                result_oid: "second-fold-must-not-replace",
                trusted_audit: None,
            },
        )
        .unwrap();

        assert_eq!(db.list_merge_queue().unwrap().pop().unwrap(), before);
    }

    #[test]
    fn gate_error_message_names_phase_and_class() {
        let message = super::gate_error_message(
            "feature",
            "timeout",
            crate::integrate::GatePhase::Gate,
            crate::integrate::GateErrorClass::Timeout,
        );
        assert_eq!(
            message,
            "feature was NOT gated (gate/timeout) — timeout. The branch was not judged; \
             fix the gate environment (see `[merge_queue] gate_setup_command`) \
             and re-run."
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "creates an isolated git worktree fixture"
    )]
    fn land_refuses_when_the_location_is_unreadable() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let wt = temp.path().join("wt");
        std::fs::create_dir(&repo).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let output = thegn_core::util::git_cmd(dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@e")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@e")
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        git(
            &repo,
            &["-c", "commit.gpgsign=false", "init", "-q", "-b", "main"],
        );
        // The code under test (the fold's `git commit-tree`) runs with the
        // ambient environment, so the identity must live in the repo itself:
        // a machine without a global git identity must still pass.
        git(&repo, &["config", "user.name", "t"]);
        git(&repo, &["config", "user.email", "t@e"]);
        git(
            &repo,
            &[
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e",
                "commit",
                "--allow-empty",
                "-q",
                "-m",
                "base",
            ],
        );
        let root_head = git(&repo, &["rev-parse", "main"]);
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                wt.to_str().unwrap(),
            ],
        );
        std::fs::write(wt.join("feature.txt"), "feature change").unwrap();
        git(&wt, &["add", "feature.txt"]);
        git(
            &wt,
            &[
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e",
                "commit",
                "--allow-empty",
                "-q",
                "-m",
                "feature",
            ],
        );
        let state = crate::testenv::IsolatedState::new();
        let broken_db = state.state_home().join("thegn/thegn.db");
        std::fs::create_dir_all(&broken_db).unwrap();
        let result = super::land_branch_pinned(&thegn_core::config::Config::default(), &wt, None);
        assert!(matches!(result, Err(error) if format!("{error:#}").contains("land refused")));
        assert_eq!(git(&repo, &["rev-parse", "main"]), root_head);
        // Restore a usable registry after the unreadable-location assertion:
        // canonical-history admission also reads the state DB even when the
        // provider location itself is overridden below.
        std::fs::remove_dir_all(broken_db).unwrap();
        drop(Db::open().expect("initialize a valid state DB for override"));
        // A provider worktree whose sandbox commits are home lands the local
        // branch through the override: the stored location is never read.
        let disabled_gate = thegn_core::config::Config {
            merge_queue: thegn_core::config::MergeQueueConfig {
                gate_on: false,
                gate_command: "true".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let overridden = super::land_branch_pinned_with_options(
            &disabled_gate,
            &wt,
            None,
            None,
            false,
            Some(thegn_core::remote::GitLoc::Local(wt.clone())),
            false,
        );
        let (_, _, outcome, _) = overridden.expect("local provider override skips lookup");
        let super::AttemptOutcome::GateError {
            reason,
            phase,
            class,
            ..
        } = outcome
        else {
            panic!("disabled gate override must reach the gate decision: {outcome:?}");
        };
        assert_eq!(phase, crate::integrate::GatePhase::Gate);
        assert_eq!(class, crate::integrate::GateErrorClass::SetupFailed);
        assert!(reason.contains("merge gate is disabled"), "{reason}");
        assert_eq!(git(&repo, &["rev-parse", "main"]), root_head);
    }

    /// The production bookkeeping boundary must not file an aliased main
    /// checkout after a successful land.
    #[test]
    fn a_symlinked_main_checkout_success_creates_no_landed_queue_row() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let root = repo.canonicalize().unwrap();
        let link = temp.path().join("link");
        let target = repo.to_str().unwrap();
        if crate::platform::private_fs::symlink_for_test(target, &link).unwrap() {
            assert_ne!(link, root, "the fixture spells the root differently");
            assert!(super::is_main_checkout(&link, &root));
            let db = Db::open_memory().unwrap();
            let result = super::record_manual_landed_row(
                &link,
                &root,
                &db,
                None,
                "main",
                "main",
                "successful-land-commit",
                None,
            );
            assert!(result.is_none());
            assert!(db.list_merge_queue().unwrap().is_empty());
        }
    }

    #[test]
    fn branch_loc_override_skips_the_location_lookup() {
        let state = crate::testenv::IsolatedState::new();
        std::fs::create_dir_all(state.state_home().join("thegn/thegn.db")).unwrap();
        let wt = std::path::PathBuf::from("/wt/provider-land");
        let local = thegn_core::remote::GitLoc::Local(wt.clone());
        assert!(matches!(
            super::branch_loc_for(&wt, Some(local)).unwrap(),
            thegn_core::remote::GitLoc::Local(path) if path == wt
        ));
        let error = super::branch_loc_for(&wt, None).unwrap_err();
        assert!(format!("{error:#}").contains("land refused"), "{error:#}");
    }

    #[test]
    fn pre_land_plan_lands_local_or_refuses() {
        use crate::provider_git::{PreLand, PullOutcome, PullReport};
        assert_eq!(super::pre_land_plan(&PreLand::NotProvider).unwrap(), None);
        let ready = PreLand::Ready {
            report: Some(PullReport {
                branch: "tg/lane".into(),
                outcome: PullOutcome::UpToDate,
                push: None,
            }),
        };
        assert_eq!(super::pre_land_plan(&ready).unwrap(), Some(false));
        assert_eq!(
            super::pre_land_plan(&PreLand::Ready { report: None }).unwrap(),
            Some(false)
        );
        assert_eq!(
            super::pre_land_plan(&PreLand::SandboxGone).unwrap(),
            Some(true)
        );
        let error = super::pre_land_plan(&PreLand::Refused(
            "kept refs/thegn/pull/x ; land refused: merge the kept ref first".into(),
        ))
        .unwrap_err();
        assert!(format!("{error:#}").contains("land refused"), "{error:#}");
    }

    #[test]
    fn pre_land_quiet_table() {
        use crate::provider_git::{PreLand, PullOutcome, PullReport};

        assert_eq!(
            super::pre_land_quiet(&PreLand::NotProvider).unwrap(),
            (None, None)
        );
        assert_eq!(
            super::pre_land_quiet(&PreLand::Ready { report: None }).unwrap(),
            (Some(false), None)
        );
        let report = PullReport {
            branch: "tg/lane".into(),
            outcome: PullOutcome::UpToDate,
            push: None,
        };
        assert_eq!(
            super::pre_land_quiet(&PreLand::Ready {
                report: Some(report),
            })
            .unwrap(),
            (Some(false), Some("pulled tg/lane: up to date".into()))
        );
        assert_eq!(
            super::pre_land_quiet(&PreLand::SandboxGone).unwrap(),
            (
                Some(true),
                Some("sandbox gone; landing the local branch".into())
            )
        );
        let error = super::pre_land_quiet(&PreLand::Refused("land refused".into())).unwrap_err();
        assert_eq!(format!("{error:#}"), "land refused");
    }

    #[test]
    fn stale_candidate_after_a_fast_forward() {
        use crate::provider_git::{PreLand, PullOutcome, PullReport};

        let fast_forwarded = PreLand::Ready {
            report: Some(PullReport {
                branch: "tg/lane".into(),
                outcome: PullOutcome::FastForwarded {
                    from: "old".into(),
                    to: "new".into(),
                    commits: 2,
                },
                push: None,
            }),
        };
        assert_eq!(
            super::stale_candidate(&fast_forwarded, Some("candidate")),
            Some("pulled 2 commit(s) from the sandbox into tg/lane; the queued candidate is stale — re-queue it (`thegn merge add`) or land it with `thegn land`".into())
        );

        let up_to_date = PreLand::Ready {
            report: Some(PullReport {
                branch: "tg/lane".into(),
                outcome: PullOutcome::UpToDate,
                push: None,
            }),
        };
        assert_eq!(super::stale_candidate(&up_to_date, Some("candidate")), None);
        assert_eq!(super::stale_candidate(&fast_forwarded, None), None);
    }

    #[test]
    fn release_flag_is_never_silent() {
        use super::release_flag;
        use crate::provider_git::{PreLand, PullOutcome, PullReport};

        let ready = PreLand::Ready {
            report: Some(PullReport {
                branch: "tg/lane".into(),
                outcome: PullOutcome::UpToDate,
                push: None,
            }),
        };
        let refused = PreLand::Refused("land refused".into());
        let legacy_line = "! --release-sandbox ignored: no pull ran for this worktree (read-only git policy, or not a provider env); the sandbox is kept";
        let cases = [
            (
                PreLand::NotProvider,
                true,
                false,
                Some("nothing was released"),
            ),
            (
                PreLand::Ready { report: None },
                true,
                false,
                Some(legacy_line),
            ),
            (ready, true, true, None),
            (PreLand::SandboxGone, true, true, None),
            (refused, true, true, None),
            (PreLand::NotProvider, false, false, None),
        ];

        for (pre, asked, expected_release, expected_line) in cases {
            let (release, dropped) = release_flag(&pre, asked);
            assert_eq!(release, expected_release);
            match expected_line {
                Some(expected) if expected == legacy_line => assert_eq!(dropped, Some(expected)),
                Some(expected) => assert!(dropped.unwrap().contains(expected)),
                None => assert_eq!(dropped, None),
            }
        }
    }

    type DestroyOutcome = Result<crate::agent_teardown::Teardown, String>;

    struct FakeRelease {
        destroy_outcome: DestroyOutcome,
        clear_error: Option<String>,
        destroys: std::cell::Cell<usize>,
        clears: std::cell::Cell<usize>,
        said: std::cell::RefCell<Vec<String>>,
        worktrees: std::cell::RefCell<Vec<String>>,
    }

    impl Default for FakeRelease {
        fn default() -> Self {
            Self::with(Ok(crate::agent_teardown::Teardown::Destroyed {
                name: "tg-lane-abc".into(),
            }))
        }
    }

    impl FakeRelease {
        fn with(destroy_outcome: DestroyOutcome) -> Self {
            Self {
                destroy_outcome,
                clear_error: None,
                destroys: std::cell::Cell::new(0),
                clears: std::cell::Cell::new(0),
                said: std::cell::RefCell::new(Vec::new()),
                worktrees: std::cell::RefCell::new(Vec::new()),
            }
        }
        fn said(&self) -> String {
            self.said.borrow().join("\n")
        }
    }

    impl super::SandboxRelease for FakeRelease {
        fn target(&self, worktree: &str) -> Result<(String, String), String> {
            self.worktrees.borrow_mut().push(worktree.to_string());
            Ok(("sprite".into(), "tg-lane-abc".into()))
        }
        fn destroy(&self, worktree: &str, env: &str) -> DestroyOutcome {
            self.worktrees.borrow_mut().push(worktree.to_string());
            assert_eq!(env, "sprite");
            self.destroys.set(self.destroys.get() + 1);
            self.destroy_outcome.clone()
        }
        fn clear_location(&self, worktree: &str) -> Result<(), String> {
            self.worktrees.borrow_mut().push(worktree.to_string());
            self.clears.set(self.clears.get() + 1);
            self.clear_error.clone().map_or(Ok(()), Err)
        }
        fn say(&self, line: &str) {
            self.said.borrow_mut().push(line.to_string());
        }
    }

    #[test]
    fn release_is_opt_in_and_never_fails_the_land() {
        use super::{Release, release_after_land};
        let wt = "/wt/provider-land";

        // Default (no --release-sandbox): zero destroy calls, location kept.
        let fake = FakeRelease::default();
        assert_eq!(release_after_land(&fake, wt, false, false), Release::Kept);
        assert_eq!((fake.destroys.get(), fake.clears.get()), (0, 0));
        assert!(
            fake.said().contains("sandbox tg-lane-abc kept"),
            "{}",
            fake.said()
        );
        assert!(!fake.said().contains("released"), "{}", fake.said());
        assert_eq!(release_after_land(&fake, wt, false, true), Release::Gone);
        assert_eq!((fake.destroys.get(), fake.clears.get()), (0, 0));

        // Opt-in: destroy, then point the worktree back at local.
        let fake = FakeRelease::default();
        assert_eq!(
            release_after_land(&fake, wt, true, false),
            Release::Released
        );
        assert_eq!((fake.destroys.get(), fake.clears.get()), (1, 1));
        assert_eq!(
            fake.worktrees.borrow().as_slice(),
            &[wt.to_string(), wt.to_string(), wt.to_string()]
        );
        assert!(
            fake.said().contains("released sandbox tg-lane-abc"),
            "{}",
            fake.said()
        );

        // A gone sandbox is not destroyed again; its location is cleared.
        let fake = FakeRelease::default();
        assert_eq!(release_after_land(&fake, wt, true, true), Release::Released);
        assert_eq!((fake.destroys.get(), fake.clears.get()), (0, 1));

        // A destroy error is a warning: the location stays provider.
        let fake = FakeRelease::with(Err("api 500".into()));
        assert_eq!(release_after_land(&fake, wt, true, false), Release::Failed);
        assert_eq!((fake.destroys.get(), fake.clears.get()), (1, 0));

        // A location error after the destroy is also only a warning.
        let fake = FakeRelease {
            clear_error: Some("db locked".into()),
            ..FakeRelease::default()
        };
        assert_eq!(release_after_land(&fake, wt, true, false), Release::Failed);
    }

    /// The release lines quote the provider (sandbox name, destroy error).
    /// Before the fix the default sink printed them raw to stdout.
    #[test]
    fn release_lines_make_provider_text_inert() {
        let hostile = "! sandbox tg\u{1b}]0;owned\u{7} kept: api 500 \u{1b}[2J\u{202e}";
        let line = super::release_line(hostile);
        assert!(
            !line.chars().any(char::is_control) && !line.contains('\u{202e}'),
            "{line:?}"
        );
        assert!(line.contains("kept: api 500"), "{line:?}");
        assert_eq!(
            super::release_line("released sandbox tg-lane-abc"),
            "released sandbox tg-lane-abc"
        );
    }

    #[test]
    fn release_clears_the_location_only_on_proof() {
        use super::{Release, release_after_land};
        use crate::agent_teardown::Teardown;
        let wt = "/wt/provider-land";

        // Destroyed (a complete inventory no longer lists it): one clear.
        let fake = FakeRelease::default();
        assert_eq!(
            release_after_land(&fake, wt, true, false),
            Release::Released
        );
        assert_eq!((fake.destroys.get(), fake.clears.get()), (1, 1));
        assert!(
            fake.said().contains("released sandbox tg-lane-abc"),
            "{}",
            fake.said()
        );

        // An unconfirmed destroy: the location is kept and the line says so.
        let fake = FakeRelease::with(Err(
            "destroy of sandbox tg-lane-abc was sent but could not be confirmed".into(),
        ));
        assert_eq!(release_after_land(&fake, wt, true, false), Release::Failed);
        assert_eq!(fake.clears.get(), 0);
        assert!(
            fake.said().contains("! sandbox tg-lane-abc kept:"),
            "{}",
            fake.said()
        );
        assert!(!fake.said().contains("released"), "{}", fake.said());

        // No sandbox resolved: nothing proven, location kept.
        let fake = FakeRelease::with(Ok(Teardown::NoSandbox));
        assert_eq!(release_after_land(&fake, wt, true, false), Release::Failed);
        assert_eq!(fake.clears.get(), 0);
        assert!(
            fake.said().contains("its location is kept"),
            "{}",
            fake.said()
        );

        // A recycled pool spare: the worktree no longer owns it, so clear once.
        let fake = FakeRelease::with(Ok(Teardown::Recycled {
            name: "tg-spare-1".into(),
        }));
        assert_eq!(
            release_after_land(&fake, wt, true, false),
            Release::Released
        );
        assert_eq!(fake.clears.get(), 1);
        assert!(
            fake.said()
                .contains("returned sandbox tg-spare-1 to the warm pool"),
            "{}",
            fake.said()
        );
    }

    #[test]
    fn release_location_clear_uses_the_worktree_registry_identity() {
        use super::{LiveRelease, SandboxRelease};
        use thegn_core::config::Config;

        let db = Db::open_memory().unwrap();
        db.put_worktree("tab", ROOT, WORKTREE, "feature", Some("provider-a"), None)
            .unwrap();
        db.put_worktree(
            "tab",
            ROOT,
            "/repo/other",
            "other",
            Some("provider-b"),
            None,
        )
        .unwrap();
        let cfg = Config::default();
        let ops = LiveRelease { cfg: &cfg, db: &db };

        ops.clear_location(WORKTREE).unwrap();

        assert_eq!(db.location_for(WORKTREE).unwrap(), None);
        assert_eq!(
            db.location_for("/repo/other").unwrap().as_deref(),
            Some("provider-b")
        );
    }
}

#[cfg(test)]
mod worktree_key_tests {
    use std::path::Path;
    use thegn_core::db::Db;
    use thegn_core::store::{WorkspaceStore, WorktreeAuxStore};

    /// THE-3298: `thegn land --worktree <alias>` must keep bookkeeping under
    /// the existing registry key, even when Git and the argument resolve to a
    /// different spelling. Before the fix `run` keyed by the Git path or the
    /// argument verbatim, either of which could miss a symlinked registry key.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "creates an isolated git worktree fixture"
    )]
    fn explicit_worktree_argument_keeps_the_existing_alias_registry_key() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let real_worktrees = temp.path().join("worktrees");
        std::fs::create_dir(&real_worktrees).unwrap();
        let linked_worktrees = temp.path().join("worktrees-link");
        let linked =
            crate::platform::symlink_dir_for_test(&real_worktrees, &linked_worktrees).is_ok();
        let worktree_parent = if linked {
            linked_worktrees
        } else {
            // Keep the lexical-alias case on hosts where symlinks are unavailable.
            repo.join("..").join("worktrees")
        };
        let wt = worktree_parent.join("wt");
        let git = |dir: &Path, args: &[&str]| {
            let output = thegn_core::util::git_cmd(dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@e")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@e")
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&repo, &["init", "-q", "-b", "main"]);
        git(
            &repo,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-q",
                "-m",
                "base",
            ],
        );
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                wt.to_str().unwrap(),
            ],
        );
        // The registry preserves the allocation spelling, including a symlinked
        // worktrees directory when the host permits creating one.
        let alias = wt.clone();
        let cwd = std::env::current_dir().unwrap();
        let cwd_components = cwd.components().collect::<Vec<_>>();
        let alias_components = alias.components().collect::<Vec<_>>();
        let common = cwd_components
            .iter()
            .zip(&alias_components)
            .take_while(|(left, right)| left == right)
            .count();
        let mut selector = std::path::PathBuf::new();
        for _ in common..cwd_components.len() {
            selector.push("..");
        }
        for component in &alias_components[common..] {
            selector.push(component.as_os_str());
        }
        let resolved = crate::cmd::resolve_worktree(Some(selector.to_string_lossy().into_owned()));
        // The trial's resolve_worktree makes a relative selector absolute (and
        // canonical); land must still map it back to the registry's alias key.
        assert!(resolved.is_absolute());
        assert_eq!(resolved.canonicalize().unwrap(), wt.canonicalize().unwrap());
        let alias_key = alias.to_string_lossy().into_owned();
        let root_key = repo.to_string_lossy().into_owned();
        let db = Db::open_memory().unwrap();
        db.put_workspace(&root_key, "repo", "repo").unwrap();
        db.put_worktree("repo-feature", &root_key, &alias_key, "feature", None, None)
            .unwrap();

        let key = super::land_worktree_key(&db, &repo, &resolved)
            .unwrap()
            .expect("registered key");
        assert_eq!(key.to_string_lossy(), alias_key);
        assert_eq!(key.canonicalize().unwrap(), wt.canonicalize().unwrap());

        // Both the landed projection and sidebar filing use the existing key.
        let observed = db.observe_merge_outcome(&alias_key).unwrap();
        super::persist_landed_row(
            &db,
            &observed,
            super::LandedRowFacts {
                worktree: &key,
                branch: "feature",
                repo_root: &repo,
                target_branch: "main",
                result_oid: "folded-commit",
                trusted_audit: None,
            },
        )
        .unwrap();
        let cfg = thegn_core::config::Config::default();
        crate::merge_lifecycle::apply_landed_in_place_checked(
            &cfg.repo_merge_queue(&repo),
            &db,
            &repo,
            &alias_key,
            "feature",
        )
        .unwrap();
        assert_eq!(
            db.list_merge_queue().unwrap()[0].worktree,
            alias_key,
            "landed row retains the registry key"
        );
        let rows = db.worktrees().unwrap();
        assert_eq!(rows.len(), 1, "filing must not create a duplicate row");
        assert_eq!(rows[0].worktree, alias_key);
        let merged_folder = db
            .folders_for_workspace(&root_key)
            .unwrap()
            .into_iter()
            .find(|folder| folder.name == "Merged")
            .expect("landed filing creates the Merged folder");
        assert_eq!(
            rows[0].folder_id,
            Some(merged_folder.folder_id),
            "sidebar filing updates the existing registry row"
        );
    }

    #[test]
    fn land_worktree_key_without_a_row_is_none() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let wt = temp.path().join("wt");
        std::fs::create_dir(&repo).unwrap();
        std::fs::create_dir(&wt).unwrap();
        let db = Db::open_memory().unwrap();

        assert!(super::land_worktree_key(&db, &repo, &wt)
            .unwrap()
            .is_none());
    }

    #[test]
    fn land_worktree_key_refuses_several_matching_rows() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let wt = temp.path().join("wt");
        std::fs::create_dir(&repo).unwrap();
        std::fs::create_dir(&wt).unwrap();
        let db = Db::open_memory().unwrap();
        let root_key = repo.to_string_lossy().into_owned();
        db.put_workspace(&root_key, "repo", "repo").unwrap();
        db.put_worktree(
            "repo-feature",
            &root_key,
            &wt.to_string_lossy(),
            "feature",
            None,
            None,
        )
        .unwrap();
        let lexical_alias = repo.join("..").join("wt");
        db.put_worktree(
            "repo-feature-alias",
            &root_key,
            &lexical_alias.to_string_lossy(),
            "feature",
            None,
            None,
        )
        .unwrap();

        let error = super::land_worktree_key(&db, &repo, &wt).unwrap_err();
        assert!(
            format!("{error:#}").contains("matches multiple registry rows"),
            "{error:#}"
        );
    }

    #[test]
    fn unregistered_land_note_names_the_path() {
        assert_eq!(
            super::unregistered_land_note(Path::new("/x/wt")),
            "note: /x/wt is not registered; landed row not recorded"
        );
    }
}
