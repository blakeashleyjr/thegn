//! Reusable merge-queue primitives shared by every surface that enqueues or
//! clears the queue: the `thegn merge` CLI (`cmd/merge.rs`), the agent-facing
//! MCP `HouseMerge` tools (`mcp_merge.rs`), and the control-API daemon
//! (`daemon/service.rs`). Keeping the branch/target resolution and repo-scoped
//! clear in one place means the three surfaces behave identically.
//!
//! Lives in the host crate (not core) because repo-membership needs git
//! resolution (`integrate::main_checkout`), which is host-side.

use anyhow::{Context, Result};
use std::fmt;
use std::path::{Path, PathBuf};
use thegn_core::config::Config;
use thegn_core::db::LeadProof;
use thegn_core::db::{Db, MergeQueueRow};
use thegn_core::merge_lifecycle::LifecycleEvent;
use thegn_core::models::WorktreeRow;
use thegn_core::remote::GitLoc;
use thegn_core::store::{
    LandedProvenance, MergeCandidate, MergeClaimView, MergeEnqueueIdentity, MergeEnqueueRegistry,
    MergeFinalOutcome, MergeFinalStatus, MergeOutcomeObservation, MergeOutcomeOperation,
    MergeOutcomeWrite, WorkspaceStore, WorktreeAuxStore,
};
#[cfg(test)]
use thegn_core::store::{MergeClaimRequest, MergeStatusFields};
use thegn_core::util;
use thegn_svc::git::{CliGit, GitBackend, PlumbingOps};

use crate::{integrate, merge_driver};

#[derive(Debug)]
pub(crate) struct PipelineWorktreeRefusals {
    pub(crate) details: Vec<String>,
}

impl fmt::Display for PipelineWorktreeRefusals {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} pipeline worktree(s) refused merge admission: {}",
            self.details.len(),
            self.details.join("; ")
        )
    }
}

impl std::error::Error for PipelineWorktreeRefusals {}

pub(crate) fn drain_add_result(result: Result<()>) -> Result<Option<String>> {
    match result {
        Ok(()) => Ok(None),
        Err(error) if error.downcast_ref::<PipelineWorktreeRefusals>().is_some() => {
            Ok(Some(error.to_string()))
        }
        Err(error) => Err(error),
    }
}

/// The branch a worktree is currently on (`None` when detached).
pub fn branch_of(worktree: &Path) -> std::result::Result<Option<String>, String> {
    let loc = GitLoc::Local(worktree.to_path_buf());
    match loc.git_text(&["symbolic-ref", "--quiet", "--short", "HEAD"]) {
        Ok(branch) if branch.is_empty() => Err("git returned an empty branch name".into()),
        Ok(branch) => Ok(Some(branch)),
        Err(error) if is_absent(&error) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn is_absent(error: &thegn_core::git_run::GitTextError) -> bool {
    matches!(
        error,
        thegn_core::git_run::GitTextError::Failed(
            thegn_core::git_run::GitOutcome::Exit {
                code: Some(1),
                stderr_tail
            }
        ) if stderr_tail.is_empty()
    )
}

/// Capture the current local branch tip before writing a deliberate enqueue.
pub(crate) fn enqueue_bound_local(
    db: &Db,
    worktree: &str,
    branch: &str,
    target: &str,
) -> Result<()> {
    enqueue_bound_local_with(db, worktree, branch, target, None)
}

pub(crate) fn enqueue_bound_local_with(
    db: &Db,
    worktree: &str,
    branch: &str,
    target: &str,
    admin_why: Option<&str>,
) -> Result<()> {
    let branch_ref = format!("refs/heads/{branch}");
    let (candidate, identity, registry) =
        local_enqueue_snapshot(db, worktree, branch, &branch_ref)?;
    crate::cmd::dispatch::gate::pipeline_merge_admission(
        db,
        worktree,
        &candidate.candidate_oid,
        admin_why,
    )?;
    anyhow::ensure!(
        local_enqueue_snapshot(db, worktree, branch, &branch_ref)?
            == (candidate.clone(), identity.clone(), registry.clone()),
        "Git worktree identity changed before the enqueue write"
    );
    db.enqueue_merge_candidate_with_registry(
        worktree, branch, target, &candidate, &identity, &registry,
    )
}

pub(crate) fn enqueue_bound_local_with_lead(
    db: &Db,
    worktree: &str,
    branch: &str,
    target: &str,
    issue_id: &str,
    proof: LeadProof<'_>,
) -> Result<()> {
    let branch_ref = format!("refs/heads/{branch}");
    let (candidate, identity, registry) =
        local_enqueue_snapshot(db, worktree, branch, &branch_ref)?;
    crate::cmd::dispatch::gate::pipeline_merge_admission(
        db,
        worktree,
        &candidate.candidate_oid,
        None,
    )?;
    anyhow::ensure!(
        local_enqueue_snapshot(db, worktree, branch, &branch_ref)?
            == (candidate.clone(), identity.clone(), registry.clone()),
        "Git worktree identity changed before the enqueue write"
    );
    db.enqueue_merge_candidate_with_identity_and_lead_registry(
        worktree, branch, target, &candidate, &identity, &registry, issue_id, proof,
    )
}

fn local_enqueue_snapshot(
    db: &Db,
    worktree: &str,
    branch: &str,
    branch_ref: &str,
) -> Result<(MergeCandidate, MergeEnqueueIdentity, MergeEnqueueRegistry)> {
    local_enqueue_snapshot_after(db, worktree, branch, branch_ref, || Ok(()))
}

fn local_enqueue_snapshot_after(
    db: &Db,
    worktree: &str,
    branch: &str,
    branch_ref: &str,
    between_captures: impl FnOnce() -> Result<()>,
) -> Result<(MergeCandidate, MergeEnqueueIdentity, MergeEnqueueRegistry)> {
    let path = Path::new(worktree);
    let canonical = path
        .canonicalize()
        .with_context(|| format!("cannot resolve worktree path {worktree}"))?;
    anyhow::ensure!(
        canonical.to_str() == Some(worktree),
        "local merge enqueue requires the canonical registered worktree path"
    );
    let git = GitLoc::Local(canonical.clone());
    let expected_ref = format!("refs/heads/{branch}");
    anyhow::ensure!(branch_ref == expected_ref, "invalid local enqueue ref");
    let registry = db.observe_merge_outcome(worktree)?;
    let registered = registry.registry_identity().ok_or_else(|| {
        anyhow::anyhow!("worktree is not registered; refresh its registration before enqueueing")
    })?;
    anyhow::ensure!(
        registered.branch.as_deref() == Some(branch),
        "registered worktree branch changed; refresh it before enqueueing"
    );
    anyhow::ensure!(
        registered
            .location
            .as_deref()
            .is_none_or(|location| location.is_empty() || location == "local"),
        "remote worktrees cannot use a local enqueue snapshot"
    );
    let registry_facts = MergeEnqueueRegistry {
        branch: registered.branch.clone(),
        repo_path: registered.repo_path.clone(),
        location: registered.location.clone(),
    };
    anyhow::ensure!(
        registry_facts.repo_path.is_some(),
        "worktree has no registered repository; refresh it before enqueueing"
    );

    let capture = || -> Result<(MergeCandidate, MergeEnqueueIdentity)> {
        let initial_identity = local_enqueue_identity(&canonical).map_err(|reason| {
            anyhow::anyhow!("cannot record the worktree identity of {worktree}: {reason}")
        })?;
        let symbolic_ref = git
            .git_text(&["symbolic-ref", "--quiet", "HEAD"])
            .map_err(|error| anyhow::anyhow!("cannot read symbolic worktree ref: {error}"))?;
        anyhow::ensure!(
            symbolic_ref == branch_ref,
            "checked out ref does not match requested branch"
        );
        let head_oid = git
            .git_text(&["rev-parse", "--verify", "HEAD^{commit}"])
            .map_err(|error| anyhow::anyhow!("cannot resolve HEAD commit: {error}"))?;
        let branch_commit = format!("{branch_ref}^{{commit}}");
        let candidate_oid = git
            .git_text(&["rev-parse", "--verify", &branch_commit])
            .map_err(|error| anyhow::anyhow!("cannot resolve branch commit: {error}"))?;
        anyhow::ensure!(
            head_oid == candidate_oid,
            "HEAD and branch ref do not resolve to the same commit"
        );
        let registered_root = registered.repo_path.as_deref().ok_or_else(|| {
            anyhow::anyhow!("worktree has no registered repository; refresh it before enqueueing")
        })?;
        let registered_root = Path::new(registered_root).canonicalize()?;
        let registered_common = GitLoc::Local(registered_root.clone())
            .git_out_path(&["rev-parse", "--path-format=absolute", "--git-common-dir"])?
            .canonicalize()?;
        anyhow::ensure!(
            registered_common == Path::new(&initial_identity.common_dir),
            "worktree repository registration does not match its Git common directory"
        );
        let top = git
            .git_out_path(&["rev-parse", "--path-format=absolute", "--show-toplevel"])?
            .canonicalize()?;
        anyhow::ensure!(
            top == canonical,
            "Git worktree root does not match registered path"
        );
        let common = git
            .git_out_path(&["rev-parse", "--path-format=absolute", "--git-common-dir"])?
            .canonicalize()?;
        let admin = git
            .git_out_path(&["rev-parse", "--path-format=absolute", "--git-dir"])?
            .canonicalize()?;
        anyhow::ensure!(
            common == Path::new(&initial_identity.common_dir)
                && admin == Path::new(&initial_identity.admin_dir),
            "Git registration changed while capturing the enqueue snapshot"
        );
        let repository_root = registered_root;
        let registration = thegn_core::worktree::inspect_registered(&repository_root, &canonical)?;
        anyhow::ensure!(
            registration.registered_path().as_path() == canonical.as_path()
                && registration.common_dir().as_path() == common.as_path()
                && registration.admin_dir().as_path() == admin.as_path()
                && registration
                    .branch()
                    .is_some_and(|value| value.raw() == branch.as_bytes()),
            "Git repository does not register this exact checkout and branch"
        );
        let identity = local_enqueue_identity(&canonical).map_err(|reason| {
            anyhow::anyhow!("cannot record the worktree identity of {worktree}: {reason}")
        })?;
        let final_head = git
            .git_text(&["rev-parse", "--verify", "HEAD^{commit}"])
            .map_err(|error| anyhow::anyhow!("cannot recheck HEAD commit: {error}"))?;
        let final_tip = git
            .git_text(&["rev-parse", "--verify", &branch_commit])
            .map_err(|error| anyhow::anyhow!("cannot recheck branch commit: {error}"))?;
        anyhow::ensure!(
            final_head == candidate_oid && final_tip == candidate_oid,
            "Git ref changed while capturing enqueue snapshot"
        );
        anyhow::ensure!(
            local_enqueue_identity(&canonical)
                .map_err(|reason| anyhow::anyhow!("cannot recheck physical identity: {reason}"))?
                == identity,
            "physical identity changed during final Git ref check"
        );
        Ok((
            MergeCandidate {
                branch_ref: branch_ref.to_owned(),
                candidate_oid,
            },
            identity,
        ))
    };
    let first = capture()?;
    between_captures()?;
    let second = capture()?;
    anyhow::ensure!(
        first == second,
        "Git worktree identity changed while capturing enqueue snapshot"
    );
    let registry_after = db.observe_merge_outcome(worktree)?;
    anyhow::ensure!(
        registry_after.registry_identity() == Some(registered),
        "worktree registration changed while capturing enqueue snapshot"
    );
    Ok((first.0, first.1, registry_facts))
}

pub(crate) fn local_enqueue_identity(
    worktree: &Path,
) -> std::result::Result<MergeEnqueueIdentity, String> {
    let canonical = worktree
        .canonicalize()
        .map_err(|error| format!("cannot resolve worktree path: {error}"))?;
    let dot_git = canonical.join(".git");
    // Canonical-history admission does not follow symlinked Git entries, so
    // reject a symlinked `.git` here instead of queueing a row the drain cannot
    // prepare.
    let metadata = std::fs::symlink_metadata(&dot_git)
        .map_err(|_| "worktree has no Git registration".to_string())?;
    let admin_path = if metadata.file_type().is_dir() {
        dot_git
    } else if metadata.file_type().is_file() {
        let contents = std::fs::read_to_string(&dot_git)
            .map_err(|_| "worktree has no Git registration".to_string())?;
        let first_line = contents.lines().next().unwrap_or_default();
        let value = first_line
            .strip_prefix("gitdir:")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "worktree has no Git registration".to_string())?;
        let path = Path::new(value);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            canonical.join(path)
        }
    } else {
        return Err("worktree has no Git registration".into());
    };
    let admin_dir = admin_path
        .canonicalize()
        .map_err(|error| format!("cannot resolve worktree registration: {error}"))?;
    let common_dir = util::git_common_dir(&canonical)
        .canonicalize()
        .map_err(|error| format!("cannot resolve repository identity: {error}"))?;
    let common_dir = common_dir
        .to_str()
        .ok_or_else(|| "worktree identity is not valid UTF-8".to_string())?;
    if admin_dir.as_path() != Path::new(common_dir) {
        let backlink = std::fs::read_to_string(admin_dir.join("gitdir")).map_err(|_| {
            "Git administrative directory has no reciprocal registration".to_string()
        })?;
        let backlink = Path::new(backlink.trim());
        let backlink = if backlink.is_absolute() {
            backlink.to_path_buf()
        } else {
            admin_dir.join(backlink)
        };
        let backlink = backlink
            .canonicalize()
            .map_err(|_| "Git reciprocal registration target is unavailable".to_string())?;
        let expected_backlink = canonical
            .join(".git")
            .canonicalize()
            .map_err(|_| "worktree Git file is unavailable".to_string())?;
        if backlink != expected_backlink {
            return Err("Git reciprocal registration does not point back to this checkout".into());
        }
    }
    let admin_dir = admin_dir
        .to_str()
        .ok_or_else(|| "worktree identity is not valid UTF-8".to_string())?;
    let stamp = |path: &Path, message: &str| -> std::result::Result<String, String> {
        let stamp = util::directory_instance_stamp(path).ok_or_else(|| message.to_string())?;
        Ok(stamp
            .as_bytes()
            .iter()
            .fold(String::new(), |mut output, byte| {
                output.push_str(&format!("{byte:02x}"));
                output
            }))
    };
    let worktree_root_identity = stamp(&canonical, "cannot prove worktree root physical instance")?;
    let common_dir_identity = stamp(
        Path::new(common_dir),
        "cannot prove repository physical instance",
    )?;
    let admin_dir_identity = stamp(
        Path::new(admin_dir),
        "cannot prove worktree registration physical instance",
    )?;
    Ok(MergeEnqueueIdentity {
        common_dir: common_dir.to_owned(),
        common_dir_identity,
        admin_dir: admin_dir.to_owned(),
        admin_dir_identity,
        worktree_root_identity,
    })
}

