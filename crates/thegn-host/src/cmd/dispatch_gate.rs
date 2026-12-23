//! Trusted Lead-only producer for commit-bound pipeline gate attestations.
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::fsperm::{PrivateDir, ensure_private_dir_beneath};
use thegn_core::pipeline_gate_attest::{
    AttestationContext, AttestationRefusal, GateAttestation, GateOutcome, GateRunner, TrustedGate,
    evaluate_latest,
};
use thegn_core::pipeline_merge_admission::{GatingRow, PipelineMergeRefused, gating_row};
use thegn_core::store::NotificationStore;
use thegn_core::util;

static GATE_LOG_SEQUENCE: AtomicU64 = AtomicU64::new(0);
use thegn_core::{GateAttestationRefusal, StoredGateAttestation};

/// Include pre-batch-64 pipeline rows saved under another spelling of this
/// worktree, such as a symlink alias or redundant path components.
fn pipeline_spellings(db: &Db, worktree: &str, canonical: &str) -> Result<Vec<String>> {
    let canonical_path = PathBuf::from(canonical);
    let mut spellings = vec![worktree.to_string(), canonical.to_string()];
    for path in db.pipeline_worktree_paths()? {
        if path != worktree
            && path != canonical
            && std::fs::canonicalize(&path).is_ok_and(|resolved| resolved == canonical_path)
        {
            spellings.push(path);
        }
    }
    Ok(spellings)
}

pub(super) fn trusted_gate_for(
    row: &thegn_core::issue::AgentDispatch,
    latest: Option<&StoredGateAttestation>,
) -> TrustedGate {
    trusted_gate_with(row, latest, &observe_attestation_context)
}

fn trusted_gate_with(
    row: &thegn_core::issue::AgentDispatch,
    latest: Option<&StoredGateAttestation>,
    observe: &dyn Fn(
        &thegn_core::issue::AgentDispatch,
        &GateAttestation,
    ) -> std::result::Result<AttestationContext, String>,
) -> TrustedGate {
    let Some(latest) = latest else {
        return evaluate_latest(None, Err("no attestation"));
    };
    let Some(attestation) = latest.attestation() else {
        return TrustedGate::Refused {
            attestation_id: latest.id,
            refusal: AttestationRefusal::UntrustedRunner,
        };
    };
    // A gate that did not pass is refused on its outcome alone, so the Git
    // subprocesses that observe the worktree would be thrown away. The
    // periodic reaper asks this for every running row.
    if latest.outcome != GateOutcome::Passed {
        return evaluate_latest(
            Some((latest.id, &attestation, latest.outcome, &latest.reason)),
            Err("worktree not observed for a gate that did not pass"),
        );
    }
    let context = observe(row, &attestation);
    evaluate_latest(
        Some((latest.id, &attestation, latest.outcome, &latest.reason)),
        context.as_ref().map_err(String::as_str),
    )
}

/// Admit a local merge enqueue only when its newest pipeline row has a trusted
/// attestation for both the observed worktree HEAD and the enqueued candidate.
pub(crate) fn pipeline_merge_admission(
    db: &Db,
    worktree: &str,
    candidate_oid: &str,
    admin_why: Option<&str>,
) -> Result<()> {
    if let Some(why) = admin_why
        && why.trim().is_empty()
    {
        anyhow::bail!("--admin requires a non-empty --why");
    }
    let canonical = std::fs::canonicalize(worktree)
        .unwrap_or_else(|_| std::path::PathBuf::from(worktree))
        .to_string_lossy()
        .to_string();
    let spellings = pipeline_spellings(db, worktree, &canonical)?;
    let spellings = spellings.iter().map(String::as_str).collect::<Vec<_>>();
    let rows = db.pipeline_rows_for_worktree_paths(&spellings)?;
    let (row, gate_state, reason, gate_hint) = match gating_row(&rows) {
        GatingRow::None => return Ok(()),
        GatingRow::Unfinished(row) => (
            row,
            "unfinished".to_string(),
            format!("is still {}", row.status.as_str()),
            false,
        ),
        GatingRow::Unrecognized(row) => (
            row,
            "unrecognized".to_string(),
            "has an unrecognized status".to_string(),
            false,
        ),
        GatingRow::NoFinishedRow(row) => (
            row,
            "no_finished_row".to_string(),
            format!(
                "is {} and no pipeline row for this worktree finished",
                row.status.as_str()
            ),
            false,
        ),
        GatingRow::Finished(row) => {
            let latest = db.latest_gate_attestation(row.id)?;
            let trusted = trusted_gate_for(row, latest.as_ref());
            let reason = if !trusted.is_satisfied() {
                trusted.detail(row.id)
            } else if let Some(attestation) = latest.as_ref()
                && attestation.commit_oid != candidate_oid
            {
                format!(
                    "was gated on {} but the enqueued commit is {candidate_oid}",
                    attestation.commit_oid
                )
            } else {
                return Ok(());
            };
            (row, trusted.token().to_string(), reason, true)
        }
    };
    if let Some(why) = admin_why {
        let account = crate::platform::current_actor_identity()
            .unwrap_or_else(|| "os account unavailable".to_string());
        let actor = format!("{account}, thegn pid {}", std::process::id());
        let note = thegn_core::pipeline_report::note_text(&format!(
            "merge admitted without a satisfied gate attestation (admin): actor {actor}; reason {why}; prior gate verdict {gate_state}: {reason}; target commit {candidate_oid}"
        ))
        .map_err(|error| anyhow::anyhow!("{error}"))?;
        db.append_dispatch_note(row.id, &note)?;
        return Ok(());
    }
    Err(anyhow::Error::new(PipelineMergeRefused {
        worktree: worktree.to_string(),
        row: row.id,
        reason,
        gate_hint,
    }))
}

/// Check whether one land may rely on the newest pipeline gate evidence.
///
/// The target tip is deliberately not persisted in the attestation schema: a
/// land is trusted only when that tip is an ancestor of the attested commit.
/// Moving the target in the meantime therefore makes this check fail closed.
#[cfg(test)]
pub(crate) fn trusted_land_gate(
    db: &Db,
    worktree: &str,
    folded_commit: &str,
    target_tip: &str,
    repo: &Path,
) -> std::result::Result<(), String> {
    trusted_land_gate_id(db, worktree, folded_commit, target_tip, repo).map(|_| ())
}

