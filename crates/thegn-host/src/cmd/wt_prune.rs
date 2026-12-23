//! `thegn wt prune` — native replacement for the `wt_cleanup.py` script:
//! remove eligible, clean, idle lane worktrees and optionally their
//! branches. The decision is `thegn_core::wt_prune`; this module gathers the
//! facts (in the CLI process only) and applies the verdicts through the same
//! worktree teardown used by `wt rm`.
//!
//! Limitations: the live-process check scans `/proc` (Linux only; elsewhere it
//! sees nothing), and a worktree open in a running instance is not detected.
//! Active dispatches, fleet lanes and merge-queue rows are checked. Facts are re-checked per worktree immediately before its
//! removal, and a branch whose tip moved since planning is left alone.

use anyhow::{Context, Result, anyhow};
use std::collections::HashMap;
use std::path::Path;
use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::git_run::{GitOutcome, GitPolicy, GitTextError};
use thegn_core::remote::GitLoc;
use thegn_core::store::NotificationStore;
use thegn_core::store::WorkspaceStore;
use thegn_core::wt_prune::{self, PruneDecision, PruneFacts};
use thegn_core::{outln, util};

/// Args for `wt prune`.
#[derive(clap::Args, Clone)]
pub struct PruneArgs {
    /// Prune worktrees whose branch is already merged into the target.
    #[arg(long)]
    pub merged: bool,
    /// Also prune branches whose commits are all patch-equivalent to the
    /// target, plus branches with no commits beyond it.
    #[arg(long)]
    pub cherry: bool,
    /// Also prune branches whose changes are contained by the target tree.
    #[arg(long)]
    pub contained: bool,
    /// Prune database rows whose local worktree folder is gone.
    #[arg(long, visible_alias = "orphaned")]
    pub missing: bool,
    /// With --wip, preserve dirty worktrees older than this many days as a commit.
    #[arg(long, requires = "wip")]
    pub stale_days: Option<u64>,
    /// Allow old dirty worktrees to be committed before removal.
    #[arg(long)]
    pub wip: bool,
    /// Delete each removed worktree's branch.
    #[arg(long)]
    pub delete_branch: bool,
    /// Branch the worktrees must be merged into (default: the repo's merge
    /// target, `[merge_queue] target_branch`, else its default branch).
    #[arg(long)]
    pub target: Option<String>,
    /// Also treat branches merged into any of these comma-separated bases as
    /// merged. When present, this list replaces the default base.
    #[arg(long, value_delimiter = ',')]
    pub merged_into: Option<Vec<String>>,
    /// Permit removal when all dirty paths are inside this checkout's `.thegn/`.
    #[arg(long)]
    pub ignore_thegn_metadata: bool,
    /// Actually remove them. Without this the command is a dry run that lists
    /// what would be removed and why each other worktree is kept. Active
    /// dispatches and `keep` dispositions also hold their worktrees.
    #[arg(long)]
    pub apply: bool,
    /// Emit one JSON object instead of the human summary.
    #[arg(long)]
    pub json: bool,
}

const MAX_CHERRY_COMMITS: usize = 256;
const STATUS_STDOUT_CAP: usize = 8 * 1024 * 1024;

/// Read complete porcelain records without text trimming or output truncation.
fn read_status(git: &GitLoc) -> Result<String> {
    let status = run_raw_status_command(
        git,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--ignore-submodules=dirty",
            "--untracked-files=all",
        ],
    )?;
    let status = String::from_utf8(status).context("git status output is not valid UTF-8")?;
    validate_status_output(&status)?;

    // Detect index-only staged renames from blobs, avoiding worktree conversion
    // filters in status's rename detector.
    let renames = run_raw_status_command(
        git,
        &[
            "diff",
            "--cached",
            "--find-renames",
            "--name-status",
            "-z",
            "--",
        ],
    )?;
    let renames =
        String::from_utf8(renames).context("git staged rename output is not valid UTF-8")?;
    let mut combined = staged_rename_records(&renames)?;
    combined.push_str(&status);
    anyhow::ensure!(
        wt_prune::status_is_well_formed(&combined),
        "git status and staged rename output are malformed"
    );
    Ok(combined)
}

fn validate_status_output(status: &str) -> Result<()> {
    anyhow::ensure!(
        wt_prune::status_is_well_formed(status),
        "git status returned malformed porcelain output"
    );
    Ok(())
}

fn run_raw_status_command(git: &GitLoc, args: &[&str]) -> Result<Vec<u8>> {
    let guarded_args = guarded_raw_git_args(args);
    let mut command = git.git_command(&guarded_args);
    let mut policy = GitPolicy::read(std::time::Duration::from_secs(60));
    policy.stdout_cap = STATUS_STDOUT_CAP;
    match thegn_core::git_run::run_command(
        &mut command,
        &policy,
        &std::sync::atomic::AtomicBool::new(false),
    ) {
        GitOutcome::Ok(bytes) => Ok(bytes),
        GitOutcome::EmptyOk => Ok(Vec::new()),
        outcome => Err(anyhow!(GitTextError::Failed(outcome))),
    }
}

fn guarded_raw_git_args<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let mut guarded_args = vec![
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "submodule.recurse=false",
    ];
    guarded_args.extend_from_slice(args);
    guarded_args
}

fn staged_rename_records(diff: &str) -> Result<String> {
    let content = if diff.is_empty() {
        ""
    } else {
        diff.strip_suffix('\0')
            .ok_or_else(|| anyhow!("git diff returned unterminated name-status output"))?
    };
    if content.is_empty() {
        return Ok(String::new());
    }
    let mut fields = content.split('\0');
    let mut records = String::new();
    while let Some(code) = fields.next() {
        if code.is_empty() {
            anyhow::bail!("git diff returned an empty name-status code");
        }
        let Some(kind) = code.as_bytes().first().copied() else {
            anyhow::bail!("git diff returned an empty name-status code");
        };
        if matches!(kind, b'R' | b'C') {
            let source = fields
                .next()
                .filter(|path| !path.is_empty())
                .ok_or_else(|| anyhow!("git diff returned a rename without a source"))?;
            let destination = fields
                .next()
                .filter(|path| !path.is_empty())
                .ok_or_else(|| anyhow!("git diff returned a rename without a destination"))?;
            records.push_str("R  ");
            records.push_str(destination);
            records.push('\0');
            records.push_str(source);
            records.push('\0');
        } else if fields.next().is_none() {
            anyhow::bail!("git diff returned a path without a name-status code");
        }
    }
    Ok(records)
}

fn add_live_holds(db: &Db, path: &str, facts: &mut PruneFacts) -> Result<()> {
    let mut aliases = vec![path.to_string()];
    if let Ok(canonical) = Path::new(path).canonicalize() {
        let canonical = canonical.to_string_lossy().into_owned();
        if canonical != path {
            aliases.push(canonical);
        }
    }
    facts.queued_or_running_lane = false;
    facts.merge_queue_row = false;
    for alias in aliases {
        facts.queued_or_running_lane |= db.lanes_for_worktree(&alias)?.into_iter().any(|lane| {
            matches!(
                thegn_core::lanes::LaneState::parse(&lane.state),
                Some(thegn_core::lanes::LaneState::Queued | thegn_core::lanes::LaneState::Running)
            )
        });
        facts.merge_queue_row |= !db.merge_queue_for_worktree(&alias)?.is_empty();
    }
    Ok(())
}

fn remove_thegn_metadata(worktree: &str) -> Result<()> {
    let root = Path::new(worktree).canonicalize()?;
    let metadata = root.join(".thegn");
    let metadata_kind = match std::fs::symlink_metadata(&metadata) {
        Ok(metadata_kind) => metadata_kind,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(
        !metadata_kind.file_type().is_symlink(),
        "refusing to remove a symlink at the .thegn metadata path"
    );
    let canonical_metadata = metadata.canonicalize()?;
    anyhow::ensure!(
        canonical_metadata.starts_with(&root) && canonical_metadata != root,
        "refusing to remove .thegn metadata outside the worktree"
    );
    std::fs::remove_dir_all(canonical_metadata)
        .with_context(|| format!("removing thegn metadata under {}", root.display()))
}

fn merged_into_any(dir: &Path, branch: &str, targets: &[String]) -> bool {
    targets
        .iter()
        .any(|target| util::git_is_ancestor(dir, branch, target) == Some(true))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MergeClass {
    Ancestor,
    PatchEquivalent,
    Empty,
    Unique,
    Unknown,
    Contained,
}

impl MergeClass {
    const fn code(self) -> &'static str {
        match self {
            Self::Ancestor => "ancestor",
            Self::PatchEquivalent => "patch-equivalent",
            Self::Empty => "empty",
            Self::Unique => "unique",
            Self::Unknown => "unknown",
            Self::Contained => "contained",
        }
    }
}

/// Find a ref whose merged tree contains the candidate tree.
fn merged_local_refs(dir: &Path, target: &str) -> Vec<String> {
    let Ok(refs) = merged_branch_names(dir, target) else {
        return Vec::new();
    };
    refs.into_keys()
        .map(|reference| format!("refs/heads/{reference}"))
        .chain(std::iter::once(target.to_owned()))
        .collect()
}

struct ContainmentInventory {
    refs: Vec<(String, String)>,
    safe_merge_driver: bool,
}

fn containment_inventory(dir: &Path, refs: &[String]) -> ContainmentInventory {
    let git = GitLoc::Local(dir.to_path_buf());
    let safe_merge_driver = git
        .git_text(&["config", "--get-regexp", r"^merge\..*\.driver$"])
        .is_err();
    let refs = refs
        .iter()
        .filter_map(|reference| {
            let tree = git
                .git_text(&[
                    "rev-parse",
                    "--verify",
                    "-q",
                    &format!("{reference}^{{tree}}"),
                ])
                .ok()?;
            Some((reference.clone(), tree))
        })
        .collect();
    ContainmentInventory {
        refs,
        safe_merge_driver,
    }
}

fn contained_by_refs(
    dir: &Path,
    branch_tip: &str,
    inventory: &ContainmentInventory,
) -> Option<String> {
    let git = GitLoc::Local(dir.to_path_buf());
    if !inventory.safe_merge_driver {
        return None;
    }
    for (reference, target_tree) in &inventory.refs {
        let Ok(merge_output) = git.git_text(&[
            "-c",
            "core.hooksPath=/dev/null",
            "merge-tree",
            "--write-tree",
            reference,
            branch_tip,
        ]) else {
            continue;
        };
        let Some(merged_tree) = merge_output.lines().next() else {
            continue;
        };
        if merged_tree == target_tree {
            // Refs are fully qualified for Git; report the branch name.
            return Some(
                reference
                    .strip_prefix("refs/heads/")
                    .unwrap_or(reference)
                    .to_owned(),
            );
        }
    }
    None
}

#[cfg(test)]
fn contained_by_ref(dir: &Path, branch_tip: &str, target: &str) -> Option<String> {
    let refs = merged_local_refs(dir, target);
    contained_by_refs(dir, branch_tip, &containment_inventory(dir, &refs))
}

#[cfg(test)]
fn classify_branch(dir: &Path, branch: &str, target: &str) -> MergeClass {
    classify_branch_with_contained(dir, branch, target, false)
}

fn classify_branch_with_contained(
    dir: &Path,
    branch: &str,
    target: &str,
    contained: bool,
) -> MergeClass {
    if branch.is_empty() {
        return MergeClass::Unknown;
    }
    let candidate_tip = match branch_tip(dir, branch) {
        Ok(Some(tip)) => tip,
        _ => return MergeClass::Unknown,
    };
    let target_tip =
        match GitLoc::Local(dir.to_path_buf()).git_text(&["rev-parse", "--verify", "-q", target]) {
            Ok(tip) => tip,
            Err(_) => return MergeClass::Unknown,
        };
    classify_branch_from_tips(
        dir,
        &candidate_tip,
        &target_tip,
        contained,
        Some(util::git_is_ancestor(dir, &candidate_tip, &target_tip) == Some(true)),
    )
}

fn classify_branch_from_tips(
    dir: &Path,
    candidate_tip: &str,
    target_tip: &str,
    contained: bool,
    ancestor: Option<bool>,
) -> MergeClass {
    // The bounded rev-list count is checked before `git cherry` is run.
    let git = GitLoc::Local(dir.to_path_buf());
    if candidate_tip == target_tip {
        return MergeClass::Empty;
    }
    if ancestor == Some(true) {
        return MergeClass::Ancestor;
    }
    if contained && {
        let refs = merged_local_refs(dir, target_tip);
        contained_by_refs(dir, candidate_tip, &containment_inventory(dir, &refs)).is_some()
    } {
        return MergeClass::Contained;
    }
    match git.git_text(&["merge-base", target_tip, candidate_tip]) {
        Ok(base) if !base.is_empty() => {}
        _ => return MergeClass::Unknown,
    }
    let count = match git.git_text(&[
        "rev-list",
        "--count",
        &format!("--max-count={}", MAX_CHERRY_COMMITS + 1),
        &format!("{target_tip}..{candidate_tip}"),
    ]) {
        Ok(count) => count,
        Err(_) => return MergeClass::Unknown,
    };
    let Ok(count) = count.parse::<usize>() else {
        return MergeClass::Unknown;
    };
    if count == 0 {
        return MergeClass::Empty;
    }
    if count > MAX_CHERRY_COMMITS {
        return MergeClass::Unknown;
    }
    match git.git_text(&["cherry", target_tip, candidate_tip]) {
        Ok(output)
            if output.lines().count() == count
                && output.lines().all(|line| line.starts_with('-')) =>
        {
            MergeClass::PatchEquivalent
        }
        Ok(output) if output.lines().any(|line| line.starts_with('+')) => MergeClass::Unique,
        _ => MergeClass::Unknown,
    }
}

/// Commit a local branch points at (`None` when the branch ref is absent).
fn branch_tip(dir: &Path, branch: &str) -> Result<Option<String>> {
    if branch.is_empty() {
        return Ok(None);
    }
    let reference = format!("refs/heads/{branch}");
    match GitLoc::Local(dir.to_path_buf()).git_text(&["rev-parse", "--verify", "-q", &reference]) {
        Ok(tip) => Ok((!tip.is_empty()).then_some(tip)),
        Err(GitTextError::Failed(GitOutcome::Exit {
            code: Some(1),
            stderr_tail,
        })) if stderr_tail.trim().is_empty() => Ok(None),
        Err(error) => Err(anyhow!("git rev-parse {reference}: {error}")),
    }
}

/// Full branch ref name (`refs/heads/main`, `refs/remotes/origin/main`) the
/// prune target names, or `None` when it is not a branch (a commit id, a tag).
fn target_full_ref(root: &Path, target_name: &str) -> Option<String> {
    // Older Git echoes `--end-of-options` here, so refuse option-like names.
    if target_name.starts_with('-') {
        return None;
    }
    GitLoc::Local(root.to_path_buf())
        .git_text(&["rev-parse", "--symbolic-full-name", target_name])
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| name.starts_with("refs/heads/") || name.starts_with("refs/remotes/"))
}