/// The repo root (main checkout) a worktree belongs to.
pub fn repo_root_of(worktree: &Path) -> Option<PathBuf> {
    integrate::main_checkout(worktree)
}

/// The `GitLoc` of a repo root — the host where the target store (and so the
/// fold/gate/CAS) lives. `Local` for an on-host repo, ssh/provider from the
/// root's own `location`. The merge queue is anchored to this host: the drain
/// must run co-located with it (a remote target can't be folded in-process —
/// see `is_remote_target`).
pub fn target_loc(db: &Db, repo_root: &Path) -> Result<GitLoc> {
    let root_s = repo_root.to_string_lossy();
    let loc_str = db.location_for(&root_s)?;
    let loc = GitLoc::from_db(&root_s, loc_str.as_deref());
    if loc_str
        .as_deref()
        .map(str::trim)
        .is_some_and(|stored| !stored.is_empty() && stored != "local")
        && !loc.is_remote()
    {
        return Err(anyhow::Error::new(InvalidTargetLocation));
    }
    Ok(loc)
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct InvalidTargetLocation;

impl fmt::Display for InvalidTargetLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid or stale location descriptor")
    }
}

impl std::error::Error for InvalidTargetLocation {}

/// A short human label for a target store's host (ssh host / provider prefix),
/// or `None` when it's local. For the "run the drain on that host" guidance.
pub fn target_host_label(loc: &GitLoc) -> Option<String> {
    match loc {
        GitLoc::Local(_) => None,
        GitLoc::Remote { ssh, .. } => Some(ssh.host.clone()),
        GitLoc::Provider { control_prefix, .. } => control_prefix.first().cloned(),
    }
}

/// Guard for the in-process drain/land/integrate paths: when the target repo
/// lives on another host, the fold/gate/CAS can't run here (the object store is
/// remote). Returns a ready-to-print message telling the user to run the drain
/// co-located with the target repo. Automatic remote/provider source fetching
/// is currently unsupported by canonical-history admission; source work must
/// be committed and integrated locally. `None` when the target is local.
///
/// (The convenience path — the local UI auto-dispatching to a merge-drain daemon
/// on the target host over ssh/iroh — needs remote-daemon reach that isn't wired
/// yet; see tasks.md J128/129. Target-host execution is necessary but does not
/// admit an off-host source.)
pub fn remote_target_guard(db: &Db, repo_root: &Path) -> Result<Option<String>> {
    let loc = target_loc(db, repo_root)?;
    let Some(host) = target_host_label(&loc) else {
        return Ok(None);
    };
    Ok(Some(format!(
        "This repo's target branch lives on another host ({host}). \
         The merge queue folds in the target's object store, so the drain must \
         run there. Commit and integrate source work locally on that host before \
         running `thegn merge drain`: automatic remote/provider source fetching \
         is currently unsupported by canonical-history admission."
    )))
}

/// Validate the stored descriptor in every fold mode, while allowing push
/// mode to retain its configured local-fold-and-push behavior for valid hosts.
pub(crate) fn target_guard_for_mode(
    db: &Db,
    repo_root: &Path,
    push_mode: bool,
) -> Result<Option<String>> {
    let guard = remote_target_guard(db, repo_root)?;
    Ok(if push_mode { None } else { guard })
}

/// Push the advanced target branch to `origin` — the `push` `remote_mode`'s
/// convergence step after a sprite drains its own clone. Surfaces git's stderr
/// on failure so a rejected push is a visible error, never a false success.
pub fn push_target(repo_root: &Path, target: &str) -> Result<()> {
    let target = thegn_core::git_operand::branch_name(target)?;
    // A bare `target` refspec is ambiguous when a tag shares the branch's name
    // ("src refspec main matches more than one"); name the branch ref exactly.
    let refspec = format!("refs/heads/{target}:refs/heads/{target}");
    #[expect(clippy::disallowed_methods)] // one-shot CLI push, not a loop read
    let out = util::git_cmd(repo_root)
        .args(["push", "origin", &refspec])
        .output()
        .with_context(|| format!("spawning `git push origin {target}`"))?;
    if !out.status.success() {
        anyhow::bail!(
            "`git push origin {target}` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Queue rows belonging to a repo (membership rule shared with the in-app drain).
pub fn rows_for_repo(db: &Db, root: &Path) -> Result<Vec<MergeQueueRow>> {
    merge_driver::rows_for_repo(db, root)
}

/// Normalize a worktree path before it is used as a queue-row key.
///
/// The queue is keyed by worktree path, and the argument arrives straight from
/// the CLI — so `merge add .` used to store the literal `"."`. That is not just
/// ugly: the key is global across repos, so two repos would collide on it, and
/// the row-to-repo membership test re-resolves the key against the *current*
/// process cwd, which only matches from the directory it was added in. Git's own
/// `worktree list` reports absolute resolved paths, so matching that form keeps
/// the two consistent. Falls back to the input when the path can't be resolved
/// (it may simply not exist — the caller reports that).
pub fn canonical_worktree(worktree: &Path) -> PathBuf {
    std::fs::canonicalize(worktree).unwrap_or_else(|_| worktree.to_path_buf())
}

fn resolve_enqueue_path(worktree: &Path) -> Result<PathBuf> {
    let absolute = if worktree.is_absolute() {
        worktree.to_path_buf()
    } else {
        std::env::current_dir()?.join(worktree)
    };
    let lexical = normalize_path(&absolute);
    let canonical = worktree
        .canonicalize()
        .with_context(|| format!("cannot resolve worktree path {}", worktree.display()))?;
    anyhow::ensure!(
        lexical == canonical,
        "local merge enqueue refuses aliased worktree paths"
    );
    Ok(canonical)
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Why a queue-aware land cannot proceed for the checked-out branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LandRefusal {
    NotQueued,
    NotOnBranch,
    BranchUnreadable { reason: String },
    NotReady { status: String },
    NoResult,
    BranchMismatch { queued: String, checked_out: String },
    NoCandidate,
    CandidateMoved { recorded: String, current: String },
    Remote,
    Claimed,
}

impl std::fmt::Display for LandRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self {
            Self::NotQueued => "worktree has no merge-queue row".to_owned(),
            Self::NotOnBranch => "worktree is not on a branch".to_owned(),
            Self::BranchUnreadable { reason } => {
                format!("worktree branch could not be read: {reason}")
            }
            Self::NotReady { status } => format!("merge-queue row is {status}, not ready"),
            Self::NoResult => "ready merge-queue row has no result OID".to_owned(),
            Self::BranchMismatch {
                queued,
                checked_out,
            } => format!("checked-out branch {checked_out} does not match queued branch {queued}"),
            Self::NoCandidate => "ready merge-queue row has no recorded candidate commit; re-enqueue it with `thegn merge add` and drain it".to_owned(),
            Self::CandidateMoved { recorded, current } => format!(
                "branch moved after the queue verified it (verified {}, now {}); re-enqueue it with `thegn merge add` so the queue verifies the new commits",
                recorded.chars().take(12).collect::<String>(),
                current.chars().take(12).collect::<String>()
            ),
            Self::Remote => "merge-queue row is not local".to_owned(),
            Self::Claimed => {
                "merge-queue row is claimed by a drain; run `thegn merge drain` to reclaim it"
                    .to_owned()
            }
        };
        if matches!(self, Self::Claimed) {
            write!(f, "{reason}")
        } else {
            write!(
                f,
                "{reason}; use `thegn land` to land the checked-out branch outside the queue"
            )
        }
    }
}

impl std::error::Error for LandRefusal {}

impl LandRefusal {
    pub(crate) fn outcome(&self) -> &'static str {
        match self {
            Self::NotQueued => "not_queued",
            Self::NotOnBranch => "not_on_branch",
            Self::BranchUnreadable { .. } => "branch_unreadable",
            Self::NotReady { .. } => "not_ready",
            Self::NoResult => "no_result",
            Self::BranchMismatch { .. } => "branch_mismatch",
            Self::NoCandidate => "no_candidate",
            Self::CandidateMoved { .. } => "candidate_moved",
            Self::Remote => "remote",
            Self::Claimed => "claimed",
        }
    }
}

/// Pure policy check shared by the CLI and panel land paths.
pub(crate) fn ready_land_check(
    row: Option<&MergeQueueRow>,
    claim: Option<&MergeClaimView>,
    checked_out_branch: &str,
    candidate: Option<&MergeCandidate>,
    live_tip: Option<&str>,
) -> std::result::Result<(), LandRefusal> {
    let Some(row) = row else {
        return Err(LandRefusal::NotQueued);
    };
    if row.status != "ready" {
        return Err(LandRefusal::NotReady {
            status: row.status.clone(),
        });
    }
    if row.result_oid.as_deref().is_none_or(str::is_empty) {
        return Err(LandRefusal::NoResult);
    }
    if !row.location.trim().is_empty() && row.location.trim() != "local" {
        return Err(LandRefusal::Remote);
    }
    if claim.is_some_and(|claim| claim.phase != "unclaimed") {
        return Err(LandRefusal::Claimed);
    }
    if row.branch != checked_out_branch {
        return Err(LandRefusal::BranchMismatch {
            queued: row.branch.clone(),
            checked_out: checked_out_branch.to_owned(),
        });
    }
    let Some(candidate) = candidate else {
        return Err(LandRefusal::NoCandidate);
    };
    if live_tip != Some(candidate.candidate_oid.as_str()) {
        return Err(LandRefusal::CandidateMoved {
            recorded: candidate.candidate_oid.clone(),
            current: live_tip.unwrap_or("missing").to_owned(),
        });
    }
    Ok(())
}

/// What a queue-aware land verified before folding.
#[derive(Debug, Clone)]
pub(crate) struct ReadyLandAdmission {
    /// Canonical worktree key of the queue row.
    pub(crate) worktree: String,
    /// The candidate OID the queue verified; the fold must land exactly this commit.
    pub(crate) candidate_oid: String,
    /// Pre-fold snapshot for the compare-and-swap outcome write.
    pub(crate) observed: MergeOutcomeObservation,
}

/// The verified outcome details to persist after a queue-aware land.
pub(crate) struct ReadyLandRecord<'a> {
    pub(crate) branch: &'a str,
    pub(crate) repo_root: &'a Path,
    pub(crate) target_branch: &'a str,
    pub(crate) result_oid: &'a str,
    pub(crate) up_to_date: bool,
}