/// Return the trusted attestation id for `trusted_land_gate`, for the CLI's
/// success message. Keeping the public check's return type as `()` makes it
/// clear that callers must not treat the id as a new authority.
pub(crate) fn trusted_land_gate_id(
    db: &Db,
    worktree: &str,
    folded_commit: &str,
    target_tip: &str,
    repo: &Path,
) -> std::result::Result<i64, String> {
    let canonical = std::fs::canonicalize(worktree)
        .unwrap_or_else(|_| PathBuf::from(worktree))
        .to_string_lossy()
        .to_string();
    let spellings = pipeline_spellings(db, worktree, &canonical)
        .map_err(|error| format!("could not read pipeline gate rows: {error}"))?;
    let spellings = spellings.iter().map(String::as_str).collect::<Vec<_>>();
    let rows = db
        .pipeline_rows_for_worktree_paths(&spellings)
        .map_err(|error| format!("could not read pipeline gate rows: {error}"))?;
    let row = match gating_row(&rows) {
        GatingRow::None => {
            return Err(format!(
                "no pipeline gate row is bound to worktree {worktree}"
            ));
        }
        GatingRow::Unfinished(row) => {
            return Err(format!(
                "pipeline gate row {} binding is unfinished ({})",
                row.id,
                row.status.as_str()
            ));
        }
        GatingRow::Unrecognized(row) => {
            return Err(format!(
                "pipeline gate row {} binding has unrecognized status",
                row.id
            ));
        }
        GatingRow::NoFinishedRow(row) => {
            return Err(format!(
                "pipeline gate row {} binding is {} and no pipeline row for worktree {worktree} finished",
                row.id,
                row.status.as_str()
            ));
        }
        GatingRow::Finished(row) => row,
    };
    let latest = db
        .latest_gate_attestation(row.id)
        .map_err(|error| {
            format!(
                "could not read attestation for pipeline row {}: {error}",
                row.id
            )
        })?
        .ok_or_else(|| format!("pipeline row {} has no gate attestation", row.id))?;
    if latest.commit_oid != folded_commit {
        return Err(format!(
            "attestation {} commit binding is {} but land commit is {folded_commit}",
            latest.id, latest.commit_oid
        ));
    }
    let trusted = trusted_gate_for(row, Some(&latest));
    if !trusted.is_satisfied() {
        return Err(format!(
            "attestation {} trust binding is not satisfied: {}",
            latest.id,
            trusted.detail(row.id).replace('\n', " ")
        ));
    }
    let folded_tree = observed_text(
        repo,
        &[
            "rev-parse",
            "--verify",
            &format!("{folded_commit}^{{tree}}"),
        ],
        &format!("land commit {folded_commit} tree binding could not be observed"),
    )?;
    if folded_tree != latest.tree_oid {
        return Err(format!(
            "attestation {} tree binding is {} but land tree is {folded_tree}",
            latest.id, latest.tree_oid
        ));
    }
    if !crate::integrate::candidate_is_ancestor(repo, target_tip, folded_commit) {
        return Err(format!(
            "target-tip binding failed: target tip {target_tip} is not an ancestor of land commit {folded_commit}"
        ));
    }
    Ok(latest.id)
}

fn observe_attestation_context(
    row: &thegn_core::issue::AgentDispatch,
    attestation: &GateAttestation,
) -> std::result::Result<AttestationContext, String> {
    let input = PathBuf::from(&row.worktree_path);
    let worktree = std::fs::canonicalize(&input)
        .map_err(|error| format!("cannot canonicalize worktree {}: {error}", input.display()))?;
    let top = observed_text(
        &worktree,
        &["rev-parse", "--show-toplevel"],
        "worktree root could not be observed",
    )?;
    let top = std::fs::canonicalize(top.trim())
        .map_err(|error| format!("cannot canonicalize Git worktree root: {error}"))?;
    if top != worktree {
        return Err("dispatch path is not the root of its Git worktree".to_string());
    }
    let branch_ref = observed_branch_ref(&worktree)?;
    let head_oid = observed_oid(
        &worktree,
        &["rev-parse", "--verify", "HEAD^{commit}"],
        "commit",
    )?;
    let head_tree_oid = observed_oid(&worktree, &["rev-parse", "--verify", "HEAD^{tree}"], "tree")?;
    let repo = observed_text(
        &worktree,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        "repository common directory could not be observed",
    )?;
    let repo = std::fs::canonicalize(repo)
        .map_err(|error| format!("cannot canonicalize repository common directory: {error}"))?
        .display()
        .to_string();
    let log_present = std::fs::metadata(&attestation.log_path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0);
    // The status walk and the full index listing are the costly reads here.
    // Evidence with no log, or bound to another commit or tree, is refused
    // for that before cleanliness is consulted, so skip both and report the
    // unscanned tree as dirty (fail closed).
    let bound_to_head =
        log_present && attestation.commit_oid == head_oid && attestation.tree_oid == head_tree_oid;
    let tree_dirty = if bound_to_head {
        let dirty = git_text(&worktree, &["status", "--porcelain"])
            .map_err(|error| format!("worktree status could not be observed: {error}"))?;
        let has_gitlinks = has_gitlinks(&worktree)
            .map_err(|error| format!("worktree gitlinks could not be observed: {error}"))?;
        !dirty.is_empty() || has_gitlinks
    } else {
        true
    };
    Ok(AttestationContext {
        dispatch_row: row.id,
        repo,
        worktree: worktree.display().to_string(),
        branch_ref,
        head_oid,
        head_tree_oid,
        tree_dirty,
        log_present,
    })
}

fn observed_oid(
    worktree: &Path,
    args: &[&str],
    label: &str,
) -> std::result::Result<String, String> {
    let value = git_text(worktree, args)
        .map_err(|error| format!("{label} OID could not be observed: {error}"))?;
    let value = value.strip_suffix('\n').unwrap_or(&value);
    if !valid_oid(value) {
        return Err(format!("Git returned malformed {label} OID"));
    }
    Ok(value.to_string())
}

fn git_text(
    worktree: &Path,
    args: &[&str],
) -> std::result::Result<String, thegn_core::git_run::GitTextError> {
    super::git_text_local(worktree, args)
}

fn has_gitlinks(worktree: &Path) -> std::result::Result<bool, thegn_core::git_run::GitTextError> {
    // Raw NUL-separated stage records: `-z` keeps path bytes untouched so a
    // tracked file name that is not UTF-8 cannot fail the gate, and no path
    // can forge an entry boundary. Scanning bytes also avoids octal quoting
    // expanding high-byte names past the read cap.
    let entries = util::git_out_raw(
        worktree,
        &[
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "submodule.recurse=false",
            "ls-files",
            "--stage",
            "-z",
            "--",
        ],
    )
    .map_err(thegn_core::git_run::GitTextError::Failed)?;
    Ok(entries
        .split(|byte| *byte == 0)
        .any(|entry| entry.starts_with(b"160000 ")))
}

fn observed_text(
    worktree: &Path,
    args: &[&str],
    label: &str,
) -> std::result::Result<String, String> {
    let value = git_text(worktree, args).map_err(|error| format!("{label}: {error}"))?;
    if value.is_empty() {
        return Err(format!("{label}: Git succeeded with empty stdout"));
    }
    Ok(value)
}

fn observed_branch_ref(worktree: &Path) -> std::result::Result<String, String> {
    classify_branch_ref(git_text(worktree, &["symbolic-ref", "-q", "HEAD"])).map_err(|error| {
        match error {
            BranchRefError::Detached => {
                "branch ref could not be observed (HEAD may be detached)".to_string()
            }
            BranchRefError::Unreadable(error) => {
                format!("could not read the worktree's branch: {error}")
            }
        }
    })
}

/// Why `git symbolic-ref -q HEAD` produced no branch ref.
#[derive(Debug)]
enum BranchRefError {
    /// HEAD is detached: Git exited 1 quietly, or printed nothing.
    Detached,
    /// Git could not answer (timeout, spawn failure, corrupt HEAD, ...).
    Unreadable(thegn_core::git_run::GitTextError),
}

/// Separate a detached HEAD from any other `symbolic-ref` failure so the
/// refusal points the operator at the right fix.
fn classify_branch_ref(
    result: std::result::Result<String, thegn_core::git_run::GitTextError>,
) -> std::result::Result<String, BranchRefError> {
    match result {
        Ok(value) if !value.is_empty() => Ok(value),
        Ok(_) => Err(BranchRefError::Detached),
        Err(error) if symbolic_ref_is_detached(&error) => Err(BranchRefError::Detached),
        Err(error) => Err(BranchRefError::Unreadable(error)),
    }
}

