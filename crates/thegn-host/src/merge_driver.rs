//! The agent-driven merge-queue driver: drain queued worktree branches one at a
//! time, dispatching a headless CLI agent to rebase/resolve/fix a branch that
//! doesn't land clean, then re-attempting the fold.
//!
//! This is the autopilot on top of the pure fold engine (`thegn_core::fold`)
//! and the single-branch land primitive (`crate::integrate::attempt_land`). The
//! per-branch loop is: try to land → on a textual conflict or a red gate, run the
//! configured `agent_command` *inside the branch's own worktree* (never the
//! canonical checkout — the agent only makes its branch clean; thegn does the
//! object-DB fold + CAS itself) → re-attempt, up to `agent_max_attempts`.
//!
//! Runs synchronously off the event loop (the CLI calls it directly; the host
//! runs it from `spawn_blocking`). It writes `merge_queue` status transitions as
//! it goes so the panel reflects live state, and reports each transition through a
//! `progress` callback the caller uses to print (CLI) or repaint (host).

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use thegn_core::attention::MqStatus;
use thegn_core::config::{Config, ConflictHandoff, MergeQueueConfig};
use thegn_core::db::Db;
use thegn_core::store::{
    MergeCandidate, MergeEnqueueIdentity, MergeStatusFields, WorkspaceStore, WorktreeAuxStore,
};
use thegn_core::util;

use crate::integrate::{self, AttemptOutcome};

#[cfg(test)]
#[path = "merge_driver_status_tests.rs"]
mod status_tests;

#[path = "merge_driver_claim.rs"]
mod claim;

#[cfg(test)]
#[path = "merge_driver_claim_tests.rs"]
mod claim_tests;

#[cfg(test)]
#[path = "merge_driver_recovery_tests.rs"]
mod recovery_tests;

/// A worktree branch to drain, as read from the `merge_queue` cache.
#[derive(Debug, Clone)]
pub(crate) struct QueueItem {
    pub worktree: String,
    pub branch: String,
    /// The worktree's `location` descriptor (from the queue row): empty = local,
    /// else an ssh/provider blob. Resolves the branch's `GitLoc` so the drain
    /// knows whether to fetch its tip into the target store (cross-host).
    pub location: String,
}

/// One status transition the driver made, handed to the caller's `progress`
/// callback. Metadata matches the attempted best-effort cache write; a failed
/// write does not turn this notification into proof of durable state.
pub(crate) struct DriveStep<'a> {
    /// The queue row's key — lets the host patch its panel row in place.
    pub worktree: &'a str,
    pub branch: &'a str,
    pub status: &'a str,
    pub detail: &'a str,
    pub fields: &'a MergeStatusFields,
}

/// Summary of a full drain.
#[derive(Debug, Default, Clone)]
pub(crate) struct DriveOutcome {
    pub landed: Vec<String>,
    pub ready: Vec<String>,
    pub deferred: Vec<String>,
    /// Agent dispatch held by environment/isolation policy, not a code verdict.
    pub agent_blocked: Vec<String>,
    pub needs_human: Vec<String>,
    /// Branches whose gate could not RUN — an environment failure, reported
    /// separately from `deferred` so a caller never reads "the branch is bad"
    /// out of "the gate binary is missing".
    pub gate_error: Vec<String>,
    /// Per-branch gate verdict details for machine and human drain reports.
    pub gate_verdicts: Vec<GateVerdictReport>,
    /// Live checkouts of the target branch and what the ref advance did to them.
    /// Advisory; the CLI warns about the ones it could not fast-forward.
    pub resyncs: Vec<thegn_core::util::CheckoutResync>,
    /// Non-fatal problems worth telling the user about — today, an agent handoff
    /// that was configured but could not be resolved. Surfaced rather than
    /// swallowed: silently degrading to "notify" looks identical to a queue that
    /// simply had nothing to fix.
    pub warnings: Vec<String>,
    /// Authoritative queue writes that failed while the drain was running.
    /// A persistence failure aborts the remaining items so the drain fails closed.
    pub persistence_errors: Vec<String>,
    /// Git advanced, but the landed status could not be persisted.
    pub bookkeeping_failed: Vec<RefAdvancedBookkeepingFailed>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GateVerdictReport {
    pub branch: String,
    pub verdict: String,
    pub phase: String,
    pub class: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub(crate) struct RefAdvancedBookkeepingFailed {
    pub branch: String,
    pub target: String,
    pub old_oid: String,
    pub new_oid: String,
    pub error: String,
}

/// Why a branch didn't land — the material a fixing agent needs.
enum Failure {
    Conflict {
        target_base: String,
        paths: Vec<String>,
        submodule_conflicts: Vec<thegn_core::submodule::SubmoduleConflict>,
    },
    Gate {
        target_base: String,
        log: String,
    },
}

#[derive(Debug)]
struct CandidateDrift {
    reason: String,
}

#[derive(Debug)]
struct CandidateUnreadable {
    reason: String,
}

fn enqueue_identity_drift(
    recorded: &MergeEnqueueIdentity,
    live: std::result::Result<&MergeEnqueueIdentity, &str>,
    drain_common: std::result::Result<&str, &str>,
) -> std::result::Result<(), String> {
    let live = live.map_err(|reason| format!("worktree identity unavailable: {reason}"))?;
    let drain_common = drain_common
        .map_err(|reason| format!("drain repository identity unavailable: {reason}"))?;
    if drain_common != recorded.common_dir {
        return Err("queued for a different repository than this drain".into());
    }
    if live.common_dir != recorded.common_dir {
        return Err("worktree now belongs to a different repository than at enqueue".into());
    }
    if live.admin_dir != recorded.admin_dir {
        return Err("worktree registration changed since enqueue (removed and re-created?)".into());
    }
    if live != recorded {
        return Err(
            "repository, worktree registration, or checkout instance changed since enqueue".into(),
        );
    }
    Ok(())
}

/// The repository common dir this process serves, as the canonical UTF-8 text a recorded identity is compared with.
fn canonical_common_dir_text(repo_root: &Path) -> std::result::Result<String, String> {
    let root = repo_root
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let common = util::git_common_dir(&root)
        .canonicalize()
        .map_err(|error| error.to_string())?;
    common
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| "not valid UTF-8".to_string())
}

/// Compare a row's recorded enqueue identity with the live checkout at `worktree` and the repository `repo_root`.
/// Shared by the drain (before a fold) and landed-worktree cleanup (before any removal).
pub(crate) fn recorded_identity_drift(
    recorded: &MergeEnqueueIdentity,
    worktree: &Path,
    repo_root: &Path,
) -> std::result::Result<(), String> {
    let live = crate::merge_ops::local_enqueue_identity(worktree);
    let drain_common = canonical_common_dir_text(repo_root);
    enqueue_identity_drift(
        recorded,
        live.as_ref().map_err(String::as_str),
        drain_common.as_deref().map_err(String::as_str),
    )
}

impl std::fmt::Display for CandidateDrift {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.reason)
    }
}

impl std::error::Error for CandidateDrift {}

impl std::fmt::Display for CandidateUnreadable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.reason)
    }
}

impl std::error::Error for CandidateUnreadable {}

fn local_git_text(dir: &Path, args: &[&str]) -> Result<String, thegn_core::git_run::GitTextError> {
    let cancel = AtomicBool::new(false);
    thegn_core::git_run::git_run(
        dir,
        args,
        &thegn_core::git_run::GitPolicy::read(thegn_core::remote::GITLOC_READ_DEADLINE),
        &cancel,
    )
    .into_text()
    .map(|text| text.trim().to_string())
}

fn read_absent(error: &thegn_core::git_run::GitTextError) -> bool {
    matches!(
        error,
        thegn_core::git_run::GitTextError::Failed(thegn_core::git_run::GitOutcome::Exit {
            code: Some(1),
            stderr_tail,
        }) if stderr_tail.is_empty()
    )
}