fn note_land_refusal(db: &Db, worktree: &str, outcome: &str) {
    if let Err(error) = db.record_merge_refusal(worktree, "land", outcome) {
        tracing::warn!(
            target: "thegn::merge",
            %error,
            worktree,
            outcome,
            "could not record the refused land in the merge-queue audit trail"
        );
    }
}

/// Verify that a worktree's local queue row is ready for queue-aware landing.
pub(crate) fn ready_land_precheck(db: &Db, worktree: &str) -> Result<ReadyLandAdmission> {
    let canonical = canonical_worktree(Path::new(worktree));
    let canonical_s = canonical.to_string_lossy().into_owned();
    let row = db
        .list_merge_queue()?
        .into_iter()
        .find(|row| row.worktree == canonical_s);
    let claim = db.observe_merge_claim(&canonical_s)?;
    let branch = match branch_of(&canonical) {
        Ok(Some(branch)) => branch,
        Ok(None) => {
            let refusal = LandRefusal::NotOnBranch;
            if row.is_some() {
                note_land_refusal(db, &canonical_s, refusal.outcome());
            }
            return Err(anyhow::Error::new(refusal));
        }
        Err(reason) => {
            let refusal = LandRefusal::BranchUnreadable { reason };
            if row.is_some() {
                note_land_refusal(db, &canonical_s, refusal.outcome());
            }
            return Err(anyhow::Error::new(refusal));
        }
    };
    let candidate = db.merge_candidate(&canonical_s)?;
    let live_tip = match candidate
        .as_ref()
        .map(|candidate| {
            CliGit
                .rev_parse(&GitLoc::from_db(&canonical_s, None), &candidate.branch_ref)
                .map_err(|error| {
                    anyhow::Error::new(LandRefusal::BranchUnreadable {
                        reason: error.to_string(),
                    })
                })
        })
        .transpose()
    {
        Ok(live_tip) => live_tip,
        Err(error) => {
            if let Some(refusal) = error.downcast_ref::<LandRefusal>()
                && row.is_some()
            {
                note_land_refusal(db, &canonical_s, refusal.outcome());
            }
            return Err(error);
        }
    };
    if let Err(refusal) = ready_land_check(
        row.as_ref(),
        claim.as_ref(),
        &branch,
        candidate.as_ref(),
        live_tip.as_deref(),
    ) {
        if row.is_some() {
            note_land_refusal(db, &canonical_s, refusal.outcome());
        }
        return Err(anyhow::Error::from(refusal));
    }
    let Some(candidate) = candidate else {
        let refusal = LandRefusal::NoCandidate;
        if row.is_some() {
            note_land_refusal(db, &canonical_s, refusal.outcome());
        }
        return Err(anyhow::Error::new(refusal));
    };
    let observed = db.observe_merge_outcome(&canonical_s)?;
    Ok(ReadyLandAdmission {
        worktree: canonical_s,
        candidate_oid: candidate.candidate_oid,
        observed,
    })
}

pub(crate) fn record_ready_land(
    db: &Db,
    admission: &ReadyLandAdmission,
    record: &ReadyLandRecord<'_>,
) -> Result<()> {
    let repo_root = record
        .repo_root
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("repository root is not valid UTF-8"))?;
    let outcome = MergeFinalOutcome {
        worktree: &admission.worktree,
        branch: record.branch,
        repo_root,
        target_branch: record.target_branch,
        location: "",
        status: MergeFinalStatus::Landed,
        operation: MergeOutcomeOperation::Land,
        result_oid: Some(record.result_oid),
        conflict_paths: None,
        error_detail: record.up_to_date.then_some("already merged"),
        isolated: admission.observed.queue_isolated(),
        provenance: Some(LandedProvenance {
            source_oid: &admission.candidate_oid,
            target_base_oid: None,
        }),
    };
    match db.persist_merge_outcome(&admission.observed, &outcome)? {
        MergeOutcomeWrite::Written => Ok(()),
        MergeOutcomeWrite::RegistryChanged => {
            note_land_refusal(db, &admission.worktree, "registry_changed");
            anyhow::bail!("worktree registry changed during the land; queue row not updated")
        }
        MergeOutcomeWrite::QueueChanged => {
            note_land_refusal(db, &admission.worktree, "queue_changed");
            anyhow::bail!("merge queue row changed during the land; queue row not updated")
        }
        MergeOutcomeWrite::Claimed => {
            note_land_refusal(db, &admission.worktree, "claimed");
            anyhow::bail!("merge row was claimed by a drain during the land; queue row not updated")
        }
    }
}

/// The repo root for a worktree, with an error that names the actual problem.
///
/// `main_checkout` runs `git -C <path> worktree list` and collapses every
/// failure to `None`, so a path that simply no longer exists (the common case
/// after `on_landed = "remove"` deleted it) reported "not inside a git
/// repository" — which sent the reader looking in entirely the wrong place.
fn resolve_repo_root(worktree: &Path) -> Result<PathBuf> {
    if !worktree.exists() {
        anyhow::bail!("no such worktree: {}", worktree.display());
    }
    integrate::main_checkout(worktree)
        .with_context(|| format!("{}: not inside a git repository", worktree.display()))
}

/// The target an enqueue writes into a row. Refuses rather than falling back to
/// `HEAD` when the default-branch probe fails (THE-4178).
pub(crate) fn write_target(
    mq: &thegn_core::config::MergeQueueConfig,
    root: &Path,
) -> Result<String> {
    integrate::resolve_target_checked(mq, root)
        .map_err(|error| anyhow::anyhow!("merge target unavailable: {error}"))
}

/// Enqueue a single worktree's current branch onto the merge queue, applying the
/// sidebar-folder lifecycle. Returns a short human message describing the
/// outcome (queued / skipped). Errors only on a genuinely broken worktree
/// (detached HEAD, not a repo) or a DB write failure.
pub fn enqueue_worktree(cfg: &Config, db: &Db, worktree: &Path) -> Result<String> {
    enqueue_worktree_with(cfg, db, worktree, None)
}

pub fn enqueue_worktree_with(
    cfg: &Config,
    db: &Db,
    worktree: &Path,
    admin_why: Option<&str>,
) -> Result<String> {
    let worktree = &resolve_enqueue_path(worktree)?;
    let root = resolve_repo_root(worktree)?;
    // Takes the whole `Config` rather than a `MergeQueueConfig`: only here is the
    // repo root known, and the per-repo layer can't be applied without it.
    let mq = &cfg.repo_merge_queue(&root);
    let target = write_target(mq, &root)?;
    let branch = branch_of(worktree)
        .map_err(|reason| {
            anyhow::anyhow!("{}: branch could not be read: {reason}", worktree.display())
        })?
        .with_context(|| format!("{}: not on a branch (detached HEAD?)", worktree.display()))?;
    let wt_s = worktree.to_string_lossy().to_string();
    if branch == target {
        return Ok(format!("skipped {branch} (that's the target branch)"));
    }
    enqueue_bound_local_with(db, &wt_s, &branch, &target, admin_why)?;
    crate::merge_lifecycle::apply(mq, db, &root, &wt_s, &branch, LifecycleEvent::Enqueued);
    Ok(format!("queued {branch}"))
}

pub(crate) fn enqueue_worktree_with_lead(
    cfg: &Config,
    db: &Db,
    worktree: &Path,
    issue_id: &str,
    proof: LeadProof<'_>,
) -> Result<String> {
    let worktree = &resolve_enqueue_path(worktree)?;
    let root = resolve_repo_root(worktree)?;
    let mq = &cfg.repo_merge_queue(&root);
    let target = write_target(mq, &root)?;
    let branch = branch_of(worktree)
        .map_err(|reason| {
            anyhow::anyhow!("{}: branch could not be read: {reason}", worktree.display())
        })?
        .with_context(|| format!("{}: not on a branch (detached HEAD?)", worktree.display()))?;
    let wt_s = worktree.to_string_lossy().to_string();
    if branch == target {
        return Ok(format!("skipped {branch} (that's the target branch)"));
    }
    enqueue_bound_local_with_lead(db, &wt_s, &branch, &target, issue_id, proof)?;
    crate::merge_lifecycle::apply(mq, db, &root, &wt_s, &branch, LifecycleEvent::Enqueued);
    Ok(format!("queued {branch}"))
}

/// Immutable registry facts used to prepare a remote enqueue without holding
/// the daemon's SQLite mutex across a provider/SSH round trip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RegisteredRemoteWorktree {
    worktree: String,
    branch: String,
    repo_root: String,
    location: String,
}

/// A remote enqueue after its live branch and host-local target have been
/// resolved. Commit re-checks the registry facts, closing the race where a
/// provider is reprovisioned or rebound while the remote Git lookup runs.
#[derive(Debug, Clone)]
pub(crate) struct PreparedRemoteEnqueue {
    registered: RegisteredRemoteWorktree,
    target: String,
}

/// Read the exact host-canonical registry row for a control-plane merge add.
/// `Ok(None)` means this is a normal on-host worktree and should retain the
/// local enqueue path. Any non-empty but malformed/stale location is treated as
/// remote and fails later; it must never degrade into local filesystem access.
pub(crate) fn registered_remote_worktree(
    db: &Db,
    worktree: &str,
) -> Result<Option<RegisteredRemoteWorktree>> {
    let Some(row) = db
        .worktrees()?
        .into_iter()
        .find(|row| row.worktree == worktree)
    else {
        // The caller has not yet canonicalized a local path. An absent exact
        // key can therefore be a harmless symlink/trailing-slash alias; return
        // it to the local confinement path, which proves membership before any
        // Git access. Route credentials cannot exploit this because their
        // authorization binding requires the exact registered identifier.
        return Ok(None);
    };
    if row.location.trim().is_empty() || row.location.trim() == "local" {
        return Ok(None);
    }
    validate_remote_registry_row(row).map(Some)
}

fn validate_remote_registry_row(row: WorktreeRow) -> Result<RegisteredRemoteWorktree> {
    anyhow::ensure!(
        !row.repo_root.trim().is_empty(),
        "registered remote worktree {} has no target repository membership",
        row.worktree
    );
    anyhow::ensure!(
        !row.branch.trim().is_empty(),
        "registered remote worktree {} has no branch metadata",
        row.worktree
    );
    let loc = GitLoc::from_db(&row.worktree, Some(&row.location));
    anyhow::ensure!(
        loc.is_remote(),
        "registered remote worktree {} has an invalid or stale location descriptor",
        row.worktree
    );
    Ok(RegisteredRemoteWorktree {
        worktree: row.worktree,
        branch: row.branch,
        repo_root: row.repo_root,
        location: row.location,
    })
}