fn branch_ref_refusal(error: BranchRefError) -> String {
    match error {
        BranchRefError::Detached => {
            "worktree has detached HEAD; check out a branch before running the gate".to_string()
        }
        BranchRefError::Unreadable(error) => {
            format!("could not read the worktree's branch: {error}")
        }
    }
}

fn symbolic_ref_is_detached(error: &thegn_core::git_run::GitTextError) -> bool {
    matches!(
        error,
        thegn_core::git_run::GitTextError::Failed(
            thegn_core::git_run::GitOutcome::Exit {
                code: Some(1),
                stderr_tail,
            }
        ) if stderr_tail.is_empty()
    )
}

#[derive(Debug)]
struct GateRunRefusal {
    id: i64,
    message: String,
}

impl std::fmt::Display for GateRunRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "dispatch {}: {}", self.id, self.message)
    }
}

impl std::error::Error for GateRunRefusal {}

fn refusal(id: i64, message: impl Into<String>) -> anyhow::Error {
    GateRunRefusal {
        id,
        message: message.into(),
    }
    .into()
}

pub(super) fn run(cfg: &Config, id: i64, json: bool) -> Result<()> {
    let db = Db::open()?;
    let state = util::xdg_state_home();
    let logs = ensure_private_dir_beneath(&state, Path::new("thegn/pipeline-gates"))
        .context("could not secure pipeline gate log directory")?;
    let stored = gate_row(
        &db,
        cfg,
        id,
        &logs,
        &crate::integrate::gate_tip,
        &util::now_ms,
    )?;
    if json {
        crate::cmd::emit_json(&stored)?;
    } else {
        thegn_core::outln!(
            "gate {} for dispatch {} at {} (log: {})",
            stored.outcome.as_str(),
            stored.dispatch_row,
            &stored.commit_oid[..stored.commit_oid.len().min(12)],
            stored.log_path
        );
    }
    match stored.outcome {
        GateOutcome::Passed => Ok(()),
        GateOutcome::Failed => {
            anyhow::bail!("gate failed for dispatch {id}; see {}", stored.log_path)
        }
        GateOutcome::Error => Err(anyhow::Error::new(crate::cmd::Retryable(anyhow::anyhow!(
            "gate could not run for dispatch {id}: {}; see {}",
            stored.reason,
            stored.log_path
        )))),
    }
}

fn gate_row(
    db: &Db,
    cfg: &Config,
    id: i64,
    logs: &PrivateDir,
    runner: &dyn Fn(
        &Path,
        &str,
        &thegn_core::config::MergeQueueConfig,
    ) -> Result<crate::integrate::GateVerdict>,
    now_ms: &dyn Fn() -> i64,
) -> Result<StoredGateAttestation> {
    let row = db
        .get_dispatch(id)?
        .ok_or_else(|| refusal(id, "row does not exist"))?;
    let worktree_input = PathBuf::from(&row.worktree_path);
    let worktree = std::fs::canonicalize(&worktree_input).map_err(|error| {
        refusal(
            id,
            format!(
                "worktree {} is missing or remote: {error}; restore its local checkout",
                worktree_input.display()
            ),
        )
    })?;
    let top = observed_text(
        &worktree,
        &["rev-parse", "--show-toplevel"],
        "worktree is not a local Git worktree; restore its local checkout",
    )
    .map_err(|error| refusal(id, error))?;
    let top = std::fs::canonicalize(top.trim())
        .map_err(|error| refusal(id, format!("cannot resolve worktree root: {error}")))?;
    if top != worktree {
        return Err(refusal(
            id,
            "dispatch path is not the root of its Git worktree",
        ));
    }

    let root = crate::integrate::main_checkout(&worktree).ok_or_else(|| {
        refusal(
            id,
            "worktree has no local repository checkout; restore the repository",
        )
    })?;
    if let Some(reason) = cfg.workspace_overlay_refusal(&root) {
        return Err(refusal(
            id,
            format!(
                "repository configuration is refused: {reason}; repair the trusted workspace overlay"
            ),
        ));
    }
    let mq = cfg.repo_merge_queue(&root);
    if mq.gate_command.trim().is_empty() {
        return Err(refusal(
            id,
            format!(
                "no [merge_queue] gate_command is configured for {}; an empty gate is not evidence; configure it and retry",
                root.display()
            ),
        ));
    }
    let branch_ref = classify_branch_ref(git_text(&worktree, &["symbolic-ref", "-q", "HEAD"]))
        .map_err(|error| refusal(id, branch_ref_refusal(error)))?;
    let commit_oid = required_oid(
        id,
        &worktree,
        &["rev-parse", "--verify", "HEAD^{commit}"],
        "commit",
    )?;
    let tree_oid = required_oid(
        id,
        &worktree,
        &["rev-parse", "--verify", "HEAD^{tree}"],
        "tree",
    )?;
    let repo = observed_text(
        &worktree,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        "cannot resolve repository common directory",
    )
    .map_err(|error| refusal(id, error))?;
    let repo = std::fs::canonicalize(repo)
        .map_err(|error| {
            refusal(
                id,
                format!("cannot canonicalize repository common directory: {error}"),
            )
        })?
        .display()
        .to_string();
    let dirty = git_text(&worktree, &["status", "--porcelain"])
        .map_err(|error| refusal(id, format!("could not inspect worktree status: {error}")))?;
    let has_gitlinks = has_gitlinks(&worktree)
        .map_err(|error| refusal(id, format!("could not inspect worktree gitlinks: {error}")))?;
    if !dirty.is_empty() || has_gitlinks {
        return Err(refusal(
            id,
            "worktree is dirty or contains uninspected gitlinks; commit, stash, or inspect submodules first: the gate runs the committed tree, not your working files",
        ));
    }

    let started = now_ms();
    let result = runner(&root, &commit_oid, &mq);
    let ended = now_ms();
    let (outcome, exit, reason, verdict_log) = match result {
        Ok(crate::integrate::GateVerdict::Passed) => {
            (GateOutcome::Passed, Some(0), String::new(), String::new())
        }
        Ok(crate::integrate::GateVerdict::Failed { log }) => (
            GateOutcome::Failed,
            None,
            "gate command failed".to_string(),
            log,
        ),
        Ok(crate::integrate::GateVerdict::Error {
            reason,
            log,
            phase,
            class,
        }) => (
            GateOutcome::Error,
            None,
            format!("{}/{}: {reason}", phase.as_str(), class.as_str()),
            log,
        ),
        Err(error) => (
            GateOutcome::Error,
            None,
            format!("runner error: {error:#}"),
            format!("{error:#}"),
        ),
    };
    let sequence = GATE_LOG_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let log_name = format!("row-{id}-{started}-{}-{sequence}.log", std::process::id());
    let body = format!(
        "row: {id}\nrepo: {repo}\nworktree: {}\nbranch: {branch_ref}\ncommit: {commit_oid}\ntree: {tree_oid}\ncommand: {}\nstarted_ms: {started}\nended_ms: {ended}\noutcome: {}\nreason: {reason}\n\n{verdict_log}",
        worktree.display(),
        mq.gate_command,
        outcome.as_str()
    );
    let body = if body.trim().is_empty() {
        "gate runner produced no output\n".to_string()
    } else {
        body
    };
    let log_path = logs
        .write_owner_only_atomic(&log_name, body.as_bytes())?
        .display()
        .to_string();
    let att = GateAttestation {
        dispatch_row: id,
        repo,
        worktree: worktree.display().to_string(),
        branch_ref,
        commit_oid,
        tree_oid,
        command: mq.gate_command,
        started_ms: started,
        ended_ms: ended,
        exit,
        log_path,
        runner: GateRunner::LeadRunner,
    };
    let stored_id = db
        .record_gate_attestation(&att, outcome, &reason)
        .map_err(|error| {
            if error.downcast_ref::<GateAttestationRefusal>().is_some() {
                error
            } else {
                error.context(format!(
                    "could not persist gate attestation for dispatch {id}"
                ))
            }
        })?;
    Ok(StoredGateAttestation {
        id: stored_id,
        dispatch_row: att.dispatch_row,
        repo: att.repo,
        worktree: att.worktree,
        branch_ref: att.branch_ref,
        commit_oid: att.commit_oid,
        tree_oid: att.tree_oid,
        command: att.command,
        started_ms: att.started_ms,
        ended_ms: att.ended_ms,
        exit: att.exit,
        log_path: att.log_path,
        runner: att.runner.as_str().to_string(),
        outcome,
        reason,
    })
}