/// Whether local `branch` is the prune target: the target ref itself, the
/// local branch tracking it as upstream, or the local branch of the same name
/// as a remote-tracking target (`main` for `origin/main`). Errs towards
/// keeping: a match only protects the worktree.
fn is_target_branch(root: &Path, branch: &str, target_ref: Option<&str>) -> bool {
    let Some(target_ref) = target_ref else {
        return false;
    };
    if branch.is_empty() {
        return false;
    }
    let local = format!("refs/heads/{branch}");
    if local == target_ref {
        return true;
    }
    let Some(remotes_target) = target_ref.strip_prefix("refs/remotes/") else {
        return false;
    };
    let same_name_branch = GitLoc::Local(root.to_path_buf())
        .git_text(&["remote"])
        .ok()
        .is_some_and(|remotes| {
            let branch_suffix = remotes
                .lines()
                .filter_map(|remote| {
                    remotes_target
                        .strip_prefix(remote)
                        .and_then(|suffix| suffix.strip_prefix('/'))
                        .filter(|suffix| !suffix.is_empty())
                })
                .min_by_key(|suffix| suffix.len());
            branch_suffix == Some(branch)
        });
    if same_name_branch {
        return true;
    }
    GitLoc::Local(root.to_path_buf())
        .git_text(&["for-each-ref", "--format=%(upstream)", &local])
        .is_ok_and(|upstream| upstream.trim() == target_ref)
}

/// Resolve all branches protected by a remote target in one repository scan.
fn target_branch_inventory(
    root: &Path,
    target_ref: Option<&str>,
) -> std::collections::HashSet<String> {
    let Some(target_ref) = target_ref else {
        return std::collections::HashSet::new();
    };
    let mut protected = std::collections::HashSet::new();
    if let Some(branch) = target_ref.strip_prefix("refs/heads/") {
        protected.insert(branch.to_string());
        return protected;
    }
    let Some(remote_target) = target_ref.strip_prefix("refs/remotes/") else {
        return protected;
    };
    let remotes = GitLoc::Local(root.to_path_buf())
        .git_text(&["remote"])
        .unwrap_or_default();
    let branch_suffix = remotes
        .lines()
        .filter_map(|remote| {
            remote_target
                .strip_prefix(remote)
                .and_then(|suffix| suffix.strip_prefix('/'))
                .filter(|suffix| !suffix.is_empty())
        })
        .min_by_key(|suffix| suffix.len())
        .map(str::to_owned);
    if let Some(branch) = branch_suffix {
        protected.insert(branch);
    }
    if let Ok(upstreams) = GitLoc::Local(root.to_path_buf()).git_text(&[
        "for-each-ref",
        "--format=%(refname)%00%(upstream)%00",
        "refs/heads",
    ]) {
        let mut fields = upstreams.split('\0');
        while let (Some(reference), Some(upstream)) = (fields.next(), fields.next()) {
            let reference = reference.trim_start_matches('\n');
            let upstream = upstream.trim_start_matches('\n');
            if upstream == target_ref
                && let Some(branch) = reference.strip_prefix("refs/heads/")
            {
                protected.insert(branch.to_string());
            }
        }
    }
    protected
}

fn resolve_commit(dir: &Path, reference: &str) -> Result<String> {
    GitLoc::Local(dir.to_path_buf())
        .git_text(&[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ])
        .map_err(|error| anyhow!("could not resolve {reference}: {error}"))
}

fn branch_name(reference: &str) -> &str {
    reference.strip_prefix("refs/heads/").unwrap_or(reference)
}

fn common_git_dir(dir: &Path) -> Result<std::path::PathBuf> {
    let common = GitLoc::Local(dir.to_path_buf()).git_text(&["rev-parse", "--git-common-dir"])?;
    let path = Path::new(&common);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        dir.join(path)
    };
    Ok(path.canonicalize()?)
}