/// Resolve live remote Git state and the host-local target without touching the
/// caller-supplied host path. This is the only remote-I/O phase.
pub(crate) fn prepare_remote_enqueue(
    cfg: &Config,
    registered: RegisteredRemoteWorktree,
) -> Result<PreparedRemoteEnqueue> {
    let loc = GitLoc::from_db(&registered.worktree, Some(&registered.location));
    anyhow::ensure!(
        loc.is_remote(),
        "registered remote worktree {} has an invalid or stale location descriptor",
        registered.worktree
    );
    let branch = CliGit.current_branch(&loc).with_context(|| {
        format!(
            "remote branch lookup failed for registered worktree {}",
            registered.worktree
        )
    })?;
    anyhow::ensure!(
        !branch.is_empty() && branch != "HEAD",
        "remote branch lookup found a detached HEAD for registered worktree {}",
        registered.worktree
    );
    anyhow::ensure!(
        branch == registered.branch,
        "registered branch for {} is stale (registry {:?}, remote {:?}); reopen or reprovision the worktree before enqueueing",
        registered.worktree,
        registered.branch,
        branch
    );

    let repo_root = Path::new(&registered.repo_root);
    anyhow::ensure!(
        repo_root.is_dir(),
        "registered target repository is unavailable on this host: {}",
        registered.repo_root
    );
    // THE-515: the registry row is bookkeeping written by whoever registered
    // the worktree (THE-73) and may name a symlink alias; key the trusted
    // overlay by the resolved root like every git-derived caller does.
    let overlay_root = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    if let Some(refusal) = cfg.workspace_overlay_refusal(&overlay_root) {
        anyhow::bail!("{}: {refusal}", overlay_root.display());
    }
    let mq = cfg.repo_merge_queue(&overlay_root);
    let target = write_target(&mq, repo_root)?;
    Ok(PreparedRemoteEnqueue { registered, target })
}

/// Commit a prepared remote enqueue only if its authoritative registry facts
/// are unchanged. The correlated `enqueue_merge` write copies the registered
/// location into the host-owned queue row in the same SQLite statement.
pub(crate) fn commit_remote_enqueue(
    cfg: &Config,
    db: &Db,
    prepared: &PreparedRemoteEnqueue,
) -> Result<String> {
    let current = registered_remote_worktree(db, &prepared.registered.worktree)?
        .context("remote worktree location became local while enqueueing")?;
    anyhow::ensure!(
        current == prepared.registered,
        "registered remote worktree metadata changed while enqueueing; retry"
    );
    if current.branch == prepared.target {
        return Ok(format!(
            "skipped {} (that's the target branch)",
            current.branch
        ));
    }
    anyhow::ensure!(
        db.enqueue_merge_if_worktree_matches(
            &current.worktree,
            &current.branch,
            &current.repo_root,
            &current.location,
            &prepared.target,
        )?,
        "registered remote worktree metadata changed while enqueueing; retry"
    );
    let overlay_root = std::fs::canonicalize(&current.repo_root)
        .unwrap_or_else(|_| PathBuf::from(&current.repo_root));
    let mq = cfg.repo_merge_queue(&overlay_root);
    crate::merge_lifecycle::apply(
        &mq,
        db,
        Path::new(&current.repo_root),
        &current.worktree,
        &current.branch,
        LifecycleEvent::Enqueued,
    );
    Ok(format!("queued {}", current.branch))
}

pub(crate) fn commit_remote_enqueue_with_lead(
    cfg: &Config,
    db: &Db,
    prepared: &PreparedRemoteEnqueue,
    issue_id: &str,
    proof: LeadProof<'_>,
) -> Result<String> {
    let current = registered_remote_worktree(db, &prepared.registered.worktree)?
        .context("remote worktree location became local while enqueueing")?;
    anyhow::ensure!(
        current == prepared.registered,
        "registered worktree metadata changed while enqueueing; retry"
    );
    if current.branch == prepared.target {
        return Ok(format!(
            "skipped {} (that's the target branch)",
            current.branch
        ));
    }
    anyhow::ensure!(
        db.enqueue_merge_if_worktree_matches_with_lead(
            &current.worktree,
            &current.branch,
            &current.repo_root,
            &current.location,
            &prepared.target,
            issue_id,
            proof,
        )?,
        "registered remote worktree metadata changed while enqueueing; retry"
    );
    let overlay_root = std::fs::canonicalize(&current.repo_root)
        .unwrap_or_else(|_| PathBuf::from(&current.repo_root));
    let mq = cfg.repo_merge_queue(&overlay_root);
    crate::merge_lifecycle::apply(
        &mq,
        db,
        Path::new(&current.repo_root),
        &current.worktree,
        &current.branch,
        LifecycleEvent::Enqueued,
    );
    Ok(format!("queued {}", current.branch))
}

/// Remove one worktree's branch from the queue AND un-file it from its
/// lifecycle folder — the symmetric teardown to [`enqueue_worktree`]. A plain
/// dequeue neither lands nor fails, so without the `Dequeued` lifecycle the
/// worktree would be stranded in the "Merging"/"Needs attention" folder its
/// enqueue filed it into (the sidebar/queue de-sync). The un-file is best-effort
/// and guarded host-side to lifecycle-managed folders; dropping the row is the
/// operation that can fail.
pub fn dequeue_worktree(cfg: &Config, db: &Db, worktree: &Path) -> Result<()> {
    dequeue_row_key(cfg, db, &canonical_worktree(worktree))
}

/// Dequeue the row stored under exactly `key`, without canonicalizing it.
/// Callers holding a stored row's key (`clear_repo`, the panel's Remove, `merge
/// rm` of a literal stored key) use this: a remote row's path may resolve
/// through a local symlink to a different row's key, and an absent key is an
/// idempotent no-op in `remove_merge_entry`, so no queue scan can race a
/// concurrent removal into deleting another row.
pub fn dequeue_stored_row(cfg: &Config, db: &Db, key: &str) -> Result<()> {
    dequeue_row_key(cfg, db, Path::new(key))
}

fn dequeue_row_key(cfg: &Config, db: &Db, worktree: &Path) -> Result<()> {
    let wt_s = worktree.to_string_lossy().to_string();
    db.remove_merge_entry(&wt_s)?;
    // `apply` only needs the worktree + repo root for a dequeue (the branch is
    // unused by the un-file), so an empty branch is fine; skip only if the repo
    // root can't be resolved (worktree dir already gone — nothing to un-file).
    if let Some(root) = integrate::main_checkout(worktree) {
        let mq = &cfg.repo_merge_queue(&root);
        crate::merge_lifecycle::apply(mq, db, &root, &wt_s, "", LifecycleEvent::Dequeued);
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClearKeptClaimed {
    pub removed: usize,
    pub kept: Vec<String>,
}

impl fmt::Display for ClearKeptClaimed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let shown = self
            .kept
            .iter()
            .take(3)
            .map(|worktree| crate::merge_sweep::safe_display(worktree))
            .collect::<Vec<_>>()
            .join(", ");
        let more = self.kept.len().saturating_sub(3);
        write!(
            f,
            "cleared {} queued branch(es); kept {} claimed by an active drain (clear again after it finishes): {}",
            self.removed,
            self.kept.len(),
            shown
        )?;
        if more > 0 {
            write!(f, " (+{more} more)")?;
        }
        Ok(())
    }
}

impl std::error::Error for ClearKeptClaimed {}

#[derive(Debug)]
pub(crate) struct ClearPartialFailure {
    pub removed: usize,
    pub kept: Vec<String>,
    pub cause: anyhow::Error,
}

impl fmt::Display for ClearPartialFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cleared {} queued branch(es) before clear failed: {}",
            self.removed, self.cause
        )?;
        if !self.kept.is_empty() {
            let shown = self
                .kept
                .iter()
                .take(3)
                .map(|worktree| crate::merge_sweep::safe_display(worktree))
                .collect::<Vec<_>>()
                .join(", ");
            write!(f, "; kept {} claimed row(s): {shown}", self.kept.len())?;
            if self.kept.len() > 3 {
                write!(f, " (+{} more)", self.kept.len() - 3)?;
            }
        }
        Ok(())
    }
}

impl std::error::Error for ClearPartialFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

fn clear_rows(
    rows: &[MergeQueueRow],
    mut dequeue: impl FnMut(&MergeQueueRow) -> Result<()>,
) -> Result<usize> {
    let mut removed = 0;
    let mut kept = Vec::new();
    for row in rows {
        match dequeue(row) {
            Ok(()) => removed += 1,
            Err(error)
                if error
                    .chain()
                    .any(|cause| cause.is::<thegn_core::store::MergeClaimActive>()) =>
            {
                kept.push(row.worktree.clone());
            }
            Err(error) => {
                if removed > 0 || !kept.is_empty() {
                    return Err(anyhow::Error::new(ClearPartialFailure {
                        removed,
                        kept,
                        cause: error,
                    }));
                }
                return Err(error);
            }
        }
    }
    if !kept.is_empty() {
        return Err(anyhow::Error::new(ClearKeptClaimed { removed, kept }));
    }
    Ok(removed)
}

/// Drop every unclaimed queue row for `root`'s repo and un-file it from its
/// lifecycle folder. Claimed rows remain queued and are named in a typed error.
pub fn clear_repo(cfg: &Config, db: &Db, root: &Path) -> Result<usize> {
    let rows = rows_for_repo(db, root)?;
    clear_rows(&rows, |row| dequeue_stored_row(cfg, db, &row.worktree))
}