fn classify_oid(
    result: Result<String, thegn_core::git_run::GitTextError>,
) -> Result<Option<String>, String> {
    match result {
        Ok(text)
            if (text.len() == 40 || text.len() == 64)
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()) =>
        {
            Ok(Some(text))
        }
        Ok(_) => Err("git returned a malformed object id".into()),
        Err(error) if read_absent(&error) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn expected_branch_oid(
    repo_root: &Path,
    ref_name: &str,
    verified_tip: Option<&str>,
) -> Result<Option<String>, String> {
    if let Some(tip) = verified_tip {
        return Ok(Some(tip.to_owned()));
    }
    classify_oid(local_git_text(
        repo_root,
        &["rev-parse", "--verify", "-q", ref_name],
    ))
}

fn unreadable_detail(reason: &str) -> String {
    format!(
        "candidate unreadable: {reason}; held without spending an attempt, retry the row once Git is readable"
    )
}

fn candidate_drift(
    candidate: Option<&MergeCandidate>,
    live_tip: Option<&str>,
) -> Result<(), String> {
    let Some(candidate) = candidate else {
        return Ok(());
    };
    let expected = &candidate.candidate_oid;
    let Some(live_tip) = live_tip else {
        return Err("branch deleted since enqueue".into());
    };
    if expected == live_tip {
        Ok(())
    } else {
        Err(format!(
            "branch moved since enqueue (expected {}, found {})",
            &expected[..expected.len().min(12)],
            &live_tip[..live_tip.len().min(12)]
        ))
    }
}

/// The commit the drain must land: the verified live tip of a row with a recorded candidate.
fn verified_land_pin(
    candidate: Option<&MergeCandidate>,
    verified_tip: Option<&str>,
) -> Option<String> {
    candidate.and(verified_tip).map(str::to_owned)
}

/// Land `branch`, pinned to `verified_tip` when the drain verified one.
fn land_verified(
    cfg: &MergeQueueConfig,
    repo_root: &Path,
    branch: &str,
    location: &thegn_core::remote::GitLoc,
    verified_tip: Option<&str>,
) -> anyhow::Result<AttemptOutcome> {
    match verified_tip {
        Some(tip) => integrate::attempt_land_pinned(cfg, repo_root, branch, location, tip),
        None => integrate::attempt_land(cfg, repo_root, branch, location),
    }
}

fn conflict_detail(
    paths: &[String],
    conflicts: &[thegn_core::submodule::SubmoduleConflict],
) -> String {
    crate::integrate::conflict_details(paths, conflicts).join("\n")
}

fn conflict_fields(
    paths: &[String],
    conflicts: &[thegn_core::submodule::SubmoduleConflict],
) -> MergeStatusFields {
    let context = crate::integrate::conflict_details(&[], conflicts).join("\n");
    MergeStatusFields {
        result_oid: None,
        conflict_paths: (!paths.is_empty()).then(|| paths.join("\n")),
        error_detail: (!context.is_empty()).then_some(context),
        isolated: false,
    }
}

fn replace_status(
    db: &Db,
    worktree: &str,
    status: MqStatus,
    fields: &MergeStatusFields,
) -> anyhow::Result<()> {
    db.replace_merge_status(worktree, status.as_str(), fields)
}

/// Queue rows belonging to `root`'s repo (the queue is global; a drain is
/// per-repo because the target ref is). Shared by the CLI (`merge` namespace)
/// and the host's in-app drain so both see exactly one membership rule.
///
/// Membership is resolved from the DB (`worktrees.repo_path`) first — that's
/// host-independent, so a queued worktree living on another machine (whose path
/// can't be `git worktree list`ed on this box) is still attributed to its repo
/// instead of being silently dropped. Only an *unregistered* worktree (an
/// ad-hoc CLI enqueue with no DB row) falls back to the local `main_checkout`.
pub(crate) fn rows_for_repo(
    db: &Db,
    root: &Path,
) -> anyhow::Result<Vec<thegn_core::db::MergeQueueRow>> {
    let root_s = root.to_string_lossy();
    let rows = db.list_merge_queue()?;
    rows.into_iter()
        .filter_map(
            |r| match row_belongs_to_repo(db, &r.worktree, &r.location, &root_s, root) {
                Ok(true) => Some(Ok(r)),
                Ok(false) => None,
                Err(e) => Some(Err(e)),
            },
        )
        .collect()
}

/// Daemon control requests are confined to registered paths, so queue
/// membership must not fall back to inspecting arbitrary local checkout paths.
pub(crate) fn rows_for_registered_repo(
    db: &Db,
    root: &Path,
) -> anyhow::Result<Vec<thegn_core::db::MergeQueueRow>> {
    let root_s = root.to_string_lossy().into_owned();
    db.list_merge_queue()?
        .into_iter()
        .filter_map(|row| match db.repo_root_for(&row.worktree) {
            Ok(Some(repo_root)) if !repo_root.is_empty() && repo_root == root_s => Some(Ok(row)),
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        })
        .collect()
}

/// One membership test (see `rows_for_repo`): DB repo_path when known, else a
/// local `git worktree list` fallback only for an unregistered local worktree.
fn row_belongs_to_repo(
    db: &Db,
    worktree: &str,
    location: &str,
    root_s: &str,
    root: &Path,
) -> anyhow::Result<bool> {
    if let Some(rp) = db.repo_root_for(worktree)?
        && !rp.is_empty()
    {
        return Ok(rp == root_s);
    }
    if !location.trim().is_empty() && location.trim() != "local" {
        tracing::debug!(
            target: "thegn::merge",
            worktree,
            location,
            "cannot attribute remote merge-queue row without a registered repo"
        );
        return Ok(false);
    }
    Ok(integrate::main_checkout(Path::new(worktree)).as_deref() == Some(root))
}

/// Drain `items` one at a time, landing clean branches and dispatching the agent
/// on the rest. `progress` is invoked only after each durable status write.
pub(crate) fn drive_queue(
    cfg: &MergeQueueConfig,
    full: &Config,
    repo_root: &Path,
    db: &Db,
    items: Vec<QueueItem>,
    progress: impl FnMut(&DriveStep),
) -> DriveOutcome {
    match crate::merge_remote::sweep_orphan_ingest_refs(
        &thegn_core::remote::GitLoc::Local(repo_root.to_path_buf()),
        || {
            db.list_merge_queue().map(|rows| {
                rows.iter()
                    .map(|row| {
                        (
                            thegn_core::remote::GitLoc::from_db(
                                &row.worktree,
                                (!row.location.is_empty()).then_some(row.location.as_str()),
                            ),
                            row.branch.clone(),
                        )
                    })
                    .collect::<Vec<_>>()
            })
        },
    ) {
        Ok(report) if report.deleted > 0 || report.failed > 0 || report.limit_reached => {
            tracing::warn!(
                target: "thegn::merge",
                deleted = report.deleted,
                failed = report.failed,
                limit_reached = report.limit_reached,
                "swept orphaned merge-queue ingest refs"
            );
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(
            target: "thegn::merge",
            %error,
            "merge-queue ingest ref sweep skipped"
        ),
    }
    let worktree_branches: HashMap<String, String> = items
        .iter()
        .map(|item| (item.worktree.clone(), item.branch.clone()))
        .collect();
    let expected_oids = RefCell::new(HashMap::<String, String>::new());
    drive_queue_with(
        cfg,
        full,
        repo_root,
        db,
        items,
        progress,
        DriveActions {
            attempt: |branch: &str,
                      location: &thegn_core::remote::GitLoc,
                      _held: bool,
                      claim_live: &dyn Fn() -> bool| {
                let mut verified_tip: Option<String> = None;
                if let thegn_core::remote::GitLoc::Local(worktree) = location {
                    let key = worktree.to_string_lossy().into_owned();
                    #[cfg(test)]
                    typed_read_tests::run_drain_fold_test_hook();
                    let candidate = db.merge_candidate(&key)?;
                    let recorded_identity = db.merge_enqueue_identity(&key)?;
                    if let Some(recorded) = recorded_identity.as_ref() {
                        if let Err(reason) = recorded_identity_drift(recorded, worktree, repo_root)
                        {
                            return Err(anyhow::Error::new(CandidateDrift { reason }));
                        }
                    } else if candidate.is_some() {
                        // A pinned candidate without an identity was written by
                        // a thegn that predates identity capture (docs/help/merge-queue.md).
                        return Err(anyhow::Error::new(CandidateDrift {
                            reason: "queued before its worktree identity was recorded (enqueued by an older thegn)"
                                .into(),
                        }));
                    } else {
                        return Err(anyhow::Error::new(CandidateDrift {
                            reason: "queued worktree identity unavailable; re-enqueue to capture the checkout"
                                .into(),
                        }));
                    }
                    let candidate = candidate.as_ref().ok_or_else(|| {
                        anyhow::Error::new(CandidateDrift {
                            reason:
                                "queued candidate unavailable; re-enqueue to capture the branch tip"
                                    .into(),
                        })
                    })?;
                    {
                        let expected_ref = format!("refs/heads/{branch}");
                        if candidate.branch_ref != expected_ref {
                            return Err(anyhow::Error::new(CandidateDrift {
                                reason: format!(
                                    "queued branch ref changed (expected {expected_ref}, found {})",
                                    candidate.branch_ref
                                ),
                            }));
                        }
                        let live_tip = match classify_oid(local_git_text(
                            repo_root,
                            &["rev-parse", "--verify", "-q", &candidate.branch_ref],
                        )) {
                            Ok(tip) => tip,
                            Err(reason) => {
                                return Err(anyhow::Error::new(CandidateUnreadable {
                                    reason: format!(
                                        "queued branch tip {}: {reason}",
                                        candidate.branch_ref
                                    ),
                                }));
                            }
                        };
                        if let Err(reason) = candidate_drift(Some(candidate), live_tip.as_deref()) {
                            return Err(anyhow::Error::new(CandidateDrift { reason }));
                        }
                        verified_tip = verified_land_pin(Some(candidate), live_tip.as_deref());
                        if let Some(tip) = verified_tip.as_deref()
                            && let Err(reason) =
                                verify_fixer_checkout(repo_root, &key, branch, Some(tip))
                        {
                            return Err(anyhow::Error::new(CandidateDrift { reason }));
                        }
                    }
                    let ref_name = format!("refs/heads/{branch}");
                    match expected_branch_oid(repo_root, &ref_name, verified_tip.as_deref()) {
                        Ok(Some(oid)) => {
                            expected_oids.borrow_mut().insert(key, oid);
                        }
                        Ok(None) => {
                            expected_oids.borrow_mut().remove(&key);
                        }
                        Err(reason) => {
                            expected_oids.borrow_mut().remove(&key);
                            tracing::warn!(
                                target: "thegn::merge",
                                branch,
                                %reason,
                                "queued branch OID unreadable; fixer dispatch will be held"
                            );
                        }
                    }
                }
                if !claim_live() {
                    return Err(anyhow::Error::new(CandidateDrift {
                        reason: "merge claim expired or was recovered during fold preparation"
                            .into(),
                    }));
                }
                #[cfg(test)]
                typed_read_tests::run_drain_land_test_hook();
                land_verified(cfg, repo_root, branch, location, verified_tip.as_deref())
            },
            floor: |worktree: &str| {
                let Some(branch) = worktree_branches.get(worktree) else {
                    return crate::agent_run::AgentDispatch::InfraHold(
                        thegn_core::merge_identity_drift::worktree_drift_detail(
                            "queue item identity is unavailable",
                        ),
                    );
                };
                let expected = expected_oids.borrow().get(worktree).cloned();
                if let Err(reason) = verify_fixer_checkout_for_dispatch(
                    repo_root,
                    worktree,
                    branch,
                    expected.as_deref(),
                ) {
                    return crate::agent_run::AgentDispatch::InfraHold(
                        thegn_core::merge_identity_drift::worktree_drift_detail(&reason),
                    );
                }
                crate::agent_run::agent_floor_gate(
                    full,
                    worktree,
                    cfg.agent_sandbox,
                    cfg.agent_isolation_floor,
                    cfg.agent_on_floor_miss,
                )
            },
            runner: |template: &str,
                     worktree: &str,
                     branch: &str,
                     target: &str,
                     failure: &Failure,
                     sandbox: Option<thegn_core::sandbox::SandboxSpec>,
                     claim_live: &dyn Fn() -> bool| {
                #[cfg(test)]
                typed_read_tests::run_fixer_dispatch_test_hook();
                if !claim_live() {
                    return crate::agent_run::AgentRunVerdict::NotStarted(
                        thegn_core::merge_identity_drift::worktree_drift_detail(
                            "merge claim expired or was recovered before fixer launch",
                        ),
                    );
                }
                let key = worktree.to_string();
                let expected = expected_oids.borrow().get(&key).cloned();
                let expected = match expected {
                    Some(expected) => expected,
                    None => {
                        return crate::agent_run::AgentRunVerdict::NotStarted(
                            thegn_core::merge_identity_drift::worktree_drift_detail(
                                "queued candidate OID unavailable",
                            ),
                        );
                    }
                };
                match db.merge_candidate(&key) {
                    Ok(Some(_)) => match db.merge_enqueue_identity(&key) {
                        Ok(Some(recorded)) => {
                            if let Err(reason) =
                                recorded_identity_drift(&recorded, Path::new(worktree), repo_root)
                            {
                                return crate::agent_run::AgentRunVerdict::NotStarted(
                                    thegn_core::merge_identity_drift::worktree_drift_detail(
                                        &reason,
                                    ),
                                );
                            }
                        }
                        Ok(None) => {
                            return crate::agent_run::AgentRunVerdict::NotStarted(
                                thegn_core::merge_identity_drift::worktree_drift_detail(
                                    "queued worktree identity unavailable",
                                ),
                            );
                        }
                        Err(error) => {
                            return crate::agent_run::AgentRunVerdict::NotStarted(
                                thegn_core::merge_identity_drift::worktree_drift_detail(&format!(
                                    "could not read queued worktree identity: {error}"
                                )),
                            );
                        }
                    },
                    Ok(None) => {}
                    Err(error) => {
                        return crate::agent_run::AgentRunVerdict::NotStarted(
                            thegn_core::merge_identity_drift::worktree_drift_detail(&format!(
                                "could not read queued candidate: {error}"
                            )),
                        );
                    }
                }
                if let Err(reason) =
                    verify_fixer_checkout_for_dispatch(repo_root, worktree, branch, Some(&expected))
                {
                    return crate::agent_run::AgentRunVerdict::NotStarted(
                        thegn_core::merge_identity_drift::worktree_drift_detail(&reason),
                    );
                }
                if crate::fold_cancel::requested() {
                    return crate::agent_run::AgentRunVerdict::NotStarted(
                        "merge drain cancelled before the fixing agent started".into(),
                    );
                }
                let bound_worktree = match Path::new(worktree).canonicalize() {
                    Ok(path) => path.to_string_lossy().into_owned(),
                    Err(error) => {
                        return crate::agent_run::AgentRunVerdict::NotStarted(
                            thegn_core::merge_identity_drift::worktree_drift_detail(&format!(
                                "cannot bind fixer launch to verified checkout: {error}"
                            )),
                        );
                    }
                };
                if !claim_live() {
                    return crate::agent_run::AgentRunVerdict::NotStarted(
                        thegn_core::merge_identity_drift::worktree_drift_detail(
                            "merge claim expired or was recovered before fixer launch",
                        ),
                    );
                }
                let verdict = run_agent(
                    cfg,
                    template,
                    &bound_worktree,
                    target,
                    failure,
                    sandbox,
                    FixerCheckoutSnapshot {
                        branch: branch.to_owned(),
                        branch_ref: format!("refs/heads/{branch}"),
                        oid: expected.clone(),
                    },
                );
                if matches!(&verdict, crate::agent_run::AgentRunVerdict::Exited(_)) {
                    let produced_oid =
                        if let Some(recorded) = db.merge_enqueue_identity(&key).ok().flatten() {
                            verify_fixer_result(
                                repo_root,
                                &bound_worktree,
                                branch,
                                &recorded,
                                &expected,
                            )
                            .ok()
                        } else {
                            None
                        };
                    #[cfg(test)]
                    typed_read_tests::run_fixer_exit_test_hook();
                    let current =
                        db.merge_enqueue_identity(&key)
                            .ok()
                            .flatten()
                            .and_then(|recorded| {
                                verify_fixer_result(
                                    repo_root, worktree, branch, &recorded, &expected,
                                )
                                .ok()
                            });
                    if current != produced_oid {
                        return crate::agent_run::AgentRunVerdict::Interrupted(
                            "fixer result changed after the fixer settled".into(),
                        );
                    }
                }
                verdict
            },
        },
    )
}

/// Whether a `git worktree list --porcelain -z` listing registers exactly `worktree` (THE-376 slice d). A malformed
/// listing is an error, never "not registered".
fn listing_registers(listing: &str, worktree: &Path) -> Result<bool, String> {
    let entries = util::parse_worktree_branches(listing)
        .ok_or_else(|| "the queued repository's worktree list is malformed".to_string())?;
    Ok(entries
        .iter()
        .any(|(path, _branch)| Path::new(path) == worktree))
}

/// Confirm the queued local checkout still names the same registered Git
/// repository, branch, and candidate commit before dispatching a fixer.
fn verify_fixer_checkout(
    repo_root: &Path,
    worktree: &str,
    branch: &str,
    expected_oid: Option<&str>,
) -> Result<(), String> {
    let path = Path::new(worktree);
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect worktree path: {error}"))?;
    if metadata.file_type().is_symlink() {
        return Err("worktree path is a symlink".into());
    }
    let canonical_worktree = path
        .canonicalize()
        .map_err(|error| format!("cannot resolve worktree path: {error}"))?;
    if path != canonical_worktree {
        return Err("worktree path uses a non-canonical alias".into());
    }
    let top_level = thegn_core::util::git_out_strict(path, &["rev-parse", "--show-toplevel"])
        .map_err(|error| format!("path is not a Git worktree: {error}"))?;
    // Strip exactly one line terminator: a worktree path may contain a newline or end in whitespace.
    let top_level = match top_level.strip_suffix('\n') {
        Some(body) => body.strip_suffix('\r').unwrap_or(body),
        None => top_level.as_str(),
    };
    if top_level.is_empty() {
        return Err("path is not a Git worktree".into());
    }
    let canonical_top_level = Path::new(top_level)
        .canonicalize()
        .map_err(|error| format!("cannot resolve Git worktree root: {error}"))?;
    if canonical_worktree != canonical_top_level {
        return Err("path does not identify the Git worktree root".into());
    }
    let expected_common = repo_root
        .canonicalize()
        .map_err(|error| format!("cannot resolve repository root: {error}"))?;
    let expected_common = util::git_common_dir(&expected_common)
        .canonicalize()
        .map_err(|error| format!("cannot resolve queued repository identity: {error}"))?;
    let actual_common = util::git_common_dir(&canonical_worktree)
        .canonicalize()
        .map_err(|error| format!("cannot resolve worktree repository identity: {error}"))?;
    if actual_common != expected_common {
        return Err("worktree belongs to a different Git repository".into());
    }
    let cancel = AtomicBool::new(false);
    let listing = thegn_core::git_run::git_run(
        repo_root,
        &util::WORKTREE_LIST_Z,
        &thegn_core::git_run::GitPolicy::read(thegn_core::remote::GITLOC_READ_DEADLINE),
        &cancel,
    )
    .into_text()
    .map_err(|error| format!("could not list the queued repository's worktrees: {error}"))?;
    let registered = listing_registers(&listing, &canonical_worktree)?;
    if !registered {
        return Err("path is not a registered worktree of the queued repository".into());
    }
    let actual_ref = match local_git_text(&canonical_worktree, &["symbolic-ref", "-q", "HEAD"]) {
        Ok(actual_ref) if !actual_ref.is_empty() => actual_ref,
        Ok(_) => return Err("worktree HEAD is detached or unavailable".into()),
        Err(error) if read_absent(&error) => {
            return Err("worktree HEAD is detached or unavailable".into());
        }
        Err(error) => return Err(format!("worktree HEAD is unavailable: {error}")),
    };
    let expected_ref = format!("refs/heads/{branch}");
    if actual_ref != expected_ref {
        return Err(format!("expected {expected_ref}, found {actual_ref}"));
    }
    if let Some(expected_oid) = expected_oid {
        let actual_oid =
            match classify_oid(local_git_text(&canonical_worktree, &["rev-parse", "HEAD"])) {
                Ok(Some(actual_oid)) => actual_oid,
                Ok(None) => return Err("worktree HEAD is unavailable".into()),
                Err(reason) => return Err(format!("worktree HEAD is unavailable: {reason}")),
            };
        if actual_oid != expected_oid {
            return Err("worktree HEAD moved since the queued candidate was folded".into());
        }
    }
    Ok(())
}

fn verify_fixer_checkout_for_dispatch(
    repo_root: &Path,
    worktree: &str,
    branch: &str,
    expected_oid: Option<&str>,
) -> Result<(), String> {
    let expected_oid =
        expected_oid.ok_or_else(|| "queued candidate OID unavailable".to_string())?;
    verify_fixer_checkout(repo_root, worktree, branch, Some(expected_oid))
}

fn verify_fixer_result(
    repo_root: &Path,
    worktree: &str,
    branch: &str,
    recorded: &MergeEnqueueIdentity,
    expected_oid: &str,
) -> Result<Option<String>, String> {
    recorded_identity_drift(recorded, Path::new(worktree), repo_root)?;
    verify_fixer_checkout(repo_root, worktree, branch, None)?;
    let head = classify_oid(local_git_text(Path::new(worktree), &["rev-parse", "HEAD"]))?
        .ok_or_else(|| "worktree HEAD is unavailable".to_string())?;
    let branch_ref = format!("refs/heads/{branch}");
    let tip = classify_oid(local_git_text(
        repo_root,
        &["rev-parse", "--verify", "-q", &branch_ref],
    ))?
    .ok_or_else(|| "queued branch tip is unavailable".to_string())?;
    if head != tip {
        return Err(format!(
            "worktree HEAD {head} differs from branch tip {tip}"
        ));
    }
    // A fixer that left the claimed tip in place produced no result to adopt:
    // the pin stays, and the next attempt (or the bounded retry budget)
    // decides the row.
    if tip == expected_oid {
        return Ok(None);
    }
    Ok(Some(tip))
}

/// Private injection points exercise the actual loop without launching Git or
/// an agent. Production supplies the same concrete operations as before.
struct DriveActions<A, F, R> {
    attempt: A,
    floor: F,
    runner: R,
}

enum PostRelease {
    Apply(thegn_core::merge_lifecycle::LifecycleEvent),
    Landed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetStampAction {
    SkipHeld,
    RetryWithoutStamp,
    Fail,
}

pub(crate) fn target_stamp_action(
    claim_active_error: bool,
    claim: Option<&thegn_core::store::MergeClaimView>,
    now_ms: i64,
) -> TargetStampAction {
    if !claim_active_error {
        return TargetStampAction::Fail;
    }
    match claim {
        Some(view)
            if view.phase != "unclaimed"
                && view.lease_until_ms.is_some_and(|until| until > now_ms) =>
        {
            TargetStampAction::SkipHeld
        }
        _ => TargetStampAction::RetryWithoutStamp,
    }
}

fn expired_recoverable(view: &thegn_core::store::MergeClaimView, now_ms: i64) -> bool {
    matches!(view.phase.as_str(), "claimed_no_child" | "settled")
        && view.lease_until_ms.is_some_and(|until| until <= now_ms)
}

/// Recovery uses a claimable status because core validates this field before
/// its expired-claim admission branch, which ignores it. `queued` cannot admit
/// an unclaimed in-progress row because that branch also checks the row status.
const EXPIRED_RECOVERY_EXPECTED_STATUS: &str = "queued";

/// Only statuses written by the drain under its claim are recoverable here:
/// an expired claim on `folding` or `verifying` means its owner died mid-drain.
/// `landed` is terminal, while `agent_running` may still have a live fixer
/// writing the worktree, so both retain the existing fail-closed warning.
fn recoverable_in_progress_status(status: &str) -> bool {
    matches!(
        thegn_core::attention::MqStatus::parse(status),
        Some(thegn_core::attention::MqStatus::Folding | thegn_core::attention::MqStatus::Verifying)
    )
}

/// Statuses the drain claims directly (no expired-claim recovery): every held status plus queued and ready.
fn drain_admits_directly(status: &str) -> bool {
    MqStatus::parse(status).is_some_and(|status| {
        status.is_held() || matches!(status, MqStatus::Queued | MqStatus::Ready)
    })
}

/// Whether an attempt starts from a held row.
fn drain_attempt_is_held(status: &str) -> bool {
    MqStatus::parse(status).is_some_and(MqStatus::is_held)
}

fn drive_queue_with(
    cfg: &MergeQueueConfig,
    full: &Config,
    repo_root: &Path,
    db: &Db,
    items: Vec<QueueItem>,
    mut progress: impl FnMut(&DriveStep),
    mut actions: DriveActions<
        impl FnMut(
            &str,
            &thegn_core::remote::GitLoc,
            bool,
            &dyn Fn() -> bool,
        ) -> anyhow::Result<AttemptOutcome>,
        impl FnMut(&str) -> crate::agent_run::AgentDispatch,
        impl FnMut(
            &str,
            &str,
            &str,
            &str,
            &Failure,
            Option<thegn_core::sandbox::SandboxSpec>,
            &dyn Fn() -> bool,
        ) -> crate::agent_run::AgentRunVerdict,
    >,
) -> DriveOutcome {
    let mut out = DriveOutcome::default();
    // Resolved once per drain, not per branch: `agent_command` verbatim, else a
    // named `[[agents]]` entry's headless form, else nothing.
    let agent_cmd = thegn_core::agent_task::resolve_agent(full, &cfg.agent, &cfg.agent_command);
    let wants_agent = cfg.conflict_handoff == ConflictHandoff::Agent;
    if wants_agent && agent_cmd.is_none() && !cfg.agent.trim().is_empty() {
        // A named agent that matched no entry would otherwise degrade to notify
        // in silence, which reads as "nothing needed fixing".
        let msg = format!(
            "merge_queue.agent = {:?} matches no [[agents]]/[[tools]] entry; \
             conflicts will be deferred instead of fixed",
            cfg.agent
        );
        tracing::warn!(target: "thegn::merge", "{msg}");
        out.warnings.push(msg);
    }
    let use_agent = wants_agent
        && agent_cmd.is_some()
        && std::env::var_os(crate::gate_sandbox::REQUIRE_SEALED_ENV).is_none();
    if wants_agent && !use_agent && agent_cmd.is_some() {
        out.warnings.push(
            "an unattended drain never hands a conflict or a red gate to the merge-queue agent; deferred for the owner"
                .into(),
        );
    }
    let target = match integrate::resolve_target_checked(cfg, repo_root) {
        Ok(target) => target,
        Err(error) => {
            out.warnings
                .push(format!("merge target unavailable: {error}"));
            return out;
        }
    };

    let total_items = items.len();
    'items: for (index, item) in items.into_iter().enumerate() {
        if crate::fold_cancel::requested() {
            let untouched = total_items - index;
            out.warnings.push(format!(
                "merge drain cancelled; {untouched} queued row(s) left untouched"
            ));
            break 'items;
        }
        let fresh_rows = match db.list_merge_queue() {
            Ok(rows) => rows,
            Err(error) => {
                out.persistence_errors.push(format!(
                    "{}: could not refresh queue row: {error}",
                    item.worktree
                ));
                break 'items;
            }
        };
        let Some(fresh) = fresh_rows
            .into_iter()
            .find(|row| row.worktree == item.worktree)
        else {
            out.warnings.push(format!(
                "{}: queue row disappeared since listing; skipped",
                item.branch
            ));
            continue;
        };
        let registered_repo = match db.repo_root_for(&item.worktree) {
            Ok(repo) => repo.filter(|repo| !repo.is_empty()),
            Err(error) => {
                out.persistence_errors.push(format!(
                    "{}: could not check merge row registration: {error}",
                    item.worktree
                ));
                break 'items;
            }
        };
        let (claim_repo, unregistered) = match registered_repo.as_deref() {
            Some(repo) => (repo.to_owned(), false),
            None => match verify_fixer_checkout(repo_root, &item.worktree, &item.branch, None) {
                Ok(()) => (repo_root.to_string_lossy().into_owned(), true),
                Err(reason) => {
                    out.warnings.push(format!(
                        "{}: unregistered queue row is not attributable to this repository ({reason}); skipped",
                        item.branch
                    ));
                    continue;
                }
            },
        };
        if fresh.branch != item.branch || fresh.location != item.location {
            out.warnings.push(format!(
                "{}: not admitted (queue identity changed since listing); skipped",
                item.branch
            ));
            continue;
        }
        let recovering: bool = if !drain_admits_directly(&fresh.status) {
            let active_claim = db.observe_merge_claim(&item.worktree);
            let now_ms = util::now_ms();
            let recoverable = match active_claim {
                Ok(Some(view))
                    if recoverable_in_progress_status(&fresh.status)
                        && expired_recoverable(&view, now_ms) =>
                {
                    true
                }
                Ok(Some(view))
                    if view.phase != "unclaimed"
                        && view.lease_until_ms.is_some_and(|until| until > now_ms) =>
                {
                    out.warnings.push(format!(
                        "{}: claimed by another drain (generation {}, until {}); skipped",
                        item.branch,
                        view.generation,
                        view.lease_until_ms.unwrap_or_default()
                    ));
                    false
                }
                Ok(_) => {
                    out.warnings.push(format!(
                        "{}: {} row is not claimable (stale in-progress state from an earlier drain?); remove and re-add it",
                        item.branch, fresh.status
                    ));
                    false
                }
                Err(error) => {
                    out.persistence_errors.push(format!(
                        "{}: could not observe merge claim: {error}",
                        item.worktree
                    ));
                    break 'items;
                }
            };
            if !recoverable {
                continue;
            }
            true
        } else {
            false
        };
        let expected_status = if recovering {
            EXPIRED_RECOVERY_EXPECTED_STATUS
        } else {
            fresh.status.as_str()
        };
        let admission = if unregistered {
            claim::RowClaim::admit_unregistered(
                db,
                &item,
                &claim_repo,
                expected_status,
                &fresh.target_branch,
            )
        } else {
            claim::RowClaim::admit(
                db,
                &item,
                &claim_repo,
                expected_status,
                &fresh.target_branch,
            )
        };
        let claim = match admission {
            Ok(claim::Admission::Claimed(claim)) => Some(claim),
            Ok(
                claim::Admission::HeldElsewhere(warning) | claim::Admission::NotAdmitted(warning),
            ) => {
                out.warnings.push(warning);
                continue;
            }
            Err(error) => {
                out.persistence_errors.push(format!(
                    "{}: could not claim merge row: {error}",
                    item.worktree
                ));
                break 'items;
            }
        };
        let claim = std::cell::RefCell::new(claim);
        let write_error = std::cell::RefCell::new(None::<String>);
        let post_release = std::cell::RefCell::new(None::<PostRelease>);
        // Landed/UpToDate progress is buffered and emitted only after the claim
        // is released and the post-land lifecycle has run: the callback prints
        // to stdout, and a closed pipe there must not strand a claimed row.
        let landed_step = std::cell::RefCell::new(None::<(MergeStatusFields, String)>);
        let lifecycle_notes = std::cell::RefCell::new(Vec::<String>::new());
        let stop_drain = std::cell::Cell::new(false);
        let record_write_error = |error: anyhow::Error| {
            let message = if error
                .to_string()
                .contains(thegn_core::store::MERGE_CLAIM_LOST)
            {
                format!(
                    "{}: merge claim lost; another drain recovered the row",
                    item.branch
                )
            } else {
                format!("{}: {error}", item.worktree)
            };
            *write_error.borrow_mut() = Some(message);
        };
        let write_fields = |db: &Db, status: MqStatus, fields: &MergeStatusFields| {
            let result = if let Some(claim) = claim.borrow().as_ref() {
                claim.write(db, status, fields)
            } else {
                replace_status(db, &item.worktree, status, fields)
            };
            if let Err(error) = result {
                record_write_error(error);
            }
        };
        let set = |db: &Db, status: MqStatus, oid: Option<&str>, detail: Option<&str>| {
            let fields = MergeStatusFields {
                result_oid: oid.map(str::to_owned),
                conflict_paths: None,
                error_detail: detail.map(str::to_owned),
                isolated: matches!(status.as_str(), "ready" | "gate_failed")
                    && cfg.gate_on
                    && !cfg.gate_command.trim().is_empty()
                    && integrate::gate_isolated(cfg.gate_sandbox),
            };
            write_fields(db, status, &fields);
            fields
        };
        let set_landed = |db: &Db, commit: &str, target_base_oid: &str| {
            let fields = MergeStatusFields {
                result_oid: Some(commit.to_owned()),
                conflict_paths: None,
                error_detail: (!integrate::gate_isolated(cfg.gate_sandbox)
                    && cfg.gate_on
                    && !cfg.gate_command.trim().is_empty())
                .then(|| integrate::UNTRUSTED_GATE_LABEL.to_owned()),
                isolated: cfg.gate_on
                    && !cfg.gate_command.trim().is_empty()
                    && integrate::gate_isolated(cfg.gate_sandbox),
            };
            let result = if let Some(claim) = claim.borrow().as_ref() {
                claim.write_landed(db, &fields, target_base_oid)
            } else {
                replace_status(db, &item.worktree, MqStatus::Landed, &fields)
            };
            if let Err(error) = result {
                record_write_error(error);
            }
            fields
        };
        macro_rules! stop_on_write_error {
            ($label:lifetime) => {
                let pending = write_error.borrow_mut().take();
                if let Some(error) = pending {
                    if error.contains("merge claim lost; another drain recovered the row") {
                        out.warnings.push(error);
                    } else {
                        tracing::error!(target: "thegn::merge", "queue state write failed: {error}");
                        out.persistence_errors.push(error);
                        stop_drain.set(true);
                    }
                    break $label;
                }
            };
        }
        // Sidebar-folder lifecycle: move the worktree on a settled transition
        // (landed ⇒ Merged/cleanup, failure ⇒ the failed folder). No-op unless
        // `[merge_queue] organize_folders` is on.
        let lifecycle = |db: &Db, event: thegn_core::merge_lifecycle::LifecycleEvent| {
            if claim.borrow().is_some() {
                *post_release.borrow_mut() = Some(PostRelease::Apply(event));
            } else {
                for note in crate::merge_lifecycle::apply_reported(
                    cfg,
                    db,
                    repo_root,
                    &item.worktree,
                    &item.branch,
                    event,
                ) {
                    lifecycle_notes.borrow_mut().push(note.text().to_owned());
                }
            }
        };
        let fields = set(db, MqStatus::Folding, None, None);
        let pending_write_error = write_error.borrow_mut().take();
        if let Some(error) = pending_write_error {
            let claim_lost = error.contains("merge claim lost; another drain recovered the row");
            if claim_lost {
                out.warnings.push(error);
            } else {
                out.persistence_errors.push(error);
            }
            if let Some(claim) = claim.borrow_mut().take()
                && let Err(error) = claim.finish(db)
                && !claim_lost
            {
                out.warnings.push(format!(
                    "{}: could not release merge claim: {error}",
                    item.branch
                ));
            }
            if claim_lost {
                continue 'items;
            }
            break 'items;
        }
        progress(&DriveStep {
            fields: &fields,
            worktree: &item.worktree,
            branch: &item.branch,
            status: MqStatus::Folding.as_str(),
            detail: "",
        });

        // Where the branch's worktree lives — drives the cross-host tip ingest
        // inside attempt_land (empty location = local = same store as target).
        let branch_loc = thegn_core::remote::GitLoc::from_db(
            &item.worktree,
            (!item.location.is_empty()).then_some(item.location.as_str()),
        );

        // Seeded from the persisted count, so the budget survives the drain that
        // spent it. `merge retry` (or a re-enqueue) resets it to 0.
        let mut agent_runs = fresh.agent_attempts;
        'attempt: loop {
            if claim.borrow().as_ref().is_some_and(claim::RowClaim::lost) {
                out.warnings.push(format!(
                    "{}: merge claim lost; another drain recovered the row",
                    item.branch
                ));
                break;
            }
            let held = drain_attempt_is_held(&fresh.status);
            let attempt_result = {
                // The ingest ref of a cross-host attempt carries this claim's generation (THE-401b).
                let _ingest_scope = claim
                    .borrow()
                    .as_ref()
                    .map(|claim| crate::merge_remote::IngestClaimScope::enter(claim.generation()));
                let claim_live = || claim.borrow().as_ref().is_none_or(|claim| !claim.lost());
                (actions.attempt)(&item.branch, &branch_loc, held, &claim_live)
            };
            let attempt = match attempt_result {
                Ok(a) => a,
                Err(e) => {
                    if let Some(drift) = e.downcast_ref::<CandidateDrift>() {
                        let detail =
                            thegn_core::merge_identity_drift::candidate_drift_detail(&drift.reason);
                        let fields = set(db, MqStatus::AgentBlocked, None, Some(&detail));
                        stop_on_write_error!('attempt);
                        progress(&DriveStep {
                            fields: &fields,
                            worktree: &item.worktree,
                            branch: &item.branch,
                            status: MqStatus::AgentBlocked.as_str(),
                            detail: &detail,
                        });
                        out.agent_blocked.push(item.branch.clone());
                        break;
                    }
                    if let Some(unreadable) = e.downcast_ref::<CandidateUnreadable>() {
                        let detail = unreadable_detail(&unreadable.reason);
                        let fields = set(db, MqStatus::AgentBlocked, None, Some(&detail));
                        stop_on_write_error!('attempt);
                        progress(&DriveStep {
                            fields: &fields,
                            worktree: &item.worktree,
                            branch: &item.branch,
                            status: MqStatus::AgentBlocked.as_str(),
                            detail: &detail,
                        });
                        out.agent_blocked.push(item.branch.clone());
                        break;
                    }
                    let detail = format!("{e}");
                    let fields = set(db, MqStatus::NeedsHuman, None, Some(&detail));
                    stop_on_write_error!('attempt);
                    lifecycle(db, thegn_core::merge_lifecycle::LifecycleEvent::Failed);
                    progress(&DriveStep {
                        fields: &fields,
                        worktree: &item.worktree,
                        branch: &item.branch,
                        status: MqStatus::NeedsHuman.as_str(),
                        detail: &detail,
                    });
                    out.needs_human.push(item.branch.clone());
                    break;
                }
            };

            let failure = match attempt {
                AttemptOutcome::Landed {
                    commit,
                    old_oid,
                    resyncs,
                } => {
                    // Carried out to the caller so the CLI can warn about any
                    // live checkout of the target left stale by the ref move.
                    out.resyncs.extend(resyncs);
                    let fields = set_landed(db, &commit, &old_oid);
                    let pending_write_error = write_error.borrow_mut().take();
                    if let Some(error) = pending_write_error {
                        out.bookkeeping_failed.push(RefAdvancedBookkeepingFailed {
                            branch: item.branch.clone(),
                            target: target.clone(),
                            old_oid,
                            new_oid: commit,
                            error,
                        });
                        out.landed.push(item.branch.clone());
                        stop_drain.set(true);
                        break 'attempt;
                    }
                    if claim.borrow().is_some() {
                        *post_release.borrow_mut() = Some(PostRelease::Landed(commit.clone()));
                    } else {
                        for note in crate::merge_lifecycle::apply_landed_reported(
                            cfg,
                            db,
                            repo_root,
                            &item.worktree,
                            &item.branch,
                            &commit,
                        ) {
                            lifecycle_notes.borrow_mut().push(note.text().to_owned());
                        }
                    }
                    let detail = if fields.error_detail.is_some() {
                        format!(
                            "{} — {}",
                            &commit[..commit.len().min(12)],
                            integrate::UNTRUSTED_GATE_LABEL
                        )
                    } else {
                        commit[..commit.len().min(12)].to_owned()
                    };
                    *landed_step.borrow_mut() = Some((fields, detail));
                    out.landed.push(item.branch.clone());
                    break;
                }
                AttemptOutcome::UpToDate { commit } => {
                    let fields = set(db, MqStatus::Landed, Some(&commit), Some("already merged"));
                    stop_on_write_error!('attempt);
                    lifecycle(db, thegn_core::merge_lifecycle::LifecycleEvent::Landed);
                    *landed_step.borrow_mut() = Some((fields, "already merged".to_owned()));
                    out.landed.push(item.branch.clone());
                    break;
                }
                AttemptOutcome::Ready { tip } => {
                    let detail = if cfg.gate_on
                        && !cfg.gate_command.trim().is_empty()
                        && !integrate::gate_isolated(cfg.gate_sandbox)
                    {
                        format!(
                            "gated green — awaiting land\n{}",
                            integrate::UNTRUSTED_GATE_LABEL
                        )
                    } else {
                        "gated green — awaiting land".to_owned()
                    };
                    let fields = set(db, MqStatus::Ready, Some(&tip), Some(&detail));
                    stop_on_write_error!('attempt);
                    progress(&DriveStep {
                        fields: &fields,
                        worktree: &item.worktree,
                        branch: &item.branch,
                        status: MqStatus::Ready.as_str(),
                        detail: &detail,
                    });
                    out.ready.push(item.branch.clone());
                    break;
                }
                AttemptOutcome::Unreachable { detail } => {
                    // Branch host unreachable / tip couldn't be fetched in. Hold
                    // (deferred) with the reason — a transient blip is retried on
                    // the next drain; never silently drop the row.
                    let fields = set(db, MqStatus::Deferred, None, Some(&detail));
                    stop_on_write_error!('attempt);
                    lifecycle(db, thegn_core::merge_lifecycle::LifecycleEvent::Failed);
                    progress(&DriveStep {
                        fields: &fields,
                        worktree: &item.worktree,
                        branch: &item.branch,
                        status: MqStatus::Deferred.as_str(),
                        detail: &detail,
                    });
                    out.deferred.push(item.branch.clone());
                    break;
                }
                AttemptOutcome::GateError {
                    reason,
                    log,
                    phase,
                    class,
                } => {
                    // The gate could not RUN. This is a fact about the
                    // environment, not a verdict about the branch, so it must
                    // NOT become a `Failure`: handing it to the fixing agent
                    // would set a coding model loose on source code in response
                    // to `command not found`. Record it as its own state and
                    // stop; the row is retried on the next drain, by which time
                    // the environment may be fixed.
                    let detail = detail_with_log(&reason, &log);
                    let fields = set(db, MqStatus::GateError, None, Some(&detail));
                    stop_on_write_error!('attempt);
                    lifecycle(db, thegn_core::merge_lifecycle::LifecycleEvent::Failed);
                    progress(&DriveStep {
                        fields: &fields,
                        worktree: &item.worktree,
                        branch: &item.branch,
                        status: MqStatus::GateError.as_str(),
                        detail: &detail,
                    });
                    out.gate_error.push(item.branch.clone());
                    out.gate_verdicts.push(GateVerdictReport {
                        branch: item.branch.clone(),
                        verdict: "error".into(),
                        phase: phase.as_str().into(),
                        class: class.as_str().into(),
                        reason: if log.trim().is_empty() {
                            reason
                        } else {
                            format!("{reason}: {}", tail_line(&log))
                        },
                    });
                    break;
                }
                AttemptOutcome::Conflict {
                    base,
                    paths,
                    submodule_conflicts,
                    driver_refusal,
                } => {
                    if let Some(reason) = driver_refusal {
                        let paths_text = conflict_detail(&paths, &submodule_conflicts);
                        let mut fields = conflict_fields(&paths, &submodule_conflicts);
                        fields.error_detail = Some(if paths_text.is_empty() {
                            reason.clone()
                        } else {
                            format!("{reason}\n{paths_text}")
                        });
                        write_fields(db, MqStatus::NeedsHuman, &fields);
                        let pending_write_error = write_error.borrow_mut().take();
                        if let Some(error) = pending_write_error {
                            if error.contains("merge claim lost; another drain recovered the row") {
                                out.warnings.push(error);
                                break 'attempt;
                            }
                            out.persistence_errors.push(format!(
                                "{}: could not persist driver refusal: {error}",
                                item.worktree
                            ));
                            stop_drain.set(true);
                            break 'attempt;
                        }
                        lifecycle(db, thegn_core::merge_lifecycle::LifecycleEvent::Failed);
                        progress(&DriveStep {
                            fields: &fields,
                            worktree: &item.worktree,
                            branch: &item.branch,
                            status: MqStatus::NeedsHuman.as_str(),
                            detail: &reason,
                        });
                        out.needs_human.push(item.branch.clone());
                        break;
                    }
                    Failure::Conflict {
                        target_base: base,
                        paths,
                        submodule_conflicts,
                    }
                }
                AttemptOutcome::GateFailed { base, log } => {
                    out.gate_verdicts.push(GateVerdictReport {
                        branch: item.branch.clone(),
                        verdict: "failed".into(),
                        phase: "gate".into(),
                        class: "red".into(),
                        reason: if log.trim().is_empty() {
                            "gate_command failed".into()
                        } else {
                            format!("gate_command failed: {}", tail_line(&log))
                        },
                    });
                    Failure::Gate {
                        target_base: base,
                        log,
                    }
                }
            };

            // A land failure. Dispatch the agent to fix it, if we still can.
            if use_agent && agent_runs < cfg.agent_max_attempts {
                if let Some(reason) = crate::agent_run::headless_unsupported() {
                    let code =
                        thegn_core::agent_task::HeadlessCapabilityCode::UnsupportedHeadlessPlatform;
                    let detail = code.hold_detail(&reason);
                    let fields = set(db, MqStatus::AgentBlocked, None, Some(&detail));
                    stop_on_write_error!('attempt);
                    progress(&DriveStep {
                        fields: &fields,
                        worktree: &item.worktree,
                        branch: &item.branch,
                        status: MqStatus::AgentBlocked.as_str(),
                        detail: &reason,
                    });
                    out.agent_blocked.push(item.branch.clone());
                    break;
                }
                // A cancel that arrived while the fold or gate ran must not
                // start a fixing agent: hold the row without spending an
                // attempt; the top of the item loop then stops the drain.
                if crate::fold_cancel::requested() {
                    let reason = "merge drain cancelled before the fixing agent started; held, no attempt spent";
                    let fields = set(db, MqStatus::AgentBlocked, None, Some(reason));
                    stop_on_write_error!('attempt);
                    progress(&DriveStep {
                        fields: &fields,
                        worktree: &item.worktree,
                        branch: &item.branch,
                        status: MqStatus::AgentBlocked.as_str(),
                        detail: reason,
                    });
                    out.agent_blocked.push(item.branch.clone());
                    break;
                }
                // The queue stores remote worktree identifiers as opaque host
                // identities. Until a remote executor exists, never reinterpret
                // one as a target-host path for sandbox resolution or `current_dir`.
                let location = item.location.trim();
                if (!location.is_empty() && location != "local") || branch_loc.is_remote() {
                    let reason = format!(
                        "cross-host fixer unsupported: {} lives on a remote host; resolve it there or `merge retry` after moving it",
                        item.branch
                    );
                    thegn_core::msg::warn(&reason);
                    let fields = set(db, MqStatus::AgentBlocked, None, Some(&reason));
                    stop_on_write_error!('attempt);
                    progress(&DriveStep {
                        fields: &fields,
                        worktree: &item.worktree,
                        branch: &item.branch,
                        status: MqStatus::AgentBlocked.as_str(),
                        detail: &reason,
                    });
                    out.agent_blocked.push(item.branch.clone());
                    break;
                }
                // Enforce the in-force isolation floor before the handoff.
                // Gate BEFORE consuming an attempt: a fail-closed miss, or an
                // unbuildable sandbox under a demanded floor, is an INFRASTRUCTURE
                // failure — hold the entry and NEVER blame the branch.
                let dispatch = (actions.floor)(&item.worktree);
                let sandbox = match dispatch {
                    crate::agent_run::AgentDispatch::InfraHold(reason) => {
                        thegn_core::msg::warn(&reason);
                        let fields = set(db, MqStatus::AgentBlocked, None, Some(&reason));
                        stop_on_write_error!('attempt);
                        progress(&DriveStep {
                            fields: &fields,
                            worktree: &item.worktree,
                            branch: &item.branch,
                            status: MqStatus::AgentBlocked.as_str(),
                            detail: &reason,
                        });
                        // Held for a later drain; NOT a branch/gate failure.
                        out.agent_blocked.push(item.branch.clone());
                        break;
                    }
                    crate::agent_run::AgentDispatch::RunDegraded(spec, warning) => {
                        thegn_core::msg::warn(&warning);
                        spec
                    }
                    crate::agent_run::AgentDispatch::Run(spec) => spec,
                };
                // Admission can provision a sandbox or verify the checkout,
                // either of which may take long enough for Ctrl-C to arrive.
                // Recheck before reserving an attempt or launching the fixer.
                if crate::fold_cancel::requested() {
                    let reason = "merge drain cancelled before the fixing agent started; held, no attempt spent";
                    let fields = set(db, MqStatus::AgentBlocked, None, Some(reason));
                    stop_on_write_error!('attempt);
                    progress(&DriveStep {
                        fields: &fields,
                        worktree: &item.worktree,
                        branch: &item.branch,
                        status: MqStatus::AgentBlocked.as_str(),
                        detail: reason,
                    });
                    out.agent_blocked.push(item.branch.clone());
                    break;
                }
                let budget_exhausted = if let Some(claim) = claim.borrow().as_ref() {
                    if claim.lost() {
                        out.warnings.push(format!(
                            "{}: merge claim lost; another drain recovered the row",
                            item.branch
                        ));
                        break;
                    }
                    match claim.consume_attempt(db, cfg.agent_max_attempts) {
                        Ok(thegn_core::store::MergeAttemptResult::Consumed) => {
                            agent_runs += 1;
                            false
                        }
                        Ok(thegn_core::store::MergeAttemptResult::BudgetExhausted) => {
                            agent_runs = cfg.agent_max_attempts;
                            true
                        }
                        Ok(thegn_core::store::MergeAttemptResult::ClaimLost) => {
                            out.warnings.push(format!(
                                "{}: merge claim lost; another drain recovered the row",
                                item.branch
                            ));
                            break;
                        }
                        Err(error) => {
                            if error
                                .to_string()
                                .contains(thegn_core::store::MERGE_CLAIM_LOST)
                            {
                                out.warnings.push(format!(
                                    "{}: merge claim lost; another drain recovered the row",
                                    item.branch
                                ));
                                break 'attempt;
                            }
                            let detail = format!("could not reserve agent attempt: {error}");
                            out.persistence_errors
                                .push(format!("{}: {detail}", item.worktree));
                            set(db, MqStatus::GateError, None, Some(&detail));
                            stop_on_write_error!('attempt);
                            stop_drain.set(true);
                            break 'attempt;
                        }
                    }
                } else {
                    agent_runs += 1;
                    if let Err(error) = db.set_merge_agent_attempts(&item.worktree, agent_runs) {
                        let detail = format!("could not reserve agent attempt: {error}");
                        out.persistence_errors
                            .push(format!("{}: {detail}", item.worktree));
                        set(db, MqStatus::GateError, None, Some(&detail));
                        stop_on_write_error!('attempt);
                        stop_drain.set(true);
                        break 'attempt;
                    }
                    false
                };
                if !budget_exhausted {
                    let note = format!("agent fixing ({agent_runs}/{})", cfg.agent_max_attempts);
                    let fields = set(db, MqStatus::AgentRunning, None, Some(&note));
                    stop_on_write_error!('attempt);
                    progress(&DriveStep {
                        fields: &fields,
                        worktree: &item.worktree,
                        branch: &item.branch,
                        status: MqStatus::AgentRunning.as_str(),
                        detail: &note,
                    });
                    // Run to completion; the re-attempt (top of loop) is the real
                    // arbiter of whether the fix worked for agents that ran.
                    if let Some(template) = agent_cmd.as_deref() {
                        if claim.borrow().as_ref().is_some_and(claim::RowClaim::lost) {
                            out.warnings.push(format!(
                                "{}: merge claim lost; another drain recovered the row",
                                item.branch
                            ));
                            break 'attempt;
                        }
                        let candidate_before = match db.merge_candidate(&item.worktree) {
                            Ok(candidate) => candidate,
                            Err(error) => {
                                out.persistence_errors.push(format!(
                                    "{}: could not read candidate before fixer: {error}",
                                    item.worktree
                                ));
                                stop_drain.set(true);
                                break 'attempt;
                            }
                        };
                        let verdict = (actions.runner)(
                            template,
                            &item.worktree,
                            &item.branch,
                            &target,
                            &failure,
                            sandbox,
                            &|| claim.borrow().as_ref().is_none_or(|claim| !claim.lost()),
                        );
                        // A fixer stopped by a drain cancel is not a drift: it
                        // falls through to the cancel hold below, which returns
                        // the row to the queue.
                        if matches!(&verdict, crate::agent_run::AgentRunVerdict::Interrupted(_))
                            && !crate::fold_cancel::requested()
                        {
                            let detail = thegn_core::merge_identity_drift::worktree_drift_detail(
                                "fixer did not settle or its result changed after exit; re-enqueue to adopt the branch tip",
                            );
                            let fields = set(db, MqStatus::AgentBlocked, None, Some(&detail));
                            stop_on_write_error!('attempt);
                            progress(&DriveStep {
                                fields: &fields,
                                worktree: &item.worktree,
                                branch: &item.branch,
                                status: MqStatus::AgentBlocked.as_str(),
                                detail: &detail,
                            });
                            out.agent_blocked.push(item.branch.clone());
                            break 'attempt;
                        }
                        if matches!(&verdict, crate::agent_run::AgentRunVerdict::Exited(_))
                            && let Some(candidate) = candidate_before.as_ref()
                        {
                            let verified = db
                                .merge_enqueue_identity(&item.worktree)
                                .map_err(|error| error.to_string())
                                .and_then(|recorded| {
                                    recorded.ok_or_else(|| {
                                        "queued worktree identity unavailable after fixer"
                                            .to_string()
                                    })
                                })
                                .and_then(|recorded| {
                                    verify_fixer_result(
                                        repo_root,
                                        &item.worktree,
                                        &item.branch,
                                        &recorded,
                                        &candidate.candidate_oid,
                                    )
                                });
                            let result_oid = match verified {
                                Ok(result_oid) => result_oid,
                                Err(reason) => {
                                    let detail =
                                        thegn_core::merge_identity_drift::worktree_drift_detail(
                                            &format!(
                                                "fixer result rejected: {reason}; re-enqueue to adopt the branch tip"
                                            ),
                                        );
                                    let fields =
                                        set(db, MqStatus::AgentBlocked, None, Some(&detail));
                                    stop_on_write_error!('attempt);
                                    progress(&DriveStep {
                                        fields: &fields,
                                        worktree: &item.worktree,
                                        branch: &item.branch,
                                        status: MqStatus::AgentBlocked.as_str(),
                                        detail: &detail,
                                    });
                                    out.agent_blocked.push(item.branch.clone());
                                    break 'attempt;
                                }
                            };
                            // No result (the tip did not move): nothing to record.
                            let recorded = match result_oid.as_ref() {
                                None => Some(Ok(true)),
                                Some(result_oid) => claim.borrow().as_ref().map(|row_claim| {
                                    row_claim.record_candidate(db, candidate, result_oid)
                                }),
                            };
                            match recorded {
                                Some(Ok(true)) => {}
                                Some(Ok(false)) | Some(Err(_))
                                    if claim
                                        .borrow()
                                        .as_ref()
                                        .is_some_and(claim::RowClaim::lost) =>
                                {
                                    out.warnings.push(format!(
                                        "{}: merge claim lost; another drain recovered the row",
                                        item.branch
                                    ));
                                    break 'attempt;
                                }
                                Some(Ok(false)) => {
                                    let detail =
                                        thegn_core::merge_identity_drift::worktree_drift_detail(
                                            "candidate changed before the verified fixer result could be recorded",
                                        );
                                    let fields =
                                        set(db, MqStatus::AgentBlocked, None, Some(&detail));
                                    stop_on_write_error!('attempt);
                                    progress(&DriveStep {
                                        fields: &fields,
                                        worktree: &item.worktree,
                                        branch: &item.branch,
                                        status: MqStatus::AgentBlocked.as_str(),
                                        detail: &detail,
                                    });
                                    out.agent_blocked.push(item.branch.clone());
                                    break 'attempt;
                                }
                                Some(Err(error)) => {
                                    out.persistence_errors.push(format!(
                                        "{}: could not record verified fixer result: {error}",
                                        item.worktree
                                    ));
                                    stop_drain.set(true);
                                    break 'attempt;
                                }
                                None => {
                                    out.warnings.push(format!(
                                        "{}: merge claim unavailable while recording fixer result",
                                        item.branch
                                    ));
                                    break 'attempt;
                                }
                            }
                        }
                        if crate::fold_cancel::requested() {
                            let detail = "merge drain cancelled after stopping the fixer";
                            set(db, MqStatus::Queued, None, Some(detail));
                            stop_on_write_error!('attempt);
                            out.warnings.push(format!("{}: {detail}", item.branch));
                            break 'attempt;
                        }
                        if let Some(reason) = verdict.not_started() {
                            let mut refund_failed = false;
                            if let Some(row_claim) = claim.borrow().as_ref() {
                                match row_claim.refund_attempt(db) {
                                    Ok(true) => {}
                                    Ok(false) => {
                                        out.warnings.push(format!(
                                            "{}: merge claim lost; another drain recovered the row",
                                            item.branch
                                        ));
                                        break 'attempt;
                                    }
                                    Err(error)
                                        if error
                                            .to_string()
                                            .contains(thegn_core::store::MERGE_CLAIM_LOST) =>
                                    {
                                        out.warnings.push(format!(
                                            "{}: merge claim lost; another drain recovered the row",
                                            item.branch
                                        ));
                                        break 'attempt;
                                    }
                                    Err(error) => {
                                        refund_failed = true;
                                        out.persistence_errors.push(format!(
                                            "{}: could not refund agent attempt: {error}",
                                            item.worktree
                                        ));
                                    }
                                }
                            } else {
                                let refunded_runs = agent_runs.saturating_sub(1);
                                if let Err(error) =
                                    db.set_merge_agent_attempts(&item.worktree, refunded_runs)
                                {
                                    out.persistence_errors.push(format!(
                                        "{}: could not refund agent attempt: {error}",
                                        item.worktree
                                    ));
                                    refund_failed = true;
                                }
                            }
                            let detail = agent_not_started_detail(reason, refund_failed);
                            thegn_core::msg::warn(&detail);
                            let fields = set(db, MqStatus::AgentBlocked, None, Some(&detail));
                            stop_on_write_error!('attempt);
                            progress(&DriveStep {
                                fields: &fields,
                                worktree: &item.worktree,
                                branch: &item.branch,
                                status: MqStatus::AgentBlocked.as_str(),
                                detail: &detail,
                            });
                            out.agent_blocked.push(item.branch.clone());
                            break;
                        }
                    }
                    continue;
                }
            }

            // Out of attempts (or agent handoff disabled) — record the terminal
            // state. A branch we tried to fix and couldn't is `needs_human`;
            // one we never tried keeps the classic deferred/gate_failed status.
            match failure {
                Failure::Conflict {
                    target_base: _,
                    paths,
                    submodule_conflicts,
                } => {
                    let detail = conflict_detail(&paths, &submodule_conflicts);
                    let status = if agent_runs > 0 {
                        MqStatus::NeedsHuman
                    } else {
                        MqStatus::Deferred
                    };
                    let fields = conflict_fields(&paths, &submodule_conflicts);
                    write_fields(db, status, &fields);
                    let pending_write_error = write_error.borrow_mut().take();
                    if let Some(error) = pending_write_error {
                        if error.contains("merge claim lost; another drain recovered the row") {
                            out.warnings.push(error);
                            break 'attempt;
                        }
                        let detail = format!("could not persist conflict outcome: {error}");
                        out.persistence_errors
                            .push(format!("{}: {detail}", item.worktree));
                        set(db, MqStatus::GateError, None, Some(&detail));
                        stop_on_write_error!('attempt);
                        stop_drain.set(true);
                        break 'attempt;
                    }
                    progress(&DriveStep {
                        fields: &fields,
                        worktree: &item.worktree,
                        branch: &item.branch,
                        status: status.as_str(),
                        detail: &detail,
                    });
                    if agent_runs > 0 {
                        out.needs_human.push(item.branch.clone());
                    } else {
                        out.deferred.push(item.branch.clone());
                    }
                }
                Failure::Gate { log, .. } => {
                    let status = if agent_runs > 0 {
                        MqStatus::NeedsHuman
                    } else {
                        MqStatus::GateFailed
                    };
                    // Persist the actual gate output, not a fixed two-word
                    // string: "breaks build" told the user nothing about WHY,
                    // and the log was otherwise discarded entirely.
                    let headline = if integrate::gate_isolated(cfg.gate_sandbox) {
                        "breaks build".to_owned()
                    } else {
                        format!("breaks build — {}", integrate::UNTRUSTED_GATE_LABEL)
                    };
                    let detail = detail_with_log(&headline, &log);
                    let fields = set(db, status, None, Some(&detail));
                    stop_on_write_error!('attempt);
                    let progress_detail = if integrate::gate_isolated(cfg.gate_sandbox) {
                        tail_line(&log)
                    } else {
                        format!("{} — {}", tail_line(&log), integrate::UNTRUSTED_GATE_LABEL)
                    };
                    progress(&DriveStep {
                        fields: &fields,
                        worktree: &item.worktree,
                        branch: &item.branch,
                        status: status.as_str(),
                        detail: &progress_detail,
                    });
                    if agent_runs > 0 {
                        out.needs_human.push(item.branch.clone());
                    } else {
                        out.deferred.push(item.branch.clone());
                    }
                }
            }
            lifecycle(db, thegn_core::merge_lifecycle::LifecycleEvent::Failed);
            break;
        }
        if let Some(claim) = claim.borrow_mut().take() {
            let claim_lost = claim.lost();
            match claim.finish(db) {
                Ok(()) => match post_release.borrow_mut().take() {
                    Some(PostRelease::Apply(event)) => {
                        for note in crate::merge_lifecycle::apply_reported(
                            cfg,
                            db,
                            repo_root,
                            &item.worktree,
                            &item.branch,
                            event,
                        ) {
                            lifecycle_notes.borrow_mut().push(note.text().to_owned());
                        }
                    }
                    Some(PostRelease::Landed(commit)) => {
                        for note in crate::merge_lifecycle::apply_landed_reported(
                            cfg,
                            db,
                            repo_root,
                            &item.worktree,
                            &item.branch,
                            &commit,
                        ) {
                            lifecycle_notes.borrow_mut().push(note.text().to_owned());
                        }
                    }
                    None => {}
                },
                Err(error) if !claim_lost => out.warnings.push(format!(
                    "{}: could not settle and release merge claim: {error}",
                    item.branch
                )),
                Err(_) => {
                    if !out.warnings.iter().any(|warning| {
                        warning.starts_with(&item.branch)
                            && warning.contains("merge claim lost; another drain recovered the row")
                    }) {
                        out.warnings.push(format!(
                            "{}: merge claim lost; another drain recovered the row",
                            item.branch
                        ));
                    }
                }
            }
        }
        out.warnings.extend(lifecycle_notes.into_inner());
        if let Some((fields, detail)) = landed_step.into_inner() {
            progress(&DriveStep {
                fields: &fields,
                worktree: &item.worktree,
                branch: &item.branch,
                status: MqStatus::Landed.as_str(),
                detail: &detail,
            });
        }
        if stop_drain.get() {
            break 'items;
        }
    }
    out
}

/// Build the prompt for a failure and run the configured agent in the branch's
/// worktree. The prompt template comes from `[merge_queue.prompts]`, defaulting
/// to thegn's built-in instructions for the kind; both the template engine and
/// the process mechanics are shared with every other queue that dispatches an
/// agent (`thegn_core::agent_task` + `crate::agent_run`).
///
/// Unconditional: `agent_run::run` carries its own Windows stub, so this must
/// not be cfg-gated — gating it left `drive_queue`'s dispatch arm calling a
/// function that did not exist on the Windows target.
fn agent_not_started_detail(reason: &str, refund_failed: bool) -> String {
    if thegn_core::merge_identity_drift::drift_reason(reason).is_some() {
        return if refund_failed {
            format!("{reason}; attempt refund failed")
        } else {
            reason.to_owned()
        };
    }
    if refund_failed {
        format!("agent did not start: {reason}; held (attempt refund failed)")
    } else {
        format!("agent did not start: {reason}; held, no attempt spent")
    }
}

struct FixerCheckoutSnapshot {
    branch: String,
    branch_ref: String,
    oid: String,
}

fn run_agent(
    cfg: &MergeQueueConfig,
    command_template: &str,
    worktree: &str,
    target: &str,
    failure: &Failure,
    sandbox: Option<thegn_core::sandbox::SandboxSpec>,
    snapshot: FixerCheckoutSnapshot,
) -> crate::agent_run::AgentRunVerdict {
    let Some((kind, vars, mut prompt)) = compose(cfg, worktree, &snapshot.branch, target, failure)
    else {
        return crate::agent_run::AgentRunVerdict::NotStarted(
            "could not compose the fixer prompt".into(),
        );
    };
    prompt.push_str(&format!(
        "\n\nThe claimed checkout snapshot is {} at {}. Keep working in that checkout and branch; \
         the queue verifies the result before it can be folded.\n",
        snapshot.branch_ref, snapshot.oid
    ));
    run_with_drain_cancellation(|cancel| {
        crate::agent_run::run_outcome_cancellable(
            &crate::agent_run::AgentTaskRun {
                kind,
                worktree,
                prompt: &prompt,
                command_template,
                vars: &vars,
                timeout_secs: cfg.agent_timeout_secs,
                sandbox,
                credential_free: true,
            },
            cancel,
        )
    })
}

fn run_with_drain_cancellation<T: Send>(run: impl FnOnce(&AtomicBool) -> T + Send) -> T {
    let cancel = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let cancel_ref = &cancel;
        let worker = scope.spawn(move || run(cancel_ref));
        while !worker.is_finished() {
            if crate::fold_cancel::requested() {
                cancel.store(true, std::sync::atomic::Ordering::Release);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        worker
            .join()
            .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
    })
}

/// Map a `Failure` to its task kind, template variables, and rendered prompt.
///
/// Split out of `run_agent` so the merge queue's own prompt path stays
/// unit-testable now that rendering itself lives in `thegn_core::agent_task` —
/// what needs covering here is the *mapping* (a conflict fills `{paths}`, a red
/// gate fills `{log}`), not the substitution.
fn compose(
    cfg: &MergeQueueConfig,
    worktree: &str,
    branch: &str,
    target: &str,
    failure: &Failure,
) -> Option<(
    thegn_core::agent_task::TaskKind,
    thegn_core::agent_task::TaskVars,
    String,
)> {
    use thegn_core::agent_task::{TaskKind, TaskVars, format_paths, render_kind_prompt};

    let (kind, vars) = match failure {
        Failure::Conflict {
            target_base,
            paths,
            submodule_conflicts,
        } => (
            TaskKind::MergeConflict,
            TaskVars::new()
                .set("target_base", target_base.as_str())
                .set("paths", format_paths(paths))
                .set(
                    "submodule_conflicts",
                    thegn_core::agent_task::format_submodule_conflicts(submodule_conflicts),
                ),
        ),
        Failure::Gate { target_base, log } => (
            TaskKind::GateFailure,
            TaskVars::new()
                .set("target_base", target_base.as_str())
                .set("log", log_tail(log)),
        ),
    };
    let vars = vars
        .set("branch", branch)
        .set("target", target)
        .set("worktree", worktree);

    match render_kind_prompt(kind, cfg.prompts.resolve(kind), &vars) {
        Ok(prompt) => Some((kind, vars, prompt)),
        Err(e) => {
            // `config validate` catches this ahead of time; if a bad template
            // still reaches here, say so rather than sending the agent garbage.
            tracing::warn!(
                target: "thegn::merge",
                kind = %kind,
                error = %e,
                "merge queue: prompt template is invalid; not dispatching"
            );
            None
        }
    }
}

/// A queue row's `error_detail`: a short headline plus the tail of the gate log.
///
/// The log used to be discarded at this boundary — the row kept only the fixed
/// string "breaks build", so neither `merge list` nor the panel could ever say
/// what actually went wrong. Bounded so a runaway gate can't bloat the row.
fn detail_with_log(headline: &str, log: &str) -> String {
    let log = log.trim();
    if log.is_empty() {
        return headline.to_string();
    }
    let mut cut = log.len().saturating_sub(MAX_LOG_LINE_BYTES);
    while cut < log.len() && !log.is_char_boundary(cut) {
        cut += 1;
    }
    let body = if cut > 0 { &log[cut..] } else { log };
    format!("{headline}\n{body}")
}

const MAX_LOG_LINE_BYTES: usize = 2000;

const PROMPT_LOG_OMISSION_MARKER: &str = "... earlier gate output omitted ...\n";

/// The bounded gate-log tail for the agent prompt, limited to the renderer's
/// `{log}` input budget and retaining more than the final summary line.
fn log_tail(log: &str) -> String {
    let max_bytes = thegn_core::agent_task::input_max_bytes(
        thegn_core::agent_task::TaskKind::GateFailure,
        "log",
    );
    let log = log.trim_end().replace('\0', "\\0");
    if log.trim().is_empty() {
        return tail_line(&log);
    }
    if log.len() <= max_bytes {
        return log;
    }
    let tail_budget = max_bytes - PROMPT_LOG_OMISSION_MARKER.len();
    let mut cut = log.len() - tail_budget;
    while !log.is_char_boundary(cut) {
        cut += 1;
    }
    format!("{PROMPT_LOG_OMISSION_MARKER}{}", &log[cut..])
}

/// The last non-empty line of a log (for a one-line status detail), falling back
/// to a headline when the command produced no output at all — a bare `exit 1`
/// gate would otherwise render as "needs a human — " with nothing after it.
fn tail_line(log: &str) -> String {
    let line = log
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("breaks build (gate exited non-zero, no output)");
    thegn_core::agent_task::bound_text(line, MAX_LOG_LINE_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refund_failure_detail_does_not_claim_the_attempt_was_refunded() {
        assert_eq!(
            agent_not_started_detail("spawn denied", true),
            "agent did not start: spawn denied; held (attempt refund failed)"
        );
        assert_eq!(
            agent_not_started_detail("spawn denied", false),
            "agent did not start: spawn denied; held, no attempt spent"
        );
    }

    #[test]
    fn fixer_registration_ignores_a_newline_forged_record() {
        let oid = "a".repeat(40);
        let listing = format!(
            "worktree /r\0HEAD {oid}\0branch refs/heads/main\0\0\
             worktree /tmp/a\nworktree /tmp/target\0HEAD {oid}\0detached\0\0"
        );
        assert_eq!(
            listing_registers(&listing, Path::new("/tmp/target")),
            Ok(false)
        );
        assert_eq!(
            listing_registers(&listing, Path::new("/tmp/a\nworktree /tmp/target")),
            Ok(true)
        );
    }

    #[test]
    fn fixer_registration_refuses_a_malformed_listing() {
        let error = listing_registers(
            "worktree /r\0HEAD 0000000000000000000000000000000000000000\0detached\0",
            Path::new("/r"),
        )
        .unwrap_err();
        assert!(error.contains("malformed"));
    }

    fn uncontained_config() -> Config {
        Config {
            sandbox: thegn_core::config::SandboxConfig {
                isolation_floor: Some(thegn_core::config::IsolationFloor::Off),
                // Uncontained fixture: a `sealed` profile refuses a host run.
                profile: thegn_core::config::SandboxProfile::Hardened,
                ..thegn_core::config::SandboxConfig::default()
            },
            ..Config::default()
        }
    }

    #[test]
    fn candidate_drift_table() {
        let candidate = MergeCandidate {
            branch_ref: "refs/heads/feat".into(),
            candidate_oid: "a".repeat(40),
        };
        let moved = "b".repeat(40);
        let cases = [
            (None, Some(moved.as_str()), None),
            (
                Some(&candidate),
                Some(candidate.candidate_oid.as_str()),
                None,
            ),
            (
                Some(&candidate),
                Some(moved.as_str()),
                Some("branch moved since enqueue (expected aaaaaaaaaaaa, found bbbbbbbbbbbb)"),
            ),
            (Some(&candidate), None, Some("branch deleted since enqueue")),
        ];
        for (candidate, live, expected) in cases {
            assert_eq!(candidate_drift(candidate, live).err().as_deref(), expected);
        }
    }

    #[test]
    fn enqueue_identity_drift_table() {
        let recorded = MergeEnqueueIdentity {
            common_dir: "/private/repo/.git".into(),
            admin_dir: "/private/repo/.git/worktrees/feature".into(),
            common_dir_identity: "repo-id".into(),
            admin_dir_identity: "admin-id".into(),
            worktree_root_identity: "root-id".into(),
        };
        let same = recorded.clone();
        let other_repo = MergeEnqueueIdentity {
            common_dir: "/private/other/.git".into(),
            admin_dir: "/private/other/.git/worktrees/feature".into(),
            ..recorded.clone()
        };
        let new_registration = MergeEnqueueIdentity {
            admin_dir: "/private/repo/.git/worktrees/feature-2".into(),
            ..recorded.clone()
        };
        let replaced_repo = MergeEnqueueIdentity {
            common_dir_identity: "replacement-repo-id".into(),
            ..recorded.clone()
        };
        let replaced_admin = MergeEnqueueIdentity {
            admin_dir_identity: "replacement-admin-id".into(),
            ..recorded.clone()
        };
        let replaced_root = MergeEnqueueIdentity {
            worktree_root_identity: "replacement-root-id".into(),
            ..recorded.clone()
        };
        let cases = [
            (
                Err("gone"),
                Ok("/private/repo/.git"),
                Some("worktree identity unavailable: gone"),
            ),
            (
                Ok(&same),
                Err("missing"),
                Some("drain repository identity unavailable: missing"),
            ),
            (
                Ok(&same),
                Ok("/private/other/.git"),
                Some("queued for a different repository than this drain"),
            ),
            (
                Ok(&other_repo),
                Ok("/private/repo/.git"),
                Some("worktree now belongs to a different repository than at enqueue"),
            ),
            (
                Ok(&new_registration),
                Ok("/private/repo/.git"),
                Some("worktree registration changed since enqueue (removed and re-created?)"),
            ),
            (
                Ok(&replaced_repo),
                Ok("/private/repo/.git"),
                Some(
                    "repository, worktree registration, or checkout instance changed since enqueue",
                ),
            ),
            (
                Ok(&replaced_admin),
                Ok("/private/repo/.git"),
                Some(
                    "repository, worktree registration, or checkout instance changed since enqueue",
                ),
            ),
            (
                Ok(&replaced_root),
                Ok("/private/repo/.git"),
                Some(
                    "repository, worktree registration, or checkout instance changed since enqueue",
                ),
            ),
            (Ok(&same), Ok("/private/repo/.git"), None),
        ];
        for (live, drain, expected) in cases {
            assert_eq!(
                enqueue_identity_drift(&recorded, live, drain)
                    .err()
                    .as_deref(),
                expected
            );
        }
    }

    #[test]
    fn candidate_drift_held_fast_forward_requires_reenqueue() {
        let candidate = MergeCandidate {
            branch_ref: "refs/heads/feat".into(),
            candidate_oid: "a".repeat(40),
        };
        let repaired = "b".repeat(40);
        assert!(
            candidate_drift(Some(&candidate), Some(&repaired))
                .unwrap_err()
                .contains("branch moved since enqueue")
        );
    }

    // Substitution and template rendering themselves are covered in
    // `thegn_core::agent_task`; what these cover is the merge queue's own
    // mapping from a `Failure` onto a task kind and its variables.

    #[test]
    fn conflict_prompt_lists_paths_and_rules() {
        let cfg = MergeQueueConfig::default();
        let (kind, vars, p) = compose(
            &cfg,
            "/w/x",
            "feat-x",
            "main",
            &Failure::Conflict {
                target_base: "0123456789abcdef".into(),
                paths: vec!["src/a.rs".into(), "src/b.rs".into()],
                submodule_conflicts: Vec::new(),
            },
        )
        .expect("built-in template renders");
        assert_eq!(kind, thegn_core::agent_task::TaskKind::MergeConflict);
        assert_eq!(vars.get("worktree"), Some("/w/x"));
        assert_eq!(vars.get("target_base"), Some("0123456789abcdef"));
        assert!(p.contains("feat-x") && p.contains("main"));
        assert!(p.contains("src/a.rs") && p.contains("src/b.rs"));
        assert!(p.contains("Do NOT push"));
        assert!(p.contains("Rebase"));
    }

    #[test]
    fn gate_prompt_includes_log_tail_and_rules() {
        let cfg = MergeQueueConfig::default();
        let (kind, _, p) = compose(
            &cfg,
            "/w/x",
            "feat-x",
            "main",
            &Failure::Gate {
                target_base: "0123456789abcdef".into(),
                log: "error: boom\n".into(),
            },
        )
        .expect("built-in template renders");
        assert_eq!(kind, thegn_core::agent_task::TaskKind::GateFailure);
        assert!(p.contains("0123456789abcdef"));
        assert!(p.contains("fails the test gate"));
        assert!(p.contains("boom"));
        assert!(p.contains("Do NOT push"));
    }

    #[test]
    fn a_configured_prompt_template_replaces_the_builtin() {
        let mut cfg = MergeQueueConfig::default();
        cfg.prompts.conflict = "fix {branch} vs {target}, see:\n{paths}".into();
        let (_, _, p) = compose(
            &cfg,
            "/w/x",
            "feat-x",
            "main",
            &Failure::Conflict {
                target_base: "0123456789abcdef".into(),
                paths: vec!["src/a.rs".into()],
                submodule_conflicts: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(p, "fix feat-x vs main, see:\n  - src/a.rs\n");
        // The built-in rules are gone precisely because the user replaced them.
        assert!(!p.contains("Do NOT push"));
    }

    #[test]
    fn conflict_prompt_receives_typed_submodule_details() {
        let mut cfg = MergeQueueConfig::default();
        cfg.prompts.conflict = "{submodule_conflicts}".into();
        let (_, vars, prompt) = compose(
            &cfg,
            "/w/x",
            "feat-x",
            "main",
            &Failure::Conflict {
                target_base: "0123456789abcdef".into(),
                paths: vec!["vendor/lib".into()],
                submodule_conflicts: vec![thegn_core::submodule::SubmoduleConflict {
                    path: "vendor/lib".into(),
                    ours_sha: "abc1234".into(),
                    theirs_sha: "def5678".into(),
                }],
            },
        )
        .unwrap();
        let expected = "submodule pointer conflict: vendor/lib (abc1234 vs def5678)";
        assert_eq!(vars.get("submodule_conflicts"), Some(expected));
        assert_eq!(prompt, expected);
    }

    #[test]
    fn an_unset_prompt_template_falls_back_to_the_builtin() {
        let mut cfg = MergeQueueConfig::default();
        // Whitespace-only counts as unset, so blanking a key in config.toml
        // restores the default rather than sending an empty prompt.
        cfg.prompts.gate_failure = "   \n ".into();
        let (_, _, p) = compose(
            &cfg,
            "/w/x",
            "b",
            "main",
            &Failure::Gate {
                target_base: "0123456789abcdef".into(),
                log: "boom".into(),
            },
        )
        .unwrap();
        assert!(p.contains("Do NOT push"));
    }

    #[test]
    fn a_broken_prompt_template_refuses_to_dispatch() {
        let mut cfg = MergeQueueConfig::default();
        cfg.prompts.conflict = "fix {branchh}".into();
        assert!(
            compose(
                &cfg,
                "/w/x",
                "b",
                "main",
                &Failure::Conflict {
                    target_base: "0123456789abcdef".into(),
                    paths: Vec::new(),
                    submodule_conflicts: Vec::new(),
                }
            )
            .is_none(),
            "a typo'd placeholder must not reach the agent as a blank"
        );
    }

    #[test]
    fn tail_line_picks_last_nonempty() {
        assert_eq!(tail_line("a\nb\n\n"), "b");
        // A gate that fails silently (a bare `exit 1`) still needs SOMETHING to
        // show, or the status line reads "needs a human — " and stops.
        assert!(tail_line("").contains("no output"));
        assert!(tail_line("   \n\n").contains("no output"));
    }

    #[test]
    fn gate_prompt_bounds_a_huge_single_line() {
        let log = "x".repeat(300_000);
        let cfg = MergeQueueConfig::default();
        let (kind, _, prompt) = compose(
            &cfg,
            "/work/feature",
            "feature",
            "main",
            &Failure::Gate {
                target_base: "0123456789abcdef".into(),
                log,
            },
        )
        .unwrap();
        assert_eq!(kind, thegn_core::agent_task::TaskKind::GateFailure);
        assert!(prompt.len() <= thegn_core::agent_task::MAX_RENDERED_PROMPT_BYTES);
        assert!(prompt.contains("earlier gate output omitted"));
    }

    #[test]
    fn gate_prompt_carries_the_log_tail_not_only_its_last_line() {
        let cfg = MergeQueueConfig::default();
        let log = "error[E0308]: mismatched types\n --> src/lib.rs:3:5\n\nerror: aborting due to 1 previous error\n";
        let (_, vars, prompt) = compose(
            &cfg,
            "/work/feature",
            "feature",
            "main",
            &Failure::Gate {
                target_base: "0123456789abcdef".into(),
                log: log.into(),
            },
        )
        .unwrap();
        assert_eq!(vars.get("log"), Some(log.trim_end()));
        assert!(prompt.contains("mismatched types"));
        assert!(prompt.contains("src/lib.rs:3:5"));
        assert!(prompt.contains("aborting due to 1 previous error"));
    }

    #[test]
    fn gate_prompt_keeps_a_long_utf8_suffix_contiguous_within_the_log_budget() {
        let mut cfg = MergeQueueConfig::default();
        cfg.prompts.gate_failure = "{log}".into();
        let diagnostic = "diagnostic-about-8k-from-end\n";
        let suffix = format!("{diagnostic}{}last line", "界".repeat(2_700));
        let log = format!("{}{}", "earlier output\n".repeat(2_000), suffix);

        let (_, vars, prompt) = compose(
            &cfg,
            "/work/feature",
            "feature",
            "main",
            &Failure::Gate {
                target_base: "0123456789abcdef".into(),
                log,
            },
        )
        .unwrap();

        assert!(
            vars.get("log").unwrap().len()
                <= thegn_core::agent_task::input_max_bytes(
                    thegn_core::agent_task::TaskKind::GateFailure,
                    "log",
                )
        );
        assert!(prompt.contains(&suffix));
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "test fixture command")]
    fn gate_prompt_escapes_nul_and_can_be_passed_to_a_subprocess() {
        let mut cfg = MergeQueueConfig::default();
        cfg.prompts.gate_failure = "{log}".into();
        let (_, vars, prompt) = compose(
            &cfg,
            "/work/feature",
            "feature",
            "main",
            &Failure::Gate {
                target_base: "0123456789abcdef".into(),
                log: "binary\0output\ncompilation failed\n".into(),
            },
        )
        .unwrap();

        assert_eq!(vars.get("log"), Some("binary\\0output\ncompilation failed"));
        assert!(prompt.contains("compilation failed"));
        assert!(!prompt.contains('\0'));
        let child = util::git_cmd(Path::new("."))
            .args(["hash-object", "--stdin"])
            .env("THEGN_TASK_PROMPT", &prompt)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(child.status.success());
    }

    #[test]
    fn log_tail_keeps_the_end_of_a_long_multibyte_log() {
        let log_budget = thegn_core::agent_task::input_max_bytes(
            thegn_core::agent_task::TaskKind::GateFailure,
            "log",
        );
        let log = format!("{}\nlast: 界", "界".repeat(log_budget));
        let tail = log_tail(&log);
        assert!(tail.starts_with("... earlier gate output omitted ...\n"));
        assert!(tail.ends_with("last: 界"));
        assert!(tail.len() <= log_budget);
        assert!(log_tail("  \n").contains("no output"));
    }

    #[test]
    fn conflict_prompt_caps_many_paths() {
        let paths: Vec<String> = (0..10_000).map(|i| format!("path-{i}")).collect();
        let cfg = MergeQueueConfig::default();
        let (kind, vars, prompt) = compose(
            &cfg,
            "/work/feature",
            "feature",
            "main",
            &Failure::Conflict {
                target_base: "0123456789abcdef".into(),
                paths,
                submodule_conflicts: vec![],
            },
        )
        .unwrap();
        assert_eq!(kind, thegn_core::agent_task::TaskKind::MergeConflict);
        assert!(vars.get("paths").unwrap().contains("more path(s) omitted"));
        assert!(prompt.len() <= thegn_core::agent_task::MAX_RENDERED_PROMPT_BYTES);
    }

    #[test]
    fn detail_with_log_keeps_the_headline_and_bounds_the_log() {
        // No log: headline alone, no stray separator.
        assert_eq!(detail_with_log("breaks build", ""), "breaks build");
        assert_eq!(detail_with_log("breaks build", "   \n "), "breaks build");
        // With a log: headline first (that is what one-line renderers show),
        // the log after.
        let d = detail_with_log("breaks build", "line1\nline2");
        assert_eq!(d.lines().next(), Some("breaks build"));
        assert!(d.contains("line2"));
        // Bounded, and still valid UTF-8 at the cut.
        let huge = "é".repeat(4000);
        let d = detail_with_log("boom", &huge);
        assert!(d.len() < 2200, "len {}", d.len());
        assert_eq!(d.lines().next(), Some("boom"));
    }

    // ── End-to-end drive with a fake headless agent (real git) ────────────────
    #[cfg(unix)]
    mod e2e {
        use super::*;
        use std::path::{Path, PathBuf};

        /// Own every fixture path and keep environment restoration alive until
        /// synchronous driver/agent work completes, including assertion failure.
        struct Fixture {
            _env: crate::testenv::EnvVarGuard,
            _root: tempfile::TempDir,
        }

        impl Fixture {
            fn new(tag: &str) -> (Self, PathBuf, PathBuf) {
                let private = tempfile::Builder::new()
                    .prefix(&format!("tg-drive-{tag}-"))
                    .tempdir_in(std::fs::canonicalize(std::env::temp_dir()).unwrap())
                    .unwrap();
                let base = private.path();
                for name in [
                    "config", "state", "cache", "thegn", "tmp", "appdata", "template", "repo",
                ] {
                    std::fs::create_dir(base.join(name)).unwrap();
                }
                let config = base.join("config");
                let state = base.join("state");
                let cache = base.join("cache");
                let thegn = base.join("thegn");
                let temporary = base.join("tmp");
                let appdata = base.join("appdata");
                let template = base.join("template");
                let global = base.join("gitconfig");
                std::fs::write(&global, "").unwrap();
                // Keep the authored fixture scripts but do not source the user's
                // login startup files. The product's shell dispatch is unchanged.
                let shell = base.join("fixture-shell");
                crate::platform::publish_private_executable(
                    &base.join("fixture-shell.staged"),
                    &shell,
                    b"#!/bin/sh\n[ \"$#\" -eq 2 ] || exit 97\ncase \"$1\" in -lc|-c) ;; *) exit 97 ;; esac\nexec /bin/sh -c \"$2\"\n",
                ).unwrap();
                let env = crate::testenv::EnvVarGuard::set_and_unset(
                    &[
                        ("XDG_CONFIG_HOME", config.to_str().unwrap()),
                        ("XDG_STATE_HOME", state.to_str().unwrap()),
                        ("XDG_CACHE_HOME", cache.to_str().unwrap()),
                        ("THEGN_DIR", thegn.to_str().unwrap()),
                        ("THEGN_PROFILE", ""),
                        ("TMPDIR", temporary.to_str().unwrap()),
                        ("TMP", temporary.to_str().unwrap()),
                        ("TEMP", temporary.to_str().unwrap()),
                        ("APPDATA", appdata.to_str().unwrap()),
                        ("LOCALAPPDATA", appdata.to_str().unwrap()),
                        ("GIT_CONFIG_GLOBAL", global.to_str().unwrap()),
                        ("GIT_CONFIG_NOSYSTEM", "1"),
                        ("GIT_CONFIG_COUNT", "0"),
                        ("GIT_CONFIG_PARAMETERS", ""),
                        ("GIT_TEMPLATE_DIR", template.to_str().unwrap()),
                        ("SHELL", shell.to_str().unwrap()),
                        ("ENV", ""),
                        ("BASH_ENV", ""),
                    ],
                    &[crate::gate_sandbox::REQUIRE_SEALED_ENV],
                );
                // CanonicalHistory uses its own on-disk connection, not the
                // driver's in-memory queue cache. Bootstrap it in this fixture.
                drop(Db::open().expect("initialize private canonical-history registry"));
                let repo = base.join("repo");
                let feature = base.join("feature");
                (
                    Self {
                        _env: env,
                        _root: private,
                    },
                    repo,
                    feature,
                )
            }
        }

        #[expect(clippy::disallowed_methods)]
        fn git(dir: &Path, args: &[&str]) {
            let ok = util::git_cmd(dir)
                .args(args)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            assert!(ok, "git {} failed in {}", args.join(" "), dir.display());
        }
        #[expect(clippy::disallowed_methods)]
        fn out(dir: &Path, args: &[&str]) -> String {
            String::from_utf8_lossy(&util::git_cmd(dir).args(args).output().unwrap().stdout)
                .trim()
                .to_string()
        }

        /// A repo on `main` with a linked worktree holding branch `feat` whose one
        /// commit conflicts with `main` on `base.txt`. Retain the owner through use.
        fn conflicting_repo(tag: &str) -> (Fixture, PathBuf, PathBuf) {
            let (fixture, root, feat_wt) = Fixture::new(tag);
            git(&root, &["init", "-q", "-b", "main"]);
            git(&root, &["config", "user.name", "t"]);
            git(&root, &["config", "user.email", "t@e"]);
            git(&root, &["config", "commit.gpgsign", "false"]);
            std::fs::write(root.join("base.txt"), "base\n").unwrap();
            git(&root, &["add", "-A"]);
            git(&root, &["commit", "-q", "-m", "c0"]);
            // feat in a linked worktree, diverging base.txt.
            git(
                &root,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "feat",
                    feat_wt.to_str().unwrap(),
                    "main",
                ],
            );
            std::fs::write(feat_wt.join("base.txt"), "feat\n").unwrap();
            git(&feat_wt, &["add", "-A"]);
            git(&feat_wt, &["commit", "-q", "-m", "feat edits base"]);
            // main diverges the same file → feat now conflicts with main.
            std::fs::write(root.join("base.txt"), "mainline\n").unwrap();
            git(&root, &["add", "-A"]);
            git(&root, &["commit", "-q", "-m", "main edits base"]);
            (fixture, root, feat_wt)
        }

        #[test]
        fn fixer_checkout_verification_rejects_identity_drift() {
            let (_fixture, root, feat_wt) = conflicting_repo("identity-check");
            let feat_oid = out(&feat_wt, &["rev-parse", "HEAD"]);
            verify_fixer_checkout(&root, feat_wt.to_str().unwrap(), "feat", Some(&feat_oid))
                .unwrap();
            assert_eq!(
                verify_fixer_checkout_for_dispatch(&root, feat_wt.to_str().unwrap(), "feat", None)
                    .unwrap_err(),
                "queued candidate OID unavailable"
            );

            let main_oid = out(&root, &["rev-parse", "HEAD"]);
            assert!(
                verify_fixer_checkout(&root, feat_wt.to_str().unwrap(), "feat", Some(&main_oid))
                    .is_err()
            );

            git(&feat_wt, &["switch", "-q", "-c", "other"]);
            assert!(verify_fixer_checkout(&root, feat_wt.to_str().unwrap(), "feat", None).is_err());
            git(&feat_wt, &["switch", "-q", "feat"]);
            git(&feat_wt, &["checkout", "-q", "--detach"]);
            assert!(verify_fixer_checkout(&root, feat_wt.to_str().unwrap(), "feat", None).is_err());

            let alias = feat_wt.with_file_name("feature-alias");
            std::os::unix::fs::symlink(&feat_wt, &alias).unwrap();
            assert!(verify_fixer_checkout(&root, alias.to_str().unwrap(), "feat", None).is_err());
        }

        #[test]
        fn fixer_registration_accepts_a_registered_newline_worktree() {
            let (_fixture, root, _feat_wt) = conflicting_repo("nl-reg");
            let nl = root.parent().unwrap().join("nl\nwt");
            git(
                &root,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "nlb",
                    nl.to_str().unwrap(),
                    "main",
                ],
            );
            verify_fixer_checkout(&root, nl.to_str().unwrap(), "nlb", None).unwrap();
        }

        #[test]
        fn fixer_checkout_accepts_a_worktree_dir_with_a_trailing_space() {
            let (_fixture, root, _feat_wt) = conflicting_repo("sp-reg");
            let sp = root.parent().unwrap().join("wt ");
            git(
                &root,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "spb",
                    sp.to_str().unwrap(),
                    "main",
                ],
            );
            verify_fixer_checkout(&root, sp.to_str().unwrap(), "spb", None).unwrap();
        }

        #[test]
        fn switched_queued_worktree_holds_without_dispatch_or_attempt_spend() {
            let (_fixture, root, feat_wt) = conflicting_repo("identity-hold");
            let sentinel = root.join("wrong-checkout-was-written");
            let db = Db::open_memory().unwrap();
            db.put_worktree(
                "feat",
                root.to_str().unwrap(),
                feat_wt.to_str().unwrap(),
                "feat",
                None,
                None,
            )
            .unwrap();
            let queued = item(&db, &feat_wt);
            git(&feat_wt, &["switch", "-q", "-c", "other"]);

            let outcome = drive_queue(
                &cfg(&format!("touch {} && {FIXER}", sentinel.display()), 2),
                &Config::default(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );

            assert_eq!(outcome.agent_blocked, ["feat"]);
            assert!(
                !sentinel.exists(),
                "identity drift must not launch the fixer"
            );
            assert_eq!(db.list_merge_queue().unwrap()[0].agent_attempts, 0);
        }

        #[test]
        fn drift_tail_detached_head_on_the_queued_tip_holds_without_dispatch() {
            let (_fixture, root, feat_wt) = conflicting_repo("detached-identity-hold");
            let sentinel = root.join("detached-checkout-was-written");
            let db = Db::open_memory().unwrap();
            db.put_worktree(
                "feat",
                root.to_str().unwrap(),
                feat_wt.to_str().unwrap(),
                "feat",
                None,
                None,
            )
            .unwrap();
            let queued = bound_item(&db, &feat_wt);
            let before_main = out(&root, &["rev-parse", "main"]);
            git(&feat_wt, &["checkout", "-q", "--detach"]);

            let outcome = drive_queue(
                &cfg(&format!("touch {} && {FIXER}", sentinel.display()), 2),
                &Config::default(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );

            assert_eq!(outcome.agent_blocked, ["feat"]);
            assert!(
                !sentinel.exists(),
                "detached HEAD must not launch the fixer"
            );
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.agent_attempts, 0);
            assert!(row.error_detail.is_some_and(|detail| !detail.is_empty()));
            assert_eq!(out(&root, &["rev-parse", "main"]), before_main);
        }

        #[test]
        fn same_path_same_tip_recreated_worktree_holds_without_dispatch() {
            let (_fixture, root, feat_wt) = conflicting_repo("recreated-identity-hold");
            let sentinel = root.join("recreated-checkout-was-written");
            let db = Db::open_memory().unwrap();
            db.put_worktree(
                "feat",
                root.to_str().unwrap(),
                feat_wt.to_str().unwrap(),
                "feat",
                None,
                None,
            )
            .unwrap();
            let queued = bound_item(&db, &feat_wt);
            let before_main = out(&root, &["rev-parse", "main"]);
            git(
                &root,
                &["worktree", "remove", "--force", feat_wt.to_str().unwrap()],
            );
            git(
                &root,
                &[
                    "worktree",
                    "add",
                    "--force",
                    "-q",
                    feat_wt.to_str().unwrap(),
                    "refs/heads/feat",
                ],
            );

            let outcome = drive_queue(
                &cfg(&format!("touch {} && {FIXER}", sentinel.display()), 2),
                &Config::default(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );

            assert_eq!(outcome.agent_blocked, ["feat"]);
            assert!(
                !sentinel.exists(),
                "recreated worktree must not launch the fixer"
            );
            assert_eq!(db.list_merge_queue().unwrap()[0].agent_attempts, 0);
            assert_eq!(out(&root, &["rev-parse", "main"]), before_main);
        }

        #[test]
        fn unsupported_platform_holds_before_merge_agent_attempt_or_spawn() {
            let code = thegn_core::agent_task::HeadlessCapabilityCode::UnsupportedHeadlessPlatform;
            for task_kind in ["merge conflict", "gate failure"] {
                let runner_calls = std::rc::Rc::new(std::cell::Cell::new(0));
                let runner_calls_hook = runner_calls.clone();
                super::typed_read_tests::set_fixer_dispatch_test_hook(move || {
                    runner_calls_hook.set(runner_calls_hook.get() + 1);
                });
                let (_fixture, root, feat_wt) = if task_kind == "merge conflict" {
                    conflicting_repo("unsupported-agent-conflict")
                } else {
                    clean_repo("unsupported-agent-gate")
                };
                let sentinel = root.join("unsupported-agent-was-run");
                let db = Db::open_memory().unwrap();
                let queued = item(&db, &feat_wt);
                let mut queue_cfg = cfg(&format!("touch {} && {FIXER}", sentinel.display()), 2);
                if task_kind == "gate failure" {
                    queue_cfg.gate_command = "false".into();
                }
                let mut progress_statuses = Vec::new();
                let unsupported = crate::agent_run::force_headless_unsupported();
                let outcome = drive_queue(
                    &queue_cfg,
                    &Config::default(),
                    &root,
                    &db,
                    vec![queued],
                    |step| progress_statuses.push(step.status.to_owned()),
                );
                drop(unsupported);

                assert_eq!(outcome.agent_blocked, ["feat"], "{task_kind}");
                if task_kind == "gate failure" {
                    assert!(
                        outcome
                            .gate_verdicts
                            .iter()
                            .any(|verdict| verdict.verdict == "failed"),
                        "the gate-failure case must reach the fixer handoff"
                    );
                }
                assert!(!sentinel.exists(), "{task_kind} runner was invoked");
                assert_eq!(
                    runner_calls.get(),
                    0,
                    "{task_kind} reached the runner boundary"
                );
                assert!(
                    !progress_statuses.contains(&MqStatus::AgentRunning.as_str().to_owned()),
                    "{task_kind} progress reported agent_running: {progress_statuses:?}"
                );
                let row = db.list_merge_queue().unwrap().remove(0);
                assert_eq!(row.status, MqStatus::AgentBlocked.as_str(), "{task_kind}");
                assert_eq!(row.agent_attempts, 0, "{task_kind}");
                assert!(
                    row.headless_hold_reason()
                        .is_some_and(|reason| reason.contains("THE-235")),
                    "{task_kind} keeps a human-readable reason"
                );
                assert_eq!(
                    row.headless_hold_code(),
                    Some(code),
                    "{task_kind} persisted typed hold"
                );
                let read_model = serde_json::to_value(&row).unwrap();
                assert_eq!(
                    read_model["headless_hold_code"], "unsupported_headless_platform",
                    "{task_kind} read model exposes the typed hold"
                );
            }
        }

        #[test]
        fn missing_queued_branch_is_held_not_a_branch_failure() {
            let (_fixture, root, feat_wt) = conflicting_repo("missing-branch");
            let db = Db::open_memory().unwrap();
            let queued = item(&db, &feat_wt);
            git(&root, &["update-ref", "-d", "refs/heads/feat"]);

            let outcome = drive_queue(
                &cfg(FIXER, 2),
                &Config::default(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );

            // Every row now carries its candidate pin (THE-230-S2), so a
            // deleted branch is a candidate drift: held before any fold or
            // gate, never a branch failure and never an attempt.
            assert_eq!(outcome.agent_blocked, ["feat"]);
            assert!(outcome.gate_verdicts.is_empty());
            assert!(outcome.needs_human.is_empty());
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.agent_attempts, 0);
            let detail = row.error_detail.unwrap();
            assert!(detail.contains("branch deleted since enqueue"), "{detail}");
        }

        /// A cleanly foldable linked branch, used to reach commit signing
        /// without first taking the conflict/agent path.
        fn clean_repo(tag: &str) -> (Fixture, PathBuf, PathBuf) {
            let (fixture, root, feat_wt) = Fixture::new(tag);
            git(&root, &["init", "-q", "-b", "main"]);
            git(&root, &["config", "user.name", "t"]);
            git(&root, &["config", "user.email", "t@e"]);
            git(&root, &["config", "commit.gpgsign", "false"]);
            std::fs::write(root.join("base.txt"), "base\n").unwrap();
            git(&root, &["add", "-A"]);
            git(&root, &["commit", "-q", "-m", "c0"]);
            git(
                &root,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "feat",
                    feat_wt.to_str().unwrap(),
                    "main",
                ],
            );
            std::fs::write(feat_wt.join("feat.txt"), "feat\n").unwrap();
            git(&feat_wt, &["add", "-A"]);
            git(&feat_wt, &["commit", "-q", "-m", "feat"]);
            (fixture, root, feat_wt)
        }

        fn cfg(agent_command: &str, max: u32) -> MergeQueueConfig {
            MergeQueueConfig {
                target_branch: "main".into(),
                gate_on: true,
                gate_sandbox: thegn_core::config::GateSandbox::Off,
                // The fixtures drive a host fixer under `uncontained_config()`; a
                // contained agent needs a container runtime these tests do not have.
                agent_sandbox: false,
                gate_command: "true".into(),
                agent_command: agent_command.into(),
                agent_max_attempts: max,
                agent_timeout_secs: 60,
                // Isolate the driver mechanics from the sidebar lifecycle: with the
                // shipped default (organize_folders + on_landed = "expire") a land
                // would refile the test worktree. That path is covered by the
                // merge_lifecycle tests and the smoke drain, not here.
                organize_folders: false,
                ..MergeQueueConfig::default()
            }
        }

        #[test]
        fn landed_step_is_emitted_after_the_claim_is_released() {
            let (_fixture, root, feat_wt) = clean_repo("landed-after-release");
            let db = Db::open_memory().unwrap();
            db.put_worktree(
                "feat",
                root.to_str().unwrap(),
                feat_wt.to_str().unwrap(),
                "feat",
                None,
                None,
            )
            .unwrap();
            let queued = item(&db, &feat_wt);
            let wt = queued.worktree.clone();
            // Ordering recorder: the claim phase observed at each step.
            let mut seen: Vec<(String, Option<String>)> = Vec::new();
            let outcome = drive_queue(
                &cfg("", 0),
                &Config::default(),
                &root,
                &db,
                vec![queued],
                |step: &DriveStep| {
                    let phase = db.observe_merge_claim(&wt).unwrap().map(|v| v.phase);
                    seen.push((step.status.to_owned(), phase));
                },
            );
            assert_eq!(outcome.landed, ["feat"]);
            let landed = seen
                .iter()
                .find(|(status, _)| status == "landed")
                .expect("a landed step is emitted");
            assert_eq!(
                landed.1.as_deref(),
                Some("unclaimed"),
                "Landed must be reported only after claim.finish: {seen:?}"
            );
        }

        #[test]
        fn agent_resolves_conflict_and_branch_lands() {
            let (_fixture, root, feat_wt) = conflicting_repo("resolve");
            let before = out(&root, &["rev-parse", "main"]);
            let prompt_file = feat_wt.join("conflict-task.txt");
            let gate_log = root.join("conflict-gate-runs.txt");
            let outside = root.join("outside-write");
            if !thegn_core::testenv::require_or_skip(
                "bwrap with user namespaces",
                thegn_core::sandbox_userns::status()
                    == thegn_core::sandbox_userns::UsernsStatus::Available,
            ) {
                return;
            }
            let full = Config {
                sandbox: thegn_core::config::SandboxConfig {
                    enabled: true,
                    backend: thegn_core::config::SandboxBackend::Bwrap,
                    backend_chain: vec!["bwrap".into()],
                    profile: thegn_core::config::SandboxProfile::Hardened,
                    ..Default::default()
                },
                ..Config::default()
            };
            // Resolve the conflict, commit in the branch worktree, and probe a
            // sibling path that is outside the agent's sandbox mounts.
            let agent = format!(
                "printf '%s' \"$THEGN_TASK_PROMPT\" > {} && \
                 git reset --hard main -q && echo feat > repair.txt && \
                 git add -A && git commit -q -m resolved && \
                 {{ if printf pwned > {} 2>/dev/null; then \
                      echo outside-write:succeeded; else echo outside-write:denied; fi; }}",
                util::sh_quote(&prompt_file.to_string_lossy()),
                util::sh_quote(&outside.to_string_lossy()),
            );
            let db = Db::open_memory().unwrap();
            let queued = item(&db, &feat_wt);
            let mut mq = cfg(&agent, 2);
            mq.agent_sandbox = true;
            mq.gate_on = true;
            mq.gate_command = format!(
                "printf 'gated\\n' >> {}; test -f repair.txt",
                util::sh_quote(&gate_log.to_string_lossy())
            );
            let out_ = drive_queue(&mq, &full, &root, &db, vec![queued], |_| {});
            assert_eq!(
                out_.landed,
                ["feat"],
                "branch should land after the agent fix"
            );
            assert!(out_.needs_human.is_empty());
            assert_ne!(out(&root, &["rev-parse", "main"]), before, "main advanced");
            let prompt = std::fs::read_to_string(prompt_file).unwrap();
            assert!(prompt.contains("branch `feat`"), "{prompt}");
            assert!(prompt.contains("onto `main`"), "{prompt}");
            assert!(
                prompt.contains(&before),
                "target base {before} missing: {prompt}"
            );
            assert!(prompt.contains("base.txt"), "{prompt}");
            assert!(!outside.exists(), "sandbox allowed an outside write");
            assert_eq!(std::fs::read_to_string(gate_log).unwrap(), "gated\n");
            assert_eq!(db.list_merge_queue().unwrap()[0].agent_attempts, 1);
            assert_eq!(out(&feat_wt, &["log", "-1", "--format=%s"]), "resolved");
            assert_eq!(
                std::fs::read_to_string(root.join("repair.txt")).unwrap(),
                "feat\n"
            );
        }

        #[test]
        fn gate_failure_handoff_includes_log_and_regates_after_agent() {
            let (_fixture, root, feat_wt) = conflicting_repo("gate-handoff");
            let prompt_file = root.join("gate-task.txt");
            let gate_log = root.join("gate-runs.txt");
            let agent_runs = root.join("agent-runs.txt");
            let agent = format!(
                "printf '%s' \"$THEGN_TASK_PROMPT\" > {}; \
                 n=$(cat {} 2>/dev/null || echo 0); n=$((n + 1)); printf '%s' \"$n\" > {}; \
                 if [ \"$n\" -eq 1 ]; then \
                   git reset --hard main -q && echo resolved > resolved.txt && \
                   git add -A && git commit -q -m resolved; \
                 else \
                   printf '%s' \"$THEGN_TASK_PROMPT\" | grep -Fq GATE-LOG-SENTINEL && \
                   echo repair > gate-repair.txt && git add gate-repair.txt && \
                   git commit -q -m gate-repair; \
                 fi",
                util::sh_quote(&prompt_file.to_string_lossy()),
                util::sh_quote(&agent_runs.to_string_lossy()),
                util::sh_quote(&agent_runs.to_string_lossy()),
            );
            let gate_command = format!(
                "printf 'run\\n' >> {0}; \
                 if [ -f gate-repair.txt ]; then exit 0; fi; \
                 printf 'GATE-LOG-SENTINEL\\n'; exit 1",
                util::sh_quote(&gate_log.to_string_lossy())
            );
            let before = out(&root, &["rev-parse", "main"]);
            let mut mq = cfg(&agent, 2);
            mq.gate_on = true;
            mq.gate_command = gate_command;
            mq.prompts.gate_failure = "Fix {branch} for {target} at {target_base}: {log}".into();

            let db = Db::open_memory().unwrap();
            let outcome = drive_queue(
                &mq,
                &uncontained_config(),
                &root,
                &db,
                vec![item(&db, &feat_wt)],
                |_| {},
            );

            assert_eq!(outcome.landed, ["feat"], "{outcome:?}");
            let prompt = std::fs::read_to_string(prompt_file).unwrap();
            assert!(prompt.contains("Fix feat for main"), "{prompt}");
            assert!(
                prompt.contains(&before),
                "target base {before} missing: {prompt}"
            );
            assert!(prompt.contains("GATE-LOG-SENTINEL"), "{prompt}");
            assert_eq!(std::fs::read_to_string(gate_log).unwrap(), "run\nrun\n");
            assert_eq!(std::fs::read_to_string(agent_runs).unwrap(), "2");
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.agent_attempts, 2);
            assert_eq!(row.status, MqStatus::Landed.as_str());
            assert!(root.join("gate-repair.txt").is_file());
        }

        #[test]
        fn missing_fixer_command_holds_without_spending_an_attempt() {
            let (_fixture, root, feat_wt) = conflicting_repo("missing-fixer");
            let db = Db::open_memory().unwrap();
            let queued = item(&db, &feat_wt);
            let outcome = drive_queue(
                &cfg("thegn-no-such-agent-b62", 2),
                &uncontained_config(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );

            assert_eq!(outcome.agent_blocked, ["feat"]);
            assert!(outcome.needs_human.is_empty());
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.agent_attempts, 0);
            assert_eq!(row.status, MqStatus::AgentBlocked.as_str());
            assert!(row.error_detail.unwrap().contains("did not start"));
        }

        #[test]
        fn agent_that_cannot_fix_marks_needs_human() {
            let (_fixture, root, feat_wt) = conflicting_repo("giveup");
            let before = out(&root, &["rev-parse", "main"]);
            // A no-op "agent" never resolves the conflict.
            let db = Db::open_memory().unwrap();
            let queued = item(&db, &feat_wt);
            let out_ = drive_queue(
                &cfg("true", 1),
                &uncontained_config(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );
            assert_eq!(out_.needs_human, ["feat"]);
            assert!(out_.landed.is_empty());
            assert_eq!(out(&root, &["rev-parse", "main"]), before, "main held");
        }

        #[test]
        fn give_up_after_bounded_retries_marks_needs_human() {
            let (_fixture, root, feat_wt) = conflicting_repo("giveup-bounded");
            let before = out(&root, &["rev-parse", "main"]);
            let attempts_file = root.join("agent-runs.txt");
            let agent = format!(
                "printf 'run\\n' >> {} && true",
                util::sh_quote(&attempts_file.to_string_lossy())
            );
            let db = Db::open_memory().unwrap();
            let outcome = drive_queue(
                &cfg(&agent, 2),
                &uncontained_config(),
                &root,
                &db,
                vec![item(&db, &feat_wt)],
                |_| {},
            );

            assert_eq!(outcome.needs_human, ["feat"]);
            assert!(outcome.landed.is_empty());
            assert_eq!(out(&root, &["rev-parse", "main"]), before, "main held");
            assert_eq!(
                std::fs::read_to_string(attempts_file).unwrap(),
                "run\nrun\n"
            );
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.status, MqStatus::NeedsHuman.as_str());
            assert_eq!(row.agent_attempts, 2);
        }

        #[test]
        fn signing_infrastructure_failure_never_blames_branch_or_wakes_agent() {
            let (_fixture, root, feat_wt) = clean_repo("sign-infra");
            let before_main = out(&root, &["rev-parse", "main"]);
            let before_feat = out(&root, &["rev-parse", "feat"]);
            git(&root, &["config", "gpg.program", "false"]);
            let sentinel = root.join("agent-must-not-run");
            let mut mq = cfg(&format!("touch {}", sentinel.display()), 1);
            mq.sign_commits = true;
            let db = Db::open_memory().unwrap();
            let queued = item(&db, &feat_wt);
            let mut statuses = Vec::new();
            let outcome = drive_queue(&mq, &Config::default(), &root, &db, vec![queued], |step| {
                statuses.push(step.status.to_string())
            });
            assert_eq!(outcome.gate_error, ["feat"]);
            assert!(outcome.needs_human.is_empty(), "{outcome:?}");
            assert!(!sentinel.exists(), "signing failure woke the fixing agent");
            assert!(statuses.iter().any(|status| status == "gate_error"));
            assert!(!statuses.iter().any(|status| status == "needs_human"));
            assert_eq!(out(&root, &["rev-parse", "main"]), before_main);
            assert_eq!(out(&root, &["rev-parse", "feat"]), before_feat);
        }

        #[test]
        fn drain_holds_a_clean_branch_when_gate_is_disabled() {
            let (_fixture, root, feat_wt) = clean_repo("gate-disabled");
            let before_main = out(&root, &["rev-parse", "main"]);
            let db = Db::open_memory().unwrap();
            let queued = item(&db, &feat_wt);
            let mut mq = cfg("", 1);
            mq.gate_on = false;
            mq.gate_command.clear();

            let outcome = drive_queue(&mq, &Config::default(), &root, &db, vec![queued], |_| {});

            assert_eq!(outcome.gate_error, ["feat"]);
            assert_eq!(out(&root, &["rev-parse", "main"]), before_main);
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.status, "gate_error");
            assert!(
                row.error_detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("trusted attestation"))
            );
        }

        #[test]
        fn drain_holds_a_clean_branch_when_gate_fails() {
            let (_fixture, root, feat_wt) = clean_repo("gate-failed");
            let before_main = out(&root, &["rev-parse", "main"]);
            let db = Db::open_memory().unwrap();
            let queued = item(&db, &feat_wt);
            let mut mq = cfg("", 1);
            mq.gate_command = "false".into();

            let outcome = drive_queue(&mq, &Config::default(), &root, &db, vec![queued], |_| {});

            assert!(outcome.landed.is_empty());
            assert_eq!(outcome.gate_verdicts[0].verdict, "failed");
            assert_eq!(out(&root, &["rev-parse", "main"]), before_main);
            assert_eq!(db.list_merge_queue().unwrap()[0].status, "gate_failed");
        }

        /// The fixing script, as a `sh` one-liner. Ends in `&& true` so the
        /// unknown-provider fallback (`<command> {prompt}`) can append the
        /// prompt harmlessly — `true` ignores its arguments.
        const FIXER: &str = "git reset --hard main -q && echo feat > feat.txt && \
                             git add -A && git commit -q -m resolved && true";

        fn item(db: &Db, feat_wt: &std::path::Path) -> QueueItem {
            bound_item(db, feat_wt)
        }

        fn bound_item(db: &Db, feat_wt: &Path) -> QueueItem {
            let worktree = feat_wt.to_string_lossy().into_owned();
            db.enqueue_merge_candidate_with_identity(
                &worktree,
                "feat",
                "main",
                &MergeCandidate {
                    branch_ref: "refs/heads/feat".into(),
                    candidate_oid: out(feat_wt, &["rev-parse", "HEAD"]),
                },
                &crate::merge_ops::local_enqueue_identity(feat_wt).unwrap(),
            )
            .unwrap();
            QueueItem {
                worktree,
                branch: "feat".into(),
                location: String::new(),
            }
        }

        fn identity_item(db: &Db, feat_wt: &Path) -> QueueItem {
            let worktree = feat_wt.to_string_lossy().into_owned();
            db.enqueue_merge_candidate_with_identity(
                &worktree,
                "feat",
                "main",
                &MergeCandidate {
                    branch_ref: "refs/heads/feat".into(),
                    candidate_oid: out(feat_wt, &["rev-parse", "HEAD"]),
                },
                &crate::merge_ops::local_enqueue_identity(feat_wt).unwrap(),
            )
            .unwrap();
            QueueItem {
                worktree,
                branch: "feat".into(),
                location: String::new(),
            }
        }

        #[test]
        fn enqueue_identity_recreated_in_other_repo_holds_without_fold_or_agent() {
            let (_fixture, root, feat_wt) = clean_repo("enqueue-identity-recreated");
            let main_before = out(&root, &["rev-parse", "main"]);
            let db = Db::open_memory().unwrap();
            db.put_worktree(
                "feat",
                root.to_str().unwrap(),
                feat_wt.to_str().unwrap(),
                "feat",
                None,
                None,
            )
            .unwrap();
            let queued = identity_item(&db, &feat_wt);
            git(
                &root,
                &["worktree", "remove", "--force", feat_wt.to_str().unwrap()],
            );

            let other = root.parent().unwrap().join("other");
            std::fs::create_dir_all(&other).unwrap();
            git(&other, &["init", "-q", "-b", "main"]);
            git(&other, &["config", "user.name", "t"]);
            git(&other, &["config", "user.email", "t@e"]);
            git(&other, &["config", "commit.gpgsign", "false"]);
            std::fs::write(other.join("base.txt"), "other base\n").unwrap();
            git(&other, &["add", "-A"]);
            git(&other, &["commit", "-q", "-m", "other base"]);
            git(
                &other,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "feat",
                    feat_wt.to_str().unwrap(),
                    "main",
                ],
            );

            let sentinel = root.join("fixer-ran");
            let outcome = drive_queue(
                &cfg(&format!("touch {}", sentinel.display()), 2),
                &Config::default(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );
            assert!(outcome.landed.is_empty());
            assert_eq!(outcome.agent_blocked, ["feat"]);
            assert_eq!(out(&root, &["rev-parse", "main"]), main_before);
            assert!(!sentinel.exists());
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.status, "agent_blocked");
            assert_eq!(row.agent_attempts, 0);
            let detail = row.error_detail.unwrap();
            assert!(detail.contains("identity drift"), "{detail}");
            assert!(detail.contains("different repository"), "{detail}");
        }

        #[test]
        fn enqueue_identity_deleted_worktree_holds_without_fold() {
            let (_fixture, root, feat_wt) = clean_repo("enqueue-identity-deleted");
            let main_before = out(&root, &["rev-parse", "main"]);
            let db = Db::open_memory().unwrap();
            db.put_worktree(
                "feat",
                root.to_str().unwrap(),
                feat_wt.to_str().unwrap(),
                "feat",
                None,
                None,
            )
            .unwrap();
            let queued = identity_item(&db, &feat_wt);
            git(
                &root,
                &["worktree", "remove", "--force", feat_wt.to_str().unwrap()],
            );

            let sentinel = root.join("fixer-ran");
            let outcome = drive_queue(
                &cfg(&format!("touch {}", sentinel.display()), 2),
                &Config::default(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );
            assert!(outcome.landed.is_empty());
            assert_eq!(outcome.agent_blocked, ["feat"]);
            assert_eq!(out(&root, &["rev-parse", "main"]), main_before);
            assert!(!sentinel.exists());
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.status, "agent_blocked");
            assert_eq!(row.agent_attempts, 0);
            let detail = row.error_detail.unwrap();
            assert!(detail.contains("identity drift"), "{detail}");
            assert!(detail.contains("worktree identity unavailable"), "{detail}");
        }

        #[test]
        fn enqueue_identity_unchanged_row_lands() {
            let (_fixture, root, feat_wt) = clean_repo("enqueue-identity-unchanged");
            let db = Db::open_memory().unwrap();
            db.put_worktree(
                "feat",
                root.to_str().unwrap(),
                feat_wt.to_str().unwrap(),
                "feat",
                None,
                None,
            )
            .unwrap();
            let queued = identity_item(&db, &feat_wt);
            let outcome = drive_queue(
                &cfg("", 2),
                &Config::default(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );
            assert_eq!(outcome.landed, ["feat"]);
        }

        #[test]
        fn same_path_same_tip_replacement_after_fixer_exit_is_held() {
            let (_fixture, root, feat_wt) = conflicting_repo("post-fixer-replacement");
            let db = Db::open_memory().unwrap();
            let queued = bound_item(&db, &feat_wt);
            let tip = out(&feat_wt, &["rev-parse", "HEAD"]);
            let moved = root.parent().unwrap().join("feat-former-instance");
            let sentinel = root.join("fixer-ran");
            let root_for_hook = root.clone();
            let worktree_for_hook = feat_wt.clone();
            let moved_for_hook = moved.clone();
            super::typed_read_tests::set_fixer_exit_test_hook(move || {
                git(
                    &root_for_hook,
                    &[
                        "worktree",
                        "move",
                        worktree_for_hook.to_str().unwrap(),
                        moved_for_hook.to_str().unwrap(),
                    ],
                );
                git(
                    &root_for_hook,
                    &[
                        "worktree",
                        "add",
                        "--force",
                        "-q",
                        worktree_for_hook.to_str().unwrap(),
                        // A branch name checks the branch out; a full ref would detach.
                        "feat",
                    ],
                );
            });

            let outcome = drive_queue(
                &cfg(&format!("touch {}", sentinel.display()), 2),
                &uncontained_config(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );

            assert_eq!(outcome.agent_blocked, ["feat"]);
            assert!(sentinel.exists());
            assert_eq!(out(&feat_wt, &["rev-parse", "HEAD"]), tip);
            assert_eq!(
                out(&feat_wt, &["symbolic-ref", "-q", "HEAD"]),
                "refs/heads/feat"
            );
            assert_eq!(out(&feat_wt, &["status", "--porcelain"]), "");
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.status, "agent_blocked");
            assert_eq!(row.agent_attempts, 1);
            assert_eq!(
                db.merge_candidate(&row.worktree)
                    .unwrap()
                    .unwrap()
                    .candidate_oid,
                tip
            );
        }

        #[test]
        fn external_fast_forward_after_noop_fixer_keeps_old_pin_and_target() {
            let (_fixture, root, feat_wt) = conflicting_repo("post-fixer-external-ff");
            let db = Db::open_memory().unwrap();
            let queued = bound_item(&db, &feat_wt);
            let original_tip = out(&feat_wt, &["rev-parse", "refs/heads/feat"]);
            let target_before = out(&root, &["rev-parse", "main"]);
            let worktree = feat_wt.clone();
            super::typed_read_tests::set_fixer_exit_test_hook(move || {
                git(
                    &worktree,
                    &[
                        "-c",
                        "commit.gpgsign=false",
                        "commit",
                        "-q",
                        "--allow-empty",
                        "-m",
                        "external advance",
                    ],
                );
            });

            let outcome = drive_queue(
                &cfg("true", 2),
                &uncontained_config(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );

            assert_eq!(outcome.agent_blocked, ["feat"]);
            assert!(outcome.landed.is_empty());
            assert_eq!(out(&root, &["rev-parse", "main"]), target_before);
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.agent_attempts, 1);
            assert_eq!(
                db.merge_candidate(&row.worktree)
                    .unwrap()
                    .unwrap()
                    .candidate_oid,
                original_tip
            );
        }

        #[test]
        fn enqueue_identity_legacy_bound_row_holds_without_fold_or_agent() {
            let (_fixture, root, feat_wt) = clean_repo("legacy-identity");
            let main_before = out(&root, &["rev-parse", "main"]);
            let db = Db::open_memory().unwrap();
            db.put_worktree(
                "feat",
                root.to_str().unwrap(),
                feat_wt.to_str().unwrap(),
                "feat",
                None,
                None,
            )
            .unwrap();
            let worktree = feat_wt.to_string_lossy().into_owned();
            db.enqueue_merge_candidate(
                &worktree,
                "feat",
                "main",
                &MergeCandidate {
                    branch_ref: "refs/heads/feat".into(),
                    candidate_oid: out(&feat_wt, &["rev-parse", "HEAD"]),
                },
            )
            .unwrap();
            let queued = QueueItem {
                worktree: worktree.clone(),
                branch: "feat".into(),
                location: String::new(),
            };
            let sentinel = root.join("legacy-fixer-ran");
            let outcome = drive_queue(
                &cfg(&format!("touch {}", sentinel.display()), 2),
                &Config::default(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );

            assert_eq!(outcome.agent_blocked, ["feat"]);
            assert!(outcome.landed.is_empty());
            assert_eq!(out(&root, &["rev-parse", "main"]), main_before);
            assert!(!sentinel.exists());
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.status, "agent_blocked");
            assert_eq!(row.agent_attempts, 0);
            let detail = row.error_detail.unwrap();
            assert!(detail.contains("identity drift"), "{detail}");
            assert!(detail.contains("older thegn"), "{detail}");
            assert!(detail.contains("re-enqueue"), "{detail}");
        }

        #[test]
        fn enqueue_identity_legacy_row_reenqueue_adopts_and_lands() {
            let (_fixture, root, feat_wt) = clean_repo("legacy-identity-reenqueue");
            let db = Db::open_memory().unwrap();
            db.put_worktree(
                "feat",
                root.to_str().unwrap(),
                feat_wt.to_str().unwrap(),
                "feat",
                None,
                None,
            )
            .unwrap();
            let worktree = feat_wt.to_string_lossy().into_owned();
            db.enqueue_merge_candidate(
                &worktree,
                "feat",
                "main",
                &MergeCandidate {
                    branch_ref: "refs/heads/feat".into(),
                    candidate_oid: out(&feat_wt, &["rev-parse", "HEAD"]),
                },
            )
            .unwrap();
            let queued = QueueItem {
                worktree: worktree.clone(),
                branch: "feat".into(),
                location: String::new(),
            };
            let first = drive_queue(
                &cfg("true", 2),
                &Config::default(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );
            assert_eq!(first.agent_blocked, ["feat"]);
            assert!(first.landed.is_empty());

            crate::merge_ops::enqueue_bound_local(&db, &worktree, "feat", "main").unwrap();
            assert!(db.merge_enqueue_identity(&worktree).unwrap().is_some());
            let outcome = drive_queue(
                &cfg("", 2),
                &Config::default(),
                &root,
                &db,
                vec![QueueItem {
                    worktree,
                    branch: "feat".into(),
                    location: String::new(),
                }],
                |_| {},
            );
            assert_eq!(outcome.landed, ["feat"]);
        }

        #[test]
        fn candidate_drift_force_update_holds_without_fold_or_agent() {
            for force_back in [false, true] {
                let tag = if force_back { "force-back" } else { "advance" };
                let (_fixture, root, feat_wt) = conflicting_repo(tag);
                let main_before = out(&root, &["rev-parse", "main"]);
                let db = Db::open_memory().unwrap();
                let queued = bound_item(&db, &feat_wt);
                if force_back {
                    git(&feat_wt, &["reset", "--hard", "HEAD~1"]);
                } else {
                    std::fs::write(feat_wt.join("extra.txt"), "advanced\n").unwrap();
                    git(&feat_wt, &["add", "-A"]);
                    git(
                        &feat_wt,
                        &[
                            "-c",
                            "commit.gpgsign=false",
                            "commit",
                            "-q",
                            "-m",
                            "advanced",
                        ],
                    );
                }
                let sentinel = root.join("fixer-ran");
                let outcome = drive_queue(
                    &cfg(&format!("touch {} && {FIXER}", sentinel.display()), 2),
                    &Config::default(),
                    &root,
                    &db,
                    vec![queued],
                    |_| {},
                );
                assert_eq!(out(&root, &["rev-parse", "main"]), main_before);
                assert_eq!(outcome.agent_blocked, ["feat"]);
                assert!(outcome.landed.is_empty());
                assert!(!sentinel.exists());
                let row = db.list_merge_queue().unwrap().remove(0);
                assert_eq!(row.status, "agent_blocked");
                assert_eq!(row.agent_attempts, 0);
                let detail = row.error_detail.unwrap();
                assert!(detail.contains("identity drift"), "{detail}");
                assert!(detail.contains("re-enqueue"), "{detail}");
            }
        }

        #[test]
        fn candidate_drift_deleted_branch_holds() {
            let (_fixture, root, feat_wt) = conflicting_repo("deleted-branch");
            let main_before = out(&root, &["rev-parse", "main"]);
            let db = Db::open_memory().unwrap();
            db.put_worktree(
                "feat",
                root.to_str().unwrap(),
                feat_wt.to_str().unwrap(),
                "feat",
                None,
                None,
            )
            .unwrap();
            let queued = bound_item(&db, &feat_wt);
            git(&feat_wt, &["checkout", "-q", "--detach"]);
            git(&root, &["branch", "-D", "feat"]);
            let sentinel = root.join("fixer-ran");
            let outcome = drive_queue(
                &cfg(&format!("touch {} && {FIXER}", sentinel.display()), 2),
                &Config::default(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );
            assert_eq!(out(&root, &["rev-parse", "main"]), main_before);
            assert_eq!(outcome.agent_blocked, ["feat"]);
            assert!(outcome.landed.is_empty());
            assert!(!sentinel.exists());
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.status, "agent_blocked");
            assert_eq!(row.agent_attempts, 0);
            assert!(row.error_detail.unwrap().contains("identity drift"));
        }

        #[test]
        fn symlink_retarget_to_another_worktree_of_the_repo_holds() {
            let (_fixture, root, feat_wt) = conflicting_repo("symlink-same-repo");
            let main_before = out(&root, &["rev-parse", "main"]);
            let db = Db::open_memory().unwrap();
            db.put_worktree(
                "feat",
                root.to_str().unwrap(),
                feat_wt.to_str().unwrap(),
                "feat",
                None,
                None,
            )
            .unwrap();
            let queued = bound_item(&db, &feat_wt);
            let other = root.parent().unwrap().join("other");
            git(
                &root,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "other",
                    other.to_str().unwrap(),
                    "main",
                ],
            );
            let target_head = out(&other, &["rev-parse", "HEAD"]);
            let target_status = out(&other, &["status", "--porcelain"]);
            let aside = root.parent().unwrap().join("feat-aside");
            std::fs::rename(&feat_wt, &aside).unwrap();
            std::os::unix::fs::symlink(&other, &feat_wt).unwrap();

            let sentinel = root.join("fixer-ran");
            let outcome = drive_queue(
                &cfg(&format!("touch {} && {FIXER}", sentinel.display()), 2),
                &Config::default(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );
            assert_eq!(out(&root, &["rev-parse", "main"]), main_before);
            assert_eq!(outcome.agent_blocked, ["feat"]);
            assert!(outcome.landed.is_empty());
            assert!(!sentinel.exists());
            assert_eq!(out(&other, &["rev-parse", "HEAD"]), target_head);
            assert_eq!(out(&other, &["status", "--porcelain"]), target_status);
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.status, "agent_blocked");
            assert_eq!(row.agent_attempts, 0);
            let detail = row.error_detail.unwrap();
            assert!(detail.contains("identity drift"), "{detail}");
            assert!(detail.contains("registration changed"), "{detail}");
        }

        #[test]
        fn symlink_retarget_to_a_clone_of_another_repository_holds() {
            let (_fixture, root, feat_wt) = conflicting_repo("symlink-other-repo");
            let main_before = out(&root, &["rev-parse", "main"]);
            let db = Db::open_memory().unwrap();
            db.put_worktree(
                "feat",
                root.to_str().unwrap(),
                feat_wt.to_str().unwrap(),
                "feat",
                None,
                None,
            )
            .unwrap();
            let queued = bound_item(&db, &feat_wt);
            let clone = root.parent().unwrap().join("clone");
            git(
                &root,
                &[
                    "clone",
                    "-q",
                    root.to_str().unwrap(),
                    clone.to_str().unwrap(),
                ],
            );
            git(&clone, &["checkout", "-q", "-b", "feat"]);
            let target_head = out(&clone, &["rev-parse", "HEAD"]);
            let target_status = out(&clone, &["status", "--porcelain"]);
            let aside = root.parent().unwrap().join("feat-aside");
            std::fs::rename(&feat_wt, &aside).unwrap();
            std::os::unix::fs::symlink(&clone, &feat_wt).unwrap();

            let sentinel = root.join("fixer-ran");
            let outcome = drive_queue(
                &cfg(&format!("touch {} && {FIXER}", sentinel.display()), 2),
                &Config::default(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );
            assert_eq!(out(&root, &["rev-parse", "main"]), main_before);
            assert_eq!(outcome.agent_blocked, ["feat"]);
            assert!(outcome.landed.is_empty());
            assert!(!sentinel.exists());
            assert_eq!(out(&clone, &["rev-parse", "HEAD"]), target_head);
            assert_eq!(out(&clone, &["status", "--porcelain"]), target_status);
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.status, "agent_blocked");
            assert_eq!(row.agent_attempts, 0);
            let detail = row.error_detail.unwrap();
            assert!(detail.contains("identity drift"), "{detail}");
            assert!(detail.contains("different repository"), "{detail}");
        }

        #[test]
        fn symlink_retarget_to_its_own_moved_checkout_holds_before_the_fixer() {
            let (_fixture, root, feat_wt) = conflicting_repo("symlink-moved-self");
            let main_before = out(&root, &["rev-parse", "main"]);
            let db = Db::open_memory().unwrap();
            db.put_worktree(
                "feat",
                root.to_str().unwrap(),
                feat_wt.to_str().unwrap(),
                "feat",
                None,
                None,
            )
            .unwrap();
            let queued = bound_item(&db, &feat_wt);
            let moved = root.parent().unwrap().join("feat-moved");
            git(
                &root,
                &[
                    "worktree",
                    "move",
                    feat_wt.to_str().unwrap(),
                    moved.to_str().unwrap(),
                ],
            );
            let target_head = out(&moved, &["rev-parse", "HEAD"]);
            let target_status = out(&moved, &["status", "--porcelain"]);
            std::os::unix::fs::symlink(&moved, &feat_wt).unwrap();

            let sentinel = root.join("fixer-ran");
            let outcome = drive_queue_with(
                &cfg(&format!("touch {} && {FIXER}", sentinel.display()), 2),
                &Config::default(),
                &root,
                &db,
                vec![queued],
                |_| {},
                DriveActions {
                    attempt: |_: &str,
                              _: &thegn_core::remote::GitLoc,
                              _: bool,
                              _: &dyn Fn() -> bool| {
                        Ok(AttemptOutcome::Conflict {
                            base: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                            paths: vec!["base.txt".into()],
                            submodule_conflicts: Vec::new(),
                            driver_refusal: None,
                        })
                    },
                    floor: |worktree: &str| match verify_fixer_checkout_for_dispatch(
                        &root,
                        worktree,
                        "feat",
                        Some(&target_head),
                    ) {
                        Ok(()) => panic!("symlinked worktree passed fixer verification"),
                        Err(reason) => crate::agent_run::AgentDispatch::InfraHold(format!(
                            "worktree identity drift: {reason}"
                        )),
                    },
                    runner: |_: &str,
                             _: &str,
                             _: &str,
                             _: &str,
                             _: &Failure,
                             _: Option<thegn_core::sandbox::SandboxSpec>,
                             _: &dyn Fn() -> bool| {
                        panic!("symlinked worktree reached the fixer")
                    },
                },
            );
            assert_eq!(out(&root, &["rev-parse", "main"]), main_before);
            assert_eq!(outcome.agent_blocked, ["feat"]);
            assert!(outcome.landed.is_empty());
            assert!(!sentinel.exists());
            assert_eq!(out(&moved, &["rev-parse", "HEAD"]), target_head);
            assert_eq!(out(&moved, &["status", "--porcelain"]), target_status);
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.status, "agent_blocked");
            assert_eq!(row.agent_attempts, 0);
            let detail = row.error_detail.unwrap();
            assert!(detail.contains("identity drift"), "{detail}");
            assert!(detail.contains("symlink"), "{detail}");
        }

        #[test]
        fn candidate_drift_fixer_commit_is_adopted_and_lands() {
            let (_fixture, root, feat_wt) = conflicting_repo("candidate-fixer-commit");
            let db = Db::open_memory().unwrap();
            let queued = bound_item(&db, &feat_wt);
            let outcome = drive_queue(
                &cfg(FIXER, 2),
                &uncontained_config(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );
            assert_eq!(outcome.landed, ["feat"]);
            let row = db.list_merge_queue().unwrap().remove(0);
            let persisted = db.merge_candidate(&row.worktree).unwrap().unwrap();
            assert_eq!(
                persisted.candidate_oid,
                out(&feat_wt, &["rev-parse", "refs/heads/feat"]),
                "candidate pin must match the fixer feature-branch tip"
            );
            assert_ne!(persisted.candidate_oid, row.result_oid.unwrap());
        }

        #[test]
        fn switched_or_detached_checkout_holds_before_a_clean_fold() {
            for detached in [false, true] {
                let label = if detached {
                    "clean-detached"
                } else {
                    "clean-switched"
                };
                let (_fixture, root, feat_wt) = clean_repo(label);
                let db = Db::open_memory().unwrap();
                db.put_worktree(
                    "feat",
                    root.to_str().unwrap(),
                    feat_wt.to_str().unwrap(),
                    "feat",
                    None,
                    None,
                )
                .unwrap();
                let queued = bound_item(&db, &feat_wt);
                let sentinel = feat_wt.join("checkout-sentinel");
                std::fs::write(&sentinel, "untouched\n").unwrap();
                let worktree = feat_wt.clone();
                super::typed_read_tests::set_drain_fold_test_hook(move || {
                    if detached {
                        git(&worktree, &["checkout", "-q", "--detach"]);
                    } else {
                        git(&worktree, &["switch", "-q", "-c", "other"]);
                    }
                });

                let outcome = drive_queue(
                    &cfg("true", 2),
                    &Config::default(),
                    &root,
                    &db,
                    vec![queued],
                    |_| {},
                );

                assert_eq!(outcome.agent_blocked, ["feat"]);
                assert!(outcome.landed.is_empty());
                assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "untouched\n");
                let row = db.list_merge_queue().unwrap().remove(0);
                assert_eq!(row.status, "agent_blocked");
                assert_eq!(row.agent_attempts, 0);
                assert!(row.error_detail.unwrap().contains("identity drift"));
            }
        }

        #[test]
        fn checkout_changed_after_floor_gate_is_held_before_fixer_starts() {
            let (_fixture, root, feat_wt) = conflicting_repo("dispatch-window-branch-switch");
            let db = Db::open_memory().unwrap();
            let queued = bound_item(&db, &feat_wt);
            let sentinel = root.join("fixer-was-started");
            let worktree = feat_wt.clone();
            super::typed_read_tests::set_fixer_dispatch_test_hook(move || {
                git(&worktree, &["switch", "-q", "-c", "other"]);
            });

            let outcome = drive_queue(
                &cfg(&format!("touch {}", sentinel.display()), 2),
                &uncontained_config(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );

            assert_eq!(outcome.agent_blocked, ["feat"]);
            assert!(
                !sentinel.exists(),
                "identity drift must prevent fixer launch"
            );
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.status, "agent_blocked");
            assert_eq!(
                row.agent_attempts, 0,
                "a non-started fixer spends no attempt"
            );
            assert!(row.error_detail.as_deref().is_some_and(|detail| {
                thegn_core::merge_identity_drift::drift_reason(detail)
                    .is_some_and(|reason| reason.contains("refs/heads/feat"))
            }));
        }

        #[test]
        fn same_ref_same_tip_replacement_before_fixer_launch_is_held() {
            let (_fixture, root, feat_wt) = conflicting_repo("dispatch-replacement");
            let db = Db::open_memory().unwrap();
            db.put_worktree(
                "feat",
                root.to_str().unwrap(),
                feat_wt.to_str().unwrap(),
                "feat",
                None,
                None,
            )
            .unwrap();
            let queued = bound_item(&db, &feat_wt);
            let tip = out(&feat_wt, &["rev-parse", "HEAD"]);
            let former = root.parent().unwrap().join("dispatch-former-instance");
            let worktree = feat_wt.clone();
            let root_for_hook = root.clone();
            super::typed_read_tests::set_fixer_dispatch_test_hook(move || {
                git(
                    &root_for_hook,
                    &[
                        "worktree",
                        "move",
                        worktree.to_str().unwrap(),
                        former.to_str().unwrap(),
                    ],
                );
                git(
                    &root_for_hook,
                    &[
                        "worktree",
                        "add",
                        "--force",
                        "-q",
                        worktree.to_str().unwrap(),
                        // A branch name checks the branch out; a full ref would detach.
                        "feat",
                    ],
                );
            });
            let sentinel = root.join("replacement-fixer-started");
            let target_before = out(&root, &["rev-parse", "main"]);

            let outcome = drive_queue(
                &cfg(&format!("touch {}", sentinel.display()), 2),
                &uncontained_config(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );

            assert_eq!(outcome.agent_blocked, ["feat"]);
            assert!(!sentinel.exists());
            assert_eq!(
                out(&feat_wt, &["symbolic-ref", "-q", "HEAD"]),
                "refs/heads/feat"
            );
            assert_eq!(out(&feat_wt, &["rev-parse", "HEAD"]), tip);
            assert_eq!(out(&root, &["rev-parse", "main"]), target_before);
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.agent_attempts, 0);
            assert_eq!(row.status, "agent_blocked");
        }

        #[test]
        fn retry_preserves_pin_and_holds_externally_advanced_tip() {
            let (_fixture, root, feat_wt) = clean_repo("held-fast-forward");
            let db = Db::open_memory().unwrap();
            let queued = bound_item(&db, &feat_wt);
            let before = db.list_merge_queue().unwrap().remove(0);
            let original_candidate = db.merge_candidate(&queued.worktree).unwrap().unwrap();
            db.replace_merge_status(
                &queued.worktree,
                "agent_blocked",
                &MergeStatusFields::default(),
            )
            .unwrap();
            assert_eq!(
                db.retry_held_merge_entry(&queued.worktree).unwrap(),
                thegn_core::store::MergeRetryOutcome::Rearmed
            );
            std::fs::write(feat_wt.join("repair.txt"), "human repair\n").unwrap();
            git(&feat_wt, &["add", "repair.txt"]);
            git(
                &feat_wt,
                &[
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-q",
                    "-m",
                    "human repair",
                ],
            );
            let repaired_tip = out(&feat_wt, &["rev-parse", "HEAD"]);

            let outcome = drive_queue(
                &cfg("true", 2),
                &Config::default(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );

            assert_eq!(outcome.agent_blocked, ["feat"]);
            assert!(outcome.landed.is_empty());
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.queued_at, before.queued_at);
            assert_eq!(row.agent_attempts, 0);
            assert_ne!(original_candidate.candidate_oid, repaired_tip);
            assert_eq!(
                db.merge_candidate(&row.worktree).unwrap(),
                Some(original_candidate)
            );
        }

        #[test]
        fn candidate_drift_held_rewrite_stays_held() {
            let (_fixture, root, feat_wt) = clean_repo("held-rewrite");
            let db = Db::open_memory().unwrap();
            let queued = bound_item(&db, &feat_wt);
            db.replace_merge_status(
                &queued.worktree,
                "agent_blocked",
                &MergeStatusFields::default(),
            )
            .unwrap();
            std::fs::write(feat_wt.join("repair.txt"), "human repair\n").unwrap();
            git(&feat_wt, &["add", "repair.txt"]);
            git(
                &feat_wt,
                &[
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-q",
                    "-m",
                    "human repair",
                ],
            );
            git(&feat_wt, &["reset", "--hard", "main"]);

            let outcome = drive_queue(
                &cfg("true", 2),
                &Config::default(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );

            assert_eq!(outcome.agent_blocked, ["feat"]);
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.agent_attempts, 0);
            assert!(row.error_detail.unwrap().contains("identity drift"));
        }

        #[test]
        fn candidate_drift_fixer_that_switches_branch_holds_before_next_fold() {
            let (_fixture, root, feat_wt) = conflicting_repo("candidate-fixer-switch");
            let main_before = out(&root, &["rev-parse", "main"]);
            let db = Db::open_memory().unwrap();
            let queued = bound_item(&db, &feat_wt);
            let sentinel = root.join("fixer-ran");
            let fixer = format!("touch {} && git switch -q -c other", sentinel.display());
            let outcome = drive_queue(
                &cfg(&fixer, 2),
                &uncontained_config(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );
            assert_eq!(out(&root, &["rev-parse", "main"]), main_before);
            assert_eq!(outcome.agent_blocked, ["feat"]);
            assert!(sentinel.exists());
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.status, "agent_blocked");
            assert_eq!(row.agent_attempts, 1);
            let detail = row.error_detail.unwrap();
            assert!(detail.contains("fixer result rejected"), "{detail}");
            assert!(detail.contains("refs/heads/feat"), "{detail}");
            assert!(detail.contains("re-enqueue"), "{detail}");
        }

        #[test]
        fn candidate_drift_unbound_row_holds_for_reenqueue() {
            let (_fixture, root, feat_wt) = clean_repo("candidate-unbound");
            let db = Db::open_memory().unwrap();
            let worktree = feat_wt.to_string_lossy().into_owned();
            db.enqueue_merge(&worktree, "feat", "main").unwrap();
            let queued = QueueItem {
                worktree,
                branch: "feat".into(),
                location: String::new(),
            };
            std::fs::write(feat_wt.join("extra.txt"), "advanced\n").unwrap();
            git(&feat_wt, &["add", "-A"]);
            git(
                &feat_wt,
                &[
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-q",
                    "-m",
                    "advanced",
                ],
            );
            let outcome = drive_queue(
                &cfg("true", 1),
                &Config::default(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );
            assert!(outcome.landed.is_empty());
            assert_eq!(outcome.agent_blocked, ["feat"]);
            let row = db.list_merge_queue().unwrap().remove(0);
            assert_eq!(row.agent_attempts, 0);
            assert!(row.error_detail.unwrap().contains("re-enqueue"));
        }

        #[test]
        fn cancelled_drain_leaves_rows_queued() {
            let (_fixture, root, feat_wt) = clean_repo("cancelled-drain");
            let db = Db::open_memory().unwrap();
            let first = item(&db, &feat_wt);
            db.put_worktree(
                "second",
                root.to_str().unwrap(),
                "/queued/second",
                "second",
                None,
                None,
            )
            .unwrap();
            db.enqueue_merge("/queued/second", "second", "main")
                .unwrap();
            let second = QueueItem {
                worktree: "/queued/second".into(),
                branch: "second".into(),
                location: String::new(),
            };
            let _scope = crate::fold_cancel::scope(|| true);
            let outcome = drive_queue(
                &cfg("", 1),
                &Config::default(),
                &root,
                &db,
                vec![first, second],
                |_| {},
            );
            let rows = db.list_merge_queue().unwrap();
            assert_eq!(rows.len(), 2);
            assert!(rows.iter().all(|row| row.status == "queued"));
            assert_eq!(outcome.warnings.len(), 1);
            assert!(outcome.warnings[0].contains("2 queued row(s) left untouched"));
            assert!(outcome.landed.is_empty());
        }

        #[test]
        fn cancellation_during_fixer_admission_refunds_no_attempt_and_leaves_later_row_queued() {
            let (_fixture, root, feat_wt) = clean_repo("cancelled-fixer-admission");
            let db = Db::open_memory().unwrap();
            let queued = item(&db, &feat_wt);
            db.put_worktree(
                "second",
                root.to_str().unwrap(),
                "/queued/second",
                "second",
                None,
                None,
            )
            .unwrap();
            db.enqueue_merge("/queued/second", "second", "main")
                .unwrap();
            let later = QueueItem {
                worktree: "/queued/second".into(),
                branch: "second".into(),
                location: String::new(),
            };
            let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let probe = std::sync::Arc::clone(&cancelled);
            let _scope =
                crate::fold_cancel::scope(move || probe.load(std::sync::atomic::Ordering::Acquire));
            let mut mq = cfg("true", 1);
            mq.conflict_handoff = ConflictHandoff::Agent;
            let fixer_started = std::cell::Cell::new(false);
            let outcome = drive_queue_with(
                &mq,
                &Config::default(),
                &root,
                &db,
                vec![queued, later],
                |_| {},
                DriveActions {
                    attempt: |_: &str,
                              _: &thegn_core::remote::GitLoc,
                              _: bool,
                              _: &dyn Fn() -> bool| {
                        Ok(AttemptOutcome::GateFailed {
                            base: "0123456789abcdef".into(),
                            log: "compilation failed".into(),
                        })
                    },
                    floor: |_: &str| {
                        cancelled.store(true, std::sync::atomic::Ordering::Release);
                        crate::agent_run::AgentDispatch::Run(None)
                    },
                    runner: |_: &str,
                             _: &str,
                             _: &str,
                             _: &str,
                             _: &Failure,
                             _: Option<thegn_core::sandbox::SandboxSpec>,
                             _: &dyn Fn() -> bool| {
                        fixer_started.set(true);
                        crate::agent_run::AgentRunVerdict::Exited(Some(0))
                    },
                },
            );

            assert!(!fixer_started.get());
            assert_eq!(outcome.agent_blocked, ["feat"]);
            let rows = db.list_merge_queue().unwrap();
            let active = rows.iter().find(|row| row.branch == "feat").unwrap();
            let later = rows.iter().find(|row| row.branch == "second").unwrap();
            assert_eq!(active.status, "agent_blocked");
            assert_eq!(active.agent_attempts, 0);
            assert_eq!(later.status, "queued");
        }

        #[test]
        fn cancelled_drain_during_gate_records_gate_error_and_leaves_later_rows_queued() {
            if thegn_core::sandbox_backend::host_os()
                == thegn_core::sandbox_backend::HostOs::Windows
            {
                return;
            }
            let (_fixture, root, feat_wt) = clean_repo("cancelled-drain-gate");
            let db = Db::open_memory().unwrap();
            let queued = item(&db, &feat_wt);
            db.put_worktree(
                "second",
                root.to_str().unwrap(),
                "/queued/second",
                "second",
                None,
                None,
            )
            .unwrap();
            db.enqueue_merge("/queued/second", "second", "main")
                .unwrap();
            let later = QueueItem {
                worktree: "/queued/second".into(),
                branch: "second".into(),
                location: String::new(),
            };
            let gate_started = root.join("gate-started");
            std::fs::write(&gate_started, "").unwrap();
            let command = format!(
                "(sleep 0.1; printf x >> {}; sleep 2 >/dev/null 2>&1) >/dev/null 2>&1 & exit 0",
                thegn_core::util::sh_quote(&gate_started.to_string_lossy()),
            );
            let mut mq = cfg("", 1);
            mq.gate_on = true;
            mq.gate_command = command;
            let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let probe = std::sync::Arc::clone(&cancelled);
            let _scope =
                crate::fold_cancel::scope(move || probe.load(std::sync::atomic::Ordering::Acquire));
            let gate_marker = gate_started.clone();
            let cancel_signal = std::sync::Arc::clone(&cancelled);
            let waiter = std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
                while std::time::Instant::now() < deadline {
                    if std::fs::metadata(&gate_marker).is_ok_and(|metadata| metadata.len() > 0) {
                        cancel_signal.store(true, std::sync::atomic::Ordering::Release);
                        return true;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                cancel_signal.store(true, std::sync::atomic::Ordering::Release);
                false
            });
            let outcome = drive_queue(
                &mq,
                &Config::default(),
                &root,
                &db,
                vec![queued, later],
                |_| {},
            );
            assert!(
                waiter.join().unwrap(),
                "the gate must start before cancellation"
            );
            assert!(
                std::fs::metadata(gate_started).is_ok_and(|metadata| metadata.len() > 0),
                "the gate start marker must contain the probe byte"
            );
            let rows = db.list_merge_queue().unwrap();
            assert_eq!(rows.len(), 2);
            let feat_worktree = feat_wt.to_string_lossy().into_owned();
            assert_eq!(
                rows.iter()
                    .find(|row| row.worktree == feat_worktree)
                    .unwrap()
                    .status,
                "gate_error",
                "an in-flight cancelled gate is an infrastructure error"
            );
            assert_eq!(
                rows.iter()
                    .find(|row| row.worktree == "/queued/second")
                    .unwrap()
                    .status,
                "queued",
                "rows not yet started remain queued"
            );
            assert_eq!(outcome.gate_error, ["feat"]);
            assert!(
                outcome.landed.is_empty(),
                "a cancelled gate must hold its target"
            );
            assert_eq!(outcome.gate_verdicts.len(), 1);
            assert_eq!(outcome.gate_verdicts[0].class, "cancelled");
            assert_eq!(outcome.warnings.len(), 1);
            assert!(outcome.warnings[0].contains("1 queued row(s) left untouched"));
        }

        #[test]
        fn a_named_agent_entry_is_dispatched_without_an_agent_command() {
            let (_fixture, root, feat_wt) = conflicting_repo("byname");
            let full = Config {
                agents: vec![thegn_core::config::NamedCommand {
                    backends: Vec::new(),
                    failover: Default::default(),
                    params: Default::default(),
                    name: "fixer".into(),
                    command: FIXER.into(),
                    hints: Vec::new(),
                    provider: None,
                    harness: None,
                    resume: false,
                    route_via_proxy: false,
                    model: None,
                    env: Default::default(),
                    permissions: Vec::new(),
                    drawer_scope: None,
                    drawer_cwd: None,
                }],
                sandbox: uncontained_config().sandbox,
                ..Config::default()
            };
            // `agent_command` empty — resolution must come from `agent`.
            let mut mq = cfg("", 2);
            mq.agent = "fixer".into();

            let db = Db::open_memory().unwrap();
            let mut steps = Vec::new();
            let out_ = drive_queue(&mq, &full, &root, &db, vec![item(&db, &feat_wt)], |step| {
                steps.push((step.status.to_owned(), step.detail.to_owned()));
            });
            assert_eq!(
                out_.landed,
                ["feat"],
                "a named [[agents]] entry should have been dispatched: {out_:?}; steps={steps:?}"
            );
            assert!(out_.warnings.is_empty());
        }

        #[test]
        fn a_named_agent_that_resolves_to_nothing_warns_instead_of_going_quiet() {
            let (_fixture, root, feat_wt) = conflicting_repo("noagent");
            let mut mq = cfg("", 2);
            mq.agent = "not-configured".into();

            let db = Db::open_memory().unwrap();
            let out_ = drive_queue(
                &mq,
                &uncontained_config(),
                &root,
                &db,
                vec![item(&db, &feat_wt)],
                |_| {},
            );
            // No agent ran, so the branch takes the classic deferred path...
            assert_eq!(out_.deferred, ["feat"]);
            assert!(out_.needs_human.is_empty());
            // ...but the reason is reported rather than looking like a clean no-op.
            assert_eq!(out_.warnings.len(), 1, "{:?}", out_.warnings);
            assert!(out_.warnings[0].contains("not-configured"));
        }

        #[test]
        fn a_custom_prompt_template_reaches_the_agent() {
            let (_fixture, root, feat_wt) = conflicting_repo("prompt");
            // The "agent" only does its job if the sentinel from the configured
            // template is present in the prompt it was handed, so a landing is
            // proof the custom text (not the built-in) got through.
            let agent = "printf '%s' \"$THEGN_TASK_PROMPT\" | grep -q MAGIC-SENTINEL && ";
            let mut mq = cfg(&format!("{agent}{FIXER}"), 2);
            mq.prompts.conflict = "MAGIC-SENTINEL fix {branch} onto {target}:\n{paths}".into();

            let db = Db::open_memory().unwrap();
            let out_ = drive_queue(
                &mq,
                &uncontained_config(),
                &root,
                &db,
                vec![item(&db, &feat_wt)],
                |_| {},
            );
            assert_eq!(
                out_.landed,
                ["feat"],
                "the configured prompt template should have reached the agent"
            );
        }

        #[test]
        fn the_builtin_prompt_carries_no_sentinel() {
            // The negative control for the test above: with no configured
            // template the same agent finds no sentinel and never fixes anything,
            // so `landed` there really was caused by the override.
            let (_fixture, root, feat_wt) = conflicting_repo("nosentinel");
            let agent = "printf '%s' \"$THEGN_TASK_PROMPT\" | grep -q MAGIC-SENTINEL && ";
            let mq = cfg(&format!("{agent}{FIXER}"), 1);

            let db = Db::open_memory().unwrap();
            let out_ = drive_queue(
                &mq,
                &uncontained_config(),
                &root,
                &db,
                vec![item(&db, &feat_wt)],
                |_| {},
            );
            assert_eq!(out_.needs_human, ["feat"]);
            assert!(out_.landed.is_empty());
        }

        #[test]
        fn unregistered_worktree_is_claimed_while_draining() {
            let (_fixture, root, feat_wt) = clean_repo("unregistered-claim");
            let db = Db::open_memory().unwrap();
            let queued = item(&db, &feat_wt);
            let observed_worktree = queued.worktree.clone();
            let outcome = drive_queue_with(
                &cfg("", 1),
                &Config::default(),
                &root,
                &db,
                vec![queued],
                |_| {},
                DriveActions {
                    attempt: |_: &str,
                              _: &thegn_core::remote::GitLoc,
                              _: bool,
                              _: &dyn Fn() -> bool| {
                        let view = db.observe_merge_claim(&observed_worktree)?.unwrap();
                        assert_ne!(view.phase, "unclaimed");
                        assert!(
                            view.lease_until_ms
                                .is_some_and(|until| until > util::now_ms())
                        );
                        Ok(AttemptOutcome::Ready { tip: "tip".into() })
                    },
                    floor: |_: &str| panic!("notify-only"),
                    runner: |_: &str,
                             _: &str,
                             _: &str,
                             _: &str,
                             _: &Failure,
                             _: Option<thegn_core::sandbox::SandboxSpec>,
                             _: &dyn Fn() -> bool| {
                        crate::agent_run::AgentRunVerdict::Exited(Some(1))
                    },
                },
            );

            assert_eq!(outcome.ready, ["feat"]);
            assert_eq!(
                db.observe_merge_claim(&observed_worktree)
                    .unwrap()
                    .unwrap()
                    .phase,
                "unclaimed"
            );
        }

        #[test]
        fn unregistered_worktree_on_another_branch_is_skipped() {
            let (_fixture, root, feat_wt) = clean_repo("unregistered-wrong-branch");
            git(&feat_wt, &["checkout", "-q", "-b", "other"]);
            let db = Db::open_memory().unwrap();
            let queued = item(&db, &feat_wt);
            let worktree = queued.worktree.clone();
            let outcome = drive_queue_with(
                &cfg("", 1),
                &Config::default(),
                &root,
                &db,
                vec![queued],
                |_| {},
                DriveActions {
                    attempt: |_: &str,
                              _: &thegn_core::remote::GitLoc,
                              _: bool,
                              _: &dyn Fn() -> bool| {
                        panic!("unattributable row must not be attempted")
                    },
                    floor: |_: &str| panic!("notify-only"),
                    runner: |_: &str,
                             _: &str,
                             _: &str,
                             _: &str,
                             _: &Failure,
                             _: Option<thegn_core::sandbox::SandboxSpec>,
                             _: &dyn Fn() -> bool| {
                        crate::agent_run::AgentRunVerdict::Exited(Some(1))
                    },
                },
            );

            assert_eq!(outcome.warnings.len(), 1);
            assert!(outcome.warnings[0].contains("refs/heads/feat"));
            assert!(outcome.warnings[0].contains("not attributable"));
            assert_eq!(db.list_merge_queue().unwrap()[0].status, "queued");
            assert_eq!(
                db.observe_merge_claim(&worktree).unwrap().unwrap().phase,
                "unclaimed"
            );
        }

        #[test]
        fn lifecycle_note_refused_cleanup_reaches_drain_warnings() {
            let (_fixture, root, feat_wt) = clean_repo("lifecycle-note-refused");
            let db = Db::open_memory().unwrap();
            let queued = item(&db, &feat_wt);
            let destroy_claim = crate::worktree_lifecycle::try_scoped_destroy_path(&feat_wt)
                .expect("test should own the first destroy claim");
            let config = MergeQueueConfig {
                organize_folders: true,
                on_landed: thegn_core::config::OnLanded::Remove,
                ..cfg("", 1)
            };

            let outcome = drive_queue(
                &config,
                &uncontained_config(),
                &root,
                &db,
                vec![queued],
                |_| {},
            );

            assert_eq!(outcome.landed, ["feat"]);
            assert!(
                outcome
                    .warnings
                    .iter()
                    .any(|warning| { warning.starts_with("merge cleanup: kept feat — ") })
            );
            drop(destroy_claim);
        }
    }
}

#[cfg(test)]
mod typed_read_tests {
    use std::cell::RefCell;

    use super::{
        CandidateUnreadable, Config, DriveActions, Failure, FixerCheckoutSnapshot, MergeCandidate,
        MergeQueueConfig, QueueItem, classify_oid, drive_queue, drive_queue_with,
        expected_branch_oid, local_git_text, run_agent, unreadable_detail, verified_land_pin,
    };
    use thegn_core::git_run::{GitOutcome, GitTextError};

    thread_local! {
        static DRAIN_LAND_TEST_HOOK: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
        static DRAIN_FOLD_TEST_HOOK: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
        static FIXER_DISPATCH_TEST_HOOK: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
        static FIXER_EXIT_TEST_HOOK: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
    }

    pub(super) fn set_fixer_dispatch_test_hook(hook: impl FnOnce() + 'static) {
        FIXER_DISPATCH_TEST_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn run_fixer_dispatch_test_hook() {
        let hook = FIXER_DISPATCH_TEST_HOOK.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(super) fn set_fixer_exit_test_hook(hook: impl FnOnce() + 'static) {
        FIXER_EXIT_TEST_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn run_fixer_exit_test_hook() {
        let hook = FIXER_EXIT_TEST_HOOK.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(super) fn set_drain_land_test_hook(hook: impl FnOnce() + 'static) {
        DRAIN_LAND_TEST_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn run_drain_land_test_hook() {
        let hook = DRAIN_LAND_TEST_HOOK.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Runs before the drain verifies the queued checkout for a fold (the
    /// land hook runs after that verification, just before landing).
    pub(super) fn set_drain_fold_test_hook(hook: impl FnOnce() + 'static) {
        DRAIN_FOLD_TEST_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn run_drain_fold_test_hook() {
        let hook = DRAIN_FOLD_TEST_HOOK.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    #[test]
    fn classify_oid_keeps_exit_one_as_absent_and_everything_else_as_failure() {
        let absent = Err(GitTextError::Failed(GitOutcome::Exit {
            code: Some(1),
            stderr_tail: String::new(),
        }));
        assert!(matches!(classify_oid(absent), Ok(None)));

        let stderr_failure = Err(GitTextError::Failed(GitOutcome::Exit {
            code: Some(1),
            stderr_tail: "fatal: x".into(),
        }));
        assert!(
            classify_oid(stderr_failure)
                .unwrap_err()
                .contains("fatal: x")
        );

        let exit_failure = Err(GitTextError::Failed(GitOutcome::Exit {
            code: Some(128),
            stderr_tail: "fatal: repository failure".into(),
        }));
        assert!(classify_oid(exit_failure).is_err());
        assert!(
            classify_oid(Err(GitTextError::Failed(GitOutcome::Timeout)))
                .unwrap_err()
                .contains("timed out")
        );

        assert!(matches!(classify_oid(Ok("a".repeat(40))), Ok(Some(_))));
        assert!(matches!(classify_oid(Ok("b".repeat(64))), Ok(Some(_))));
        for malformed in [String::new(), "HEAD".into(), "A".repeat(40)] {
            assert!(
                classify_oid(Ok(malformed))
                    .unwrap_err()
                    .contains("malformed object id")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn fixer_runner_observes_drain_thread_cancellation() {
        use std::time::{Duration, Instant};

        let worktree = tempfile::tempdir().unwrap();
        let started = worktree.path().join("fixer-started");
        let completed = worktree.path().join("fixer-completed");
        let started_shell = started.display();
        let completed_shell = completed.display();
        let cancellation_marker = started.clone();
        let _scope = crate::fold_cancel::scope(move || cancellation_marker.exists());
        let cfg = MergeQueueConfig {
            agent_timeout_secs: 3,
            ..MergeQueueConfig::default()
        };
        let failure = Failure::Gate {
            target_base: "base".into(),
            log: "fixture gate failure".into(),
        };
        let start = Instant::now();
        let command = format!("touch {started_shell}; sleep 30; touch {completed_shell}");
        let verdict = run_agent(
            &cfg,
            &command,
            worktree.path().to_str().unwrap(),
            "main",
            &failure,
            None,
            FixerCheckoutSnapshot {
                branch: "feature".into(),
                branch_ref: "refs/heads/feature".into(),
                oid: "a".repeat(40),
            },
        );
        let elapsed = start.elapsed();

        assert!(started.exists(), "the fixture fixer never started");
        assert_eq!(
            verdict,
            crate::agent_run::AgentRunVerdict::Interrupted("cancelled".into())
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "cancellation took {elapsed:?}"
        );
        assert!(
            !completed.exists(),
            "the cancelled fixer continued after reap"
        );
    }

    #[test]
    fn queued_tip_read_in_a_non_repository_is_a_failure_not_absence() {
        // This fixture relies on /tmp being outside the checked-out repository so
        // Git's upward repository discovery cannot find the outer worktree.
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let result = classify_oid(local_git_text(
            dir.path(),
            &["rev-parse", "--verify", "-q", "refs/heads/feat"],
        ));
        assert!(result.is_err(), "non-repository read was treated as absent");
        assert!(
            result
                .unwrap_err()
                .to_lowercase()
                .contains("not a git repository")
        );
    }

    #[test]
    fn queued_tip_read_distinguishes_present_and_absent_refs() {
        // Positive control: Git's clean exit-1 answer for a missing verified ref remains absence.
        #[expect(clippy::disallowed_methods, reason = "create an isolated Git fixture")]
        fn git(dir: &std::path::Path, args: &[&str]) {
            let status = thegn_core::util::git_cmd(dir)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed with {status}");
        }

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        git(dir.path(), &["init", "-q", "-b", "main"]);
        git(dir.path(), &["config", "user.email", "t@e"]);
        git(dir.path(), &["config", "user.name", "t"]);
        git(
            dir.path(),
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "base",
            ],
        );

        let present = expected_branch_oid(dir.path(), "refs/heads/main", None);
        assert!(matches!(present, Ok(Some(oid)) if oid.len() == 40 || oid.len() == 64));
        assert!(matches!(
            expected_branch_oid(dir.path(), "refs/heads/nope", None),
            Ok(None)
        ));
    }

    #[test]
    fn missing_queued_ref_with_checkout_path_is_not_reported_as_unreadable() {
        use thegn_core::store::{WorkspaceStore, WorktreeAuxStore};

        #[expect(clippy::disallowed_methods, reason = "create an isolated Git fixture")]
        fn git(dir: &std::path::Path, args: &[&str]) {
            let status = thegn_core::util::git_cmd(dir)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed with {status}");
        }

        let repo = tempfile::tempdir_in("/tmp").unwrap();
        git(repo.path(), &["init", "-q", "-b", "main"]);
        git(repo.path(), &["config", "user.email", "t@e"]);
        git(repo.path(), &["config", "user.name", "t"]);
        std::fs::write(repo.path().join("base.txt"), "base\n").unwrap();
        git(repo.path(), &["add", "-A"]);
        git(
            repo.path(),
            &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "base"],
        );
        let checkout_path = repo.path().join("refs/heads/feat");
        std::fs::create_dir_all(checkout_path.parent().unwrap()).unwrap();
        std::fs::write(&checkout_path, "ordinary checkout file\n").unwrap();

        let db = thegn_core::db::Db::open_memory().unwrap();
        let repo_path = repo.path().to_string_lossy().into_owned();
        db.put_worktree("feat", &repo_path, &repo_path, "feat", None, None)
            .unwrap();
        db.enqueue_merge(&repo_path, "feat", "main").unwrap();
        let outcome = drive_queue(
            &MergeQueueConfig {
                organize_folders: false,
                ..MergeQueueConfig::default()
            },
            &Config::default(),
            repo.path(),
            &db,
            vec![QueueItem {
                worktree: repo_path,
                branch: "feat".into(),
                location: String::new(),
            }],
            |_| {},
        );

        assert!(
            !outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("queued branch OID unreadable")),
            "an absent ref with a matching checkout path was reported unreadable: {:?}",
            outcome.warnings
        );
    }

    #[test]
    fn unreadable_queued_tip_holds_row_without_attempt_or_fixer() {
        use thegn_core::store::{WorkspaceStore, WorktreeAuxStore};

        #[expect(clippy::disallowed_methods, reason = "create an isolated Git fixture")]
        fn git(dir: &std::path::Path, args: &[&str]) {
            let status = thegn_core::util::git_cmd(dir)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed with {status}");
        }

        let repo = tempfile::tempdir_in("/tmp").unwrap();
        git(repo.path(), &["init", "-q", "-b", "main"]);
        let db = thegn_core::db::Db::open_memory().unwrap();
        let repo_path = repo.path().to_string_lossy().into_owned();
        db.put_worktree("feat", &repo_path, &repo_path, "feat", None, None)
            .unwrap();
        db.enqueue_merge(&repo_path, "feat", "main").unwrap();
        let queued = QueueItem {
            worktree: repo_path.clone(),
            branch: "feat".into(),
            location: String::new(),
        };

        let outcome = drive_queue_with(
            &MergeQueueConfig {
                organize_folders: false,
                ..MergeQueueConfig::default()
            },
            &Config::default(),
            repo.path(),
            &db,
            vec![queued],
            |_| {},
            DriveActions {
                attempt: |_: &str,
                          _: &thegn_core::remote::GitLoc,
                          _: bool,
                          _: &dyn Fn() -> bool|
                 -> anyhow::Result<super::AttemptOutcome> {
                    Err(anyhow::Error::new(CandidateUnreadable {
                        reason: "queued branch tip refs/heads/feat: Git command timed out".into(),
                    }))
                },
                floor: |_: &str| panic!("unreadable candidate must not dispatch a fixer"),
                runner: |_: &str,
                         _: &str,
                         _: &str,
                         _: &str,
                         _: &Failure,
                         _: Option<thegn_core::sandbox::SandboxSpec>,
                         _: &dyn Fn() -> bool| {
                    panic!("unreadable candidate must not run a fixer")
                },
            },
        );

        assert_eq!(outcome.agent_blocked, ["feat"]);
        assert!(outcome.landed.is_empty());
        assert!(outcome.needs_human.is_empty());
        let row = db.list_merge_queue().unwrap().remove(0);
        assert_eq!(row.status, "agent_blocked");
        assert_eq!(row.agent_attempts, 0);
        let detail = row.error_detail.unwrap();
        assert!(detail.contains("candidate unreadable"));
        assert!(!detail.contains("identity drift"));
        assert!(!detail.contains("re-enqueue"));
    }

    #[test]
    fn unreadable_detail_is_not_identity_drift() {
        let detail = unreadable_detail("Git command timed out");
        assert!(detail.contains("candidate unreadable"));
        assert!(detail.contains("Git command timed out"));
        assert!(!detail.contains("identity drift"));
        assert!(!detail.contains("re-enqueue"));
    }

    #[test]
    fn drain_land_pin_is_the_verified_tip_of_a_candidate_row() {
        let candidate = MergeCandidate {
            branch_ref: "refs/heads/feat".into(),
            candidate_oid: "a".repeat(40),
        };
        let verified_tip = "b".repeat(40);
        assert_eq!(
            verified_land_pin(Some(&candidate), Some(&verified_tip)),
            Some(verified_tip)
        );
    }

    #[test]
    fn drain_land_pin_is_none_without_a_candidate() {
        let candidate = MergeCandidate {
            branch_ref: "refs/heads/feat".into(),
            candidate_oid: "a".repeat(40),
        };
        let verified_tip = "b".repeat(40);
        assert_eq!(verified_land_pin(None, Some(&verified_tip)), None);
        assert_eq!(verified_land_pin(Some(&candidate), None), None);
    }

    #[test]
    fn drain_passes_verified_tip_when_branch_moves_before_landing() {
        use thegn_core::store::{WorkspaceStore, WorktreeAuxStore};

        #[expect(clippy::disallowed_methods, reason = "create an isolated Git fixture")]
        fn git(dir: &std::path::Path, args: &[&str]) {
            let status = thegn_core::util::git_cmd(dir)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed with {status}");
        }

        let tmp_root = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let dir = tempfile::tempdir_in(tmp_root).unwrap();
        git(dir.path(), &["init", "-q", "-b", "main"]);
        git(dir.path(), &["config", "user.email", "t@e"]);
        git(dir.path(), &["config", "user.name", "t"]);
        git(
            dir.path(),
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "base",
            ],
        );
        git(dir.path(), &["checkout", "-q", "-b", "feat"]);
        git(
            dir.path(),
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "first feature commit",
            ],
        );

        let main_before = local_git_text(dir.path(), &["rev-parse", "refs/heads/main"])
            .unwrap()
            .trim()
            .to_owned();
        let worktree = dir.path().to_string_lossy().into_owned();
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree("feat", &worktree, &worktree, "feat", None, None)
            .unwrap();
        db.enqueue_merge_candidate_with_identity(
            &worktree,
            "feat",
            "main",
            &MergeCandidate {
                branch_ref: "refs/heads/feat".into(),
                candidate_oid: local_git_text(dir.path(), &["rev-parse", "refs/heads/feat"])
                    .unwrap()
                    .trim()
                    .to_owned(),
            },
            &crate::merge_ops::local_enqueue_identity(dir.path()).unwrap(),
        )
        .unwrap();

        // This runs after drive_queue verifies the queued candidate and just
        // before it calls the production land path, reproducing a concurrent
        // branch advance at the boundary the pin protects.
        let hook_dir = dir.path().to_path_buf();
        set_drain_land_test_hook(move || {
            git(
                &hook_dir,
                &[
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "second feature commit",
                ],
            );
        });

        let outcome = drive_queue(
            &MergeQueueConfig {
                target_branch: "main".into(),
                organize_folders: false,
                ..MergeQueueConfig::default()
            },
            &Config::default(),
            dir.path(),
            &db,
            vec![QueueItem {
                worktree,
                branch: "feat".into(),
                location: String::new(),
            }],
            |_| {},
        );
        assert!(
            outcome.gate_error == ["feat"],
            "expected moved branch to be refused, got {outcome:?}"
        );
        let expected_class = if thegn_core::sandbox_backend::host_os()
            == thegn_core::sandbox_backend::HostOs::Windows
        {
            "preparation"
        } else {
            "source_moved"
        };
        assert_eq!(outcome.gate_verdicts[0].class, expected_class);
        let main_after = local_git_text(dir.path(), &["rev-parse", "refs/heads/main"])
            .unwrap()
            .trim()
            .to_owned();
        assert_eq!(main_after, main_before, "refused landing changed main");
        let row = db.list_merge_queue().unwrap().remove(0);
        assert_eq!(row.status, "gate_error");
    }
}