/// Gather the facts for one worktree. Git read failures (status, target ref,
/// branch tip) are returned as errors; only an absent branch ref reads as no
/// tip. `git merge-base --is-ancestor` failures still count against removal.
#[cfg(test)]
fn facts_for(
    path: &str,
    branch: &str,
    target: &str,
    root: &Path,
    provider_sandbox: bool,
    cherry_enabled: bool,
) -> Result<PruneFacts> {
    facts_for_with_contained(
        path,
        branch,
        target,
        root,
        provider_sandbox,
        cherry_enabled,
        false,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn facts_for_with_contained(
    path: &str,
    branch: &str,
    target: &str,
    root: &Path,
    provider_sandbox: bool,
    cherry_enabled: bool,
    contained_enabled: bool,
    ignore_thegn_metadata: bool,
) -> Result<PruneFacts> {
    let class = classify_branch_with_contained(Path::new(path), branch, target, contained_enabled);
    facts_for_classified(
        path,
        branch,
        target,
        root,
        provider_sandbox,
        cherry_enabled,
        contained_enabled,
        ignore_thegn_metadata,
        class,
    )
}

#[allow(clippy::too_many_arguments)]
fn facts_for_classified(
    path: &str,
    branch: &str,
    target: &str,
    root: &Path,
    provider_sandbox: bool,
    cherry_enabled: bool,
    contained_enabled: bool,
    ignore_thegn_metadata: bool,
    merge_class: MergeClass,
) -> Result<PruneFacts> {
    let dir = Path::new(path);
    let branch_opt = (!branch.is_empty()).then(|| branch.to_string());
    let candidate_tip = match branch_opt.as_deref() {
        Some(branch) => branch_tip(dir, branch)?,
        None => None,
    };
    let target_tip = GitLoc::Local(dir.to_path_buf())
        .git_text(&["rev-parse", "--verify", "-q", target])
        .map_err(|error| anyhow!("git rev-parse --verify -q {target}: {error}"))
        .with_context(|| format!("reading target ref {target}"))?;
    let ancestor_from_inventory = merge_class == MergeClass::Contained
        || candidate_tip
            .as_deref()
            .is_some_and(|tip| util::git_is_ancestor(dir, tip, target) == Some(true));
    facts_for_tips(
        path,
        branch,
        target,
        root,
        provider_sandbox,
        cherry_enabled,
        contained_enabled,
        ignore_thegn_metadata,
        merge_class,
        candidate_tip,
        &target_tip,
        ancestor_from_inventory,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn facts_for_tips(
    path: &str,
    branch: &str,
    target: &str,
    root: &Path,
    provider_sandbox: bool,
    cherry_enabled: bool,
    contained_enabled: bool,
    ignore_thegn_metadata: bool,
    merge_class: MergeClass,
    candidate_tip: Option<String>,
    target_tip: &str,
    ancestor_from_inventory: bool,
    inspect_status: bool,
) -> Result<PruneFacts> {
    let dir = Path::new(path);
    let branch_opt = (!branch.is_empty()).then(|| branch.to_string());
    let ancestor_of_target =
        ancestor_from_inventory || (contained_enabled && merge_class == MergeClass::Contained);
    let status = if inspect_status {
        read_status(&GitLoc::Local(dir.to_path_buf()))
            .map_err(|error| anyhow!("git status --porcelain: {error}"))?
    } else {
        String::new()
    };
    // A gitlink's nested worktree is never inspected (host reads fence
    // submodule state), so its cleanliness is unknown and never clean.
    let has_gitlinks = if inspect_status {
        let gitlinks = GitLoc::Local(dir.to_path_buf())
            .git_text(&["ls-files", "--stage", "-z", "--"])
            .map_err(|error| anyhow!("git ls-files --stage: {error}"))?;
        has_gitlink_entry(&gitlinks)
    } else {
        false
    };
    let only_thegn_dirty =
        !has_gitlinks && wt_prune::only_thegn_dirt(&status, ignore_thegn_metadata);
    let dirty_path = wt_prune::status_dirty_path(&status, ignore_thegn_metadata);
    let tree_clean = dirty_path.is_none() && !has_gitlinks;
    let tip_equals_target = match branch_opt.as_deref() {
        Some(_) => candidate_tip
            .as_deref()
            .is_some_and(|tip| tip == target_tip),
        None => false,
    };
    Ok(PruneFacts {
        path: path.to_string(),
        is_primary: Path::new(path) == root,
        is_target_branch: branch == target,
        // removal_refusal also refuses the primary checkout; only a Git lock counts here.
        locked: Path::new(path) != root
            && thegn_core::worktree::removal_refusal(root, dir).is_some(),
        branch: branch_opt,
        ancestor_of_target,
        merged_into_any: false,
        patch_equivalent: merge_class == MergeClass::PatchEquivalent,
        empty: merge_class == MergeClass::Empty,
        cherry_enabled,
        tip_equals_target,
        tree_clean,
        only_thegn_dirty,
        dirty_path,
        live_cwd_pids: crate::platform::proc::pids_with_cwd_under(dir),
        held_by_session: false,
        queued_or_running_lane: false,
        merge_queue_row: false,
        provider_sandbox,
    })
}

fn git_text_without_config_redirect(
    git: &GitLoc,
    args: &[&str],
) -> std::result::Result<String, GitTextError> {
    let mut command = git.git_command(args);
    command.env_remove("GIT_CONFIG");
    let cancel = std::sync::atomic::AtomicBool::new(false);
    thegn_core::git_run::run_command(
        &mut command,
        &thegn_core::git_run::GitPolicy::read(std::time::Duration::from_secs(60)),
        &cancel,
    )
    .into_text()
    .map(|text| text.trim().to_owned())
}

fn git_text_with_literal_pathspecs_disabled(
    git: &GitLoc,
    args: &[&str],
) -> std::result::Result<String, GitTextError> {
    let mut command = git.git_command(args);
    command.env_remove("GIT_LITERAL_PATHSPECS");
    let cancel = std::sync::atomic::AtomicBool::new(false);
    thegn_core::git_run::run_command(
        &mut command,
        &thegn_core::git_run::GitPolicy::read(std::time::Duration::from_secs(60)),
        &cancel,
    )
    .into_text()
    .map(|text| text.trim().to_owned())
}

fn require_verified_filter_absence(
    probe: std::result::Result<String, GitTextError>,
) -> std::result::Result<(), String> {
    match probe {
        Err(GitTextError::Failed(GitOutcome::Exit { code: Some(1), .. })) => Ok(()),
        Ok(_) => Err("configured Git clean/process filters make WIP staging unsafe".into()),
        Err(error) => Err(format!(
            "could not verify Git filters before WIP staging: {error}"
        )),
    }
}

fn stage_after_verified_filter_absence<T>(
    probe: std::result::Result<String, GitTextError>,
    stage: impl FnOnce() -> T,
) -> std::result::Result<T, String> {
    require_verified_filter_absence(probe)?;
    Ok(stage())
}

fn has_gitlink_entry(entries: &str) -> bool {
    entries
        .split('\0')
        .any(|entry| entry.starts_with("160000 "))
}

fn status_tree_is_clean(status: &str, gitlinks: &str, ignore_thegn_metadata: bool) -> bool {
    wt_prune::status_dirty_path(status, ignore_thegn_metadata).is_none()
        && !has_gitlink_entry(gitlinks)
}

/// Gather one registered worktree without letting a damaged checkout abort the
/// rest of the prune inventory. A path that vanishes during inspection keeps
/// the stable `missing` reason; other Git fact failures are reported as broken.
fn gather_candidate<T>(
    path: &Path,
    gather: impl FnOnce() -> Result<T>,
) -> std::result::Result<T, String> {
    if !path.is_dir() {
        return Err("missing".to_string());
    }
    match gather() {
        Ok(value) => Ok(value),
        Err(_) if !path.is_dir() => Err("missing".to_string()),
        Err(error) => Err(format!("broken: {error:#}")),
    }
}

#[derive(Clone, Debug)]
struct PruneWorktree {
    path: String,
    branch: String,
    exists: bool,
    created_at: i64,
}

/// Read only this repository's Git worktree list and attach registry ages.
/// The general `wt list` collector also measures status and ahead/behind for
/// every known repository, which is unnecessary work for a prune inventory.
fn prune_worktrees(
    cfg: &Config,
    db: &Db,
    root: &Path,
    allow_unreadable_listing: bool,
) -> Result<Vec<PruneWorktree>> {
    let root_s = root.to_string_lossy().into_owned();
    let known_repos = db.known_repos()?;
    let registered = known_repos.iter().any(|repo| repo == &root_s);
    let listed = if registered {
        match util::worktree_branches(root) {
            Some(listed) => listed,
            None if allow_unreadable_listing => Vec::new(),
            None => anyhow::bail!("could not read git worktree list for {}", root.display()),
        }
    } else {
        Vec::new()
    };
    let rows = db.worktrees()?;
    let registry: HashMap<String, i64> = rows
        .iter()
        .filter(|row| row.repo_root.as_str() == root_s.as_str())
        .map(|row| (row.worktree.clone(), row.created_at))
        .collect();
    let is_managed = |path: &str, branch: &str| {
        path.starts_with(&cfg.worktrees_dir)
            || path.contains("/.worktrees/")
            || branch.starts_with(&cfg.branch_prefix)
    };
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (path, branch) in listed {
        let branch = branch.unwrap_or_default();
        if path.as_str() == root_s || !is_managed(&path, &branch) {
            continue;
        }
        seen.insert(path.clone());
        out.push(PruneWorktree {
            exists: Path::new(&path).is_dir(),
            created_at: registry.get(&path).copied().unwrap_or_default(),
            path,
            branch,
        });
    }
    for row in rows {
        if row.repo_root.as_str() == root_s.as_str()
            && !seen.contains(&row.worktree)
            && !Path::new(&row.worktree).is_dir()
            && missing_row_skip_reason(cfg, &row).is_none()
        {
            out.push(PruneWorktree {
                path: row.worktree,
                branch: row.branch,
                exists: false,
                created_at: row.created_at,
            });
        }
    }
    out.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(out)
}

/// Read branch tips and merged branch names once, then use lookups while
/// classifying the worktree rows.
fn branch_inventory(
    root: &Path,
    target: &str,
) -> Result<(HashMap<String, String>, HashMap<String, String>)> {
    let git = GitLoc::Local(root.to_path_buf());
    let refs = git.git_text(&[
        "for-each-ref",
        "--format=%(refname)%00%(objectname)%00",
        "refs/heads",
    ])?;
    let mut fields = refs.split('\0');
    let mut tips = HashMap::new();
    while let (Some(reference), Some(tip)) = (fields.next(), fields.next()) {
        let reference = reference.trim_start_matches('\n');
        if reference.is_empty() || tip.is_empty() {
            continue;
        }
        if let Some(branch) = reference.strip_prefix("refs/heads/") {
            tips.insert(branch.to_string(), tip.to_string());
        }
    }
    let merged = merged_branch_names(root, target)?;
    Ok((tips, merged))
}

fn merged_branch_names(root: &Path, target: &str) -> Result<HashMap<String, String>> {
    let merged = GitLoc::Local(root.to_path_buf()).git_text(&[
        "branch",
        "--format=%(refname)%00%(objectname)%00",
        "--merged",
        target,
    ])?;
    let mut fields = merged.split('\0');
    let mut refs = HashMap::new();
    while let (Some(reference), Some(tip)) = (fields.next(), fields.next()) {
        let reference = reference.trim_start_matches('\n');
        if let Some(branch) = reference.strip_prefix("refs/heads/")
            && !branch.is_empty()
            && !tip.is_empty()
        {
            refs.insert(branch.to_string(), tip.to_string());
        }
    }
    Ok(refs)
}

pub fn run(cfg: &Config, args: PruneArgs) -> Result<()> {
    run_at(cfg, args, super::resolve_worktree(None))
}

fn run_at(cfg: &Config, args: PruneArgs, start: std::path::PathBuf) -> Result<()> {
    if args.missing
        && (args.merged || args.merged_into.is_some() || args.wip || args.cherry || args.contained)
    {
        anyhow::bail!("--missing cannot be combined with merge pruning options");
    }
    if args.merged_into.as_ref().is_some_and(Vec::is_empty) {
        anyhow::bail!("--merged-into requires at least one branch");
    }
    if args.merged_into.is_some() && (args.cherry || args.contained || args.wip) {
        anyhow::bail!("--merged-into cannot be combined with --cherry, --contained, or --wip");
    }
    if !args.merged && args.merged_into.is_none() && !args.missing {
        anyhow::bail!(
            "wt prune needs a mode: pass --merged, --merged-into, or --missing (remove stale rows whose folders are gone)"
        );
    }
    let Some(root) = thegn_core::repo::main_worktree(&start) else {
        anyhow::bail!("not a git repo: {}", start.display());
    };
    let merged_into_names = args.merged_into.clone().unwrap_or_default();
    let target_name = match args.target.clone() {
        Some(t) => t,
        None => merged_into_names.first().cloned().unwrap_or_else(|| {
            crate::integrate::resolve_target(&cfg.repo_merge_queue(&root), &root)
        }),
    };
    let target = match GitLoc::Local(root.clone()).git_text(&[
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{target_name}^{{commit}}"),
    ]) {
        Ok(oid) => oid,
        Err(error) => anyhow::bail!("could not resolve prune target {target_name}: {error}"),
    };
    // `target` is a commit id, so branch identity is checked against the
    // target's full ref name instead (THE-3407).
    let target_ref = target_full_ref(&root, &target_name);
    let target_branches = target_branch_inventory(&root, target_ref.as_deref());
    let mut merged_into_targets = Vec::with_capacity(merged_into_names.len());
    for name in &merged_into_names {
        let oid = GitLoc::Local(root.clone()).git_text(&[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{name}^{{commit}}"),
        ]);
        match oid {
            Ok(oid) => merged_into_targets.push(oid),
            Err(error) => anyhow::bail!("could not resolve prune base {name}: {error}"),
        }
    }
    let default_branch =
        thegn_core::worktree::default_branch_checked(&root).map_err(anyhow::Error::msg)?;
    let mut protected_branches = vec![target_name.clone()];
    protected_branches.extend(merged_into_names.iter().cloned());
    protected_branches.push(default_branch);
    protected_branches.push(crate::integrate::resolve_target(
        &cfg.repo_merge_queue(&root),
        &root,
    ));
    protected_branches.sort();
    protected_branches.dedup();
    let protected_line_tips: Vec<String> = protected_branches
        .iter()
        .filter_map(|branch| resolve_commit(&root, branch).ok())
        .collect();
    let root_s = root.to_string_lossy().into_owned();
    let db = if args.apply {
        Db::open()?
    } else {
        match Db::open_read_only_current()? {
            Some(db) => db,
            None => Db::open_memory()?,
        }
    };
    let worktrees = prune_worktrees(cfg, &db, &root, args.missing)?;
    let candidate_count = worktrees.len();
    thegn_core::msg::info(&format!(
        "Inspecting {candidate_count} worktrees for prune..."
    ));
    let (branch_tips, merged_branches) = if args.missing {
        (HashMap::new(), HashMap::new())
    } else {
        branch_inventory(&root, &target)?
    };
    let mut merged_into_branches = HashMap::<String, String>::new();
    for base in &merged_into_targets {
        if base == &target {
            merged_into_branches.extend(merged_branches.clone());
        } else {
            merged_into_branches.extend(merged_branch_names(&root, base)?);
        }
    }
    let mut branches: Vec<(String, String, Option<String>)> = Vec::new();
    let mut classes: HashMap<String, MergeClass> = HashMap::new();
    let mut contained_refs: HashMap<String, String> = HashMap::new();
    let mut skipped: Vec<(String, String)> = Vec::new();
    let mut facts: Vec<PruneFacts> = Vec::new();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut stale_wip = HashMap::<String, bool>::new();
    let mut missing_rows = Vec::<thegn_core::models::WorktreeRow>::new();
    let containment_refs = if args.contained {
        let refs = merged_local_refs(&root, &target);
        containment_inventory(&root, &refs)
    } else {
        ContainmentInventory {
            refs: Vec::new(),
            safe_merge_driver: false,
        }
    };
    for (index, worktree) in worktrees.into_iter().enumerate() {
        if index > 0 && (index.is_multiple_of(25) || index + 1 == candidate_count) {
            thegn_core::msg::info(&format!(
                "Inspected {}/{} worktrees for prune",
                index + 1,
                candidate_count
            ));
        }
        if !worktree.exists {
            if args.missing {
                if let Ok(Some(row)) = db.worktree_record(&worktree.path) {
                    if let Some(reason) = missing_row_skip_reason(cfg, &row) {
                        skipped.push((worktree.path, reason.to_string()));
                    } else if confirmed_absent(Path::new(&worktree.path)) {
                        missing_rows.push(row);
                    }
                }
            } else {
                skipped.push((worktree.path, "missing".to_string()));
            }
            continue;
        }
        if !args.merged && args.merged_into.is_none() {
            continue;
        }
        let gathered = gather_candidate(Path::new(&worktree.path), || {
            let tip = branch_tips.get(&worktree.branch).cloned();
            let provider_sandbox = !matches!(
                crate::provider_git::bound_offline(cfg, &worktree.path),
                Ok(crate::provider_git::OfflineBinding::Unbound)
            );
            let merged_tip = merged_branches.get(&worktree.branch);
            let merged = tip.as_ref().is_some_and(|tip| merged_tip == Some(tip));
            let mut class = if tip.as_deref() == Some(target.as_str()) {
                MergeClass::Empty
            } else if merged {
                MergeClass::Ancestor
            } else {
                match tip.as_deref() {
                    Some(tip) => classify_branch_from_tips(
                        Path::new(&worktree.path),
                        tip,
                        &target,
                        false,
                        Some(false),
                    ),
                    None => MergeClass::Unknown,
                }
            };
            let containing_ref = if args.contained {
                tip.as_deref()
                    .and_then(|tip| contained_by_refs(&root, tip, &containment_refs))
            } else {
                None
            };
            if containing_ref.is_some() {
                class = MergeClass::Contained;
            }
            let held_by_session = db.has_cleanup_dispatch(&worktree.path)?;
            let merged_into = tip
                .as_ref()
                .is_some_and(|tip| merged_into_branches.get(&worktree.branch) == Some(tip));
            let mut facts = facts_for_tips(
                &worktree.path,
                &worktree.branch,
                &target,
                &root,
                provider_sandbox,
                args.cherry,
                args.contained,
                args.ignore_thegn_metadata,
                class,
                tip.clone(),
                &target,
                merged,
                merged
                    || merged_into
                    || (args.cherry
                        && matches!(class, MergeClass::PatchEquivalent | MergeClass::Empty))
                    || (args.contained && class == MergeClass::Contained),
            )?;
            facts.merged_into_any = merged_into;
            if args.merged_into.is_some() {
                facts.ancestor_of_target = false;
                facts.patch_equivalent = false;
                facts.empty = false;
                if !facts.merged_into_any {
                    class = MergeClass::Unique;
                }
            }
            facts.is_target_branch |= protected_branches
                .iter()
                .any(|protected| branch_name(protected) == worktree.branch);
            if facts.merged_into_any {
                class = MergeClass::Ancestor;
            }
            add_live_holds(&db, &worktree.path, &mut facts)?;
            facts.held_by_session = held_by_session;
            facts.is_target_branch =
                facts.is_target_branch || target_branches.contains(&worktree.branch);
            let old_dirty = args.wip
                && args.stale_days.is_some_and(|days| {
                    worktree.created_at > 0
                        && now.saturating_sub(worktree.created_at as u64)
                            >= days.saturating_mul(86_400)
                })
                && facts.dirty_path.is_some();
            if old_dirty {
                facts.tree_clean = true;
                stale_wip.insert(worktree.path.clone(), true);
            }
            Ok::<_, anyhow::Error>((tip, facts, class, containing_ref))
        });
        match gathered {
            Ok((tip, worktree_facts, class, containing_ref)) => {
                classes.insert(worktree.path.clone(), class);
                if let Some(reference) = containing_ref {
                    contained_refs.insert(worktree.path.clone(), reference);
                }
                branches.push((worktree.path, worktree.branch, tip));
                facts.push(worktree_facts);
            }
            Err(reason) => skipped.push((worktree.path, reason)),
        }
    }
    if args.missing {
        for row in db.worktrees()? {
            if row.repo_root != root_s {
                continue;
            }
            if let Some(reason) = missing_row_skip_reason(cfg, &row) {
                skipped.push((row.worktree, reason.into()));
            } else if confirmed_absent(Path::new(&row.worktree))
                && !missing_rows
                    .iter()
                    .any(|candidate| candidate.worktree == row.worktree)
            {
                missing_rows.push(row);
            }
        }
    }
    let dirty_paths: HashMap<String, String> = facts
        .iter()
        .filter_map(|fact| {
            fact.dirty_path
                .as_ref()
                .map(|path| (fact.path.clone(), path.clone()))
        })
        .collect();
    let plan = wt_prune::plan(facts);
    let (mut removable, kept) = wt_prune::counts(&plan);
    removable += missing_rows.len();

    let mut failed: Vec<(String, String)> = Vec::new();
    let mut removed = 0usize;
    let mut retained_branches = HashMap::<String, String>::new();
    let mut removed_sizes = HashMap::<String, u64>::new();
    if args.apply {
        let tips: HashMap<String, Option<String>> = branches
            .iter()
            .map(|(p, _, t)| (p.clone(), t.clone()))
            .collect();
        let branch_of: HashMap<&str, &str> = branches
            .iter()
            .map(|(p, b, _)| (p.as_str(), b.as_str()))
            .collect();
        let apply_total = plan.len() + missing_rows.len();
        thegn_core::msg::info(&format!("Applying prune to {apply_total} plan entries..."));
        let out = apply_plan_with_options(
            &plan,
            &tips,
            &branch_of,
            cfg,
            &target,
            target_ref.as_deref(),
            &root,
            &db,
            ApplyOptions {
                cherry_enabled: args.cherry,
                contained_enabled: args.contained,
                ignore_thegn_metadata: args.ignore_thegn_metadata,
                wip_enabled: args.wip,
                stale_wip: &stale_wip,
                delete_branch_enabled: args.delete_branch,
                merged_into_only: args.merged_into.is_some(),
                merged_into_targets: &merged_into_targets,
                protected_branches: &protected_branches,
            },
            &mut |path, del, preserved_tip| {
                let branch = branch_of.get(path).copied().unwrap_or_default();
                let planned_tip = tips.get(path).cloned().flatten();
                let expected_tip = preserved_tip
                    .map(str::to_owned)
                    .or_else(|| planned_tip.clone());
                let revalidate = || -> std::result::Result<(), String> {
                    let dir = Path::new(path);
                    let current_target =
                        resolve_commit(&root, &target_name).map_err(|error| error.to_string())?;
                    let current_bases = merged_into_names
                        .iter()
                        .map(|name| resolve_commit(&root, name))
                        .collect::<Result<Vec<_>>>()
                        .map_err(|error| error.to_string())?;
                    if current_target != target || current_bases != merged_into_targets {
                        return Err("a protected comparison base moved since planning".into());
                    }
                    if let Some(reason) = thegn_core::worktree::removal_refusal(&root, dir) {
                        return Err(reason);
                    }
                    if !matches!(
                        crate::provider_git::bound_offline(cfg, path),
                        Ok(crate::provider_git::OfflineBinding::Unbound)
                    ) {
                        return Err("provider sandbox binding appeared before teardown".into());
                    }
                    let live_head = GitLoc::Local(dir.to_path_buf())
                        .git_text(&["symbolic-ref", "-q", "HEAD"])
                        .map_err(|error| error.to_string())?;
                    let live_root = GitLoc::Local(dir.to_path_buf())
                        .git_text(&["rev-parse", "--show-toplevel"])
                        .map_err(|error| error.to_string())?;
                    if live_head != format!("refs/heads/{branch}")
                        || Path::new(&live_root).canonicalize().ok() != dir.canonicalize().ok()
                        || common_git_dir(dir).ok() != common_git_dir(&root).ok()
                        || branch_tip(dir, branch).map_err(|error| error.to_string())?
                            != expected_tip
                    {
                        return Err(
                            "checkout identity or branch tip changed before teardown".into()
                        );
                    }
                    if let Some(tip) = preserved_tip {
                        let parents = GitLoc::Local(dir.to_path_buf())
                            .git_text(&["rev-list", "--parents", "-n", "1", tip])
                            .map_err(|error| error.to_string())?;
                        let mut ids = parents.split_whitespace().skip(1);
                        if ids.next() != planned_tip.as_deref() || ids.next().is_some() {
                            return Err(
                                "WIP commit no longer sits on the planned branch tip".into()
                            );
                        }
                    }
                    let mut fresh = facts_for_with_contained(
                        path,
                        branch,
                        &target,
                        &root,
                        false,
                        args.cherry,
                        args.contained,
                        args.ignore_thegn_metadata,
                    )
                    .map_err(|error| error.to_string())?;
                    fresh.merged_into_any = planned_tip
                        .as_deref()
                        .is_some_and(|tip| merged_into_any(dir, tip, &merged_into_targets));
                    fresh.is_target_branch |= protected_branches
                        .iter()
                        .any(|protected| branch_name(protected) == branch);
                    if args.merged_into.is_some() {
                        fresh.ancestor_of_target = false;
                        fresh.patch_equivalent = false;
                        fresh.empty = false;
                    }
                    add_live_holds(&db, path, &mut fresh).map_err(|error| error.to_string())?;
                    fresh.held_by_session = db
                        .has_cleanup_dispatch(path)
                        .map_err(|error| error.to_string())?;
                    if preserved_tip.is_some() {
                        // The WIP commit is new work on a tip verified merged at plan and
                        // apply time; only merged-ness is waived, never clean/holds/locks.
                        fresh.ancestor_of_target = args.merged_into.is_none()
                            && planned_tip.as_deref().is_some_and(|tip| {
                                thegn_core::util::git_is_ancestor(dir, tip, &target)
                                    == Some(true)
                            });
                        fresh.tip_equals_target = false;
                    }
                    if !matches!(wt_prune::decide(&fresh), PruneDecision::Remove { .. }) {
                        return Err(
                            "worktree became dirty, held, or outside the protected lines".into(),
                        );
                    }
                    Ok(())
                };
                let workspace = util::slugify(&thegn_core::repo::repo_name_from_path(&root));
                let size_bytes = thegn_core::disk::measure_worktree(Path::new(path)).total_bytes;
                let (removed, message) = crate::worktree_lifecycle::destroy_one_checked(
                    cfg,
                    &root,
                    Path::new(path),
                    branch,
                    &workspace,
                    false,
                    false,
                    thegn_core::hooks::HookExecutionMode::User,
                    Some(&db),
                    &revalidate,
                    Some(&|| {
                        revalidate()?;
                        let status = read_status(&GitLoc::Local(Path::new(path).to_path_buf()))
                            .map_err(|error| error.to_string())?;
                        let gitlinks = GitLoc::Local(Path::new(path).to_path_buf())
                            .git_text(&["ls-files", "--stage", "-z", "--"])
                            .map_err(|error| error.to_string())?;
                        if has_gitlink_entry(&gitlinks) {
                            return Err(
                                "uninspected gitlinks appeared immediately before worktree teardown"
                                    .into(),
                            );
                        }
                        if wt_prune::only_thegn_dirt(&status, args.ignore_thegn_metadata) {
                            remove_thegn_metadata(path).map_err(|error| error.to_string())?;
                        } else if wt_prune::status_dirty_path(&status, args.ignore_thegn_metadata)
                            .is_some()
                        {
                            return Err("worktree became dirty before metadata cleanup".into());
                        }
                        thegn_core::worktree::remove_detailed_no_force(&root, Path::new(path))
                    }),
                    None,
                );
                anyhow::ensure!(removed, "{message}");
                removed_sizes.insert(path.to_string(), size_bytes);
                if del {
                    let latest_protected_tips = protected_branches
                        .iter()
                        .map(|reference| resolve_commit(&root, reference))
                        .collect::<Result<Vec<_>>>();
                    if latest_protected_tips.as_ref().ok() != Some(&protected_line_tips) {
                        retained_branches.insert(
                            path.to_string(),
                            "protected branch tip moved or could not be resolved".into(),
                        );
                    } else if !planned_tip.as_deref().is_some_and(|tip| {
                        protected_line_tips
                            .iter()
                            .any(|base| util::git_is_ancestor(&root, tip, base) == Some(true))
                    }) {
                        retained_branches.insert(
                            path.to_string(),
                            "branch tip is not contained in a protected comparison line".into(),
                        );
                    } else if branch_tip(&root, branch).ok().flatten() != planned_tip {
                        retained_branches.insert(
                            path.to_string(),
                            "branch tip moved after worktree removal".into(),
                        );
                    } else if let Err(error) =
                        thegn_core::worktree::delete_branch_if_merged(&root, branch)
                    {
                        retained_branches.insert(path.to_string(), error);
                    }
                }
                Ok(())
            },
        );
        removed = out.removed;
        skipped.extend(out.skipped);
        failed = out.failed;
        for (index, row) in missing_rows.iter().enumerate() {
            match remove_missing_row(&db, row, cfg) {
                Ok(()) => removed += 1,
                Err(error) => failed.push((row.worktree.clone(), format!("{error:#}"))),
            }
            let progress = plan.len() + index + 1;
            if progress.is_multiple_of(25) || progress == apply_total {
                thegn_core::msg::info(&format!("Processed {progress}/{apply_total} prune entries"));
            }
        }
    }
    skipped.sort_by(|left, right| left.0.cmp(&right.0));
    skipped.dedup_by(|left, right| left.0 == right.0);
    let kept = kept + skipped.len();

    if args.json {
        let mut items: Vec<serde_json::Value> = plan
            .iter()
            .map(|(path, d)| match d {
                PruneDecision::Remove { .. } => serde_json::json!({
                    "path": path, "action": effective_action(path, args.apply, removed, &skipped, &failed), "delete_branch": args.delete_branch && !stale_wip.contains_key(path),
                    "branch_retained": retained_branches.get(path),
                    "size_bytes": removed_sizes.get(path),
                    "class": classes.get(path).copied().unwrap_or(MergeClass::Unknown).code(),
                    "reason": row_action_reason(path, &skipped, &failed).map(str::to_owned).unwrap_or_else(|| {
                        if stale_wip.contains_key(path) {
                            "stale dirty worktree; preserve as WIP commit".to_string()
                        } else if let Some(reference) = contained_refs.get(path) {
                            format!("contained by {reference}")
                        } else {
                            "merged".to_string()
                        }
                    }),
                }),
                PruneDecision::Keep(r) => serde_json::json!({
                    "path": path, "action": "keep", "reason": r.code(),
                    "dirty_path": dirty_paths.get(path),
                    "class": classes.get(path).copied().unwrap_or(MergeClass::Unknown).code(),
                }),
            })
            .chain(missing_rows.iter().map(|row| {
                serde_json::json!({
                    "path": row.worktree,
                    "action": effective_action(&row.worktree, args.apply, removed, &skipped, &failed),
                    "reason": row_action_reason(&row.worktree, &skipped, &failed).unwrap_or("missing local worktree folder"),
                    "delete_branch": false
                })
            }))
            .collect();
        items.extend(
            skipped
                .iter()
                .filter(|(path, _)| {
                    !plan.iter().any(|(candidate, _)| candidate == path)
                        && !missing_rows.iter().any(|candidate| candidate.worktree == *path)
                })
                .map(|(path, reason)| {
                    serde_json::json!({"path":path,"action":"keep","reason":reason})
                }),
        );
        let out = serde_json::json!({
            "target": target,
            "applied": args.apply,
            "removed": removed,
            "kept": kept,
            "skipped": skipped.iter().map(|(p, e)| serde_json::json!({"path": p, "reason": e})).collect::<Vec<_>>(),
            "failed": failed.iter().map(|(p, e)| serde_json::json!({"path": p, "error": e})).collect::<Vec<_>>(),
            "worktrees": items,
        });
        super::emit_json(&out)?;
    } else {
        for (path, d) in &plan {
            let class = classes.get(path).copied().unwrap_or(MergeClass::Unknown);
            let class_label = contained_refs
                .get(path)
                .map(|reference| format!("contained by {reference}"))
                .unwrap_or_else(|| class.code().to_string());
            let reason = if stale_wip.contains_key(path) {
                "; stale dirty changes will be preserved as WIP"
            } else {
                ""
            };
            let dirty_path = dirty_paths
                .get(path)
                .map(|dirty| format!(" ({dirty})"))
                .unwrap_or_default();
            outln!(
                "{}{} [{}]",
                match d {
                    PruneDecision::Remove { .. }
                        if args.apply && failed.iter().any(|(candidate, _)| candidate == path) =>
                    {
                        format!("failed to remove {path}")
                    }
                    PruneDecision::Remove { .. }
                        if args.apply && skipped.iter().any(|(candidate, _)| candidate == path) =>
                    {
                        format!("kept {path}")
                    }
                    PruneDecision::Remove { .. }
                        if args.delete_branch && !stale_wip.contains_key(path) =>
                    {
                        match retained_branches.get(path) {
                            Some(reason) => format!("removed {path}; kept branch: {reason}"),
                            None if args.apply => format!(
                                "removed {path} ({} bytes, and branch)",
                                removed_sizes.get(path).copied().unwrap_or_default()
                            ),
                            None => format!("remove {path} (and branch)"),
                        }
                    }
                    PruneDecision::Remove { .. } if args.apply => format!(
                        "removed {path} ({} bytes)",
                        removed_sizes.get(path).copied().unwrap_or_default()
                    ),
                    _ => wt_prune::render(path, d),
                },
                dirty_path,
                format!("{class_label}{reason}")
            );
        }
        for (path, why) in &skipped {
            thegn_core::msg::warn(&format!("kept {path}: {why}"));
        }
        for row in &missing_rows {
            outln!(
                "{}",
                if args.apply && row_action_reason(&row.worktree, &skipped, &failed).is_none() {
                    format!("removed {}: missing local worktree folder", row.worktree)
                } else if failed.iter().any(|(path, _)| path == &row.worktree) {
                    format!(
                        "failed to remove {}: {}",
                        row.worktree,
                        row_action_reason(&row.worktree, &skipped, &failed)
                            .unwrap_or("unknown error")
                    )
                } else if let Some(reason) = row_action_reason(&row.worktree, &skipped, &failed) {
                    format!("kept {}: {reason}", row.worktree)
                } else {
                    format!(
                        "would remove {}: missing local worktree folder",
                        row.worktree
                    )
                }
            );
        }
        for (path, why) in &failed {
            thegn_core::msg::warn(&format!("could not remove {path}: {why}"));
        }
        if args.apply {
            outln!("Pruned {removed}, kept {kept}");
        } else {
            outln!("Would prune {removable}, kept {kept} (dry run; pass --apply)");
        }
    }
    finish(&failed)
}

fn finish(failed: &[(String, String)]) -> Result<()> {
    if failed.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("{} worktree(s) could not be removed", failed.len())
    }
}

fn remove_missing_row(db: &Db, row: &thegn_core::models::WorktreeRow, cfg: &Config) -> Result<()> {
    anyhow::ensure!(
        confirmed_absent(Path::new(&row.worktree)),
        "worktree path exists or metadata is unavailable"
    );
    let current = db
        .worktree_record(&row.worktree)?
        .ok_or_else(|| anyhow!("worktree row changed since planning"))?;
    anyhow::ensure!(
        current.repo_root == row.repo_root
            && current.branch == row.branch
            && current.location == row.location,
        "worktree row identity changed since planning"
    );
    anyhow::ensure!(
        missing_row_skip_reason(cfg, &current).is_none(),
        "worktree became provider-bound since planning"
    );
    anyhow::ensure!(
        !db.has_cleanup_dispatch(&row.worktree)?,
        "worktree acquired a cleanup hold since planning"
    );
    db.transaction_immediate(|tx| {
        anyhow::ensure!(
            confirmed_absent(Path::new(&row.worktree)),
            "worktree path was recreated during cleanup"
        );
        let latest = tx
            .worktree_record(&row.worktree)?
            .ok_or_else(|| anyhow!("worktree row changed during cleanup"))?;
        anyhow::ensure!(
            latest.repo_root == row.repo_root
                && latest.branch == row.branch
                && latest.location == row.location,
            "worktree row identity changed during cleanup"
        );
        tx.del_worktree(&row.worktree)?;
        tx.delete_tab_groups_for_worktree_all_sessions(&row.worktree)?;
        Ok(())
    })
}

fn confirmed_absent(path: &Path) -> bool {
    matches!(std::fs::symlink_metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

fn row_action_reason<'a>(
    path: &str,
    skipped: &'a [(String, String)],
    failed: &'a [(String, String)],
) -> Option<&'a str> {
    skipped
        .iter()
        .find(|(p, _)| p == path)
        .map(|(_, r)| r.as_str())
        .or_else(|| {
            failed
                .iter()
                .find(|(p, _)| p == path)
                .map(|(_, r)| r.as_str())
        })
}

fn effective_action(
    path: &str,
    apply: bool,
    _removed: usize,
    skipped: &[(String, String)],
    failed: &[(String, String)],
) -> &'static str {
    if !apply {
        "remove"
    } else if failed.iter().any(|(p, _)| p == path) {
        "failed"
    } else if skipped.iter().any(|(p, _)| p == path) {
        "keep"
    } else {
        "removed"
    }
}

fn missing_row_skip_reason(
    cfg: &Config,
    row: &thegn_core::models::WorktreeRow,
) -> Option<&'static str> {
    if GitLoc::from_db(&row.worktree, Some(&row.location)).is_remote() {
        return Some("provider or remote worktree; sandbox kept");
    }
    if !matches!(
        crate::provider_git::bound_offline(cfg, &row.worktree),
        Ok(crate::provider_git::OfflineBinding::Unbound)
    ) {
        return Some("provider or remote worktree; sandbox kept");
    }
    None
}

/// Outcome of applying a plan.
#[derive(Default)]
struct Applied {
    removed: usize,
    /// Planned for removal but no longer safe at apply time.
    skipped: Vec<(String, String)>,
    failed: Vec<(String, String)>,
}

struct ApplyOptions<'a> {
    cherry_enabled: bool,
    contained_enabled: bool,
    ignore_thegn_metadata: bool,
    wip_enabled: bool,
    stale_wip: &'a HashMap<String, bool>,
    delete_branch_enabled: bool,
    merged_into_only: bool,
    merged_into_targets: &'a [String],
    protected_branches: &'a [String],
}