/// Read token-free claim views for the listed rows. A failed observation is
/// retained for the panel to display, while remaining rows are still checked.
pub(crate) fn collect_claims(
    db: &impl WorktreeAuxStore,
    rows: &[MergeQueueRow],
) -> (Vec<MergeClaimView>, Option<String>) {
    let mut claims = Vec::new();
    let mut first_error = None;
    for row in rows {
        match db.observe_merge_claim(&row.worktree) {
            Ok(Some(view)) if view.phase != "unclaimed" => claims.push(view),
            Ok(_) => {}
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error.to_string());
                }
            }
        }
    }
    (claims, first_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_add_continues_after_pipeline_refusals_but_propagates_other_errors() {
        let refusal: Result<()> = Err(PipelineWorktreeRefusals {
            details: vec!["branch-a: pipeline row 12 refused".to_string()],
        }
        .into());
        let warning = drain_add_result(refusal).unwrap().unwrap();
        assert!(warning.contains("branch-a"));

        let other_error = anyhow::anyhow!("database unavailable");
        let result = drain_add_result(Err(other_error));
        assert!(matches!(result, Err(error) if error.to_string().contains("database unavailable")));
    }

    fn land_row(
        status: &str,
        result_oid: Option<&str>,
        location: &str,
        branch: &str,
    ) -> MergeQueueRow {
        MergeQueueRow {
            worktree: "/repo/worktree".to_owned(),
            branch: branch.to_owned(),
            target_branch: "main".to_owned(),
            status: status.to_owned(),
            queued_at: 1,
            updated_at: 2,
            result_oid: result_oid.map(str::to_owned),
            conflict_paths: None,
            error_detail: None,
            location: location.to_owned(),
            agent_attempts: 0,
            isolated: false,
        }
    }

    fn land_claim(phase: &str) -> MergeClaimView {
        MergeClaimView {
            worktree: "/repo/worktree".to_owned(),
            generation: 1,
            phase: phase.to_owned(),
            lease_until_ms: None,
            owner_hint: None,
        }
    }

    #[test]
    fn ready_land_check_refuses_every_non_ready_shape() {
        let ready = land_row("ready", Some("fold-oid"), "local", "feature");
        assert_eq!(
            ready_land_check(None, None, "feature", None, None),
            Err(LandRefusal::NotQueued)
        );

        for status in [
            "queued",
            "folding",
            "verifying",
            "landed",
            "deferred",
            "gate_failed",
            "gate_error",
            "agent_blocked",
            "agent_running",
            "needs_human",
        ] {
            assert_eq!(
                ready_land_check(
                    Some(&land_row(status, Some("fold-oid"), "local", "feature")),
                    None,
                    "feature",
                    None,
                    None
                ),
                Err(LandRefusal::NotReady {
                    status: status.to_owned(),
                }),
                "status {status} must refuse"
            );
        }
        assert_eq!(
            ready_land_check(
                Some(&land_row("ready", None, "local", "feature")),
                None,
                "feature",
                None,
                None
            ),
            Err(LandRefusal::NoResult)
        );
        assert_eq!(
            ready_land_check(
                Some(&land_row("ready", Some(""), "local", "feature")),
                None,
                "feature",
                None,
                None
            ),
            Err(LandRefusal::NoResult)
        );
        assert_eq!(
            ready_land_check(
                Some(&land_row(
                    "ready",
                    Some("fold-oid"),
                    "{remote descriptor}",
                    "feature"
                )),
                None,
                "feature",
                None,
                None
            ),
            Err(LandRefusal::Remote)
        );
        assert_eq!(
            ready_land_check(
                Some(&ready),
                Some(&land_claim("claimed")),
                "feature",
                None,
                None
            ),
            Err(LandRefusal::Claimed)
        );
        assert_eq!(
            ready_land_check(Some(&ready), None, "other-branch", None, None),
            Err(LandRefusal::BranchMismatch {
                queued: "feature".to_owned(),
                checked_out: "other-branch".to_owned(),
            })
        );
    }

    #[test]
    fn ready_land_check_accepts_a_ready_local_row() {
        let ready = land_row("ready", Some("fold-oid"), "local", "feature");
        let candidate = MergeCandidate {
            branch_ref: "refs/heads/feature".to_owned(),
            candidate_oid: "a".repeat(40),
        };
        assert_eq!(
            ready_land_check(
                Some(&ready),
                None,
                "feature",
                Some(&candidate),
                Some(&candidate.candidate_oid)
            ),
            Ok(())
        );
        assert_eq!(
            ready_land_check(
                Some(&ready),
                Some(&land_claim("unclaimed")),
                "feature",
                Some(&candidate),
                Some(&candidate.candidate_oid)
            ),
            Ok(())
        );
    }

    #[test]
    fn ready_land_check_refuses_a_branch_that_moved_after_ready() {
        let ready = land_row("ready", Some("fold-oid"), "local", "feature");
        let candidate = MergeCandidate {
            branch_ref: "refs/heads/feature".to_owned(),
            candidate_oid: "a".repeat(40),
        };
        let moved = "b".repeat(40);
        assert_eq!(
            ready_land_check(
                Some(&ready),
                None,
                "feature",
                Some(&candidate),
                Some(&moved)
            ),
            Err(LandRefusal::CandidateMoved {
                recorded: candidate.candidate_oid.clone(),
                current: moved.clone(),
            })
        );
        assert_eq!(
            ready_land_check(Some(&ready), None, "feature", Some(&candidate), None),
            Err(LandRefusal::CandidateMoved {
                recorded: candidate.candidate_oid.clone(),
                current: "missing".to_owned(),
            })
        );
        let refusal = LandRefusal::CandidateMoved {
            recorded: candidate.candidate_oid.clone(),
            current: moved,
        }
        .to_string();
        assert!(refusal.contains("verified aaaaaaaaaaaa, now bbbbbbbbbbbb"));
        assert!(refusal.contains("thegn merge add"));
        assert!(!refusal.contains("thegn merge drain"));
        assert!(refusal.contains("thegn land"));
    }

    #[test]
    fn ready_land_check_refuses_a_ready_row_without_a_candidate() {
        let ready = land_row("ready", Some("fold-oid"), "local", "feature");
        assert_eq!(
            ready_land_check(Some(&ready), None, "feature", None, None),
            Err(LandRefusal::NoCandidate)
        );
        let refusal = LandRefusal::NoCandidate.to_string();
        assert!(refusal.contains("re-enqueue it with `thegn merge add`"));
        assert!(refusal.contains("thegn land"));
    }

    #[test]
    fn ready_land_precheck_resolves_symlinked_worktree_for_row_and_claim() {
        let _git_config = crate::testenv::EnvVarGuard::set(&[
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ]);
        let temp = thegn_core::testenv::symlinked_tempdir();
        if temp.path() == temp.real_path() {
            // Directory symlinks are unavailable to unprivileged Windows tests.
            return;
        }
        init_repo(temp.real_path());

        let db = Db::open_memory().unwrap();
        let worktree = temp.real_path().to_string_lossy().into_owned();
        db.put_worktree("main", &worktree, &worktree, "main", None, None)
            .unwrap();
        let main_tip = rev_parse_tip(temp.real_path(), "refs/heads/main");
        db.enqueue_merge_candidate(
            &worktree,
            "main",
            "main",
            &MergeCandidate {
                branch_ref: "refs/heads/main".to_owned(),
                candidate_oid: main_tip,
            },
        )
        .unwrap();
        db.update_merge_status(&worktree, "ready", Some("fold-oid"), None, None)
            .unwrap();

        let alias = temp.path().to_string_lossy().into_owned();
        ready_land_precheck(&db, &alias).unwrap();
        assert!(
            db.admit_merge_claim(&MergeClaimRequest {
                worktree,
                branch: "main".to_owned(),
                repo_root: temp.real_path().to_string_lossy().into_owned(),
                target_branch: "main".to_owned(),
                location: String::new(),
                expected_status: "ready".to_owned(),
                lease_until_ms: util::now_ms() + 60_000,
                owner_hint: Some("test-drain".to_owned()),
            })
            .unwrap()
            .is_some()
        );
        let error = ready_land_precheck(&db, &alias).unwrap_err();
        assert!(error.to_string().contains("claimed by a drain"), "{error}");

        let refusal = LandRefusal::Claimed.to_string();
        assert!(refusal.contains("thegn merge drain"), "{refusal}");
        assert!(!refusal.contains("thegn land"), "{refusal}");
    }

    #[expect(clippy::disallowed_methods)] // deterministic real-Git fixture, test only
    fn git(dir: &Path, args: &[&str]) {
        let output = util::git_cmd(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo(path: &Path) {
        std::fs::create_dir_all(path).unwrap();
        git(path, &["init", "-q", "-b", "main"]);
        git(path, &["config", "user.name", "Thegn Test"]);
        git(path, &["config", "user.email", "thegn@example.invalid"]);
        git(path, &["config", "commit.gpgsign", "false"]);
        std::fs::write(path.join("base.txt"), "base\n").unwrap();
        git(path, &["add", "-A"]);
        git(path, &["commit", "-q", "-m", "base"]);
    }

    fn local_candidate_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, Db, Config) {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        init_repo(&repo);
        let worktree = temp.path().join("feat");
        let worktree_s = worktree.to_string_lossy().into_owned();
        git(&repo, &["worktree", "add", "-q", "-b", "feat", &worktree_s]);
        std::fs::write(worktree.join("feat.txt"), "first\n").unwrap();
        git(&worktree, &["add", "-A"]);
        git(
            &worktree,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "feature one",
            ],
        );
        let db = Db::open_at(&temp.path().join("host.db")).unwrap();
        let repo_s = repo.canonicalize().unwrap().to_string_lossy().into_owned();
        let worktree_s = worktree
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        db.put_worktree("feat", &repo_s, &worktree_s, "feat", None, None)
            .unwrap();
        let mut cfg = Config::default();
        cfg.merge_queue.organize_folders = false;
        cfg.merge_queue.gate_command.clear();
        (temp, repo, worktree, db, cfg)
    }

    fn branch_tip(path: &Path) -> String {
        rev_parse_tip(path, "refs/heads/feat")
    }

    #[expect(clippy::disallowed_methods)] // read a real fixture ref for the precheck
    fn rev_parse_tip(path: &Path, reference: &str) -> String {
        let output = util::git_cmd(path)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["rev-parse", reference])
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn ready_land_precheck_refuses_new_commits_after_ready() {
        let (_temp, _repo, worktree, db, _cfg) = local_candidate_fixture();
        let worktree_s = std::fs::canonicalize(&worktree)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        enqueue_bound_local(&db, &worktree_s, "feat", "main").unwrap();
        db.update_merge_status(&worktree_s, "ready", Some("fold-oid"), None, None)
            .unwrap();

        ready_land_precheck(&db, &worktree_s).unwrap();

        std::fs::write(worktree.join("feat.txt"), "second commit\n").unwrap();
        git(&worktree, &["add", "-A"]);
        git(
            &worktree,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "feature two",
            ],
        );
        let current = branch_tip(&worktree);
        let error = ready_land_precheck(&db, &worktree_s).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<LandRefusal>(),
            Some(LandRefusal::CandidateMoved { current: found, .. }) if found == &current
        ));
    }

    #[test]
    fn ready_land_precheck_returns_the_verified_candidate() {
        let (_temp, _repo, worktree, db, _cfg) = local_candidate_fixture();
        let worktree_s = std::fs::canonicalize(&worktree)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        enqueue_bound_local(&db, &worktree_s, "feat", "main").unwrap();
        db.update_merge_status(&worktree_s, "ready", Some("fold-oid"), None, None)
            .unwrap();

        let admission = ready_land_precheck(&db, &worktree_s).unwrap();
        assert_eq!(admission.candidate_oid, branch_tip(&worktree));
        assert_eq!(admission.worktree, worktree_s);
    }

    #[test]
    fn record_ready_land_refuses_a_row_changed_after_admission() {
        let (_temp, repo, worktree, db, _cfg) = local_candidate_fixture();
        let worktree_s = std::fs::canonicalize(&worktree)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let repo_canonical = repo.canonicalize().unwrap();
        enqueue_bound_local(&db, &worktree_s, "feat", "main").unwrap();
        db.update_merge_status(&worktree_s, "ready", Some("fold-oid"), None, None)
            .unwrap();
        let admission = ready_land_precheck(&db, &worktree_s).unwrap();
        db.replace_merge_status(
            &worktree_s,
            "queued",
            &MergeStatusFields {
                result_oid: None,
                conflict_paths: None,
                error_detail: None,
                isolated: false,
            },
        )
        .unwrap();

        let error = record_ready_land(
            &db,
            &admission,
            &ReadyLandRecord {
                branch: "feat",
                repo_root: &repo_canonical,
                target_branch: "main",
                result_oid: &"a".repeat(40),
                up_to_date: false,
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("changed during the land"));
        let row = db
            .list_merge_queue()
            .unwrap()
            .into_iter()
            .find(|row| row.worktree == worktree_s)
            .unwrap();
        assert_eq!(row.status, "queued");
        assert!(row.result_oid.is_none());
    }

    #[test]
    fn record_ready_land_refuses_a_row_claimed_after_admission() {
        let (_temp, repo, worktree, db, _cfg) = local_candidate_fixture();
        let worktree_s = std::fs::canonicalize(&worktree)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let repo_canonical = repo.canonicalize().unwrap();
        let repo_canonical_s = repo_canonical.to_string_lossy().into_owned();
        db.put_worktree("feat", &repo_canonical_s, &worktree_s, "feat", None, None)
            .unwrap();
        enqueue_bound_local(&db, &worktree_s, "feat", "main").unwrap();
        db.update_merge_status(&worktree_s, "ready", Some("fold-oid"), None, None)
            .unwrap();
        let admission = ready_land_precheck(&db, &worktree_s).unwrap();
        assert!(
            db.admit_merge_claim(&MergeClaimRequest {
                worktree: worktree_s.clone(),
                branch: "feat".into(),
                repo_root: repo_canonical_s,
                target_branch: "main".into(),
                location: String::new(),
                expected_status: "ready".into(),
                lease_until_ms: util::now_ms() + 60_000,
                owner_hint: Some("test-drain".into()),
            })
            .unwrap()
            .is_some()
        );

        let error = record_ready_land(
            &db,
            &admission,
            &ReadyLandRecord {
                branch: "feat",
                repo_root: &repo_canonical,
                target_branch: "main",
                result_oid: &"a".repeat(40),
                up_to_date: false,
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("claimed by a drain"));
        let row = db
            .list_merge_queue()
            .unwrap()
            .into_iter()
            .find(|row| row.worktree == worktree_s)
            .unwrap();
        assert_ne!(row.status, "landed");
    }

    #[test]
    fn land_refusal_outcomes_are_distinct() {
        let refusals = [
            LandRefusal::NotQueued,
            LandRefusal::NotOnBranch,
            LandRefusal::BranchUnreadable {
                reason: "unreadable".into(),
            },
            LandRefusal::NotReady {
                status: "queued".into(),
            },
            LandRefusal::NoResult,
            LandRefusal::BranchMismatch {
                queued: "queued".into(),
                checked_out: "checked-out".into(),
            },
            LandRefusal::NoCandidate,
            LandRefusal::CandidateMoved {
                recorded: "recorded".into(),
                current: "current".into(),
            },
            LandRefusal::Remote,
            LandRefusal::Claimed,
        ];
        let outcomes = refusals
            .iter()
            .map(LandRefusal::outcome)
            .collect::<Vec<_>>();
        assert!(outcomes.iter().all(|outcome| !outcome.is_empty()));
        assert_eq!(
            outcomes
                .iter()
                .copied()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            10
        );
    }

    #[test]
    fn land_refusal_of_a_queued_row_is_recorded() {
        let (_temp, _repo, worktree, db, _cfg) = local_candidate_fixture();
        let worktree_s = std::fs::canonicalize(&worktree)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        enqueue_bound_local(&db, &worktree_s, "feat", "main").unwrap();

        let error = ready_land_precheck(&db, &worktree_s).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<LandRefusal>(),
            Some(LandRefusal::NotReady { status }) if status == "queued"
        ));
        let events = db.merge_queue_events(&worktree_s, 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].operation, "land");
        assert_eq!(events[0].outcome, "not_ready");
        assert_eq!(events[0].old_status, "queued");
        assert_eq!(db.list_merge_queue().unwrap()[0].status, "queued");
    }

    #[test]
    fn land_refusal_without_a_row_records_nothing() {
        let (_temp, _repo, worktree, db, _cfg) = local_candidate_fixture();
        let worktree_s = std::fs::canonicalize(&worktree)
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let error = ready_land_precheck(&db, &worktree_s).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<LandRefusal>(),
            Some(LandRefusal::NotQueued)
        ));
        assert!(db.merge_queue_events(&worktree_s, 10).unwrap().is_empty());
    }

    #[test]
    fn record_ready_land_refusal_is_recorded() {
        let (_temp, repo, worktree, db, _cfg) = local_candidate_fixture();
        let worktree_s = std::fs::canonicalize(&worktree)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let repo_canonical = repo.canonicalize().unwrap();
        let repo_canonical_s = repo_canonical.to_string_lossy().into_owned();
        db.put_worktree("feat", &repo_canonical_s, &worktree_s, "feat", None, None)
            .unwrap();
        enqueue_bound_local(&db, &worktree_s, "feat", "main").unwrap();
        db.update_merge_status(&worktree_s, "ready", Some("fold-oid"), None, None)
            .unwrap();
        let admission = ready_land_precheck(&db, &worktree_s).unwrap();
        assert!(
            db.admit_merge_claim(&MergeClaimRequest {
                worktree: worktree_s.clone(),
                branch: "feat".into(),
                repo_root: repo_canonical_s,
                target_branch: "main".into(),
                location: String::new(),
                expected_status: "ready".into(),
                lease_until_ms: util::now_ms() + 60_000,
                owner_hint: Some("test-drain".into()),
            })
            .unwrap()
            .is_some()
        );

        let error = record_ready_land(
            &db,
            &admission,
            &ReadyLandRecord {
                branch: "feat",
                repo_root: &repo_canonical,
                target_branch: "main",
                result_oid: &"a".repeat(40),
                up_to_date: false,
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("claimed by a drain"));
        let events = db.merge_queue_events(&worktree_s, 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].operation, "land");
        assert_eq!(events[0].outcome, "claimed");
        assert_ne!(db.list_merge_queue().unwrap()[0].status, "landed");
    }

    #[test]
    fn record_ready_land_writes_landed_when_unchanged() {
        let (_temp, repo, worktree, db, _cfg) = local_candidate_fixture();
        let worktree_s = std::fs::canonicalize(&worktree)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let repo_canonical = repo.canonicalize().unwrap();
        enqueue_bound_local(&db, &worktree_s, "feat", "main").unwrap();
        db.update_merge_status(&worktree_s, "ready", Some("fold-oid"), None, None)
            .unwrap();
        let admission = ready_land_precheck(&db, &worktree_s).unwrap();
        let result_oid = "a".repeat(40);

        record_ready_land(
            &db,
            &admission,
            &ReadyLandRecord {
                branch: "feat",
                repo_root: &repo_canonical,
                target_branch: "main",
                result_oid: &result_oid,
                up_to_date: true,
            },
        )
        .unwrap();
        let row = db
            .list_merge_queue()
            .unwrap()
            .into_iter()
            .find(|row| row.worktree == worktree_s)
            .unwrap();
        assert_eq!(row.status, "landed");
        assert_eq!(row.result_oid.as_deref(), Some(result_oid.as_str()));
        assert_eq!(row.error_detail.as_deref(), Some("already merged"));
    }

    #[test]
    fn candidate_enqueue_records_branch_tip() {
        let (_temp, _repo, worktree, db, cfg) = local_candidate_fixture();
        let tip = branch_tip(&worktree);
        assert_eq!(
            enqueue_worktree(&cfg, &db, &worktree).unwrap(),
            "queued feat"
        );
        let wt = crate::merge_ops::canonical_worktree(&worktree)
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            db.merge_candidate(&wt).unwrap(),
            Some(MergeCandidate {
                branch_ref: "refs/heads/feat".into(),
                candidate_oid: tip,
            })
        );
    }

    #[test]
    fn enqueue_identity_records_repository_and_worktree_registration() {
        let (_temp, repo, worktree, db, cfg) = local_candidate_fixture();
        let _queued = enqueue_worktree(&cfg, &db, &worktree).unwrap();
        let wt = crate::merge_ops::canonical_worktree(&worktree)
            .to_string_lossy()
            .into_owned();
        let expected = crate::merge_ops::local_enqueue_identity(Path::new(&wt)).unwrap();
        assert_eq!(
            db.merge_enqueue_identity(&wt).unwrap(),
            Some(expected.clone())
        );
        assert!(expected.admin_dir.ends_with("/worktrees/feat"));
        assert_eq!(
            expected.common_dir,
            format!("{}/.git", repo.canonicalize().unwrap().display())
        );
        assert!(!expected.worktree_root_identity.is_empty());
        assert!(!expected.common_dir_identity.is_empty());
        assert!(!expected.admin_dir_identity.is_empty());
    }

    #[test]
    fn enqueue_refuses_checkout_moved_outside_git_registration() {
        let (temp, repo, worktree, db, _cfg) = local_candidate_fixture();
        let moved = temp.path().join("moved-feature");
        std::fs::rename(&worktree, &moved).unwrap();
        let moved = moved.canonicalize().unwrap().to_string_lossy().into_owned();
        // Register the moved path in thegn's registry so the refusal under test
        // is Git's missing reciprocal registration, not the registry check.
        let repo_s = repo.canonicalize().unwrap().to_string_lossy().into_owned();
        db.put_worktree("feat", &repo_s, &moved, "feat", None, None)
            .unwrap();
        let error = enqueue_bound_local(&db, &moved, "feat", "main").unwrap_err();
        assert!(
            error.to_string().contains("reciprocal registration"),
            "{error}"
        );
        assert!(db.list_merge_queue().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_and_lead_enqueue_refuse_worktree_aliases() {
        let (temp, _repo, worktree, db, cfg) = local_candidate_fixture();
        let alias = temp.path().join("feature-alias");
        std::os::unix::fs::symlink(&worktree, &alias).unwrap();
        assert!(enqueue_worktree_with(&cfg, &db, &alias, None).is_err());
        assert!(
            enqueue_worktree_with_lead(&cfg, &db, &alias, "linear:TEST", LeadProof::Unbound,)
                .is_err()
        );
        assert!(db.list_merge_queue().unwrap().is_empty());
    }

    #[test]
    fn enqueue_refuses_when_default_branch_probe_fails() {
        let (_temp, repo, worktree, db, cfg) = local_candidate_fixture();
        enqueue_worktree(&cfg, &db, &worktree).unwrap();
        let before = db.list_merge_queue().unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].target_branch, "main");
        // origin/HEAD pointing at a non-remote ref makes the probe fail.
        git(
            &repo,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/heads/main",
            ],
        );
        let error = enqueue_worktree(&cfg, &db, &worktree).unwrap_err();
        assert!(
            error.to_string().contains("merge target unavailable"),
            "{error}"
        );
        let after = db.list_merge_queue().unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].target_branch, "main");
    }

    #[test]
    fn enqueue_with_lead_refuses_when_default_branch_probe_fails() {
        let (_temp, repo, worktree, db, cfg) = local_candidate_fixture();
        git(
            &repo,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/heads/main",
            ],
        );
        let error =
            enqueue_worktree_with_lead(&cfg, &db, &worktree, "linear:TEST", LeadProof::Unbound)
                .unwrap_err();
        assert!(
            error.to_string().contains("merge target unavailable"),
            "{error}"
        );
        assert!(db.list_merge_queue().unwrap().is_empty());
    }

    #[test]
    fn reenqueue_same_path_ref_and_tip_persists_new_physical_instance() {
        let (temp, repo, worktree, db, cfg) = local_candidate_fixture();
        enqueue_worktree(&cfg, &db, &worktree).unwrap();
        let worktree_s = worktree
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let before = db.merge_enqueue_identity(&worktree_s).unwrap().unwrap();
        let candidate_before = db.merge_candidate(&worktree_s).unwrap().unwrap();
        git(&repo, &["worktree", "remove", "--force", &worktree_s]);
        git(&repo, &["worktree", "add", "-q", &worktree_s, "feat"]);
        let live = local_enqueue_identity(&worktree).unwrap();
        assert_eq!(live.common_dir, before.common_dir);
        assert_eq!(branch_tip(&worktree), candidate_before.candidate_oid);
        assert_ne!(live, before);
        enqueue_worktree(&cfg, &db, &worktree).unwrap();
        let reopened = Db::open_at(&temp.path().join("host.db")).unwrap();
        assert_eq!(
            reopened.merge_enqueue_identity(&worktree_s).unwrap(),
            Some(live)
        );
        assert_eq!(
            reopened.merge_candidate(&worktree_s).unwrap(),
            Some(candidate_before)
        );
    }

    #[test]
    fn enqueue_same_paths_after_repository_replacement_records_new_instance() {
        let (_temp, repo, worktree, db, cfg) = local_candidate_fixture();
        enqueue_worktree(&cfg, &db, &worktree).unwrap();
        let worktree_s = worktree
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let before = db.merge_enqueue_identity(&worktree_s).unwrap().unwrap();
        git(&repo, &["worktree", "remove", "--force", &worktree_s]);
        let old_repo = repo.with_extension("old-repo");
        std::fs::rename(&repo, &old_repo).unwrap();
        init_repo(&repo);
        git(&repo, &["worktree", "add", "-q", "-b", "feat", &worktree_s]);
        let live = local_enqueue_identity(&worktree).unwrap();
        assert_eq!(live.common_dir, before.common_dir);
        assert_ne!(live.common_dir_identity, before.common_dir_identity);
        enqueue_worktree(&cfg, &db, &worktree).unwrap();
        assert_eq!(db.merge_enqueue_identity(&worktree_s).unwrap(), Some(live));
    }

    #[test]
    fn enqueue_snapshot_ref_drift_during_capture_is_refused() {
        let (_temp, _repo, worktree, db, _cfg) = local_candidate_fixture();
        let worktree_s = std::fs::canonicalize(&worktree)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let error =
            local_enqueue_snapshot_after(&db, &worktree_s, "feat", "refs/heads/feat", || {
                std::fs::write(worktree.join("during-capture.txt"), "changed\n")?;
                git(&worktree, &["add", "-A"]);
                git(
                    &worktree,
                    &[
                        "-c",
                        "commit.gpgsign=false",
                        "commit",
                        "-q",
                        "-m",
                        "capture race",
                    ],
                );
                Ok(())
            })
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("identity changed while capturing")
        );
        assert!(db.list_merge_queue().unwrap().is_empty());
    }

    #[test]
    fn enqueue_identity_rejects_a_symlinked_git_dir() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        init_repo(&repo);
        let store = temp.path().join("store.git");
        std::fs::rename(repo.join(".git"), &store).unwrap();
        if !thegn_core::testenv::symlink_file(&store, &repo.join(".git")).unwrap() {
            // No unprivileged symlink API on this platform.
            return;
        }
        // Git itself accepts the symlinked repository, but canonical-history
        // admission does not, so enqueue identity capture must reject it.
        assert_eq!(branch_of(&repo).unwrap().as_deref(), Some("main"));

        let result = local_enqueue_identity(&repo);
        assert!(matches!(result, Err(reason) if reason == "worktree has no Git registration"));
    }

    #[test]
    fn candidate_moved_branch_keeps_stored_oid_until_reenqueue() {
        let (_temp, _repo, worktree, db, cfg) = local_candidate_fixture();
        let wt = crate::merge_ops::canonical_worktree(&worktree)
            .to_string_lossy()
            .into_owned();
        enqueue_worktree(&cfg, &db, &worktree).unwrap();
        let stored = db.merge_candidate(&wt).unwrap().unwrap();
        std::fs::write(worktree.join("feat.txt"), "second\n").unwrap();
        git(&worktree, &["add", "-A"]);
        git(
            &worktree,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "feature two",
            ],
        );
        let moved_tip = branch_tip(&worktree);
        assert_ne!(stored.candidate_oid, moved_tip);
        assert_eq!(db.merge_candidate(&wt).unwrap(), Some(stored));
        enqueue_worktree(&cfg, &db, &worktree).unwrap();
        assert_eq!(
            db.merge_candidate(&wt).unwrap(),
            Some(MergeCandidate {
                branch_ref: "refs/heads/feat".into(),
                candidate_oid: moved_tip,
            })
        );
    }

    #[test]
    fn route_to_host_enqueues_registered_metadata_but_holds_unverified_provider_source() {
        #[derive(Debug, PartialEq, Eq)]
        struct RepoSnapshot {
            refs: Vec<u8>,
            index: Vec<u8>,
            config: Vec<u8>,
            base: Vec<u8>,
            remote: Option<Vec<u8>>,
        }

        #[expect(clippy::disallowed_methods)] // private read-only Git snapshot
        fn snapshot(path: &Path) -> RepoSnapshot {
            let output = util::git_cmd(path).arg("show-ref").output().unwrap();
            assert!(output.status.success());
            let remote = match std::fs::read(path.join("remote.txt")) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => panic!("private tracked file snapshot failed: {error}"),
            };
            RepoSnapshot {
                refs: output.stdout,
                index: std::fs::read(path.join(".git/index")).unwrap(),
                config: std::fs::read(path.join(".git/config")).unwrap(),
                base: std::fs::read(path.join("base.txt")).unwrap(),
                remote,
            }
        }

        let temp = tempfile::Builder::new()
            .prefix("thegn-remote-queue-history-")
            .tempdir_in(std::fs::canonicalize(std::env::temp_dir()).unwrap())
            .unwrap();
        let state = temp.path().join("state");
        let config_root = temp.path().join("config");
        let local = temp.path().join("local");
        let global = temp.path().join("gitconfig");
        let template = temp.path().join("template");
        std::fs::write(&global, "").unwrap();
        std::fs::create_dir(&template).unwrap();
        let _env = crate::testenv::EnvVarGuard::set(&[
            ("XDG_STATE_HOME", state.to_str().unwrap()),
            ("XDG_CONFIG_HOME", config_root.to_str().unwrap()),
            ("APPDATA", config_root.to_str().unwrap()),
            ("LOCALAPPDATA", local.to_str().unwrap()),
            ("THEGN_DIR", temp.path().to_str().unwrap()),
            ("THEGN_PROFILE", ""),
            ("GIT_CONFIG_GLOBAL", global.to_str().unwrap()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_COUNT", "0"),
            ("GIT_CONFIG_PARAMETERS", ""),
            ("GIT_TEMPLATE_DIR", template.to_str().unwrap()),
        ]);
        // CanonicalHistory opens its own registry: isolate and initialize it
        // before any fixture Git or provider work, not just the two queue DBs.
        let _private_registry = Db::open().unwrap();
        let host_repo = temp.path().join("host-repo");
        let remote_repo = temp.path().join("remote-repo");
        init_repo(&host_repo);
        git(
            temp.path(),
            &[
                "clone",
                "-q",
                &host_repo.to_string_lossy(),
                &remote_repo.to_string_lossy(),
            ],
        );
        git(&remote_repo, &["config", "user.name", "Thegn Test"]);
        git(
            &remote_repo,
            &["config", "user.email", "thegn@example.invalid"],
        );
        git(&remote_repo, &["config", "commit.gpgsign", "false"]);
        git(&remote_repo, &["checkout", "-q", "-b", "feat/remote"]);
        std::fs::write(remote_repo.join("remote.txt"), "remote\n").unwrap();
        git(&remote_repo, &["add", "-A"]);
        git(&remote_repo, &["commit", "-q", "-m", "remote"]);

        // This is the stable identifier the host registered and injected. It
        // intentionally does not exist on the host; only `location` reaches the
        // separate clone/object store.
        let host_canonical_id = temp.path().join("absent-host-path");
        assert!(!host_canonical_id.exists());
        let host_id = host_canonical_id.to_string_lossy().into_owned();
        let provider_marker = temp.path().join("provider-must-not-run");
        let provider_armed = temp.path().join("provider-armed");
        let provider_audit = temp.path().join("provider-lookups");
        assert_eq!(
            util::git_out(&remote_repo, &["rev-parse", "--abbrev-ref", "HEAD"])
                .unwrap()
                .trim(),
            "feat/remote"
        );
        let expected_query = util::sh_join(&[
            "env".into(),
            "git".into(),
            "-C".into(),
            remote_repo.to_str().unwrap().into(),
            "rev-parse".into(),
            "--symbolic-full-name".into(),
            "HEAD".into(),
        ]);
        // Stub only the exact enqueue lookup; never evaluate a provider script
        // or source login profiles. The repositories and queue writes are real.
        let location = GitLoc::provider_db_string(
            &[
                "sh".into(),
                "-c".into(),
                concat!(
                    "if [ -e \"$1\" ]; then printf invoked > \"$2\"; exit 97; fi; ",
                    "if [ \"$#\" -ne 7 ] || [ \"$5\" != /bin/sh ] || ",
                    "[ \"$6\" != -lc ] || [ \"$7\" != \"$4\" ]; then ",
                    "printf unexpected > \"$2\"; exit 96; fi; ",
                    "printf 'lookup\\n' >> \"$3\"; printf 'refs/heads/feat/remote\\n'"
                )
                .into(),
                "private-provider-canary".into(),
                provider_armed.to_str().unwrap().into(),
                provider_marker.to_str().unwrap().into(),
                provider_audit.to_str().unwrap().into(),
                expected_query,
            ],
            &remote_repo.to_string_lossy(),
        );
        let db = Db::open_at(&temp.path().join("host.db")).unwrap();
        db.put_worktree(
            "repo/feat-remote",
            &host_repo.to_string_lossy(),
            &host_id,
            "feat/remote",
            Some(&location),
            None,
        )
        .unwrap();
        let remote_db = Db::open_at(&temp.path().join("remote.db")).unwrap();

        let mut cfg = Config::default();
        cfg.merge_queue.organize_folders = false;
        cfg.merge_queue.gate_command.clear();
        let registered = registered_remote_worktree(&db, &host_id)
            .unwrap()
            .expect("registered remote");
        let prepared = prepare_remote_enqueue(&cfg, registered).unwrap();
        assert_eq!(
            commit_remote_enqueue(&cfg, &db, &prepared).unwrap(),
            "queued feat/remote"
        );

        let rows = db.list_merge_queue().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].worktree, host_id);
        assert_eq!(rows[0].location, location);
        assert_eq!(rows[0].status, "queued");
        assert_eq!(rows[0].agent_attempts, 0);
        assert!(remote_db.list_merge_queue().unwrap().is_empty());
        assert_eq!(std::fs::read(&provider_audit).unwrap(), b"lookup\n");
        assert!(!provider_marker.exists());
        std::fs::write(&provider_armed, "drain must not invoke provider").unwrap();
        let host_before = snapshot(&host_repo);
        let source_before = snapshot(&remote_repo);
        let mut progress = Vec::new();

        let item = crate::merge_driver::QueueItem {
            worktree: rows[0].worktree.clone(),
            branch: rows[0].branch.clone(),
            location: rows[0].location.clone(),
        };
        let outcome = crate::merge_driver::drive_queue(
            &cfg.merge_queue,
            &cfg,
            &host_repo,
            &db,
            vec![item],
            |step| progress.push(step.status.to_owned()),
        );
        assert_eq!(outcome.gate_error, ["feat/remote"]);
        assert!(outcome.landed.is_empty());
        assert!(outcome.ready.is_empty());
        assert!(outcome.deferred.is_empty());
        assert!(outcome.needs_human.is_empty());
        assert!(outcome.resyncs.is_empty());
        assert!(outcome.warnings.is_empty());
        assert_eq!(progress, ["folding", "gate_error"]);
        let after_rows = db.list_merge_queue().unwrap();
        assert_eq!(after_rows.len(), 1);
        let held = &after_rows[0];
        assert_eq!(held.status, "gate_error");
        assert_eq!(held.worktree, rows[0].worktree);
        assert_eq!(held.branch, rows[0].branch);
        assert_eq!(held.target_branch, rows[0].target_branch);
        assert_eq!(held.location, rows[0].location);
        assert_eq!(held.queued_at, rows[0].queued_at);
        assert_eq!(held.agent_attempts, rows[0].agent_attempts);
        assert!(held.result_oid.is_none());
        assert!(held.conflict_paths.is_none());
        let detail = held.error_detail.as_deref().unwrap();
        if thegn_core::sandbox_backend::host_os() == thegn_core::sandbox_backend::HostOs::Windows {
            assert!(detail.contains("verified local gate state is unsupported on this platform"));
            assert!(!detail.contains("unsupported for remote/provider"));
        } else {
            assert!(
                detail.contains(
                    "canonical history is unsupported for remote/provider merge operations"
                )
            );
        }
        assert!(!provider_marker.exists());
        assert_eq!(std::fs::read(&provider_audit).unwrap(), b"lookup\n");
        assert_eq!(snapshot(&host_repo), host_before);
        assert_eq!(snapshot(&remote_repo), source_before);
        assert!(remote_db.list_merge_queue().unwrap().is_empty());
    }

    #[test]
    fn stale_or_malformed_remote_metadata_never_falls_back_to_local_path() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        init_repo(&repo);
        let remote = temp.path().join("remote");
        git(
            temp.path(),
            &[
                "clone",
                "-q",
                &repo.to_string_lossy(),
                &remote.to_string_lossy(),
            ],
        );
        git(&remote, &["checkout", "-q", "-b", "feat"]);
        let id = temp.path().join("absent-id").to_string_lossy().into_owned();
        let db = Db::open_at(&temp.path().join("db.sqlite")).unwrap();
        db.put_worktree(
            "repo/feat",
            &repo.to_string_lossy(),
            &id,
            "feat",
            Some("not-a-location"),
            None,
        )
        .unwrap();
        let error = registered_remote_worktree(&db, &id)
            .unwrap_err()
            .to_string();
        assert!(error.contains("invalid or stale location"));
        assert!(db.list_merge_queue().unwrap().is_empty());

        let location = GitLoc::provider_db_string(&["env".into()], &remote.to_string_lossy());
        db.set_worktree_location(&id, &location).unwrap();
        let registered = registered_remote_worktree(&db, &id).unwrap().unwrap();
        let prepared = prepare_remote_enqueue(&Config::default(), registered).unwrap();
        db.put_worktree(
            "repo/feat",
            &repo.to_string_lossy(),
            &id,
            "changed",
            Some(&location),
            None,
        )
        .unwrap();
        let error = commit_remote_enqueue(&Config::default(), &db, &prepared)
            .unwrap_err()
            .to_string();
        assert!(error.contains("metadata changed"));
        assert!(db.list_merge_queue().unwrap().is_empty());
    }

    #[test]
    fn absent_exact_registry_key_delegates_to_local_alias_confinement() {
        let db = Db::open_memory().unwrap();
        assert_eq!(
            registered_remote_worktree(&db, "/local/alias").unwrap(),
            None
        );
    }

    #[test]
    fn clear_rows_removes_unclaimed_and_reports_claimed() {
        let rows = [
            MergeQueueRow {
                worktree: "/repo/first".into(),
                ..land_row("queued", None, "local", "first")
            },
            MergeQueueRow {
                worktree: "/repo/claimed".into(),
                ..land_row("folding", None, "local", "claimed")
            },
            MergeQueueRow {
                worktree: "/repo/third".into(),
                ..land_row("ready", Some("oid"), "local", "third")
            },
        ];
        let mut attempted = Vec::new();
        let result = clear_rows(&rows, |row| {
            attempted.push(row.worktree.clone());
            if row.worktree == "/repo/claimed" {
                return Err(anyhow::Error::new(thegn_core::store::MergeClaimActive));
            }
            Ok(())
        });
        assert_eq!(attempted, ["/repo/first", "/repo/claimed", "/repo/third"]);
        let error = result.unwrap_err();
        let kept = error.downcast_ref::<ClearKeptClaimed>().unwrap();
        assert_eq!(kept.removed, 2);
        assert_eq!(kept.kept, ["/repo/claimed"]);
        assert!(error.to_string().contains("cleared 2 queued branch(es)"));
        assert!(error.to_string().contains("/repo/claimed"));
    }

    #[test]
    fn claim_conflict_clear_rows_matches_the_typed_refusal() {
        let rows = [land_row("queued", None, "local", "claimed")];
        let result = clear_rows(&rows, |_| {
            Err(anyhow::Error::new(thegn_core::store::MergeClaimActive).context("dequeue"))
        });
        let error = result.unwrap_err();
        let kept = error.downcast_ref::<ClearKeptClaimed>().unwrap();
        assert_eq!(kept.kept, ["/repo/worktree"]);
    }

    #[test]
    fn claim_conflict_clear_rows_ignores_a_lookalike_message() {
        let rows = [land_row("queued", None, "local", "claimed")];
        let result = clear_rows(&rows, |_| {
            Err(anyhow::anyhow!(thegn_core::store::MERGE_CLAIM_ACTIVE))
        });
        assert!(
            matches!(result, Err(error) if error.to_string() == thegn_core::store::MERGE_CLAIM_ACTIVE)
        );
    }

    #[test]
    fn dequeue_removes_a_row_stored_under_a_non_canonical_key() {
        let temp = thegn_core::testenv::symlinked_tempdir();
        if temp.path() == temp.real_path() {
            // Directory symlinks are unavailable to unprivileged Windows tests.
            return;
        }
        let alias = temp.path().to_string_lossy().into_owned();
        let real = temp.real_path().to_string_lossy().into_owned();
        // A selected alias row plus a distinct surviving canonical row.
        let db = db_with_row(&alias).unwrap();
        db.enqueue_merge(&real, "other", "main").unwrap();
        dequeue_stored_row(&Config::default(), &db, &alias).unwrap();
        let left = db.list_merge_queue().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].worktree, real);

        // The alias row is already gone (a concurrent removal): the stored-key
        // path must not follow the symlink and delete the canonical row.
        let rows = [MergeQueueRow {
            worktree: alias.clone(),
            ..land_row("queued", None, "local", "feature")
        }];
        let removed = clear_rows(&rows, |row| {
            dequeue_stored_row(&Config::default(), &db, &row.worktree)
        })
        .unwrap();
        assert_eq!(removed, 1);
        assert_eq!(db.list_merge_queue().unwrap().len(), 1);
    }

    #[test]
    fn dequeue_worktree_still_canonicalizes_a_local_alias() {
        let temp = thegn_core::testenv::symlinked_tempdir();
        if temp.path() == temp.real_path() {
            return;
        }
        let real = temp.real_path().to_string_lossy().into_owned();
        let db = db_with_row(&real).unwrap();
        dequeue_worktree(&Config::default(), &db, temp.path()).unwrap();
        assert!(db.list_merge_queue().unwrap().is_empty());
    }

    fn db_with_row(key: &str) -> Result<Db> {
        let db = Db::open_memory()?;
        db.enqueue_merge(key, "feature", "main")?;
        Ok(db)
    }

    #[test]
    fn claim_conflict_dequeue_of_a_claimed_row_is_typed_and_keeps_the_row() {
        let db = Db::open_memory().unwrap();
        db.put_worktree(
            "feature",
            "/private/repo",
            "/private/repo/feature",
            "feature",
            None,
            None,
        )
        .unwrap();
        db.enqueue_merge("/private/repo/feature", "feature", "main")
            .unwrap();
        db.admit_merge_claim(&MergeClaimRequest {
            worktree: "/private/repo/feature".into(),
            branch: "feature".into(),
            repo_root: "/private/repo".into(),
            target_branch: "main".into(),
            location: String::new(),
            expected_status: "queued".into(),
            lease_until_ms: util::now_ms() + 60_000,
            owner_hint: Some("worker-a".into()),
        })
        .unwrap()
        .unwrap();

        let error = dequeue_worktree(&Config::default(), &db, Path::new("/private/repo/feature"))
            .unwrap_err();
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<thegn_core::store::MergeClaimActive>())
        );
        assert_eq!(db.list_merge_queue().unwrap().len(), 1);
    }

    #[test]
    fn clear_rows_stops_on_a_database_error() {
        let rows = [
            land_row("queued", None, "local", "first"),
            land_row("queued", None, "local", "second"),
        ];
        let mut attempted = Vec::new();
        let result = clear_rows(&rows, |row| {
            attempted.push(row.branch.clone());
            anyhow::bail!("database failure")
        });
        assert_eq!(attempted, ["first"]);
        assert_eq!(result.unwrap_err().to_string(), "database failure");
    }

    #[test]
    fn clear_rows_reports_partial_progress_and_kept_claims_when_a_later_dequeue_fails() {
        let rows = [
            land_row("queued", None, "local", "first"),
            MergeQueueRow {
                worktree: "/repo/claimed".into(),
                ..land_row("folding", None, "local", "claimed")
            },
            land_row("queued", None, "local", "third"),
        ];
        let error = clear_rows(&rows, |row| match row.branch.as_str() {
            "claimed" => Err(anyhow::Error::new(thegn_core::store::MergeClaimActive)),
            "third" => Err(anyhow::Error::new(std::io::Error::other(
                "database failure",
            ))),
            _ => Ok(()),
        })
        .unwrap_err();

        let partial = error.downcast_ref::<ClearPartialFailure>().unwrap();
        assert_eq!(partial.removed, 1);
        assert_eq!(partial.kept, ["/repo/claimed"]);
        assert_eq!(partial.cause.to_string(), "database failure");
        assert!(error.chain().any(|cause| cause.is::<std::io::Error>()));
        assert!(error.to_string().contains("cleared 1 queued branch(es)"));
        assert!(error.to_string().contains("database failure"));
    }

    #[test]
    fn target_location_rejects_a_malformed_non_local_descriptor() {
        let db = Db::open_memory().unwrap();
        db.put_worktree("main", "/repo", "/repo", "main", Some("not-json"), None)
            .unwrap();

        let error = target_loc(&db, Path::new("/repo")).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("invalid or stale location descriptor")
        );
        assert!(target_guard_for_mode(&db, Path::new("/repo"), true).is_err());

        let location = GitLoc::provider_db_string(&["example-provider".into()], "/remote/repo");
        db.set_worktree_location("/repo", &location).unwrap();
        assert!(
            target_guard_for_mode(&db, Path::new("/repo"), true)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn clear_rows_reports_the_plain_count_when_nothing_is_claimed() {
        let rows = [
            land_row("queued", None, "local", "first"),
            land_row("ready", Some("oid"), "local", "second"),
        ];
        assert_eq!(clear_rows(&rows, |_| Ok(())).unwrap(), 2);
    }

    #[test]
    fn collect_claims_reads_an_admitted_claim_and_omits_unclaimed_rows() {
        let temp = tempfile::tempdir().unwrap();
        let claimed_repo = temp.path().join("claimed");
        let unclaimed_repo = temp.path().join("unclaimed");
        init_repo(&claimed_repo);
        init_repo(&unclaimed_repo);
        let claimed_worktree = claimed_repo.to_string_lossy().into_owned();
        let unclaimed_worktree = unclaimed_repo.to_string_lossy().into_owned();
        let db = Db::open_memory().unwrap();

        for worktree in [&claimed_worktree, &unclaimed_worktree] {
            db.put_worktree("main", worktree, worktree, "main", None, None)
                .unwrap();
            db.enqueue_merge(worktree, "main", "main").unwrap();
            db.update_merge_status(worktree, "ready", Some("fold-oid"), None, None)
                .unwrap();
        }
        db.admit_merge_claim(&MergeClaimRequest {
            worktree: claimed_worktree.clone(),
            branch: "main".to_owned(),
            repo_root: claimed_worktree.clone(),
            target_branch: "main".to_owned(),
            location: String::new(),
            expected_status: "ready".to_owned(),
            lease_until_ms: util::now_ms() + 60_000,
            owner_hint: Some("test-drain".to_owned()),
        })
        .unwrap()
        .unwrap();

        let rows = db.list_merge_queue().unwrap();
        let (claims, error) = collect_claims(&db, &rows);
        assert_eq!(error, None);
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].worktree, claimed_worktree);
        assert_eq!(claims[0].owner_hint.as_deref(), Some("test-drain"));
        assert!(!claims[0].phase.is_empty());
    }
}