fn required_oid(id: i64, worktree: &Path, args: &[&str], label: &str) -> Result<String> {
    let value = git_text(worktree, args).map_err(|error| {
        refusal(
            id,
            format!("cannot resolve {label} OID; repair the worktree and retry: {error}"),
        )
    })?;
    let value = value.strip_suffix('\n').unwrap_or(&value);
    if !valid_oid(value) {
        return Err(refusal(
            id,
            format!("Git returned malformed {label} OID; repair the repository"),
        ));
    }
    Ok(value.to_string())
}

fn valid_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::{
        branch_ref_refusal, classify_branch_ref, gate_row, observed_branch_ref,
        pipeline_merge_admission, trusted_gate_for, trusted_gate_with, trusted_land_gate,
        trusted_land_gate_id,
    };
    use crate::integrate::{GateErrorClass, GatePhase, GateVerdict};
    use std::path::{Path, PathBuf};
    use thegn_core::StoredGateAttestation;
    use thegn_core::config::{Config, MergeQueueConfig};
    use thegn_core::db::Db;
    use thegn_core::fsperm::ensure_private_dir_beneath;
    use thegn_core::issue::{AgentDispatchStatus, NewDispatch};
    use thegn_core::pipeline_gate_attest::{
        AttestationContext, AttestationRefusal, AttestationVerdict, GateAttestation, GateOutcome,
        GateRunner, TrustedGate,
    };
    use thegn_core::store::NotificationStore;
    use thegn_core::util;

    #[expect(
        clippy::disallowed_methods,
        reason = "fixture captures git command output to verify setup"
    )]
    fn git(dir: &Path, args: &[&str]) -> String {
        let output = util::git_cmd(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "fixture feeds git command input to build a large index"
    )]
    fn git_with_stdin(dir: &Path, args: &[&str], input: &[u8]) {
        use std::io::Write as _;
        let mut child = util::git_cmd(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("repo");
        std::fs::create_dir(&path).unwrap();
        init_repo(&path);
        (dir, path)
    }

    fn init_repo(path: &Path) {
        git(path, &["init", "--quiet"]);
        git(path, &["config", "user.name", "Test User"]);
        git(path, &["config", "user.email", "test@example.invalid"]);
        std::fs::write(path.join("file.txt"), "committed\n").unwrap();
        git(path, &["add", "file.txt"]);
        git(
            path,
            &["-c", "commit.gpgsign=false", "commit", "-m", "fixture"],
        );
    }

    fn setup(
        worktree: &Path,
    ) -> (
        Db,
        i64,
        Config,
        tempfile::TempDir,
        thegn_core::fsperm::PrivateDir,
    ) {
        let db_dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&db_dir.path().join("state.db")).unwrap();
        let id = db
            .put_agent_dispatch(NewDispatch::new(
                "linear:THE-1103",
                &worktree.display().to_string(),
                "fixture",
            ))
            .unwrap();
        let cfg = Config {
            merge_queue: MergeQueueConfig {
                gate_command: "just test".to_string(),
                ..MergeQueueConfig::default()
            },
            ..Config::default()
        };
        let log_dir = tempfile::tempdir().unwrap();
        let logs = ensure_private_dir_beneath(log_dir.path(), Path::new("gates")).unwrap();
        (db, id, cfg, log_dir, logs)
    }

    fn pipeline_setup(
        worktree: &Path,
    ) -> (
        Db,
        i64,
        Config,
        tempfile::TempDir,
        thegn_core::fsperm::PrivateDir,
    ) {
        let db_dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&db_dir.path().join("state.db")).unwrap();
        let path = worktree.display().to_string();
        let id = db
            .put_agent_dispatch(NewDispatch {
                stage: Some("code"),
                artifact_path: Some(".thegn/pipeline/THE-1103/code/1.md"),
                ..NewDispatch::new("linear:THE-1103", &path, "fixture")
            })
            .unwrap();
        let cfg = Config {
            merge_queue: MergeQueueConfig {
                gate_command: "just test".to_string(),
                ..MergeQueueConfig::default()
            },
            ..Config::default()
        };
        let log_dir = tempfile::tempdir().unwrap();
        let logs = ensure_private_dir_beneath(log_dir.path(), Path::new("gates")).unwrap();
        (db, id, cfg, log_dir, logs)
    }

    fn finish_pipeline_row(db: &Db, id: i64) {
        db.update_dispatch_status(id, AgentDispatchStatus::Done)
            .unwrap();
    }

    fn assert_refused(result: anyhow::Result<StoredGateAttestation>, row: i64) {
        let error = result.unwrap_err();
        let refusal = error.downcast_ref::<super::GateRunRefusal>().unwrap();
        assert_eq!(refusal.id, row);
        assert!(!refusal.message.trim().is_empty());
    }

    #[test]
    fn gate_records_a_passing_attestation_bound_to_head() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, cfg, _log_dir, logs) = setup(&repo_path);
        let commit = git(&repo_path, &["rev-parse", "HEAD"]);
        let tree = git(&repo_path, &["rev-parse", "HEAD^{tree}"]);
        let stored = gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| Ok(GateVerdict::Passed),
            &|| 100,
        )
        .unwrap();
        assert_eq!(stored.commit_oid, commit);
        assert_eq!(stored.tree_oid, tree);
        assert_eq!(stored.runner, "lead_runner");
        assert!(
            !std::fs::read_to_string(&stored.log_path)
                .unwrap()
                .is_empty()
        );
        let ctx = AttestationContext {
            dispatch_row: id,
            repo: stored.repo.clone(),
            worktree: stored.worktree.clone(),
            branch_ref: stored.branch_ref.clone(),
            head_oid: commit,
            head_tree_oid: tree,
            tree_dirty: false,
            log_present: true,
        };
        let att = GateAttestation {
            dispatch_row: stored.dispatch_row,
            repo: stored.repo.clone(),
            worktree: stored.worktree.clone(),
            branch_ref: stored.branch_ref.clone(),
            commit_oid: stored.commit_oid.clone(),
            tree_oid: stored.tree_oid.clone(),
            command: stored.command.clone(),
            started_ms: stored.started_ms,
            ended_ms: stored.ended_ms,
            exit: stored.exit,
            log_path: stored.log_path.clone(),
            runner: GateRunner::LeadRunner,
        };
        assert_eq!(
            thegn_core::pipeline_gate_attest::attestation_satisfies(&att, &ctx),
            AttestationVerdict::Satisfied
        );
    }

    #[test]
    fn gate_records_a_failed_attestation_and_errors() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, cfg, _log_dir, logs) = setup(&repo_path);
        let failed = gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| {
                Ok(GateVerdict::Failed {
                    log: "failure output".to_string(),
                })
            },
            &|| 101,
        )
        .unwrap();
        assert_eq!(failed.outcome, GateOutcome::Failed);
        assert!(failed.exit.is_none());
        assert!(
            std::fs::read_to_string(&failed.log_path)
                .unwrap()
                .contains("failure output")
        );
        let errored = gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| {
                Ok(GateVerdict::Error {
                    reason: "missing tool".to_string(),
                    log: "stderr".to_string(),
                    phase: GatePhase::Gate,
                    class: GateErrorClass::Spawn,
                })
            },
            &|| 102,
        )
        .unwrap();
        assert_eq!(errored.outcome, GateOutcome::Error);
        assert!(errored.exit.is_none());
        assert!(errored.reason.contains("gate/spawn"));
        let runner_error = gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| Err(anyhow::anyhow!("runner crashed")),
            &|| 103,
        )
        .unwrap();
        assert_eq!(runner_error.outcome, GateOutcome::Error);
        assert!(runner_error.reason.contains("runner error: runner crashed"));
        assert_eq!(db.gate_attestations_for(id, 10).unwrap().len(), 3);
    }

    #[test]
    fn gate_accepts_a_tracked_file_name_that_is_not_utf8() {
        let Some(name) = crate::platform::test_non_utf8_file_name() else {
            return;
        };
        let (_repo_dir, repo_path) = repo();
        if let Err(error) = std::fs::write(repo_path.join(&name), "latin-1 name\n") {
            if matches!(
                error.kind(),
                std::io::ErrorKind::InvalidInput | std::io::ErrorKind::Unsupported
            ) {
                return; // this filesystem rejects invalid UTF-8 names
            }
            panic!("writing non-UTF-8 fixture failed: {error}");
        }
        git(&repo_path, &["add", "-A"]);
        git(
            &repo_path,
            &["-c", "commit.gpgsign=false", "commit", "-m", "latin-1 name"],
        );
        assert!(!super::has_gitlinks(&repo_path).unwrap());
        let (db, id, cfg, _log_dir, logs) = setup(&repo_path);
        let stored = gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| Ok(GateVerdict::Passed),
            &|| 100,
        )
        .unwrap();
        assert_eq!(stored.outcome, GateOutcome::Passed);
    }

    #[test]
    fn gitlink_scan_handles_an_index_larger_than_the_quoted_read_cap() {
        let (_repo_dir, repo_path) = repo();
        let head = git(&repo_path, &["rev-parse", "HEAD"]);
        // Four 200-byte components of two-byte UTF-8 characters: raw stage
        // records stay under the 64 MiB read cap, while quoted output expands
        // every high byte to four ASCII characters and overflows it.
        let component = "\u{e9}".repeat(100);
        let mut prefix = String::new();
        for _ in 0..4 {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(&component);
        }
        let mut index_info = String::new();
        for i in 0..24_000 {
            index_info.push_str(&format!("100644 {head} 0\t{prefix}/{i}\n"));
        }
        git_with_stdin(
            &repo_path,
            &["update-index", "--add", "--index-info"],
            index_info.as_bytes(),
        );

        assert!(!super::has_gitlinks(&repo_path).unwrap());
    }

    #[test]
    fn gitlink_scan_still_finds_a_gitlink_entry() {
        let (_repo_dir, repo_path) = repo();
        let head = git(&repo_path, &["rev-parse", "HEAD"]);
        git(
            &repo_path,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},modules/example"),
            ],
        );
        assert!(super::has_gitlinks(&repo_path).unwrap());
    }

    #[test]
    fn gate_refuses_an_unconfigured_gate_without_recording() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, _, _log_dir, logs) = setup(&repo_path);
        let cfg = Config::default();
        let result = gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| Ok(GateVerdict::Passed),
            &|| 100,
        );
        assert_refused(result, id);
        assert!(db.gate_attestations_for(id, 10).unwrap().is_empty());
    }

    #[test]
    fn gate_refuses_a_dirty_worktree_without_running() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, cfg, _log_dir, logs) = setup(&repo_path);
        std::fs::write(repo_path.join("file.txt"), "dirty\n").unwrap();
        let result = gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| panic!("dirty worktree must not run gate"),
            &|| 100,
        );
        assert_refused(result, id);
        assert!(db.gate_attestations_for(id, 10).unwrap().is_empty());
    }

    #[test]
    fn gate_refuses_detached_head() {
        let (_repo_dir, repo_path) = repo();
        git(&repo_path, &["checkout", "--detach", "--quiet", "HEAD"]);
        let (db, id, cfg, _log_dir, logs) = setup(&repo_path);
        let result = gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| Ok(GateVerdict::Passed),
            &|| 100,
        );
        assert_refused(result, id);
        assert!(db.gate_attestations_for(id, 10).unwrap().is_empty());
    }

    #[test]
    fn gate_branch_refusal_names_detached_head_only_when_detached() {
        use thegn_core::git_run::{GitOutcome, GitTextError};
        let detached = classify_branch_ref(Err(GitTextError::Failed(GitOutcome::Exit {
            code: Some(1),
            stderr_tail: String::new(),
        })))
        .unwrap_err();
        assert_eq!(
            branch_ref_refusal(detached),
            "worktree has detached HEAD; check out a branch before running the gate"
        );
        let empty = classify_branch_ref(Ok(String::new())).unwrap_err();
        assert!(branch_ref_refusal(empty).contains("detached HEAD"));

        for error in [
            GitTextError::Failed(GitOutcome::Exit {
                code: Some(128),
                stderr_tail: "fatal: bad HEAD".to_string(),
            }),
            GitTextError::Failed(GitOutcome::Spawn(std::io::Error::other("no git"))),
            GitTextError::InvalidUtf8,
        ] {
            let message = branch_ref_refusal(classify_branch_ref(Err(error)).unwrap_err());
            assert!(
                message.starts_with("could not read the worktree's branch: "),
                "{message}"
            );
            assert!(!message.contains("detached"), "{message}");
        }
        assert_eq!(
            classify_branch_ref(Ok("refs/heads/main".to_string())).unwrap(),
            "refs/heads/main"
        );
    }

    #[test]
    fn gate_row_refuses_an_unreadable_branch_and_retains_git_cause() {
        let (_repo_dir, repo_path) = repo();
        // symbolic-ref prints the malformed ref bytes successfully, and the
        // typed Git text boundary reports the invalid UTF-8 to both callers.
        std::fs::write(repo_path.join(".git/HEAD"), b"ref: refs/heads/\xff\n").unwrap();
        let branch_error = observed_branch_ref(&repo_path).unwrap_err();
        assert!(
            branch_error.starts_with("could not read the worktree's branch: "),
            "{branch_error}"
        );
        assert!(branch_error.contains("not valid UTF-8"), "{branch_error}");

        let (db, id, cfg, _log_dir, logs) = setup(&repo_path);
        let result = gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| panic!("an unreadable branch must refuse before running the gate"),
            &|| 100,
        );
        let error = match result {
            Ok(_) => panic!("an unreadable branch must refuse before running the gate"),
            Err(error) => error,
        };
        let refusal = error.downcast_ref::<super::GateRunRefusal>().unwrap();
        assert_eq!(refusal.id, id);
        assert!(
            refusal
                .message
                .starts_with("could not read the worktree's branch: "),
            "{}",
            refusal.message
        );
        assert!(
            refusal.message.contains("not valid UTF-8"),
            "{}",
            refusal.message
        );
    }

    #[test]
    fn land_gate_refuses_an_unreadable_repository_with_typed_git_reason() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, cfg, _log_dir, logs) = pipeline_setup(&repo_path);
        gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| Ok(GateVerdict::Passed),
            &|| 100,
        )
        .unwrap();
        finish_pipeline_row(&db, id);
        let commit = git(&repo_path, &["rev-parse", "HEAD"]);
        let git_dir = repo_path.join(".git");
        if thegn_core::fsperm::set_mode_for_test(&git_dir, 0o000).is_err() {
            return;
        }
        let result = trusted_land_gate(
            &db,
            &repo_path.display().to_string(),
            &commit,
            &commit,
            &repo_path,
        );
        thegn_core::fsperm::set_mode_for_test(&git_dir, 0o700).unwrap();
        let error = result.unwrap_err();
        assert!(error.contains("could not be observed"), "{error}");
        assert!(error.contains("Git exited"), "{error}");
    }

    #[test]
    fn gate_refuses_a_missing_worktree() {
        let parent = tempfile::tempdir().unwrap();
        let missing = parent.path().join("removed-worktree");
        let (db, id, cfg, _log_dir, logs) = setup(&missing);
        let result = gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| Ok(GateVerdict::Passed),
            &|| 100,
        );
        assert_refused(result, id);
        assert!(db.gate_attestations_for(id, 10).unwrap().is_empty());
    }

    #[test]
    fn trusted_gate_for_is_satisfied_after_a_gate_run() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, cfg, _log_dir, logs) = setup(&repo_path);
        gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| Ok(GateVerdict::Passed),
            &|| 100,
        )
        .unwrap();
        let row = db.get_dispatch(id).unwrap().unwrap();
        let latest = db.latest_gate_attestation(id).unwrap().unwrap();
        assert!(matches!(
            trusted_gate_for(&row, Some(&latest)),
            TrustedGate::Satisfied { .. }
        ));
    }

    #[test]
    fn trusted_gate_for_is_stale_after_a_new_commit() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, cfg, _log_dir, logs) = setup(&repo_path);
        gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| Ok(GateVerdict::Passed),
            &|| 100,
        )
        .unwrap();
        std::fs::write(repo_path.join("new.txt"), "new commit\n").unwrap();
        git(&repo_path, &["add", "new.txt"]);
        git(
            &repo_path,
            &["-c", "commit.gpgsign=false", "commit", "-m", "new tip"],
        );
        let row = db.get_dispatch(id).unwrap().unwrap();
        let latest = db.latest_gate_attestation(id).unwrap().unwrap();
        assert!(matches!(
            trusted_gate_for(&row, Some(&latest)),
            TrustedGate::Refused {
                refusal: AttestationRefusal::StaleCommit { .. },
                ..
            }
        ));
    }

    #[test]
    fn trusted_gate_skips_worktree_observation_when_the_gate_did_not_pass() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, cfg, _log_dir, logs) = setup(&repo_path);
        gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| {
                Ok(GateVerdict::Failed {
                    log: "failure output".to_string(),
                })
            },
            &|| 100,
        )
        .unwrap();
        let row = db.get_dispatch(id).unwrap().unwrap();
        let latest = db.latest_gate_attestation(id).unwrap().unwrap();
        let verdict = trusted_gate_with(&row, Some(&latest), &|_, _| {
            panic!("a gate that did not pass must not spawn Git to observe the worktree")
        });
        assert!(
            matches!(
                verdict,
                TrustedGate::NotPassed {
                    outcome: GateOutcome::Failed,
                    ..
                }
            ),
            "{verdict:?}"
        );
        assert_eq!(verdict, trusted_gate_for(&row, Some(&latest)));
    }

    #[test]
    fn trusted_gate_for_skips_the_cleanliness_scan_for_a_stale_commit() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, cfg, _log_dir, logs) = setup(&repo_path);
        gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| Ok(GateVerdict::Passed),
            &|| 100,
        )
        .unwrap();
        std::fs::write(repo_path.join("new.txt"), "new commit\n").unwrap();
        git(&repo_path, &["add", "new.txt"]);
        git(
            &repo_path,
            &["-c", "commit.gpgsign=false", "commit", "-m", "new tip"],
        );
        // A corrupt index fails `git status` and `git ls-files` but not the
        // ref reads. Evidence for another commit is stale whatever the tree
        // holds, so those two scans must not run (they used to, and their
        // failure hid the stale verdict).
        std::fs::write(repo_path.join(".git/index"), b"not an index").unwrap();
        let row = db.get_dispatch(id).unwrap().unwrap();
        let latest = db.latest_gate_attestation(id).unwrap().unwrap();
        let verdict = trusted_gate_for(&row, Some(&latest));
        assert!(
            matches!(
                verdict,
                TrustedGate::Refused {
                    refusal: AttestationRefusal::StaleCommit { .. },
                    ..
                }
            ),
            "{verdict:?}"
        );
    }

    #[test]
    fn trusted_gate_for_still_scans_cleanliness_when_bound_to_head() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, cfg, _log_dir, logs) = setup(&repo_path);
        gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| Ok(GateVerdict::Passed),
            &|| 100,
        )
        .unwrap();
        std::fs::write(repo_path.join("file.txt"), "dirty\n").unwrap();
        let row = db.get_dispatch(id).unwrap().unwrap();
        let latest = db.latest_gate_attestation(id).unwrap().unwrap();
        let verdict = trusted_gate_for(&row, Some(&latest));
        assert!(
            matches!(
                verdict,
                TrustedGate::Refused {
                    refusal: AttestationRefusal::DirtyWorktree,
                    ..
                }
            ),
            "{verdict:?}"
        );
    }

    #[test]
    fn trusted_gate_for_refuses_a_missing_log() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, cfg, _log_dir, logs) = setup(&repo_path);
        gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| Ok(GateVerdict::Passed),
            &|| 100,
        )
        .unwrap();
        let row = db.get_dispatch(id).unwrap().unwrap();
        let latest = db.latest_gate_attestation(id).unwrap().unwrap();
        std::fs::remove_file(&latest.log_path).unwrap();
        assert!(matches!(
            trusted_gate_for(&row, Some(&latest)),
            TrustedGate::Refused {
                refusal: AttestationRefusal::MissingLog,
                ..
            }
        ));
    }

    #[test]
    fn trusted_gate_for_is_missing_without_an_attestation() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, _cfg, _log_dir, _logs) = setup(&repo_path);
        let row = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!(trusted_gate_for(&row, None), TrustedGate::Missing);
    }

    #[test]
    fn trusted_land_gate_refuses_when_no_pipeline_row_exists() {
        let (_repo_dir, repo_path) = repo();
        let db = Db::open_memory().unwrap();
        let commit = git(&repo_path, &["rev-parse", "HEAD"]);
        let error = trusted_land_gate(
            &db,
            &repo_path.display().to_string(),
            &commit,
            &commit,
            &repo_path,
        )
        .unwrap_err();
        assert!(error.contains("no pipeline gate row"), "{error}");
    }

    #[test]
    fn trusted_land_gate_refuses_an_unfinished_pipeline_row() {
        let (_repo_dir, repo_path) = repo();
        let (db, _id, _cfg, _log_dir, _logs) = pipeline_setup(&repo_path);
        let commit = git(&repo_path, &["rev-parse", "HEAD"]);
        let error = trusted_land_gate(
            &db,
            &repo_path.display().to_string(),
            &commit,
            &commit,
            &repo_path,
        )
        .unwrap_err();
        assert!(error.contains("unfinished"), "{error}");
    }

    #[test]
    fn trusted_land_gate_refuses_a_finished_row_without_attestation() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, _cfg, _log_dir, _logs) = pipeline_setup(&repo_path);
        finish_pipeline_row(&db, id);
        let commit = git(&repo_path, &["rev-parse", "HEAD"]);
        let error = trusted_land_gate(
            &db,
            &repo_path.display().to_string(),
            &commit,
            &commit,
            &repo_path,
        )
        .unwrap_err();
        assert!(error.contains("no gate attestation"), "{error}");
    }

    #[test]
    fn trusted_land_gate_refuses_a_worker_runner_attestation() {
        let (_repo_dir, repo_path) = repo();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("state.db");
        let db = Db::open_at(&db_path).unwrap();
        let worktree = repo_path.display().to_string();
        let id = db
            .put_agent_dispatch(NewDispatch {
                stage: Some("code"),
                artifact_path: Some(".thegn/pipeline/THE-1103/code/1.md"),
                ..NewDispatch::new("linear:THE-1103", &worktree, "fixture")
            })
            .unwrap();
        finish_pipeline_row(&db, id);
        let commit = git(&repo_path, &["rev-parse", "HEAD"]);
        let tree = git(&repo_path, &["rev-parse", "HEAD^{tree}"]);
        let repo_common = git(
            &repo_path,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        );
        let branch_ref = git(&repo_path, &["symbolic-ref", "-q", "HEAD"]);
        let worktree = std::fs::canonicalize(&repo_path)
            .unwrap()
            .display()
            .to_string();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO pipeline_gate_attestations
             (dispatch_id,repo,worktree,branch_ref,commit_oid,tree_oid,command,
              started_ms,ended_ms,exit_code,outcome,reason,log_path,runner)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            rusqlite::params![
                id,
                repo_common,
                worktree,
                branch_ref,
                commit,
                tree,
                "gate",
                1_i64,
                2_i64,
                0_i32,
                "passed",
                "",
                "/tmp/worker-gate.log",
                "worker",
            ],
        )
        .unwrap();
        let error = trusted_land_gate(
            &db,
            &repo_path.display().to_string(),
            &commit,
            &commit,
            &repo_path,
        )
        .unwrap_err();
        assert!(error.contains("trust binding"), "{error}");
    }

    #[test]
    fn trusted_land_gate_refuses_a_wrong_commit_binding() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, cfg, _log_dir, logs) = pipeline_setup(&repo_path);
        gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| Ok(GateVerdict::Passed),
            &|| 100,
        )
        .unwrap();
        finish_pipeline_row(&db, id);
        let commit = git(&repo_path, &["rev-parse", "HEAD"]);
        let error = trusted_land_gate(
            &db,
            &repo_path.display().to_string(),
            &"f".repeat(40),
            &commit,
            &repo_path,
        )
        .unwrap_err();
        assert!(error.contains("commit binding"), "{error}");
    }

    #[test]
    fn trusted_land_gate_refuses_a_non_ancestor_target_tip() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, cfg, _log_dir, logs) = pipeline_setup(&repo_path);
        gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| Ok(GateVerdict::Passed),
            &|| 100,
        )
        .unwrap();
        finish_pipeline_row(&db, id);
        let commit = git(&repo_path, &["rev-parse", "HEAD"]);
        let error = trusted_land_gate(
            &db,
            &repo_path.display().to_string(),
            &commit,
            &"0".repeat(40),
            &repo_path,
        )
        .unwrap_err();
        assert!(error.contains("target-tip binding"), "{error}");
    }

    #[test]
    fn trusted_land_gate_accepts_a_satisfied_attestation_and_returns_its_id() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, cfg, _log_dir, logs) = pipeline_setup(&repo_path);
        gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| Ok(GateVerdict::Passed),
            &|| 100,
        )
        .unwrap();
        finish_pipeline_row(&db, id);
        let commit = git(&repo_path, &["rev-parse", "HEAD"]);
        let attestation_id = trusted_land_gate_id(
            &db,
            &repo_path.display().to_string(),
            &commit,
            &commit,
            &repo_path,
        )
        .unwrap();
        assert!(attestation_id > 0);
    }

    #[test]
    fn merge_admission_refuses_an_ungated_finished_row() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, _cfg, _log_dir, _logs) = pipeline_setup(&repo_path);
        finish_pipeline_row(&db, id);
        let candidate = git(&repo_path, &["rev-parse", "HEAD"]);
        let result =
            pipeline_merge_admission(&db, &repo_path.display().to_string(), &candidate, None);
        assert!(matches!(
            result,
            Err(error) if error.downcast_ref::<thegn_core::pipeline_merge_admission::PipelineMergeRefused>()
                .is_some_and(|refusal| refusal.reason.contains("dispatch gate"))
        ));
    }

    #[test]
    fn merge_admission_refuses_a_finished_row_stored_under_a_symlink_alias() {
        let temp = thegn_core::testenv::symlinked_tempdir();
        if temp.path() == temp.real_path() {
            // This platform cannot create an unprivileged directory symlink.
            return;
        }
        init_repo(temp.real_path());
        let (db, id, _cfg, _log_dir, _logs) = pipeline_setup(temp.path());
        finish_pipeline_row(&db, id);
        let candidate = git(temp.real_path(), &["rev-parse", "HEAD"]);
        let result = pipeline_merge_admission(
            &db,
            &temp.real_path().display().to_string(),
            &candidate,
            None,
        );
        assert!(matches!(
            result,
            Err(error) if error.downcast_ref::<thegn_core::pipeline_merge_admission::PipelineMergeRefused>()
                .is_some_and(|refusal| refusal.reason.contains("dispatch gate"))
        ));
    }

    #[test]
    fn merge_admission_refuses_a_finished_row_stored_under_a_redundant_spelling() {
        let (_repo_dir, repo_path) = repo();
        let redundant_path = repo_path.join(".");
        let (db, id, _cfg, _log_dir, _logs) = pipeline_setup(&redundant_path);
        finish_pipeline_row(&db, id);
        let candidate = git(&repo_path, &["rev-parse", "HEAD"]);
        let result =
            pipeline_merge_admission(&db, &repo_path.display().to_string(), &candidate, None);
        assert!(matches!(
            result,
            Err(error) if error.downcast_ref::<thegn_core::pipeline_merge_admission::PipelineMergeRefused>()
                .is_some_and(|refusal| refusal.reason.contains("dispatch gate"))
        ));
    }

    #[test]
    fn merge_admission_admits_a_gated_row_stored_under_an_alias() {
        let temp = thegn_core::testenv::symlinked_tempdir();
        if temp.path() == temp.real_path() {
            // This platform cannot create an unprivileged directory symlink.
            return;
        }
        init_repo(temp.real_path());
        let (db, id, cfg, _log_dir, logs) = pipeline_setup(temp.path());
        gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| Ok(GateVerdict::Passed),
            &|| 100,
        )
        .unwrap();
        finish_pipeline_row(&db, id);
        let candidate = git(temp.real_path(), &["rev-parse", "HEAD"]);
        pipeline_merge_admission(
            &db,
            &temp.real_path().display().to_string(),
            &candidate,
            None,
        )
        .unwrap();
    }

    #[test]
    fn merge_admission_refuses_a_failed_gate_attestation() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, cfg, _log_dir, logs) = pipeline_setup(&repo_path);
        let failed = gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| {
                Ok(GateVerdict::Failed {
                    log: "fixture failure".to_string(),
                })
            },
            &|| 100,
        )
        .unwrap();
        assert_eq!(failed.outcome, GateOutcome::Failed);
        finish_pipeline_row(&db, id);
        let candidate = git(&repo_path, &["rev-parse", "HEAD"]);
        let result =
            pipeline_merge_admission(&db, &repo_path.display().to_string(), &candidate, None);
        assert!(matches!(
            result,
            Err(error) if error.downcast_ref::<thegn_core::pipeline_merge_admission::PipelineMergeRefused>()
                .is_some_and(|refusal| refusal.reason.contains("did not pass"))
        ));
    }

    #[test]
    fn merge_admission_admits_a_gated_finished_row_for_its_commit() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, cfg, _log_dir, logs) = pipeline_setup(&repo_path);
        gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| Ok(GateVerdict::Passed),
            &|| 100,
        )
        .unwrap();
        finish_pipeline_row(&db, id);
        let candidate = git(&repo_path, &["rev-parse", "HEAD"]);
        pipeline_merge_admission(&db, &repo_path.display().to_string(), &candidate, None).unwrap();
    }

    #[test]
    fn merge_admission_refuses_after_a_new_commit() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, cfg, _log_dir, logs) = pipeline_setup(&repo_path);
        gate_row(
            &db,
            &cfg,
            id,
            &logs,
            &|_, _, _| Ok(GateVerdict::Passed),
            &|| 100,
        )
        .unwrap();
        finish_pipeline_row(&db, id);
        std::fs::write(repo_path.join("next.txt"), "new commit\n").unwrap();
        git(&repo_path, &["add", "next.txt"]);
        git(
            &repo_path,
            &["-c", "commit.gpgsign=false", "commit", "-m", "next"],
        );
        let candidate = git(&repo_path, &["rev-parse", "HEAD"]);
        let result =
            pipeline_merge_admission(&db, &repo_path.display().to_string(), &candidate, None);
        assert!(matches!(
            result,
            Err(error) if error.downcast_ref::<thegn_core::pipeline_merge_admission::PipelineMergeRefused>().is_some()
        ));
    }

    #[test]
    fn merge_admission_refuses_an_unfinished_row() {
        let (_repo_dir, repo_path) = repo();
        let (db, _id, _cfg, _log_dir, _logs) = pipeline_setup(&repo_path);
        let candidate = git(&repo_path, &["rev-parse", "HEAD"]);
        let result =
            pipeline_merge_admission(&db, &repo_path.display().to_string(), &candidate, None);
        assert!(matches!(
            &result,
            Err(error) if error.downcast_ref::<thegn_core::pipeline_merge_admission::PipelineMergeRefused>()
                .is_some_and(|refusal| refusal.reason.contains("still queued") && !refusal.gate_hint)
        ));
        let text = result.unwrap_err().to_string();
        assert!(text.contains("finish or reconcile the row"), "{text}");
        assert!(!text.contains("dispatch gate"), "{text}");
    }

    #[test]
    fn merge_admission_admin_override_records_a_note() {
        let (_repo_dir, repo_path) = repo();
        let (db, id, _cfg, _log_dir, _logs) = pipeline_setup(&repo_path);
        finish_pipeline_row(&db, id);
        let candidate = git(&repo_path, &["rev-parse", "HEAD"]);
        pipeline_merge_admission(
            &db,
            &repo_path.display().to_string(),
            &candidate,
            Some("hotfix"),
        )
        .unwrap();
        let notes = db.dispatch_notes(id, None, 0).unwrap();
        let actor = crate::platform::current_actor_identity()
            .unwrap_or_else(|| "os account unavailable".to_string());
        assert!(notes.iter().any(|note| {
            note.text.contains(&format!("actor {actor}, thegn pid "))
                && note.text.contains("reason hotfix")
                && note.text.contains("prior gate verdict missing")
                && note.text.contains(&candidate)
        }));
    }

    #[test]
    fn merge_admission_refuses_a_worktree_whose_pipeline_rows_all_failed() {
        // Regression: failed history was skipped and an all-failed roster fell
        // through to the no-pipeline answer, admitting the worktree ungated.
        let (_repo_dir, repo_path) = repo();
        let (db, id, _cfg, _log_dir, _logs) = pipeline_setup(&repo_path);
        db.update_dispatch_status(id, AgentDispatchStatus::Failed)
            .unwrap();
        let candidate = git(&repo_path, &["rev-parse", "HEAD"]);
        let worktree = repo_path.display().to_string();
        let result = pipeline_merge_admission(&db, &worktree, &candidate, None);
        assert!(matches!(
            &result,
            Err(error) if error.downcast_ref::<thegn_core::pipeline_merge_admission::PipelineMergeRefused>()
                .is_some_and(|refusal| refusal.row == id
                    && refusal.reason.contains("no pipeline row for this worktree finished")
                    && !refusal.gate_hint)
        ));
        let land = trusted_land_gate(&db, &worktree, &candidate, &candidate, &repo_path);
        assert!(
            land.as_ref()
                .is_err_and(|error| error.contains("no pipeline row for worktree")),
            "{land:?}"
        );
    }

    #[test]
    fn merge_admission_refuses_a_worktree_with_only_a_failed_legacy_held_row() {
        // Regression: a migrated v109 row with no artifact was excluded from
        // the pipeline roster, so an all-failed legacy-held worktree admitted
        // ungated with neither an attestation nor an admin audit note.
        let (_repo_dir, repo_path) = repo();
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("state.db");
        drop(Db::open_at(&db_path).unwrap());
        let worktree = repo_path.display().to_string();
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "ALTER TABLE agent_dispatches DROP COLUMN dispatch_kind;
                 PRAGMA user_version=109;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO agent_dispatches
                   (issue_id,worktree_path,agent_name,dispatched_at_ms,status,stage,artifact_path)
                 VALUES ('linear:THE-1103-legacy',?1,'fixture',1,'failed','review',NULL)",
                rusqlite::params![worktree],
            )
            .unwrap();
        }
        let db = Db::open_at(&db_path).unwrap();
        let rows = db
            .pipeline_rows_for_worktree_paths(&[&worktree])
            .unwrap();
        assert_eq!(rows.len(), 1);
        let id = rows[0].id;
        assert_eq!(rows[0].status, AgentDispatchStatus::Failed);
        assert_eq!(
            db.dispatch_kind(id).unwrap().as_deref(),
            Some("legacy_held")
        );
        let candidate = git(&repo_path, &["rev-parse", "HEAD"]);
        let result = pipeline_merge_admission(&db, &worktree, &candidate, None);
        assert!(matches!(
            &result,
            Err(error) if error.downcast_ref::<thegn_core::pipeline_merge_admission::PipelineMergeRefused>()
                .is_some_and(|refusal| refusal.row == id
                    && refusal.reason.contains("no pipeline row for this worktree finished")
                    && !refusal.gate_hint)
        ));
        pipeline_merge_admission(&db, &worktree, &candidate, Some("legacy override")).unwrap();
        let notes = db.dispatch_notes(id, None, 0).unwrap();
        assert!(notes.iter().any(|note| {
            note.text.contains("reason legacy override")
                && note.text.contains("prior gate verdict no_finished_row")
                && note.text.contains(&candidate)
        }));
    }

    #[test]
    fn merge_admission_ignores_worktrees_without_pipeline_rows() {
        let (_repo_dir, repo_path) = repo();
        let db_dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&db_dir.path().join("state.db")).unwrap();
        let candidate = git(&repo_path, &["rev-parse", "HEAD"]);
        pipeline_merge_admission(&db, &repo_path.display().to_string(), &candidate, None).unwrap();
    }
}