/// Remove every `Remove` entry. Each worktree's facts are recomputed right
/// before removal. A normal candidate is skipped if its branch tip changed;
/// an opted-in stale dirty candidate first receives its preservation commit.
/// A failing removal does not stop the rest.
#[allow(clippy::too_many_arguments)] // test seam: every effect is injected
#[cfg(test)]
fn apply_plan(
    plan: &[(String, PruneDecision)],
    tips: &HashMap<String, Option<String>>,
    branch_of: &HashMap<&str, &str>,
    cfg: &Config,
    target: &str,
    root: &Path,
    db: &Db,
    cherry_enabled: bool,
    remove: &mut dyn FnMut(&str, bool, Option<&str>) -> Result<()>,
) -> Applied {
    apply_plan_with_options(
        plan,
        tips,
        branch_of,
        cfg,
        target,
        target_full_ref(root, target).as_deref(),
        root,
        db,
        ApplyOptions {
            cherry_enabled,
            contained_enabled: false,
            ignore_thegn_metadata: false,
            wip_enabled: false,
            stale_wip: &HashMap::new(),
            delete_branch_enabled: false,
            merged_into_only: false,
            merged_into_targets: &[],
            protected_branches: &[],
        },
        remove,
    )
}

#[allow(clippy::too_many_arguments)]
fn apply_plan_with_options(
    plan: &[(String, PruneDecision)],
    tips: &HashMap<String, Option<String>>,
    branch_of: &HashMap<&str, &str>,
    cfg: &Config,
    target: &str,
    target_ref: Option<&str>,
    root: &Path,
    db: &Db,
    options: ApplyOptions<'_>,
    remove: &mut dyn FnMut(&str, bool, Option<&str>) -> Result<()>,
) -> Applied {
    let ApplyOptions {
        cherry_enabled,
        contained_enabled,
        ignore_thegn_metadata,
        wip_enabled,
        stale_wip,
        delete_branch_enabled,
        merged_into_only,
        merged_into_targets,
        protected_branches,
    } = options;
    let mut out = Applied::default();
    let progress = std::cell::Cell::new(0usize);
    for (path, decision) in plan {
        let _progress = ApplyProgress {
            progress: &progress,
            total: plan.len(),
        };
        if !matches!(decision, PruneDecision::Remove { .. }) {
            continue;
        }
        let branch = branch_of.get(path.as_str()).copied().unwrap_or("");
        if !Path::new(path).is_dir() {
            out.skipped.push((path.clone(), "missing".to_string()));
            continue;
        }
        let provider_sandbox = !matches!(
            crate::provider_git::bound_offline(cfg, path),
            Ok(crate::provider_git::OfflineBinding::Unbound)
        );
        if provider_sandbox {
            out.skipped.push((
                path.clone(),
                "provider binding changed since planning".to_string(),
            ));
            continue;
        }
        match db.has_cleanup_dispatch(path) {
            Ok(true) => {
                out.skipped.push((
                    path.clone(),
                    "held by a live session or dispatch".to_string(),
                ));
                continue;
            }
            Ok(false) => {}
            Err(error) => {
                out.skipped.push((
                    path.clone(),
                    format!("could not recheck dispatch hold: {error:#}"),
                ));
                continue;
            }
        }
        let planned_tip = tips.get(path).cloned().flatten();
        let expected_head = format!("refs/heads/{branch}");
        let live_head =
            GitLoc::Local(Path::new(path).to_path_buf()).git_text(&["symbolic-ref", "-q", "HEAD"]);
        let live_root = GitLoc::Local(Path::new(path).to_path_buf())
            .git_text(&["rev-parse", "--show-toplevel"]);
        if !matches!(live_head.as_deref(), Ok(head) if head == expected_head)
            || live_root
                .as_ref()
                .ok()
                .and_then(|live| Path::new(live).canonicalize().ok())
                != Path::new(path).canonicalize().ok()
            || common_git_dir(Path::new(path)).ok() != common_git_dir(root).ok()
        {
            out.skipped.push((
                path.clone(),
                "checkout identity changed since planning".to_string(),
            ));
            continue;
        }
        let original_tip = match branch_tip(Path::new(path), branch) {
            Ok(tip) => tip,
            Err(error) => {
                out.skipped.push((
                    path.clone(),
                    format!("could not recheck branch tip: {error:#}"),
                ));
                continue;
            }
        };
        if planned_tip.is_none() || original_tip != planned_tip {
            out.skipped
                .push((path.clone(), "branch moved since planning".to_string()));
            continue;
        }
        let preserving_wip = wip_enabled && stale_wip.get(path).copied().unwrap_or(false);
        if preserving_wip {
            let expected_head = format!("refs/heads/{branch}");
            let live_head = GitLoc::Local(Path::new(path).to_path_buf()).git_text(&[
                "symbolic-ref",
                "-q",
                "HEAD",
            ]);
            let live_tip = branch_tip(Path::new(path), branch);
            let live_root = GitLoc::Local(Path::new(path).to_path_buf())
                .git_text(&["rev-parse", "--show-toplevel"]);
            if !matches!(live_head.as_deref(), Ok(head) if head == expected_head)
                || live_tip.as_ref().ok().and_then(Option::as_deref) != planned_tip.as_deref()
                || live_root
                    .as_ref()
                    .ok()
                    .and_then(|live| Path::new(live).canonicalize().ok())
                    != Path::new(path).canonicalize().ok()
                || common_git_dir(Path::new(path)).ok() != common_git_dir(root).ok()
            {
                out.skipped.push((
                    path.clone(),
                    "checkout identity or expected parent changed since planning".into(),
                ));
                continue;
            }
        }
        let mut fresh = match facts_for_with_contained(
            path,
            branch,
            target,
            root,
            provider_sandbox,
            cherry_enabled,
            contained_enabled,
            ignore_thegn_metadata,
        ) {
            Ok(fresh) => fresh,
            Err(error) => {
                if !Path::new(path).is_dir() {
                    out.skipped.push((path.clone(), "missing".to_string()));
                    continue;
                }
                out.skipped.push((
                    path.clone(),
                    format!("could not recheck Git facts: {error:#}"),
                ));
                continue;
            }
        };
        fresh.is_target_branch =
            fresh.is_target_branch || is_target_branch(root, branch, target_ref);
        if let Err(error) = add_live_holds(db, path, &mut fresh) {
            out.skipped.push((
                path.clone(),
                format!("could not recheck lane and queue holds: {error:#}"),
            ));
            continue;
        }
        fresh.merged_into_any = branch_tip(Path::new(path), branch)
            .ok()
            .flatten()
            .as_deref()
            .is_some_and(|tip| merged_into_any(Path::new(path), tip, merged_into_targets));
        fresh.is_target_branch |= protected_branches
            .iter()
            .any(|protected| branch_name(protected) == branch);
        if merged_into_only {
            fresh.ancestor_of_target = false;
            fresh.patch_equivalent = false;
            fresh.empty = false;
        }
        if preserving_wip {
            fresh.tree_clean = true;
        }
        let PruneDecision::Remove { .. } = wt_prune::decide(&fresh) else {
            let why = match wt_prune::decide(&fresh) {
                PruneDecision::Keep(wt_prune::KeepReason::Dirty) => fresh
                    .dirty_path
                    .as_deref()
                    .map(|path| format!("{} ({path})", wt_prune::KeepReason::Dirty.describe()))
                    .unwrap_or_else(|| wt_prune::KeepReason::Dirty.describe().to_string()),
                PruneDecision::Keep(reason) => reason.describe().to_string(),
                PruneDecision::Remove { .. } => "changed".to_string(),
            };
            out.skipped
                .push((path.clone(), format!("changed since planning: {why}")));
            continue;
        };
        if preserving_wip {
            let git = GitLoc::Local(Path::new(path).to_path_buf());
            // Refuse configured clean/process filters, which can execute programs
            // while staging. `.thegn/` untracked state is disposable; tracked
            // edits there are included by `add -u` above the explicit paths.
            let filter_probe = git_text_without_config_redirect(
                &git,
                &["config", "--get-regexp", r"^filter\..*\.(clean|process)$"],
            );
            let staged = match stage_after_verified_filter_absence(filter_probe, || {
                git_text_with_literal_pathspecs_disabled(
                    &git,
                    &["-c", "core.hooksPath=/dev/null", "add", "-u"],
                )
                // One pathspec-driven add instead of re-feeding `ls-files`
                // lines: those are C-quoted for unusual names and would not
                // match. Ignored files stay out; `.thegn/` stays out.
                .and_then(|_| {
                    git_text_with_literal_pathspecs_disabled(
                        &git,
                        &[
                            "-c",
                            "core.hooksPath=/dev/null",
                            "add",
                            "-A",
                            "--",
                            ".",
                            ":(exclude).thegn",
                        ],
                    )
                })
                .and_then(|_| {
                    git_text_with_literal_pathspecs_disabled(
                        &git,
                        &[
                            "-c",
                            "core.hooksPath=/dev/null",
                            "commit",
                            "-m",
                            "wip: preserved before prune",
                        ],
                    )
                })
            }) {
                Ok(staged) => staged,
                Err(reason) => {
                    out.skipped.push((path.clone(), reason));
                    continue;
                }
            };
            if let Err(error) = staged {
                out.skipped.push((
                    path.clone(),
                    format!("could not preserve dirty changes as WIP: {error}"),
                ));
                continue;
            }
            let expected_head = format!("refs/heads/{branch}");
            let git = GitLoc::Local(Path::new(path).to_path_buf());
            let head = git.git_text(&["symbolic-ref", "-q", "HEAD"]);
            let new_tip = branch_tip(Path::new(path), branch);
            let head_tip = git.git_text(&["rev-parse", "--verify", "HEAD"]);
            let parent_line = new_tip
                .as_ref()
                .ok()
                .and_then(Option::as_deref)
                .and_then(|tip| {
                    git.git_text(&["rev-list", "--parents", "-n", "1", tip])
                        .ok()
                });
            let has_expected_parent = parent_line
                .as_deref()
                .is_some_and(|line| line.split_whitespace().nth(1) == planned_tip.as_deref());
            let status = read_status(&git);
            let gitlinks = git.git_text(&["ls-files", "--stage", "-z", "--"]);
            if !matches!(head.as_deref(), Ok(head) if head == expected_head)
                || new_tip.as_ref().ok().and_then(Option::as_deref) == planned_tip.as_deref()
                || head_tip.as_ref().ok().and_then(|tip| {
                    new_tip
                        .as_ref()
                        .ok()
                        .and_then(Option::as_deref)
                        .map(|new| tip == new)
                }) != Some(true)
                || !has_expected_parent
                || common_git_dir(Path::new(path)).ok() != common_git_dir(root).ok()
                || match (status, gitlinks) {
                    (Ok(status), Ok(gitlinks)) => {
                        !status_tree_is_clean(&status, &gitlinks, ignore_thegn_metadata)
                    }
                    _ => true,
                }
            {
                out.skipped.push((
                    path.clone(),
                    "checkout changed or residual user changes remain after WIP commit".into(),
                ));
                continue;
            }
        }
        let current_tip = match branch_tip(Path::new(path), branch) {
            Ok(tip) => tip,
            Err(error) => {
                if !Path::new(path).is_dir() {
                    out.skipped.push((path.clone(), "missing".to_string()));
                    continue;
                }
                out.skipped.push((
                    path.clone(),
                    format!("could not recheck branch tip: {error:#}"),
                ));
                continue;
            }
        };
        if planned_tip.is_none() || (!preserving_wip && current_tip != planned_tip) {
            out.skipped
                .push((path.clone(), "branch moved since planning".to_string()));
            continue;
        }
        let preserved_tip = if preserving_wip {
            current_tip.as_deref()
        } else {
            None
        };
        if preserving_wip && preserved_tip.is_none() {
            out.skipped.push((
                path.clone(),
                "branch tip unavailable after WIP commit".to_string(),
            ));
            continue;
        }
        match remove(path, delete_branch_enabled && !preserving_wip, preserved_tip) {
            Ok(()) => out.removed += 1,
            Err(_) if !Path::new(path).is_dir() => {
                out.skipped.push((path.clone(), "missing".to_string()));
            }
            Err(why) => out.failed.push((path.clone(), format!("{why:#}"))),
        }
    }
    out
}