#[cfg(test)]
mod operand_tests {
    #[test]
    fn push_target_refuses_dash_branch_before_spawn() {
        let e = super::push_target(std::path::Path::new("/nonexistent"), "--mirror").unwrap_err();
        assert!(e.to_string().contains("must not begin with '-'"), "{e}");
    }

    #[test]
    fn push_target_pushes_the_branch_when_a_tag_shares_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().join("origin.git");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&origin).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        git(&origin, &["init", "-q", "--bare"]);
        git(&repo, &["init", "-q", "-b", "main"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "fixture",
            ],
        );
        git(
            &repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(&repo, &["tag", "main"]);

        super::push_target(&repo, "main").unwrap();

        git(
            &origin,
            &["rev-parse", "--verify", "--quiet", "refs/heads/main"],
        );
    }

    #[allow(clippy::disallowed_methods, reason = "test fixture git")]
    fn git(path: &std::path::Path, args: &[&str]) {
        let status = thegn_core::util::git_cmd(path)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "git {args:?} failed in {}",
            path.display()
        );
    }
}

#[cfg(test)]
mod typed_branch_tests {
    use super::{LandRefusal, branch_of};
    use std::path::Path;

    #[test]
    fn branch_of_non_repository_is_an_error() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let result = branch_of(dir.path());
        assert!(
            matches!(
                &result,
                Err(reason) if !reason.is_empty() && reason.contains("Git exited with status")
            ),
            "{result:?}"
        );
    }

    #[test]
    fn branch_of_reads_the_checked_out_branch() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        init_repo(dir.path());
        assert_eq!(branch_of(dir.path()).unwrap().as_deref(), Some("feat"));
    }

    #[test]
    fn branch_of_detached_head_is_none() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        init_repo(dir.path());
        git(dir.path(), &["checkout", "-q", "--detach", "HEAD"]);
        assert_eq!(branch_of(dir.path()).unwrap(), None);
    }

    #[test]
    fn branch_unreadable_refusal_names_the_reason() {
        let refusal = LandRefusal::BranchUnreadable {
            reason: "boom".into(),
        };
        assert!(refusal.to_string().contains("could not be read: boom"));
    }

    fn init_repo(path: &Path) {
        git(path, &["init", "-q", "-b", "feat"]);
        git(
            path,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-m",
                "fixture",
            ],
        );
    }

    #[allow(clippy::disallowed_methods, reason = "test fixture git")]
    fn git(path: &Path, args: &[&str]) {
        let status = thegn_core::util::git_cmd(path)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "git {args:?} failed in {}",
            path.display()
        );
    }
}