struct ApplyProgress<'a> {
    progress: &'a std::cell::Cell<usize>,
    total: usize,
}

impl Drop for ApplyProgress<'_> {
    fn drop(&mut self) {
        let progress = self.progress.get() + 1;
        self.progress.set(progress);
        report_apply_progress(progress, self.total);
    }
}

fn report_apply_progress(progress: usize, total: usize) {
    if progress.is_multiple_of(25) || progress == total {
        thegn_core::msg::info(&format!("Processed {progress}/{total} prune entries"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::issue::{AgentDispatchStatus, NewDispatch};

    #[test]
    fn gitlink_entries_keep_prune_cleanliness_unknown() {
        assert!(has_gitlink_entry("160000 abcdef0123456789\tmodules/lib\0"));
        assert!(!has_gitlink_entry("100644 abcdef0123456789\tREADME.md\0"));
        assert!(!status_tree_is_clean(
            "",
            "160000 abcdef0123456789 0\tmodules/lib\0",
            false
        ));
    }

    #[test]
    fn raw_status_read_keeps_local_git_safety_fences() {
        let args = guarded_raw_git_args(&[
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--ignore-submodules=dirty",
            "--untracked-files=all",
        ]);
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-c", "core.hooksPath=/dev/null"])
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-c", "core.fsmonitor=false"])
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-c", "submodule.recurse=false"])
        );
        assert!(args.contains(&"--ignore-submodules=dirty"));
        assert!(args.contains(&"--no-renames"));
    }

    #[test]
    fn malformed_raw_status_is_rejected_before_wip_planning() {
        let status = "?? .thegn/a\0?? .thegn/b";
        let mut staging_attempted = false;
        let gathered = gather_candidate(Path::new("."), || {
            validate_status_output(status)?;
            staging_attempted = true;
            Ok(())
        });
        assert!(gathered.is_err());
        assert!(
            !staging_attempted,
            "malformed status reached stale-WIP staging"
        );
    }

    #[test]
    fn prune_plan_names_whitespace_and_staged_rename_destination() {
        let repo = repo();
        let whitespace_name = " leading and trailing ";
        std::fs::write(repo.path().join(whitespace_name), "tracked\n").unwrap();
        std::fs::write(repo.path().join("before.txt"), "tracked\n").unwrap();
        git(repo.path(), &["add", "--", whitespace_name, "before.txt"]);
        git(repo.path(), &["commit", "-q", "-m", "tracked file"]);
        let candidate = merged_lane(repo.path(), "prune-check");
        let candidate_s = candidate.to_string_lossy().into_owned();

        let whitespace_path = candidate.join(whitespace_name);
        std::fs::write(&whitespace_path, "dirty\n").unwrap();
        let facts = facts_for_with_contained(
            &candidate_s,
            "tg/prune-check",
            "main",
            repo.path(),
            false,
            false,
            false,
            false,
        )
        .unwrap();
        assert_eq!(facts.dirty_path.as_deref(), Some(whitespace_name));
        assert_eq!(
            wt_prune::plan(vec![facts])[0].1,
            PruneDecision::Keep(wt_prune::KeepReason::Dirty)
        );

        std::fs::write(&whitespace_path, "tracked\n").unwrap();
        git(&candidate, &["mv", "before.txt", "after.txt"]);
        let facts = facts_for_with_contained(
            &candidate_s,
            "tg/prune-check",
            "main",
            repo.path(),
            false,
            false,
            false,
            false,
        )
        .unwrap();
        assert_eq!(facts.dirty_path.as_deref(), Some("after.txt"));
        assert_eq!(
            wt_prune::plan(vec![facts])[0].1,
            PruneDecision::Keep(wt_prune::KeepReason::Dirty)
        );
    }

    #[test]
    fn status_planning_does_not_run_worktree_clean_filters() {
        let _state = crate::testenv::IsolatedState::new();
        let repo = repo();
        let marker = repo.path().join("filter-ran");
        std::fs::write(repo.path().join(".gitattributes"), "*.txt filter=watch\n").unwrap();
        git(repo.path(), &["add", ".gitattributes"]);
        git(
            repo.path(),
            &[
                "config",
                "filter.watch.clean",
                &format!("sh -c 'touch {} ; cat'", marker.display()),
            ],
        );
        std::fs::write(repo.path().join("before.txt"), "same content\n").unwrap();
        git(repo.path(), &["add", "before.txt"]);
        git(repo.path(), &["commit", "-q", "-m", "filter fixture"]);
        let candidate = merged_lane(repo.path(), "filter-prune");
        let source = candidate.join("before.txt");
        let destination = candidate.join("after.txt");
        std::fs::rename(source, destination).unwrap();
        if marker.exists() {
            std::fs::remove_file(&marker).unwrap();
        }

        let status = read_status(&GitLoc::Local(candidate)).unwrap();

        assert!(
            !marker.exists(),
            "status planning invoked a configured clean filter"
        );
        assert!(wt_prune::status_is_well_formed(&status));
        assert!(status.contains(" D before.txt\0"));
        assert!(status.contains("?? after.txt\0"));
    }

    fn git(dir: &Path, args: &[&str]) {
        assert!(
            util::git_ok(
                dir,
                ["-c", "commit.gpgsign=false"]
                    .iter()
                    .chain(args)
                    .copied()
                    .collect::<Vec<_>>()
                    .as_slice()
            ),
            "git {args:?}"
        );
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let p = dir.path();
        git(p, &["init", "-q", "-b", "main"]);
        git(p, &["config", "user.email", "t@example.invalid"]);
        git(p, &["config", "user.name", "t"]);
        git(p, &["commit", "--allow-empty", "-q", "-m", "init"]);
        dir
    }

    #[test]
    fn branch_inventory_batches_tips_and_merged_classification() {
        let repo = repo();
        git(repo.path(), &["branch", "merged-copy", "main"]);
        git(repo.path(), &["switch", "-c", "unmerged-copy"]);
        git(
            repo.path(),
            &["commit", "--allow-empty", "-q", "-m", "unmerged"],
        );

        let (tips, merged) = branch_inventory(repo.path(), "main").unwrap();

        assert!(merged.contains_key("main"));
        assert!(merged.contains_key("merged-copy"));
        assert!(!merged.contains_key("unmerged-copy"));
        assert!(tips.contains_key("main"));
        assert!(tips.contains_key("merged-copy"));
        assert!(tips.contains_key("unmerged-copy"));
    }

    #[test]
    fn branch_tag_name_collision_keeps_exact_local_ref_membership() {
        let repo = repo();
        git(repo.path(), &["branch", "tg/lane", "main"]);
        git(repo.path(), &["tag", "tg/lane", "main"]);

        let (tips, merged) = branch_inventory(repo.path(), "main").unwrap();

        assert_eq!(
            tips.get("tg/lane").map(String::as_str),
            tips.get("main").map(String::as_str)
        );
        assert_eq!(merged.get("tg/lane"), tips.get("tg/lane"));
    }

    #[test]
    fn prune_worktree_inventory_is_limited_to_managed_checkouts_in_the_repo() {
        let repo = repo();
        let checkouts = tempfile::tempdir_in("/tmp").unwrap();
        let stem = repo.path().file_name().unwrap().to_string_lossy();
        let managed_root = checkouts.path().join(format!("{stem}-managed"));
        let managed = managed_root.join("worktree");
        let unmanaged = checkouts.path().join(format!("{stem}-unmanaged"));
        std::fs::create_dir_all(managed.parent().unwrap()).unwrap();
        git(
            repo.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "tg/managed",
                managed.to_str().unwrap(),
            ],
        );
        git(
            repo.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "unmanaged",
                unmanaged.to_str().unwrap(),
            ],
        );
        let cfg = Config {
            worktrees_dir: managed_root.to_string_lossy().into_owned(),
            branch_prefix: "tg/".into(),
            ..Config::default()
        };

        let db = Db::open_memory().unwrap();
        assert!(
            prune_worktrees(&cfg, &db, repo.path(), false)
                .unwrap()
                .is_empty()
        );
        let repo_path = repo
            .path()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        db.put_workspace(&repo_path, "repo", "repo").unwrap();
        let worktrees = prune_worktrees(&cfg, &db, repo.path(), false).unwrap();

        assert_eq!(worktrees.len(), 1);
        assert_eq!(
            worktrees[0].path,
            managed
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        );
        assert_eq!(worktrees[0].branch, "tg/managed");
    }

    #[test]
    fn metadata_cleanup_removes_only_the_worktree_local_thegn_directory() {
        let repo = repo();
        let metadata = repo.path().join(".thegn/state.json");
        std::fs::create_dir_all(metadata.parent().unwrap()).unwrap();
        std::fs::write(&metadata, "local handoff\n").unwrap();
        let status = read_status(&GitLoc::Local(repo.path().to_path_buf())).unwrap();
        assert!(wt_prune::only_thegn_dirt(&status, true));
        assert_eq!(wt_prune::status_dirty_path(&status, true), None);

        remove_thegn_metadata(repo.path().to_str().unwrap()).unwrap();

        assert!(!repo.path().join(".thegn").exists());
        assert!(util::git_ok(repo.path(), &["status", "--porcelain"]));
    }

    #[test]
    fn merged_into_any_checks_every_selected_base() {
        let repo = repo();
        git(repo.path(), &["switch", "-c", "topic"]);
        std::fs::write(repo.path().join("topic.txt"), "topic\n").unwrap();
        git(repo.path(), &["add", "topic.txt"]);
        git(repo.path(), &["commit", "-q", "-m", "topic"]);
        git(repo.path(), &["branch", "tg/polish"]);
        git(repo.path(), &["switch", "main"]);

        assert!(merged_into_any(
            repo.path(),
            "topic",
            &["main".to_string(), "tg/polish".to_string()]
        ));
        assert!(!merged_into_any(
            repo.path(),
            "topic",
            &["main".to_string()]
        ));
    }

    #[test]
    fn prune_branch_deletion_uses_git_merged_check() {
        let repo = repo();
        git(repo.path(), &["switch", "-c", "merged"]);
        std::fs::write(repo.path().join("merged.txt"), "merged\n").unwrap();
        git(repo.path(), &["add", "merged.txt"]);
        git(repo.path(), &["commit", "-q", "-m", "merged"]);
        git(repo.path(), &["switch", "main"]);
        git(repo.path(), &["merge", "--ff-only", "merged"]);
        thegn_core::worktree::delete_branch_if_merged(repo.path(), "merged").unwrap();
        assert!(!util::git_ok(
            repo.path(),
            &["show-ref", "--verify", "refs/heads/merged"]
        ));

        git(repo.path(), &["switch", "-c", "unmerged"]);
        std::fs::write(repo.path().join("unmerged.txt"), "unmerged\n").unwrap();
        git(repo.path(), &["add", "unmerged.txt"]);
        git(repo.path(), &["commit", "-q", "-m", "unmerged"]);
        git(repo.path(), &["switch", "main"]);
        assert!(thegn_core::worktree::delete_branch_if_merged(repo.path(), "unmerged").is_err());
        assert!(util::git_ok(
            repo.path(),
            &["show-ref", "--verify", "refs/heads/unmerged"]
        ));
    }

    #[test]
    fn prune_source_never_uses_force_branch_delete() {
        let source = include_str!("wt_prune.rs");
        let force_delete = format!("{}{}", "-", "D");
        assert!(!source.contains(&force_delete));
        let worktree_source = include_str!("../../../thegn-core/src/worktree.rs");
        let deletion = worktree_source
            .split("pub fn delete_branch_if_merged")
            .nth(1)
            .and_then(|body| body.split('}').next())
            .expect("merged-only deletion helper exists");
        assert!(deletion.contains("\"-d\""));
        assert!(!deletion.contains(&force_delete));
    }

    #[test]
    fn cherry_picked_branch_is_patch_equivalent() {
        let main = repo();
        git(main.path(), &["switch", "-c", "tg/cherry"]);
        std::fs::write(main.path().join("change"), "same patch\n").unwrap();
        git(main.path(), &["add", "change"]);
        git(main.path(), &["commit", "-q", "-m", "change"]);
        git(main.path(), &["switch", "main"]);
        // Diverge main first: cherry-picking onto the branch's own parent in the same
        // second would recreate the identical commit and classify as Empty.
        git(
            main.path(),
            &["commit", "--allow-empty", "-q", "-m", "main moves on"],
        );
        git(main.path(), &["cherry-pick", "tg/cherry"]);

        assert_eq!(
            classify_branch(main.path(), "tg/cherry", "main"),
            MergeClass::PatchEquivalent
        );
        let mut facts = facts_for(
            main.path().to_str().unwrap(),
            "tg/cherry",
            "main",
            main.path(),
            false,
            true,
        )
        .unwrap();
        facts.is_primary = false;
        assert!(matches!(
            wt_prune::decide(&facts),
            PruneDecision::Remove { .. }
        ));
    }

    #[test]
    fn contained_branch_is_recognized_by_its_merged_tree() {
        let main = repo();
        git(main.path(), &["switch", "-c", "tg/contained"]);
        std::fs::write(main.path().join("same-change"), "integrated\n").unwrap();
        git(main.path(), &["add", "same-change"]);
        git(main.path(), &["commit", "-q", "-m", "feature change"]);
        let feature_tip = GitLoc::Local(main.path().to_path_buf())
            .git_text(&["rev-parse", "tg/contained"])
            .unwrap();
        git(main.path(), &["switch", "main"]);
        git(main.path(), &["switch", "-c", "tg/polish"]);
        git(
            main.path(),
            &[
                "commit",
                "--allow-empty",
                "-q",
                "-m",
                "polish starts from a distinct parent",
            ],
        );
        git(main.path(), &["cherry-pick", &feature_tip]);
        git(main.path(), &["switch", "main"]);
        git(main.path(), &["merge", "--no-ff", "-q", "tg/polish"]);
        std::fs::write(main.path().join("same-change"), "target later edit\n").unwrap();
        git(main.path(), &["add", "same-change"]);
        git(
            main.path(),
            &["commit", "-q", "-m", "target diverges after integration"],
        );

        assert_eq!(
            util::git_is_ancestor(main.path(), "tg/contained", "main"),
            Some(false)
        );
        assert_eq!(
            classify_branch_with_contained(main.path(), "tg/contained", "main", true),
            MergeClass::Contained
        );
        assert_eq!(
            contained_by_ref(
                main.path(),
                &branch_tip(main.path(), "tg/contained").unwrap().unwrap(),
                "main"
            )
            .as_deref(),
            Some("tg/polish")
        );
    }

    #[test]
    fn squash_merged_multi_commit_branch_is_reported_as_unique() {
        let main = repo();
        git(main.path(), &["switch", "-c", "tg/squashed"]);
        std::fs::write(main.path().join("one"), "one\n").unwrap();
        git(main.path(), &["add", "one"]);
        git(main.path(), &["commit", "-q", "-m", "one"]);
        std::fs::write(main.path().join("two"), "two\n").unwrap();
        git(main.path(), &["add", "two"]);
        git(main.path(), &["commit", "-q", "-m", "two"]);
        git(main.path(), &["switch", "main"]);
        git(main.path(), &["merge", "--squash", "-q", "tg/squashed"]);
        git(main.path(), &["commit", "-q", "-m", "squash"]);

        assert_eq!(
            classify_branch(main.path(), "tg/squashed", "main"),
            MergeClass::Unique
        );
    }

    #[test]
    fn branch_at_target_is_classified_empty() {
        let main = repo();
        git(main.path(), &["branch", "tg/empty", "main"]);
        assert_eq!(
            classify_branch(main.path(), "tg/empty", "main"),
            MergeClass::Empty
        );
        let mut facts = facts_for(
            main.path().to_str().unwrap(),
            "tg/empty",
            "main",
            main.path(),
            false,
            true,
        )
        .unwrap();
        facts.is_primary = false;
        facts.is_target_branch = false;
        assert!(matches!(
            wt_prune::decide(&facts),
            PruneDecision::Remove { .. }
        ));
    }

    #[test]
    fn production_plan_keeps_or_removes_equal_tip_by_cherry_option() {
        let main = repo();
        git(main.path(), &["branch", "tg/empty", "main"]);
        let target = resolve_commit(main.path(), "main").unwrap();
        let tip = branch_tip(main.path(), "tg/empty").unwrap();
        for (cherry, expected_remove) in [(false, false), (true, true)] {
            let mut facts = facts_for_tips(
                main.path().to_str().unwrap(),
                "tg/empty",
                &target,
                main.path(),
                false,
                cherry,
                false,
                false,
                MergeClass::Empty,
                tip.clone(),
                &target,
                false,
                true,
            )
            .unwrap();
            facts.is_primary = false;
            facts.is_target_branch = false;
            assert_eq!(
                matches!(
                    wt_prune::plan(vec![facts]).first(),
                    Some((_, PruneDecision::Remove { .. }))
                ),
                expected_remove,
                "cherry={cherry}"
            );
        }
    }

    #[test]
    fn branch_without_merge_base_is_unknown() {
        let main = repo();
        git(main.path(), &["checkout", "--orphan", "tg/disconnected"]);
        git(
            main.path(),
            &["commit", "--allow-empty", "-q", "-m", "root"],
        );
        git(main.path(), &["checkout", "-q", "main"]);
        assert_eq!(
            classify_branch(main.path(), "tg/disconnected", "main"),
            MergeClass::Unknown
        );
    }

    #[test]
    fn merged_clean_worktree_is_removable_and_unmerged_is_not() {
        let main = repo();
        let wt = main.path().join("wt-merged");
        git(
            main.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "tg/merged",
                wt.to_str().unwrap(),
            ],
        );
        git(&wt, &["commit", "--allow-empty", "-q", "-m", "work"]);
        git(
            main.path(),
            &["merge", "--no-ff", "-q", "-m", "merge", "tg/merged"],
        );
        let f = facts_for(
            wt.to_str().unwrap(),
            "tg/merged",
            "main",
            main.path(),
            false,
            false,
        )
        .unwrap();
        assert!(f.ancestor_of_target && f.tree_clean && !f.is_primary && !f.is_target_branch);
        assert!(matches!(
            wt_prune::decide(&f),
            PruneDecision::Remove {
                delete_branch: false
            }
        ));

        git(&wt, &["commit", "--allow-empty", "-q", "-m", "ahead"]);
        let f = facts_for(
            wt.to_str().unwrap(),
            "tg/merged",
            "main",
            main.path(),
            false,
            false,
        )
        .unwrap();
        assert!(!f.ancestor_of_target);
    }

    #[test]
    fn untracked_file_marks_the_tree_dirty_and_primary_is_flagged() {
        let main = repo();
        std::fs::write(main.path().join("stray"), "x").unwrap();
        let f = facts_for(
            main.path().to_str().unwrap(),
            "main",
            "main",
            main.path(),
            false,
            false,
        )
        .unwrap();
        assert!(!f.tree_clean && f.is_primary && f.is_target_branch);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test reaps the sleep child it parked inside the fixture repo"
    )]
    fn a_process_cwd_inside_the_worktree_is_reported() {
        // A child parked inside a private repository stands in for a shell left
        // open in the worktree. The ambient checkout is not used: a test host's
        // copy of the source may have no `.git` or no `main` ref.
        let main = repo();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .current_dir(main.path())
            .spawn()
            .unwrap();
        let f = facts_for(
            main.path().to_str().unwrap(),
            "",
            "main",
            Path::new("/nonexistent"),
            false,
            false,
        );
        child.kill().unwrap();
        child.wait().unwrap();
        let f = f.unwrap();
        if cfg!(target_os = "linux") {
            assert!(f.live_cwd_pids.contains(&child.id()));
        }
        assert!(f.branch.is_none());
    }

    #[test]
    fn unreadable_worktree_git_facts_return_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let branch_error = branch_tip(dir.path(), "main").unwrap_err();
        assert!(
            branch_error.to_string().contains("git rev-parse"),
            "{branch_error}"
        );
        let error = facts_for(
            dir.path().to_str().unwrap(),
            "main",
            "main",
            Path::new("/nonexistent"),
            false,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("git"), "{error}");
    }

    #[test]
    fn broken_worktree_is_skipped_and_later_worktree_is_gathered() {
        let broken = tempfile::tempdir().unwrap();
        let main = repo();
        let mut gathered = Vec::new();
        let mut skipped = Vec::new();

        for (path, branch) in [(broken.path(), "main"), (main.path(), "main")] {
            let result = gather_candidate(path, || {
                facts_for(
                    path.to_str().unwrap(),
                    branch,
                    "main",
                    main.path(),
                    false,
                    false,
                )
            });
            match result {
                Ok(facts) => gathered.push(facts.path),
                Err(reason) => skipped.push((path.to_string_lossy().into_owned(), reason)),
            }
        }

        assert_eq!(gathered, vec![main.path().to_string_lossy().into_owned()]);
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].0, broken.path().to_string_lossy());
        assert!(skipped[0].1.starts_with("broken: git "), "{}", skipped[0].1);
    }

    /// THE-3407: `run` resolves `--target origin/main` to a commit id, so a
    /// linked worktree on local `main` at the same tip read as `empty` and was
    /// removed by `--cherry --apply`. It must be kept as the target branch.
    #[test]
    fn local_branch_of_a_remote_target_is_kept_as_the_target_branch() {
        let main = repo();
        let root = main.path();
        git(root, &["switch", "-q", "-c", "tg/primary"]);
        // A configured remote: same-name matching splits the ref on remote names.
        git(root, &["remote", "add", "origin", root.to_str().unwrap()]);
        git(root, &["update-ref", "refs/remotes/origin/main", "main"]);
        let wt = root.join("wt-main");
        git(
            root,
            &["worktree", "add", "-q", wt.to_str().unwrap(), "main"],
        );
        let target = GitLoc::Local(root.to_path_buf())
            .git_text(&["rev-parse", "--verify", "origin/main^{commit}"])
            .unwrap();
        let target_ref = target_full_ref(root, "origin/main");
        assert_eq!(target_ref.as_deref(), Some("refs/remotes/origin/main"));

        let class = classify_branch_with_contained(&wt, "main", &target, false);
        let mut facts = facts_for_classified(
            wt.to_str().unwrap(),
            "main",
            &target,
            root,
            false,
            true,
            false,
            false,
            class,
        )
        .unwrap();
        // Comparing the branch name with the commit id never matches.
        assert!(!facts.is_target_branch);
        facts.is_target_branch |= is_target_branch(root, "main", target_ref.as_deref());
        assert_eq!(
            wt_prune::decide(&facts),
            PruneDecision::Keep(wt_prune::KeepReason::TargetBranch)
        );
    }

    #[test]
    fn target_branch_matches_upstream_and_local_ref_but_not_lanes() {
        let main = repo();
        let root = main.path();
        git(root, &["update-ref", "refs/remotes/origin/main", "main"]);
        git(
            root,
            &["remote", "add", "origin", "/nonexistent/origin.git"],
        );
        git(root, &["branch", "trunk", "main"]);
        git(root, &["config", "branch.trunk.remote", "origin"]);
        git(root, &["config", "branch.trunk.merge", "refs/heads/main"]);
        git(root, &["branch", "tg/lane", "main"]);
        git(root, &["branch", "tg/local-upstream", "main"]);
        git(root, &["config", "branch.tg/local-upstream.remote", "."]);
        git(
            root,
            &[
                "config",
                "branch.tg/local-upstream.merge",
                "refs/heads/main",
            ],
        );
        let remote = target_full_ref(root, "origin/main");
        let local = target_full_ref(root, "main");
        assert_eq!(local.as_deref(), Some("refs/heads/main"));

        assert!(is_target_branch(root, "trunk", remote.as_deref()));
        assert!(is_target_branch(root, "main", local.as_deref()));
        assert!(!is_target_branch(root, "tg/lane", remote.as_deref()));
        assert!(!is_target_branch(root, "tg/lane", local.as_deref()));
        assert!(!is_target_branch(
            root,
            "tg/local-upstream",
            local.as_deref()
        ));
        assert!(!is_target_branch(root, "trunk", local.as_deref()));
        let oid = GitLoc::Local(root.to_path_buf())
            .git_text(&["rev-parse", "main"])
            .unwrap();
        assert_eq!(target_full_ref(root, &oid), None);
    }

    #[test]
    fn remote_name_with_slash_matches_only_the_local_branch_suffix() {
        let main = repo();
        let root = main.path();
        git(
            root,
            &[
                "remote",
                "add",
                "team/upstream",
                "/nonexistent/team-upstream.git",
            ],
        );
        git(
            root,
            &["update-ref", "refs/remotes/team/upstream/main", "main"],
        );
        git(root, &["branch", "upstream/main", "main"]);
        let target = target_full_ref(root, "team/upstream/main");

        assert_eq!(target.as_deref(), Some("refs/remotes/team/upstream/main"));
        assert!(is_target_branch(root, "main", target.as_deref()));
        assert!(!is_target_branch(root, "upstream/main", target.as_deref()));
    }

    #[test]
    fn upstream_added_after_planning_keeps_target_branch_during_apply() {
        let _state = crate::testenv::IsolatedState::new();
        let main = repo();
        let wt = merged_lane(main.path(), "upstream-late");
        git(
            main.path(),
            &["remote", "add", "origin", "/nonexistent/origin.git"],
        );
        git(
            main.path(),
            &["update-ref", "refs/remotes/origin/main", "main"],
        );
        let target_ref = target_full_ref(main.path(), "origin/main");
        let (plan, tips, branch) = one(main.path(), &wt, "upstream-late");
        assert!(matches!(plan[0].1, PruneDecision::Remove { .. }));
        git(
            main.path(),
            &["config", "branch.tg/upstream-late.remote", "origin"],
        );
        git(
            main.path(),
            &["config", "branch.tg/upstream-late.merge", "refs/heads/main"],
        );

        let path = wt.to_string_lossy().into_owned();
        let branch_of = HashMap::from([(path.as_str(), branch.as_str())]);
        let mut called = false;
        let out = apply_plan_with_options(
            &plan,
            &tips,
            &branch_of,
            &Config::default(),
            "origin/main",
            target_ref.as_deref(),
            main.path(),
            &Db::open_memory().unwrap(),
            ApplyOptions {
                cherry_enabled: true,
                contained_enabled: false,
                ignore_thegn_metadata: false,
                wip_enabled: false,
                stale_wip: &HashMap::new(),
                delete_branch_enabled: false,
                merged_into_only: false,
                merged_into_targets: &[],
                protected_branches: &[],
            },
            &mut |_, _, _| {
                called = true;
                Ok(())
            },
        );

        assert!(!called && out.removed == 0);
        assert_eq!(out.skipped.len(), 1);
        assert_eq!(
            out.skipped[0].1,
            "changed since planning: holds the target branch"
        );
        assert!(wt.is_dir());
    }

    #[test]
    fn run_keeps_managed_local_branch_of_remote_target() {
        let _state = crate::testenv::IsolatedState::new();
        let main = repo();
        let root = main.path();
        git(root, &["switch", "-q", "-c", "tg/primary"]);
        git(
            root,
            &["remote", "add", "origin", "/nonexistent/origin.git"],
        );
        git(root, &["update-ref", "refs/remotes/origin/main", "main"]);
        let wt = root.join(".worktrees/wt-main");
        std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
        git(
            root,
            &["worktree", "add", "-q", wt.to_str().unwrap(), "main"],
        );

        let db = Db::open().unwrap();
        let repo_path = root.to_string_lossy().into_owned();
        let wt_path = wt.to_string_lossy().into_owned();
        db.put_workspace(&repo_path, "repo", "repo").unwrap();
        db.put_worktree("repo/main", &repo_path, &wt_path, "main", None, None)
            .unwrap();
        let cfg = Config {
            worktrees_dir: root.join(".worktrees").to_string_lossy().into_owned(),
            ..Config::default()
        };

        run_at(
            &cfg,
            PruneArgs {
                merged: true,
                cherry: true,
                contained: false,
                missing: false,
                stale_days: None,
                wip: false,
                delete_branch: false,
                target: Some("origin/main".into()),
                apply: true,
                json: true,
                ignore_thegn_metadata: false,
                merged_into: None,
            },
            root.to_path_buf(),
        )
        .unwrap();

        assert!(wt.is_dir());
        let target = GitLoc::Local(root.to_path_buf())
            .git_text(&["rev-parse", "origin/main^{commit}"])
            .unwrap();
        let mut facts =
            facts_for(wt.to_str().unwrap(), "main", &target, root, false, true).unwrap();
        let target_ref = target_full_ref(root, "origin/main");
        facts.is_target_branch |= is_target_branch(root, "main", target_ref.as_deref());
        assert_eq!(
            wt_prune::decide(&facts),
            PruneDecision::Keep(wt_prune::KeepReason::TargetBranch)
        );
    }

    #[test]
    fn run_stale_wip_removes_worktree_and_keeps_wip_branch() {
        let _state = crate::testenv::IsolatedState::with_env_unset(
            &[
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_CONFIG_COUNT", "0"),
                ("GIT_LITERAL_PATHSPECS", "1"),
            ],
            &["GIT_CONFIG_PARAMETERS"],
        );
        let main = repo();
        let root = main.path();
        git(root, &["config", "commit.gpgsign", "false"]);
        let wt = root.join(".worktrees/wt-stale");
        std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
        git(
            root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "tg/stale",
                wt.to_str().unwrap(),
            ],
        );
        git(&wt, &["commit", "--allow-empty", "-q", "-m", "work"]);
        git(
            root,
            &["merge", "--no-ff", "-q", "-m", "merge", "tg/stale"],
        );
        std::fs::write(wt.join("user-change"), "preserve me\n").unwrap();

        let db = Db::open().unwrap();
        let repo_path = root.to_string_lossy().into_owned();
        let wt_path = wt.to_string_lossy().into_owned();
        db.put_workspace(&repo_path, "repo", "repo").unwrap();
        db.put_worktree("repo/stale", &repo_path, &wt_path, "tg/stale", None, None)
            .unwrap();
        let cfg = Config {
            worktrees_dir: root.join(".worktrees").to_string_lossy().into_owned(),
            ..Config::default()
        };

        run_at(
            &cfg,
            PruneArgs {
                merged: true,
                cherry: false,
                contained: false,
                missing: false,
                stale_days: Some(0),
                wip: true,
                delete_branch: false,
                target: Some("main".into()),
                apply: true,
                json: true,
                ignore_thegn_metadata: false,
                merged_into: None,
            },
            root.to_path_buf(),
        )
        .unwrap();

        assert!(!wt.exists());
        assert!(util::git_ok(
            root,
            &["show-ref", "--verify", "refs/heads/tg/stale"]
        ));
        assert_eq!(
            GitLoc::Local(root.to_path_buf())
                .git_text(&["show", "tg/stale:user-change"])
                .unwrap(),
            "preserve me"
        );
        assert_eq!(
            GitLoc::Local(root.to_path_buf())
                .git_text(&["log", "-1", "--format=%s", "tg/stale"])
                .unwrap(),
            "wip: preserved before prune"
        );
    }

    #[test]
    fn missing_target_ref_is_not_treated_as_a_matching_tip() {
        let main = repo();
        assert_eq!(branch_tip(main.path(), "no-such-branch").unwrap(), None);
        let error = facts_for(
            main.path().to_str().unwrap(),
            "main",
            "no-such-target",
            main.path(),
            false,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("no-such-target"), "{error}");
    }

    /// Merge `branch` into main with a merge commit so the lane tip differs
    /// from the target tip (an ff-merged tip would count as "no work").
    fn merged_lane(main: &Path, name: &str) -> std::path::PathBuf {
        let wt = main.join(format!("wt-{name}"));
        git(
            main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &format!("tg/{name}"),
                wt.to_str().unwrap(),
            ],
        );
        git(&wt, &["commit", "--allow-empty", "-q", "-m", "work"]);
        git(
            main,
            &[
                "merge",
                "--no-ff",
                "-q",
                "-m",
                "merge",
                &format!("tg/{name}"),
            ],
        );
        wt
    }

    type OneResult = (
        Vec<(String, PruneDecision)>,
        HashMap<String, Option<String>>,
        String,
    );

    fn one(main: &Path, wt: &Path, name: &str) -> OneResult {
        let path = wt.to_str().unwrap().to_string();
        let branch = format!("tg/{name}");
        let f = facts_for(&path, &branch, "main", main, false, false).unwrap();
        let tips = HashMap::from([(path.clone(), branch_tip(wt, &branch).unwrap())]);
        (wt_prune::plan(vec![f]), tips, branch)
    }

    #[test]
    fn fresh_branch_at_target_tip_is_kept() {
        let main = repo();
        let wt = main.path().join("wt-fresh");
        git(
            main.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "tg/fresh",
                wt.to_str().unwrap(),
            ],
        );
        let f = facts_for(
            wt.to_str().unwrap(),
            "tg/fresh",
            "main",
            main.path(),
            false,
            false,
        )
        .unwrap();
        assert!(f.tip_equals_target && f.ancestor_of_target);
        assert!(matches!(
            wt_prune::decide(&f),
            PruneDecision::Keep(wt_prune::KeepReason::NoWork)
        ));
    }

    #[test]
    fn prune_keeps_a_provider_bound_worktree() {
        let main = repo();
        let wt = merged_lane(main.path(), "provider-bound");
        let f = facts_for(
            wt.to_str().unwrap(),
            "tg/provider-bound",
            "main",
            main.path(),
            true,
            false,
        )
        .unwrap();
        assert_eq!(
            wt_prune::decide(&f),
            PruneDecision::Keep(wt_prune::KeepReason::ProviderSandbox)
        );
    }

    #[test]
    fn apply_removes_merged_lane_and_passes_delete_branch() {
        let _state = crate::testenv::IsolatedState::new();
        let main = repo();
        let wt = merged_lane(main.path(), "ok");
        let (plan, tips, branch) = one(main.path(), &wt, "ok");
        let branch_of = HashMap::from([(wt.to_str().unwrap(), branch.as_str())]);
        let mut seen = Vec::new();
        let out = apply_plan(
            &plan,
            &tips,
            &branch_of,
            &Config::default(),
            "main",
            main.path(),
            &Db::open_memory().unwrap(),
            false,
            &mut |p, d, _| {
                seen.push((p.to_string(), d));
                git(main.path(), &["worktree", "remove", "--force", p]);
                Ok(())
            },
        );
        assert_eq!(out.removed, 1);
        assert_eq!(seen, vec![(wt.to_str().unwrap().to_string(), false)]);
        assert!(!wt.exists());
        assert!(util::git_ok(
            main.path(),
            &["show-ref", "--verify", "refs/heads/tg/ok"]
        ));
    }

    #[test]
    fn keep_dispatch_is_rechecked_as_a_lane_pin_before_removal() {
        let _state = crate::testenv::IsolatedState::new();
        let main = repo();
        let wt = merged_lane(main.path(), "pinned");
        let (plan, tips, branch) = one(main.path(), &wt, "pinned");
        let branch_of = HashMap::from([(wt.to_str().unwrap(), branch.as_str())]);
        let db = Db::open_memory().unwrap();
        let id = db
            .put_agent_dispatch(NewDispatch::new(
                "linear:THE-1",
                wt.to_str().unwrap(),
                "fixture",
            ))
            .unwrap();
        db.set_dispatch_status_checked(
            id,
            AgentDispatchStatus::Queued,
            AgentDispatchStatus::Keep,
            None,
        )
        .unwrap();
        let mut called = false;
        let out = apply_plan(
            &plan,
            &tips,
            &branch_of,
            &Config::default(),
            "main",
            main.path(),
            &db,
            false,
            &mut |_, _, _| {
                called = true;
                Ok(())
            },
        );
        assert!(!called && out.removed == 0);
        assert_eq!(
            out.skipped,
            vec![(
                wt.to_string_lossy().into_owned(),
                "held by a live session or dispatch".to_string()
            )]
        );
    }

    #[test]
    fn lane_dirtied_between_plan_and_apply_is_kept() {
        let _state = crate::testenv::IsolatedState::new();
        let main = repo();
        let wt = merged_lane(main.path(), "dirty");
        let (plan, tips, branch) = one(main.path(), &wt, "dirty");
        assert!(matches!(plan[0].1, PruneDecision::Remove { .. }));
        std::fs::write(wt.join("late"), "work").unwrap();
        let branch_of = HashMap::from([(wt.to_str().unwrap(), branch.as_str())]);
        let mut called = false;
        let out = apply_plan(
            &plan,
            &tips,
            &branch_of,
            &Config::default(),
            "main",
            main.path(),
            &Db::open_memory().unwrap(),
            false,
            &mut |_, _, _| {
                called = true;
                Ok(())
            },
        );
        assert!(!called && out.removed == 0 && out.skipped.len() == 1);
    }

    #[test]
    fn stale_wip_is_committed_before_removal_and_branch_is_kept_by_default() {
        let _state = crate::testenv::IsolatedState::with_env_unset(
            &[
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_CONFIG_COUNT", "0"),
                ("GIT_LITERAL_PATHSPECS", "1"),
            ],
            &["GIT_CONFIG_PARAMETERS"],
        );
        let main = repo();
        git(main.path(), &["config", "commit.gpgsign", "false"]);
        let wt = merged_lane(main.path(), "stale-wip");
        std::fs::write(wt.join("user-change"), "preserve me\n").unwrap();
        std::fs::create_dir_all(wt.join(".thegn")).unwrap();
        std::fs::write(wt.join(".thegn/runtime.json"), "disposable\n").unwrap();
        let path = wt.to_string_lossy().into_owned();
        let branch = "tg/stale-wip";
        let tip = branch_tip(&wt, branch).unwrap();
        let mut facts = facts_for(&path, branch, "main", main.path(), false, false).unwrap();
        assert!(facts.dirty_path.is_some());
        facts.tree_clean = true;
        let plan = wt_prune::plan(vec![facts]);
        assert!(
            matches!(plan[0].1, PruneDecision::Remove { .. }),
            "planned: {plan:?}"
        );
        let tips = HashMap::from([(path.clone(), tip)]);
        let branch_of = HashMap::from([(path.as_str(), branch)]);
        let stale_wip = HashMap::from([(path.clone(), true)]);
        let mut deleted_branch = true;
        let mut seen_tip: Option<String> = None;
        let out = apply_plan_with_options(
            &plan,
            &tips,
            &branch_of,
            &Config::default(),
            "main",
            None,
            main.path(),
            &Db::open_memory().unwrap(),
            ApplyOptions {
                cherry_enabled: false,
                contained_enabled: false,
                // THE-2972 made ignoring untracked .thegn/ metadata opt-in.
                ignore_thegn_metadata: true,
                wip_enabled: true,
                stale_wip: &stale_wip,
                delete_branch_enabled: true,
                merged_into_only: false,
                merged_into_targets: &[],
                protected_branches: &[],
            },
            &mut |path, delete_branch, preserved_tip| {
                deleted_branch = delete_branch;
                seen_tip = preserved_tip.map(str::to_owned);
                git(main.path(), &["worktree", "remove", "--force", path]);
                Ok(())
            },
        );
        assert_eq!(
            seen_tip,
            branch_tip(main.path(), "tg/stale-wip").unwrap(),
            "remove must receive the post-WIP tip"
        );
        assert_eq!(
            out.removed, 1,
            "planned: {plan:?}; skipped: {:?}; failed: {:?}",
            out.skipped, out.failed
        );
        assert!(
            out.skipped.is_empty(),
            "planned: {plan:?}; skipped: {:?}; failed: {:?}",
            out.skipped,
            out.failed
        );
        assert!(
            out.failed.is_empty(),
            "planned: {plan:?}; skipped: {:?}; failed: {:?}",
            out.skipped,
            out.failed
        );
        assert!(!deleted_branch);
        assert!(!wt.exists());
        assert!(util::git_ok(
            main.path(),
            &["show-ref", "--verify", "refs/heads/tg/stale-wip"]
        ));
        assert_eq!(
            GitLoc::Local(main.path().to_path_buf())
                .git_text(&["show", "tg/stale-wip:user-change"])
                .unwrap(),
            "preserve me"
        );
        assert!(!util::git_ok(
            main.path(),
            &["cat-file", "-e", "tg/stale-wip:.thegn/runtime.json"]
        ));
    }

    #[test]
    fn wip_filter_probe_timeout_refuses_staging() {
        let mut staged = false;
        let error = stage_after_verified_filter_absence(
            Err(GitTextError::Failed(GitOutcome::Timeout)),
            || staged = true,
        )
        .unwrap_err();
        assert!(error.contains("could not verify Git filters"), "{error}");
        assert!(!staged);
    }

    #[test]
    fn stale_wip_preserves_untracked_files_with_quoted_names() {
        // `git ls-files` C-quotes non-ASCII names by default
        // (`"caf\303\251"`), so feeding its lines back to `git add` used to
        // fail and the stale worktree was never preserved or pruned.
        let _state = crate::testenv::IsolatedState::with_env_unset(
            &[
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_CONFIG_COUNT", "0"),
                ("GIT_LITERAL_PATHSPECS", "1"),
            ],
            &["GIT_CONFIG_PARAMETERS"],
        );
        let main = repo();
        git(main.path(), &["config", "commit.gpgsign", "false"]);
        let wt = merged_lane(main.path(), "stale-quoted");
        std::fs::write(wt.join("café notes"), "preserve me\n").unwrap();
        std::fs::create_dir_all(wt.join(".thegn")).unwrap();
        std::fs::write(wt.join(".thegn/runtime.json"), "disposable\n").unwrap();
        let path = wt.to_string_lossy().into_owned();
        let branch = "tg/stale-quoted";
        let tip = branch_tip(&wt, branch).unwrap();
        let mut facts = facts_for(&path, branch, "main", main.path(), false, false).unwrap();
        facts.tree_clean = true;
        let plan = wt_prune::plan(vec![facts]);
        let tips = HashMap::from([(path.clone(), tip)]);
        let branch_of = HashMap::from([(path.as_str(), branch)]);
        let stale_wip = HashMap::from([(path.clone(), true)]);
        let out = apply_plan_with_options(
            &plan,
            &tips,
            &branch_of,
            &Config::default(),
            "main",
            None,
            main.path(),
            &Db::open_memory().unwrap(),
            ApplyOptions {
                cherry_enabled: false,
                contained_enabled: false,
                // THE-2972 made ignoring untracked .thegn/ metadata opt-in.
                ignore_thegn_metadata: true,
                wip_enabled: true,
                stale_wip: &stale_wip,
                delete_branch_enabled: false,
                merged_into_only: false,
                merged_into_targets: &[],
                protected_branches: &[],
            },
            &mut |path, _, _| {
                git(main.path(), &["worktree", "remove", "--force", path]);
                Ok(())
            },
        );
        assert_eq!(
            out.removed, 1,
            "skipped: {:?}; failed: {:?}",
            out.skipped, out.failed
        );
        assert_eq!(
            GitLoc::Local(main.path().to_path_buf())
                .git_text(&["show", "tg/stale-quoted:café notes"])
                .unwrap(),
            "preserve me"
        );
        assert!(!util::git_ok(
            main.path(),
            &["cat-file", "-e", "tg/stale-quoted:.thegn/runtime.json"]
        ));
    }

    #[test]
    fn linked_worktree_on_the_target_branch_is_kept_even_with_cherry() {
        let main = repo();
        git(main.path(), &["switch", "-q", "-c", "side"]);
        let wt = main.path().join("wt-main");
        git(
            main.path(),
            &["worktree", "add", "-q", wt.to_str().unwrap(), "main"],
        );
        let target = GitLoc::Local(main.path().to_path_buf())
            .git_text(&["rev-parse", "main^{commit}"])
            .unwrap();
        let mut facts = facts_for(
            wt.to_str().unwrap(),
            "main",
            &target,
            main.path(),
            false,
            true,
        )
        .unwrap();
        facts.live_cwd_pids.clear();
        let target_ref = target_full_ref(main.path(), "main");
        facts.is_target_branch =
            target_branch_inventory(main.path(), target_ref.as_deref()).contains("main");
        assert_eq!(
            wt_prune::decide(&facts),
            PruneDecision::Keep(wt_prune::KeepReason::TargetBranch)
        );
        for alias in ["main", "heads/main"] {
            let target_ref = target_full_ref(main.path(), alias);
            assert_eq!(target_ref.as_deref(), Some("refs/heads/main"));
            assert!(is_target_branch(main.path(), "main", target_ref.as_deref()));
        }

        let same_tip = main.path().join("wt-same-tip");
        git(
            main.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "tg/same-tip",
                same_tip.to_str().unwrap(),
                "main",
            ],
        );
        let mut lane_facts = facts_for(
            same_tip.to_str().unwrap(),
            "tg/same-tip",
            &target,
            main.path(),
            false,
            true,
        )
        .unwrap();
        lane_facts.live_cwd_pids.clear();
        lane_facts.is_target_branch =
            target_branch_inventory(main.path(), target_ref.as_deref()).contains("tg/same-tip");
        // Branch deletion is the caller's `--delete-branch` opt-in; the policy
        // verdict never sets it (HUNT-core-113).
        assert_eq!(
            wt_prune::decide(&lane_facts),
            PruneDecision::Remove {
                delete_branch: false
            }
        );
    }

    #[test]
    fn lane_gaining_a_commit_between_plan_and_apply_is_kept() {
        let _state = crate::testenv::IsolatedState::new();
        let main = repo();
        let wt = merged_lane(main.path(), "moved");
        let (plan, tips, branch) = one(main.path(), &wt, "moved");
        git(&wt, &["commit", "--allow-empty", "-q", "-m", "late"]);
        let branch_of = HashMap::from([(wt.to_str().unwrap(), branch.as_str())]);
        let mut called = false;
        let out = apply_plan(
            &plan,
            &tips,
            &branch_of,
            &Config::default(),
            "main",
            main.path(),
            &Db::open_memory().unwrap(),
            false,
            &mut |_, _, _| {
                called = true;
                Ok(())
            },
        );
        assert!(!called && out.skipped.len() == 1);
    }

    #[test]
    fn switched_checkout_is_not_committed_or_removed() {
        let _state = crate::testenv::IsolatedState::new();
        let main = repo();
        let wt = merged_lane(main.path(), "switched");
        let (plan, tips, branch) = one(main.path(), &wt, "switched");
        git(&wt, &["switch", "-c", "tg/other-checkout"]);
        let branch_of = HashMap::from([(wt.to_str().unwrap(), branch.as_str())]);
        let mut called = false;
        let out = apply_plan(
            &plan,
            &tips,
            &branch_of,
            &Config::default(),
            "main",
            main.path(),
            &Db::open_memory().unwrap(),
            false,
            &mut |_, _, _| {
                called = true;
                Ok(())
            },
        );
        assert!(!called && out.removed == 0);
        assert!(out.skipped[0].1.contains("checkout identity changed"));
        assert_eq!(
            branch_tip(&wt, &branch).unwrap(),
            tips[wt.to_str().unwrap()]
        );
    }

    #[test]
    fn missing_worktree_is_skipped_with_a_stable_reason() {
        let _state = crate::testenv::IsolatedState::new();
        let missing = tempfile::tempdir().unwrap();
        let path = missing.path().join("removed-worktree");
        let path = path.to_string_lossy().into_owned();
        let plan = vec![(
            path.clone(),
            PruneDecision::Remove {
                delete_branch: true,
            },
        )];
        let tips = HashMap::from([(path.clone(), Some("planned-tip".to_string()))]);
        let branch = "tg/missing";
        let branch_of = HashMap::from([(path.as_str(), branch)]);
        let mut called = false;
        let out = apply_plan(
            &plan,
            &tips,
            &branch_of,
            &Config::default(),
            "main",
            Path::new("/nonexistent"),
            &Db::open_memory().unwrap(),
            false,
            &mut |_, _, _| {
                called = true;
                Ok(())
            },
        );
        assert!(!called);
        assert_eq!(out.skipped, vec![(path, "missing".to_string())]);
        assert!(out.failed.is_empty());
    }

    #[test]
    fn missing_local_row_is_removed_without_touching_its_branch() {
        let _state = crate::testenv::IsolatedState::new();
        let main = repo();
        git(main.path(), &["branch", "tg/lane"]);
        let db = Db::open_memory().unwrap();
        let repo_root = main.path().to_string_lossy().into_owned();
        db.put_workspace(&repo_root, "repo", "repo").unwrap();
        let parent = tempfile::tempdir().unwrap();
        let path = parent.path().join("removed-worktree");
        let path = path.to_string_lossy().into_owned();
        db.put_worktree("repo/lane", &repo_root, &path, "tg/lane", None, None)
            .unwrap();
        let row = db
            .worktrees()
            .unwrap()
            .into_iter()
            .find(|row| row.worktree == path)
            .unwrap();

        remove_missing_row(&db, &row, &Config::default()).unwrap();

        assert!(
            !db.worktrees()
                .unwrap()
                .iter()
                .any(|row| row.worktree == path)
        );
        assert!(!Path::new(&path).exists());
        assert!(util::git_ok(
            main.path(),
            &["show-ref", "--verify", "refs/heads/tg/lane"]
        ));
    }

    #[test]
    fn missing_row_cleanup_is_path_keyed_when_tab_names_are_shared() {
        let _state = crate::testenv::IsolatedState::new();
        let main = repo();
        let db = Db::open_memory().unwrap();
        let repo_root = main.path().to_string_lossy().into_owned();
        let parent = tempfile::tempdir().unwrap();
        let a = parent
            .path()
            .join("missing-a")
            .to_string_lossy()
            .into_owned();
        let b = parent
            .path()
            .join("missing-b")
            .to_string_lossy()
            .into_owned();
        db.put_worktree("repo/shared", &repo_root, &a, "tg/a", None, None)
            .unwrap();
        db.put_worktree("repo/shared", &repo_root, &b, "tg/b", None, None)
            .unwrap();
        let row = db.worktree_record(&a).unwrap().unwrap();

        remove_missing_row(&db, &row, &Config::default()).unwrap();

        assert!(db.worktree_record(&a).unwrap().is_none());
        assert!(db.worktree_record(&b).unwrap().is_some());
    }

    #[test]
    fn missing_row_rebound_after_planning_is_retained() {
        let main = repo();
        let db = Db::open_memory().unwrap();
        let repo_root = main.path().to_string_lossy().into_owned();
        let parent = tempfile::tempdir().unwrap();
        let path = parent
            .path()
            .join("missing-rebound")
            .to_string_lossy()
            .into_owned();
        db.put_worktree("repo/lane", &repo_root, &path, "tg/lane", None, None)
            .unwrap();
        let row = db.worktree_record(&path).unwrap().unwrap();
        let provider = GitLoc::provider_db_string(&["sprite".into(), "exec".into()], &path);
        db.set_worktree_location(&path, &provider).unwrap();

        assert!(remove_missing_row(&db, &row, &Config::default()).is_err());
        assert!(db.worktree_record(&path).unwrap().is_some());
    }

    #[test]
    fn missing_provider_row_is_skipped_without_sandbox_teardown() {
        let row = thegn_core::models::WorktreeRow {
            worktree: "/workspace/lane".into(),
            branch: "tg/lane".into(),
            agent: String::new(),
            created_at: 0,
            repo_root: "/repo".into(),
            tab_name: "repo/lane".into(),
            session_name: "repo".into(),
            location: GitLoc::provider_db_string(
                &["sprite".into(), "exec".into(), "--".into()],
                "/workspace/lane",
            ),
            position: 0,
            sandbox_backend: None,
            observed_backend: None,
            folder_id: None,
            env_name: None,
            sandbox_profile: None,
        };

        assert_eq!(
            missing_row_skip_reason(&Config::default(), &row),
            Some("provider or remote worktree; sandbox kept")
        );
    }

    #[test]
    fn prune_does_not_delete_branch_without_explicit_option() {
        let _state = crate::testenv::IsolatedState::new();
        let main = repo();
        let wt = merged_lane(main.path(), "keep-branch");
        let (plan, tips, branch) = one(main.path(), &wt, "keep-branch");
        let branch_of = HashMap::from([(wt.to_str().unwrap(), branch.as_str())]);
        let mut delete_branch = true;
        let out = apply_plan(
            &plan,
            &tips,
            &branch_of,
            &Config::default(),
            "main",
            main.path(),
            &Db::open_memory().unwrap(),
            false,
            &mut |_, delete, _| {
                delete_branch = delete;
                Ok(())
            },
        );

        assert_eq!(out.removed, 1);
        assert!(!delete_branch);
        assert!(util::git_ok(
            main.path(),
            &["show-ref", "--verify", "refs/heads/tg/keep-branch"]
        ));
    }

    #[test]
    fn worktree_removed_during_apply_is_skipped_as_missing() {
        let _state = crate::testenv::IsolatedState::new();
        let main = repo();
        let wt = merged_lane(main.path(), "removed-during-apply");
        let (plan, tips, branch) = one(main.path(), &wt, "removed-during-apply");
        let path = wt.to_str().unwrap().to_string();
        let branch_of = HashMap::from([(path.as_str(), branch.as_str())]);
        let out = apply_plan(
            &plan,
            &tips,
            &branch_of,
            &Config::default(),
            "main",
            main.path(),
            &Db::open_memory().unwrap(),
            false,
            &mut |path, _, _| {
                std::fs::remove_dir_all(path)?;
                anyhow::bail!("worktree disappeared")
            },
        );
        assert_eq!(out.skipped, vec![(path, "missing".to_string())]);
        assert!(out.failed.is_empty());
    }

    #[test]
    fn a_failed_removal_does_not_stop_the_rest_and_exits_nonzero() {
        let _state = crate::testenv::IsolatedState::new();
        let main = repo();
        let a = merged_lane(main.path(), "a");
        let b = merged_lane(main.path(), "b");
        let mut plan = Vec::new();
        let mut tips = HashMap::new();
        let mut names = Vec::new();
        for (wt, n) in [(&a, "a"), (&b, "b")] {
            let (p, t, br) = one(main.path(), wt, n);
            plan.extend(p);
            tips.extend(t);
            names.push((wt.to_str().unwrap().to_string(), br));
        }
        let branch_of: HashMap<&str, &str> = names
            .iter()
            .map(|(p, b)| (p.as_str(), b.as_str()))
            .collect();
        let first = a.to_str().unwrap().to_string();
        let out = apply_plan(
            &plan,
            &tips,
            &branch_of,
            &Config::default(),
            "main",
            main.path(),
            &Db::open_memory().unwrap(),
            false,
            &mut |p, _, _| {
                if p == first {
                    anyhow::bail!("boom")
                }
                Ok(())
            },
        );
        assert_eq!((out.removed, out.failed.len()), (1, 1));
        assert!(finish(&out.failed).is_err());
        assert!(finish(&[]).is_ok());
    }

    #[test]
    fn bare_prune_without_merged_is_refused() {
        let args = PruneArgs {
            merged: false,
            cherry: false,
            contained: false,
            missing: false,
            stale_days: None,
            wip: false,
            delete_branch: false,
            target: None,
            merged_into: None,
            ignore_thegn_metadata: false,
            apply: false,
            json: false,
        };
        let err = run(&Config::default(), args).unwrap_err().to_string();
        assert!(err.contains("--merged"), "{err}");
    }
}
