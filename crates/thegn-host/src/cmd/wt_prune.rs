//! `thegn wt prune` — native replacement for the `wt_cleanup.py` script:
//! remove eligible, clean, idle lane worktrees and optionally their
//! branches. The decision is `thegn_core::wt_prune`; this module gathers the
//! facts (in the CLI process only) and applies the verdicts through the same
//! worktree teardown used by `wt rm`.
//!
//! Limitations: the live-process check scans `/proc` on Linux and
//! `proc_listallpids` on macOS (elsewhere it sees nothing), and a worktree open
//! in a running instance is not detected.
//! Active dispatches, fleet lanes and merge-queue rows are checked. Facts are re-checked per worktree immediately before its
//! removal, and a branch whose tip moved since planning is left alone.

use anyhow::{Context, Result, anyhow};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash as _, Hasher as _};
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
    /// Emit NDJSON instead of the human summary: one line per worktree as soon
    /// as it is decided, then a summary line.
    #[arg(long)]
    pub json: bool,
}

const MAX_CHERRY_COMMITS: usize = 256;
const STATUS_STDOUT_CAP: usize = 8 * 1024 * 1024;

/// Read complete porcelain records without text trimming or output truncation.
pub(crate) fn read_status(git: &GitLoc) -> Result<String> {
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

struct ContainmentInventory {
    refs: Vec<ContainmentRef>,
    safe_merge_driver: bool,
}

/// A ref that may contain a candidate: the target, or a branch merged into it.
#[derive(Clone)]
struct ContainmentRef {
    name: String,
    commit: String,
    tree: String,
}

/// How many refs one `git merge-tree --stdin` process tests before the results
/// are looked at.
const CONTAINMENT_BATCH: usize = 64;

/// Read the target and every local branch merged into it, one entry per
/// commit, target first. `target_label` is how the target is reported.
fn containment_inventory(dir: &Path, target: &str, target_label: &str) -> ContainmentInventory {
    let merged = head_refs(dir, &[&format!("--merged={target}")]).unwrap_or_default();
    containment_inventory_from(dir, target, target_label, merged)
}

/// [`containment_inventory`] over branches already listed: the caller read the
/// local branches merged into `target`, so they are not listed again.
fn containment_inventory_from(
    dir: &Path,
    target: &str,
    target_label: &str,
    merged: Vec<ContainmentRef>,
) -> ContainmentInventory {
    let git = GitLoc::Local(dir.to_path_buf());
    let safe_merge_driver = git
        .git_text(&["config", "--get-regexp", r"^merge\..*\.driver$"])
        .is_err();
    let mut refs = Vec::new();
    let mut seen = HashSet::new();
    if let Ok(commit) = resolve_commit(dir, target)
        && let Ok(tree) =
            git.git_text(&["rev-parse", "--verify", "-q", &format!("{commit}^{{tree}}")])
    {
        seen.insert(commit.clone());
        refs.push(ContainmentRef {
            name: target_label.to_owned(),
            commit,
            tree,
        });
    }
    for head in merged {
        if seen.insert(head.commit.clone()) {
            refs.push(head);
        }
    }
    ContainmentInventory {
        refs,
        safe_merge_driver,
    }
}

/// Local branches with their commit and tree, in name order.
fn head_refs(dir: &Path, filter: &[&str]) -> Result<Vec<ContainmentRef>> {
    let mut args = vec![
        "for-each-ref",
        "--format=%(refname)%00%(objectname)%00%(tree)%00",
    ];
    args.extend_from_slice(filter);
    args.push("refs/heads");
    let output = GitLoc::Local(dir.to_path_buf()).git_text(&args)?;
    let mut fields = output.split('\0');
    let mut heads = Vec::new();
    while let (Some(name), Some(commit), Some(tree)) = (fields.next(), fields.next(), fields.next())
    {
        let name = name.trim_start_matches('\n');
        if let Some(name) = name.strip_prefix("refs/heads/")
            && !commit.is_empty()
            && !tree.is_empty()
        {
            heads.push(ContainmentRef {
                name: name.to_owned(),
                commit: commit.to_owned(),
                tree: tree.to_owned(),
            });
        }
    }
    Ok(heads)
}

/// Find a ref whose tree does not change when `branch_tip` is merged into it.
fn contained_by_refs<'a>(
    dir: &Path,
    branch_tip: &str,
    refs: impl Iterator<Item = &'a ContainmentRef>,
) -> Option<String> {
    let refs: Vec<&ContainmentRef> = refs.collect();
    for batch in refs.chunks(CONTAINMENT_BATCH) {
        let trees = merged_trees(dir, batch, branch_tip).unwrap_or_else(|| {
            batch
                .iter()
                .map(|candidate| merged_tree(dir, &candidate.commit, branch_tip))
                .collect()
        });
        for (candidate, tree) in batch.iter().zip(trees) {
            if tree.as_deref() == Some(candidate.tree.as_str()) {
                return Some(candidate.name.clone());
            }
        }
    }
    None
}

/// The tree of a clean merge of `branch_tip` into `commit`.
fn merged_tree(dir: &Path, commit: &str, branch_tip: &str) -> Option<String> {
    GitLoc::Local(dir.to_path_buf())
        .git_text(&["merge-tree", "--write-tree", commit, branch_tip])
        .ok()?
        .lines()
        .next()
        .map(str::to_owned)
}

/// [`merged_tree`] for several refs in one Git process. `None` when Git cannot
/// answer the whole batch (an older Git, or a pair without a merge base).
fn merged_trees(
    dir: &Path,
    refs: &[&ContainmentRef],
    branch_tip: &str,
) -> Option<Vec<Option<String>>> {
    let input: String = refs
        .iter()
        .map(|candidate| format!("{} {branch_tip}\n", candidate.commit))
        .collect();
    let output = git_with_input(
        dir,
        &[
            "merge-tree",
            "--write-tree",
            "--stdin",
            "--no-messages",
            "--name-only",
        ],
        &input,
    )?;
    parse_merged_trees(&String::from_utf8(output).ok()?, refs.len())
}

/// Parse `merge-tree --stdin --no-messages --name-only`: per merge a status
/// (`1` is clean), the tree, any conflicted names, then an empty field.
fn parse_merged_trees(output: &str, expected: usize) -> Option<Vec<Option<String>>> {
    let mut fields = output.strip_suffix('\0')?.split('\0');
    let mut trees = Vec::with_capacity(expected);
    while let Some(status) = fields.next() {
        let tree = fields.next()?;
        while !fields.next()?.is_empty() {}
        trees.push((status == "1").then(|| tree.to_owned()));
    }
    (trees.len() == expected).then_some(trees)
}

/// Run a guarded read-only Git batch command; `None` on any failure.
fn git_with_input(dir: &Path, args: &[&str], input: impl AsRef<[u8]>) -> Option<Vec<u8>> {
    let mut command = GitLoc::Local(dir.to_path_buf()).git_command(&guarded_raw_git_args(args));
    match thegn_core::git_run::run_command_with_input(
        &mut command,
        &GitPolicy::read(std::time::Duration::from_secs(60)),
        input.as_ref(),
        &std::sync::atomic::AtomicBool::new(false),
    ) {
        GitOutcome::Ok(bytes) => Some(bytes),
        GitOutcome::EmptyOk => Some(Vec::new()),
        _ => None,
    }
}

/// One rev-walk of the target and of every unmerged candidate, shared by all
/// worktrees so none has to walk the target again.
struct TargetWalk {
    /// Commits reachable from a candidate but not from the target.
    unique: HashMap<String, WalkedCommit>,
    /// Target commits that some candidate does not have.
    target: HashMap<String, Vec<String>>,
    /// Every target commit outside `target` is an ancestor of every candidate.
    target_is_bounded: bool,
    /// Git's patch ids of the non-merge commits in `target` (`""` for an empty
    /// diff); `None` when they could not be read.
    target_patches: Option<HashSet<String>>,
    /// `None` when the changed paths could not be read, or when Git may move a
    /// path into a renamed directory (so an untouched path proves nothing).
    target_paths: Option<TargetPaths>,
}

/// Hashed paths changed by the commits in [`TargetWalk::target`]. A collision
/// only sends a branch to the exact Git comparison.
struct TargetPaths {
    /// Every path some commit changed, conflict resolutions included, numbered
    /// for the bit sets of `reach`.
    index: HashMap<u64, usize>,
    /// For each walked target commit, the paths changed anywhere in its walked
    /// history, as a bit set over `index`. `None` when that would be too large.
    reach: Option<HashMap<String, Vec<u64>>>,
}

/// Most `u64` words the per-commit path sets may use together (128 MiB).
// mechanism: memory bound of one in-process computation
const MAX_REACH_WORDS: usize = 16 * 1024 * 1024;

/// How many commits one patch-id read covers, bounding the diff text in memory.
const PATCH_ID_BATCH: usize = 200;

/// Most target commits whose patches are read for the shared comparison.
// mechanism: work bound; past it a row falls back to its own comparison
const MAX_PATCH_WALK: usize = 20_000;

struct WalkedCommit {
    parents: Vec<String>,
    /// Sorted hashes of the changed paths; `None` for merges and unread commits.
    paths: Option<Vec<u64>>,
    /// Git's patch id (`""` for an empty diff); `None` for merges and unread
    /// commits.
    patch: Option<String>,
}

impl TargetWalk {
    /// `tips` are the candidate commits not merged into `target` (a commit id).
    fn read(dir: &Path, target: &str, tips: &[&str]) -> Option<Self> {
        let mut input: String = tips.iter().map(|tip| format!("{tip}\n")).collect();
        input.push_str(&format!("^{target}\n"));
        let unique = rev_list_parents(dir, &input)?;
        // Every parent outside the walk is reachable from the target.
        let forks: HashSet<&str> = unique
            .values()
            .flatten()
            .filter(|parent| !unique.contains_key(*parent))
            .map(String::as_str)
            .collect();
        let base = common_base(dir, forks);
        let exclude = base.as_ref().map(|base| format!("^{base}\n"));
        let input = format!("{target}\n{}", exclude.unwrap_or_default());
        let walked_target = rev_list_parents(dir, &input)?;
        let target_paths = if directory_renames_move_paths(dir) {
            None
        } else {
            changed_paths(dir, &walked_target).map(|paths| TargetPaths::new(&walked_target, &paths))
        };
        // Patch ids and changed paths of every candidate commit, read once.
        let mut unique_paths = changed_paths(dir, &unique).unwrap_or_default();
        let mut unique_patches = patch_ids(dir, &unique).unwrap_or_default();
        // Diffing a target walk with no common base, which is its whole
        // history, would cost more than the per-branch comparisons it replaces.
        let target_patches = (walked_target.len() <= MAX_PATCH_WALK)
            .then(|| patch_ids(dir, &walked_target))
            .flatten()
            .map(|ids| ids.into_values().collect::<HashSet<_>>());
        Some(Self {
            unique: unique
                .into_iter()
                .map(|(commit, parents)| {
                    let merge = parents.len() >= 2;
                    let paths = unique_paths.remove(&commit).filter(|_| !merge);
                    let patch = unique_patches.remove(&commit).filter(|_| !merge);
                    (
                        commit,
                        WalkedCommit {
                            parents,
                            paths,
                            patch,
                        },
                    )
                })
                .collect(),
            target: walked_target,
            target_is_bounded: base.is_some(),
            target_patches,
            target_paths,
        })
    }

    /// Classify an unmerged tip when the walk alone settles it. `None` leaves
    /// the exact patch comparison to [`classify_branch_from_tips`]: the walk
    /// proves a commit has no equivalent, never that it has one.
    fn classify(&self, tip: &str) -> Option<MergeClass> {
        let (commits, forks) = self.unique_history(tip, MAX_CHERRY_COMMITS)?;
        if commits.len() > MAX_CHERRY_COMMITS || forks.is_empty() {
            return Some(MergeClass::Unknown);
        }
        let target_patches = self.target_patches.as_ref()?;
        // `git cherry` matches commits by patch id, so a commit whose patch no
        // target commit has no equivalent there. Every candidate is answered
        // from the one patch-id set of the target: nothing here runs Git.
        commits
            .iter()
            .filter_map(|commit| self.unique.get(*commit)?.patch.as_ref())
            .any(|patch| !target_patches.contains(patch))
            .then_some(MergeClass::Unique)
    }

    /// Commits only `tip` has, stopping once there are more than `limit`, and
    /// the target commits they fork from.
    fn unique_history(&self, tip: &str, limit: usize) -> Option<(HashSet<&str>, Vec<&str>)> {
        let (tip, _) = self.unique.get_key_value(tip)?;
        let mut commits = HashSet::from([tip.as_str()]);
        let mut forks = Vec::new();
        let mut pending = vec![tip.as_str()];
        while let Some(commit) = pending.pop() {
            for parent in &self.unique.get(commit)?.parents {
                if !self.unique.contains_key(parent) {
                    forks.push(parent.as_str());
                } else if commits.insert(parent) {
                    pending.push(parent);
                }
            }
            if commits.len() > limit {
                break;
            }
        }
        Some((commits, forks))
    }

    /// Target commits in the walk that `tip` already has.
    fn target_history(&self, tip: &str) -> Option<HashSet<&str>> {
        let (_, mut pending) = self.unique_history(tip, usize::MAX)?;
        let mut seen = HashSet::new();
        while let Some(commit) = pending.pop() {
            if let Some((commit, parents)) = self.target.get_key_value(commit)
                && seen.insert(commit.as_str())
            {
                pending.extend(parents.iter().map(String::as_str));
            }
        }
        Some(seen)
    }

    /// Hashes of the paths `tip` surely changes: each was changed exactly once
    /// in its merge-free history, so it differs from the fork point (one
    /// changed twice may have been reverted). `None` when that is not known.
    fn surely_changed(&self, tip: &str) -> Option<Vec<u64>> {
        let (commits, _) = self.unique_history(tip, MAX_CHERRY_COMMITS)?;
        if commits.len() > MAX_CHERRY_COMMITS {
            return None;
        }
        let mut changes = HashMap::<u64, usize>::new();
        for commit in commits {
            for path in self.unique.get(commit)?.paths.as_ref()? {
                *changes.entry(*path).or_default() += 1;
            }
        }
        Some(
            changes
                .into_iter()
                .filter(|(_, count)| *count == 1)
                .map(|(path, _)| path)
                .collect(),
        )
    }

    /// The refs that can still contain `tip`; `None` when none can.
    ///
    /// Merging `tip` into a ref only leaves the ref's tree unchanged when the
    /// ref already has `tip`'s changes. A path `tip` surely changes that the
    /// ref never changed since their merge base is merged in as `tip`'s
    /// version, so such a ref is not a container. Every ref is on the target's
    /// history, so what each one changed is known from the one shared walk, and
    /// a path no target commit touched rules out every ref. Anything the walk
    /// cannot show stays in the list for the exact merge.
    fn refs_that_may_contain<'a>(
        &self,
        tip: &str,
        refs: Vec<&'a ContainmentRef>,
    ) -> Option<Vec<&'a ContainmentRef>> {
        let Some(target_paths) = &self.target_paths else {
            return Some(refs);
        };
        let Some(changed) = self.surely_changed(tip) else {
            return Some(refs);
        };
        let mut bits = Vec::with_capacity(changed.len());
        for hash in changed {
            bits.push(*target_paths.index.get(&hash)?);
        }
        let Some(reach) = &target_paths.reach else {
            return Some(refs);
        };
        Some(
            refs.into_iter()
                .filter(|candidate| {
                    reach.get(&candidate.commit).is_none_or(|set| {
                        bits.iter()
                            .all(|bit| ((set[bit / 64] >> (bit % 64)) & 1) == 1)
                    })
                })
                .collect(),
        )
    }

    /// [`contained_by_refs`] for an unmerged tip. Merging `tip` into one of its
    /// own ancestors yields `tip`'s tree, so those refs need no Git merge.
    fn containing_ref(
        &self,
        dir: &Path,
        tip: &str,
        tip_tree: &str,
        refs: &[ContainmentRef],
    ) -> Option<String> {
        if self
            .unique_history(tip, usize::MAX)
            .is_some_and(|(_, forks)| forks.is_empty())
        {
            // No history in common with the target, so Git refuses the merge.
            return None;
        }
        let history = self.target_history(tip).unwrap_or_default();
        let known = self.unique.contains_key(tip);
        let (ancestors, others): (Vec<_>, Vec<_>) = refs.iter().partition(|candidate| {
            known
                && if self.target.contains_key(&candidate.commit) {
                    history.contains(candidate.commit.as_str())
                } else {
                    self.target_is_bounded
                }
        });
        ancestors
            .iter()
            .find(|candidate| candidate.tree == tip_tree)
            .map(|candidate| candidate.name.clone())
            .or_else(|| {
                let others = self.refs_that_may_contain(tip, others)?;
                contained_by_refs(dir, tip, others.into_iter())
            })
    }
}

/// `git rev-list --parents` over revisions given one per line.
fn rev_list_parents(dir: &Path, revisions: &str) -> Option<HashMap<String, Vec<String>>> {
    let output = git_with_input(dir, &["rev-list", "--parents", "--stdin"], revisions)?;
    let output = String::from_utf8(output).ok()?;
    Some(
        output
            .lines()
            .filter_map(|line| {
                let mut ids = line.split(' ').map(str::to_owned);
                Some((ids.next()?, ids.collect()))
            })
            .collect(),
    )
}

/// A common ancestor of all `commits`, if they have one.
fn common_base(dir: &Path, commits: HashSet<&str>) -> Option<String> {
    let git = GitLoc::Local(dir.to_path_buf());
    let commits: Vec<&str> = commits.into_iter().collect();
    let mut base: Option<String> = None;
    // Chunked so the argument list stays within every platform's limit.
    for chunk in commits.chunks(200) {
        let mut args = vec!["merge-base", "--octopus"];
        args.extend(base.as_deref());
        args.extend_from_slice(chunk);
        base = Some(git.git_text(&args).ok().filter(|base| !base.is_empty())?);
    }
    base
}

/// Sorted hashes of the paths each commit changed. For a merge these are only
/// the paths that differ from every parent.
fn changed_paths(
    dir: &Path,
    commits: &HashMap<String, Vec<String>>,
) -> Option<HashMap<String, Vec<u64>>> {
    let ids: Vec<&str> = commits.keys().map(String::as_str).collect();
    let mut sets = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(2000) {
        let input: String = chunk.iter().map(|id| format!("{id}\n")).collect();
        let output = git_with_input(
            dir,
            &[
                "diff-tree",
                "--stdin",
                "--root",
                "--always",
                "-r",
                "-c",
                "--no-renames",
                "--ignore-submodules=none",
                "--name-only",
                "-z",
            ],
            &input,
        )?;
        for (id, paths) in chunk.iter().zip(parse_changed_paths(&output, chunk)?) {
            sets.insert((*id).to_owned(), paths);
        }
    }
    Some(sets)
}

fn path_hash(path: &[u8]) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    path.hash(&mut hasher);
    hasher.finish()
}

/// Split `diff-tree --stdin -z --name-only` output into the sorted path hashes
/// of each commit in `ids`, in order. A commit's paths run up to the next
/// commit id, which a path could also be named, so output where any id turns up
/// other than once as its own header is refused (`None`): the caller then
/// classifies from exact Git reads.
fn parse_changed_paths(output: &[u8], ids: &[&str]) -> Option<Vec<Vec<u64>>> {
    let headers: HashSet<&[u8]> = ids.iter().map(|id| id.as_bytes()).collect();
    let fields: Vec<&[u8]> = output
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
        .collect();
    if fields
        .iter()
        .filter(|field| headers.contains(**field))
        .count()
        != ids.len()
    {
        return None;
    }
    let mut fields = fields.into_iter().peekable();
    let mut sets = Vec::with_capacity(ids.len());
    for id in ids {
        if fields.next()? != id.as_bytes() {
            return None;
        }
        let mut paths = Vec::new();
        while let Some(path) = fields.next_if(|field| !headers.contains(*field)) {
            paths.push(path_hash(path));
        }
        paths.sort_unstable();
        sets.push(paths);
    }
    fields.next().is_none().then_some(sets)
}

impl TargetPaths {
    /// The paths each of `walked` changed, with what its whole history changed.
    fn new(walked: &HashMap<String, Vec<String>>, paths: &HashMap<String, Vec<u64>>) -> Self {
        let mut index = HashMap::new();
        for hash in paths.values().flatten() {
            let next = index.len();
            index.entry(*hash).or_insert(next);
        }
        let words = index.len().div_ceil(64);
        let reach = (walked.len().saturating_mul(words) <= MAX_REACH_WORDS)
            .then(|| reach_sets(walked, paths, &index, words));
        Self { index, reach }
    }
}

/// For each commit of `walked`, the bit set of every path changed by it or an
/// ancestor in `walked`. Parents are filled before their children.
fn reach_sets(
    walked: &HashMap<String, Vec<String>>,
    paths: &HashMap<String, Vec<u64>>,
    index: &HashMap<u64, usize>,
    words: usize,
) -> HashMap<String, Vec<u64>> {
    let mut reach: HashMap<String, Vec<u64>> = HashMap::with_capacity(walked.len());
    for start in walked.keys() {
        let mut stack = vec![(start.as_str(), false)];
        while let Some((commit, expanded)) = stack.pop() {
            if reach.contains_key(commit) {
                continue;
            }
            let Some(parents) = walked.get(commit) else {
                continue;
            };
            if !expanded {
                stack.push((commit, true));
                stack.extend(
                    parents
                        .iter()
                        .filter(|parent| {
                            walked.contains_key(*parent) && !reach.contains_key(*parent)
                        })
                        .map(|parent| (parent.as_str(), false)),
                );
                continue;
            }
            let mut set = vec![0u64; words];
            for parent_set in parents.iter().filter_map(|parent| reach.get(parent)) {
                for (word, bits) in set.iter_mut().zip(parent_set) {
                    *word |= bits;
                }
            }
            for bit in paths
                .get(commit)
                .into_iter()
                .flatten()
                .filter_map(|hash| index.get(hash))
            {
                set[bit / 64] |= 1 << (bit % 64);
            }
            reach.insert(commit.to_owned(), set);
        }
    }
    reach
}

/// Git's patch id of each non-merge commit in `commits`, as `git cherry`
/// compares them (`""` for a commit with an empty diff). `None` when Git
/// cannot read them all.
fn patch_ids(
    dir: &Path,
    commits: &HashMap<String, Vec<String>>,
) -> Option<HashMap<String, String>> {
    let ids: Vec<&str> = commits
        .iter()
        .filter(|(_, parents)| parents.len() < 2)
        .map(|(commit, _)| commit.as_str())
        .collect();
    let mut patches = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(PATCH_ID_BATCH) {
        let input: String = chunk.iter().map(|id| format!("{id}\n")).collect();
        let diffs = git_with_input(
            dir,
            &[
                "log",
                "--no-walk=unsorted",
                "--stdin",
                "--root",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "-U3",
                "-p",
                "--format=commit %H",
            ],
            &input,
        )?;
        let listed = String::from_utf8(git_with_input(dir, &["patch-id"], &diffs)?).ok()?;
        let mut found = HashMap::new();
        for line in listed.lines() {
            let (patch, commit) = line.split_once(' ')?;
            found.insert(commit, patch);
        }
        for id in chunk {
            patches.insert(
                (*id).to_owned(),
                found
                    .get(id)
                    .map_or_else(String::new, |patch| (*patch).to_owned()),
            );
        }
    }
    Some(patches)
}

/// Whether `merge.directoryRenames` lets Git move a path a branch adds into a
/// directory the target renamed. The target never touched that path, so the
/// untouched-path proofs in [`TargetWalk`] do not hold then.
fn directory_renames_move_paths(dir: &Path) -> bool {
    GitLoc::Local(dir.to_path_buf())
        .git_text(&["config", "--get", "merge.directoryRenames"])
        .is_ok_and(|value| {
            !matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "false" | "no" | "off" | "0" | "conflict"
            )
        })
}

#[cfg(test)]
fn contained_by_ref(dir: &Path, branch_tip: &str, target: &str) -> Option<String> {
    let inventory = containment_inventory(dir, target, target);
    contained_by_refs(dir, branch_tip, inventory.refs.iter())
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
        let inventory = containment_inventory(dir, target_tip, target_tip);
        inventory.safe_merge_driver
            && contained_by_refs(dir, candidate_tip, inventory.refs.iter()).is_some()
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
        &crate::platform::proc::CwdSnapshot::capture(),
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
    cwds: &crate::platform::proc::CwdSnapshot,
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
        live_cwd_pids: cwds.pids_under(dir),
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
        if path.as_str() == root_s
            || !(is_managed(&path, &branch)
                || super::list::is_ours(root, &path)
                || thegn_core::worktree_owner::refusal(root, Path::new(&path)).is_some())
        {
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
            && (missing_row_skip_reason(cfg, db, &row).is_none()
                || thegn_core::worktree_owner::refusal(root, Path::new(&row.worktree)).is_some())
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

/// Most worktrees inspected at once. Each inspection is mostly Git processes,
/// so more workers than this contend for disk rather than finish sooner.
// mechanism: disk contention bound of a one-shot scan
const MAX_INSPECT_WORKERS: usize = 16;

fn inspect_workers(worktrees: usize) -> usize {
    workers_for(
        std::thread::available_parallelism().map_or(1, usize::from),
        worktrees,
    )
}

/// Progress goes to stderr every this many worktrees.
const PROGRESS_EVERY: usize = 25;

/// The stderr progress line after `done` of `total` worktrees, when one is due.
fn inspect_progress(done: usize, total: usize) -> Option<String> {
    (done.is_multiple_of(PROGRESS_EVERY) || done == total)
        .then(|| format!("Inspected {done}/{total} worktrees for prune"))
}

fn report_inspect_progress(done: usize, total: usize) {
    if let Some(line) = inspect_progress(done, total) {
        thegn_core::msg::info(&line);
    }
}

/// Inspections wait on Git, not the CPU, so even one CPU gets two workers: a
/// pool of one would let a single stalled worktree hold up every other result.
fn workers_for(cpus: usize, worktrees: usize) -> usize {
    cpus.clamp(2, MAX_INSPECT_WORKERS).min(worktrees)
}

/// How often the calling thread looks up from waiting for a result.
// mechanism: how promptly the caller notices a cancel
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/// Run `inspect` over `items` on one thread per element of `states`, handing
/// each result to `consume` on the calling thread as it completes. `poll` runs
/// on the calling thread between results, at least every [`POLL_INTERVAL`].
fn inspect_in_parallel<T: Sync, S: Send, R: Send>(
    items: &[T],
    states: Vec<S>,
    inspect: impl Fn(&mut S, &T) -> R + Sync,
    mut consume: impl FnMut(usize, R),
    mut poll: impl FnMut(),
) {
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let (sender, results) = std::sync::mpsc::channel();
        for mut state in states {
            let (sender, next, inspect) = (sender.clone(), &next, &inspect);
            scope.spawn(move || {
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(item) = items.get(index) else {
                        break;
                    };
                    if sender.send((index, inspect(&mut state, item))).is_err() {
                        break;
                    }
                }
            });
        }
        drop(sender);
        loop {
            poll();
            match results.recv_timeout(POLL_INTERVAL) {
                Ok((index, result)) => consume(index, result),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });
}

/// What every worktree inspection shares; read once before the workers start.
struct InspectContext<'a> {
    cfg: &'a Config,
    args: &'a PruneArgs,
    root: &'a Path,
    target: &'a str,
    target_name: &'a str,
    target_branches: HashSet<String>,
    protected_branches: &'a [String],
    branch_tips: HashMap<String, String>,
    merged_branches: HashMap<String, String>,
    merged_into_branches: HashMap<String, String>,
    /// Set with `--contained`.
    containment: Option<ContainmentInventory>,
    /// Trees of the local branch tips, by commit; read with `--contained`.
    tip_trees: HashMap<String, String>,
    /// `None` when the shared walk failed: each branch is then compared alone.
    walk: Option<TargetWalk>,
    cwds: crate::platform::proc::CwdSnapshot,
    now: u64,
}

struct Inspected {
    tip: Option<String>,
    facts: PruneFacts,
    class: MergeClass,
    containing_ref: Option<String>,
    stale_wip: bool,
}

impl InspectContext<'_> {
    /// The ref containing `tip`, when `--contained` asks for one.
    fn containing_ref(&self, tip: &str, merged: bool) -> Option<String> {
        let inventory = self.containment.as_ref()?;
        if !inventory.safe_merge_driver {
            return None;
        }
        if merged {
            return Some(self.target_name.to_owned());
        }
        match (&self.walk, self.tip_trees.get(tip)) {
            (Some(walk), Some(tree)) => walk.containing_ref(self.root, tip, tree, &inventory.refs),
            _ => contained_by_refs(self.root, tip, inventory.refs.iter()),
        }
    }

    fn inspect(&self, db: &Db, worktree: &PruneWorktree) -> Result<Inspected> {
        let args = self.args;
        let tip = self.branch_tips.get(&worktree.branch).cloned();
        let provider_sandbox = !matches!(
            crate::provider_git::bound_offline_in(self.cfg, db, &worktree.path),
            Ok(crate::provider_git::OfflineBinding::Unbound)
        );
        let merged = tip
            .as_ref()
            .is_some_and(|tip| self.merged_branches.get(&worktree.branch) == Some(tip));
        let containing_ref = tip
            .as_deref()
            .and_then(|tip| self.containing_ref(tip, merged));
        let mut class = if containing_ref.is_some() {
            MergeClass::Contained
        } else if tip.as_deref() == Some(self.target) {
            MergeClass::Empty
        } else if merged {
            MergeClass::Ancestor
        } else {
            tip.as_deref().map_or(MergeClass::Unknown, |tip| {
                self.walk
                    .as_ref()
                    .and_then(|walk| walk.classify(tip))
                    .unwrap_or_else(|| {
                        classify_branch_from_tips(
                            Path::new(&worktree.path),
                            tip,
                            self.target,
                            false,
                            Some(false),
                        )
                    })
            })
        };
        let held_by_session = db.has_cleanup_dispatch(&worktree.path)?;
        let merged_into = tip
            .as_ref()
            .is_some_and(|tip| self.merged_into_branches.get(&worktree.branch) == Some(tip));
        let mut facts = facts_for_tips(
            &worktree.path,
            &worktree.branch,
            self.target,
            self.root,
            provider_sandbox,
            args.cherry,
            args.contained,
            args.ignore_thegn_metadata,
            class,
            tip.clone(),
            self.target,
            merged,
            merged
                || merged_into
                || (args.cherry
                    && matches!(class, MergeClass::PatchEquivalent | MergeClass::Empty))
                || (args.contained && class == MergeClass::Contained),
            &self.cwds,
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
        facts.is_target_branch |= self
            .protected_branches
            .iter()
            .any(|protected| branch_name(protected) == worktree.branch);
        if facts.merged_into_any {
            class = MergeClass::Ancestor;
        }
        add_live_holds(db, &worktree.path, &mut facts)?;
        facts.held_by_session = held_by_session;
        facts.is_target_branch =
            facts.is_target_branch || self.target_branches.contains(&worktree.branch);
        let stale_wip = args.wip
            && args.stale_days.is_some_and(|days| {
                worktree.created_at > 0
                    && self.now.saturating_sub(worktree.created_at as u64)
                        >= days.saturating_mul(86_400)
            })
            && facts.dirty_path.is_some();
        if stale_wip {
            facts.tree_clean = true;
        }
        Ok(Inspected {
            tip,
            facts,
            class,
            containing_ref,
            stale_wip,
        })
    }
}

/// The `--json` output: one line per worktree, written as soon as its result
/// is final, then one summary line. A stream without a summary was cut short.
struct JsonStream {
    enabled: bool,
    written: HashSet<String>,
    /// Set when SIGINT or SIGTERM arrives (see [`exit_if_interrupted`]).
    interrupt: Option<&'static std::sync::atomic::AtomicBool>,
}

/// Exit status of a run stopped by SIGINT or SIGTERM, as a shell reports it.
const EXIT_INTERRUPTED: i32 = 130;

/// Stop here when SIGINT or SIGTERM arrived. Called only between records, so
/// every line already written is whole, and no summary line follows.
fn exit_if_interrupted(interrupt: Option<&'static std::sync::atomic::AtomicBool>) {
    if interrupt.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst)) {
        std::process::exit(EXIT_INTERRUPTED);
    }
}

impl JsonStream {
    /// Write a worktree's line, unless it already has one.
    fn worktree(&mut self, path: &str, mut row: serde_json::Value) -> Result<()> {
        exit_if_interrupted(self.interrupt);
        if self.enabled && self.written.insert(path.to_owned()) {
            row["type"] = "worktree".into();
            row["path"] = path.into();
            super::emit_json_record(&row)?;
        }
        Ok(())
    }

    fn kept(&mut self, path: &str, reason: &str) -> Result<()> {
        self.worktree(
            path,
            serde_json::json!({"action": "keep", "reason": reason}),
        )
    }

    fn missing_row(
        &mut self,
        path: &str,
        apply: bool,
        skipped: &[(String, String)],
        failed: &[(String, String)],
    ) -> Result<()> {
        self.worktree(
            path,
            serde_json::json!({
                "action": effective_action(path, apply, skipped, failed),
                "reason": row_action_reason(path, skipped, failed)
                    .unwrap_or("missing local worktree folder"),
                "delete_branch": false,
            }),
        )
    }
}

/// Write the line of a freshly inspected worktree. With `--apply`, a planned
/// removal is written once its outcome is known instead.
fn stream_inspected(
    stream: &mut JsonStream,
    args: &PruneArgs,
    path: &str,
    result: &std::result::Result<Inspected, String>,
) -> Result<()> {
    let result = match result {
        Ok(result) => result,
        Err(reason) => return stream.kept(path, reason),
    };
    match wt_prune::decide(&result.facts) {
        PruneDecision::Keep(reason) => stream.worktree(
            path,
            serde_json::json!({
                "action": "keep",
                "reason": reason.code(),
                "dirty_path": result.facts.dirty_path,
                "class": result.class.code(),
            }),
        ),
        PruneDecision::Remove { .. } if args.apply => Ok(()),
        PruneDecision::Remove { .. } => stream.worktree(
            path,
            removal_row(
                args,
                "remove",
                None,
                result.class,
                result.containing_ref.as_deref(),
                result.stale_wip,
                None,
                None,
            ),
        ),
    }
}

/// The `--json` fields of a worktree planned for removal.
#[allow(clippy::too_many_arguments)]
fn removal_row(
    args: &PruneArgs,
    action: &str,
    outcome: Option<&str>,
    class: MergeClass,
    containing_ref: Option<&str>,
    stale_wip: bool,
    branch_retained: Option<&str>,
    size_bytes: Option<u64>,
) -> serde_json::Value {
    let reason = match (outcome, containing_ref) {
        (Some(outcome), _) => outcome.to_owned(),
        (None, _) if stale_wip => "stale dirty worktree; preserve as WIP commit".to_owned(),
        (None, Some(reference)) => format!("contained by {reference}"),
        (None, None) => "merged".to_owned(),
    };
    serde_json::json!({
        "action": action,
        "delete_branch": args.delete_branch && !stale_wip,
        "branch_retained": branch_retained,
        "size_bytes": size_bytes,
        "class": class.code(),
        "reason": reason,
    })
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
    // A `--json` run is cut short at a record boundary, not mid-line.
    let interrupt_guard = args.json.then(crate::platform::InterruptGuard::install);
    let interrupt = interrupt_guard.as_ref().map(|guard| guard.flag());
    let mut stream = JsonStream {
        enabled: args.json,
        written: HashSet::new(),
        interrupt,
    };
    let mut present = Vec::new();
    let mut inspected = 0;
    for worktree in worktrees {
        if let Some(reason) = thegn_core::worktree_owner::refusal(&root, Path::new(&worktree.path))
        {
            inspected += 1;
            report_inspect_progress(inspected, candidate_count);
            stream.kept(&worktree.path, &reason)?;
            skipped.push((worktree.path, reason));
            continue;
        }
        if worktree.exists {
            present.push(worktree);
            continue;
        }
        inspected += 1;
        report_inspect_progress(inspected, candidate_count);
        if args.missing {
            if let Ok(Some(row)) = db.worktree_record(&worktree.path) {
                if let Some(reason) = missing_row_skip_reason(cfg, &db, &row) {
                    skipped.push((worktree.path, reason.to_string()));
                } else if confirmed_absent(Path::new(&worktree.path)) {
                    missing_rows.push(row);
                }
            }
        } else {
            stream.kept(&worktree.path, "missing")?;
            skipped.push((worktree.path, "missing".to_string()));
        }
    }
    if !args.missing {
        let unmerged: Vec<&str> = present
            .iter()
            .filter_map(|worktree| {
                let tip = branch_tips.get(&worktree.branch)?;
                (merged_branches.get(&worktree.branch) != Some(tip)).then_some(tip.as_str())
            })
            .collect();
        let walk = TargetWalk::read(&root, &target, &unmerged);
        // One listing of the local branches serves the containment refs (the
        // branches already known to be merged) and the tree of every tip.
        let heads = if args.contained {
            head_refs(&root, &[])?
        } else {
            Vec::new()
        };
        let containment = args.contained.then(|| {
            let merged = heads
                .iter()
                .filter(|head| merged_branches.get(&head.name) == Some(&head.commit))
                .cloned()
                .collect();
            containment_inventory_from(&root, &target, &target_name, merged)
        });
        let tip_trees: HashMap<String, String> = heads
            .into_iter()
            .map(|head| (head.commit, head.tree))
            .collect();
        let context = InspectContext {
            cfg,
            args: &args,
            root: &root,
            target: &target,
            target_name: &target_name,
            target_branches,
            protected_branches: &protected_branches,
            branch_tips,
            merged_branches,
            merged_into_branches,
            containment,
            tip_trees,
            walk,
            cwds: crate::platform::proc::CwdSnapshot::capture(),
            now,
        };
        // SQLite handles are not shared between threads: one per worker.
        let handles = (0..inspect_workers(present.len()))
            .map(|_| match Db::open_read_only_current()? {
                Some(db) => Ok(db),
                None => Db::open_memory(),
            })
            .collect::<Result<Vec<_>>>()?;
        let mut results = Vec::with_capacity(present.len());
        let mut written = Ok(());
        inspect_in_parallel(
            &present,
            handles,
            |db, worktree| {
                gather_candidate(Path::new(&worktree.path), || context.inspect(db, worktree))
            },
            |index, result| {
                inspected += 1;
                report_inspect_progress(inspected, candidate_count);
                if written.is_ok() {
                    written = stream_inspected(&mut stream, &args, &present[index].path, &result);
                }
                results.push((index, result));
            },
            || exit_if_interrupted(interrupt),
        );
        written?;
        results.sort_unstable_by_key(|(index, _)| *index);
        for ((_, result), worktree) in results.into_iter().zip(present) {
            match result {
                Ok(result) => {
                    classes.insert(worktree.path.clone(), result.class);
                    if let Some(reference) = result.containing_ref {
                        contained_refs.insert(worktree.path.clone(), reference);
                    }
                    if result.stale_wip {
                        stale_wip.insert(worktree.path.clone(), true);
                    }
                    branches.push((worktree.path, worktree.branch, result.tip));
                    facts.push(result.facts);
                }
                Err(reason) => skipped.push((worktree.path, reason)),
            }
        }
    }
    if args.missing {
        let rows = db.worktrees()?;
        let row_count = rows.len();
        for (index, row) in rows.into_iter().enumerate() {
            if (index + 1).is_multiple_of(PROGRESS_EVERY) || index + 1 == row_count {
                thegn_core::msg::info(&format!(
                    "Checked {}/{row_count} database rows for prune",
                    index + 1
                ));
            }
            if row.repo_root != root_s {
                continue;
            }
            if let Some(reason) = missing_row_skip_reason(cfg, &db, &row) {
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
    let retained_branches = RefCell::new(HashMap::<String, String>::new());
    let removed_sizes = RefCell::new(HashMap::<String, u64>::new());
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
        let mut remove = |path: &str, del: bool, preserved_tip: Option<&str>| -> Result<()> {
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
                    || branch_tip(dir, branch).map_err(|error| error.to_string())? != expected_tip
                {
                    return Err("checkout identity or branch tip changed before teardown".into());
                }
                if let Some(tip) = preserved_tip {
                    let parents = GitLoc::Local(dir.to_path_buf())
                        .git_text(&["rev-list", "--parents", "-n", "1", tip])
                        .map_err(|error| error.to_string())?;
                    let mut ids = parents.split_whitespace().skip(1);
                    if ids.next() != planned_tip.as_deref() || ids.next().is_some() {
                        return Err("WIP commit no longer sits on the planned branch tip".into());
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
                            thegn_core::util::git_is_ancestor(dir, tip, &target) == Some(true)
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
            removed_sizes
                .borrow_mut()
                .insert(path.to_string(), size_bytes);
            if del {
                let latest_protected_tips = protected_branches
                    .iter()
                    .map(|reference| resolve_commit(&root, reference))
                    .collect::<Result<Vec<_>>>();
                if latest_protected_tips.as_ref().ok() != Some(&protected_line_tips) {
                    retained_branches.borrow_mut().insert(
                        path.to_string(),
                        "protected branch tip moved or could not be resolved".into(),
                    );
                } else if !planned_tip.as_deref().is_some_and(|tip| {
                    protected_line_tips
                        .iter()
                        .any(|base| util::git_is_ancestor(&root, tip, base) == Some(true))
                }) {
                    retained_branches.borrow_mut().insert(
                        path.to_string(),
                        "branch tip is not contained in a protected comparison line".into(),
                    );
                } else if branch_tip(&root, branch).ok().flatten() != planned_tip {
                    retained_branches.borrow_mut().insert(
                        path.to_string(),
                        "branch tip moved after worktree removal".into(),
                    );
                } else if let Err(error) =
                    thegn_core::worktree::delete_branch_if_merged(&root, branch)
                {
                    retained_branches
                        .borrow_mut()
                        .insert(path.to_string(), error);
                }
            }
            Ok(())
        };
        // One entry at a time, so each removal is reported once it is settled.
        for (index, entry) in plan.iter().enumerate() {
            let out = apply_plan_with_options(
                std::slice::from_ref(entry),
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
                &mut remove,
            );
            removed += out.removed;
            let path = &entry.0;
            if matches!(entry.1, PruneDecision::Remove { .. }) {
                let row = removal_row(
                    &args,
                    effective_action(path, true, &out.skipped, &out.failed),
                    row_action_reason(path, &out.skipped, &out.failed),
                    classes.get(path).copied().unwrap_or(MergeClass::Unknown),
                    contained_refs.get(path).map(String::as_str),
                    stale_wip.contains_key(path),
                    retained_branches.borrow().get(path).map(String::as_str),
                    removed_sizes.borrow().get(path).copied(),
                );
                stream.worktree(path, row)?;
            }
            skipped.extend(out.skipped);
            failed.extend(out.failed);
            report_apply_progress(index + 1, apply_total);
        }
        for (index, row) in missing_rows.iter().enumerate() {
            match remove_missing_row(&db, row, cfg) {
                Ok(()) => removed += 1,
                Err(error) => failed.push((row.worktree.clone(), format!("{error:#}"))),
            }
            stream.missing_row(&row.worktree, true, &skipped, &failed)?;
            report_apply_progress(plan.len() + index + 1, apply_total);
        }
    } else {
        for row in &missing_rows {
            stream.missing_row(&row.worktree, false, &skipped, &failed)?;
        }
    }
    let retained_branches = retained_branches.into_inner();
    let removed_sizes = removed_sizes.into_inner();
    skipped.sort_by(|left, right| left.0.cmp(&right.0));
    skipped.dedup_by(|left, right| left.0 == right.0);
    let kept = kept + skipped.len();

    if args.json {
        // Every path not decided above, such as a kept `--missing` row.
        for (path, reason) in &skipped {
            stream.kept(path, reason)?;
        }
        // A stopped run never reports a summary, even when its work was done.
        exit_if_interrupted(interrupt);
        super::emit_json_record(&serde_json::json!({
            "type": "summary",
            "target": target,
            "applied": args.apply,
            "removed": removed,
            "kept": kept,
            "skipped": skipped.len(),
            "failed": failed.len(),
        }))?;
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
        missing_row_skip_reason(cfg, db, &current).is_none(),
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
    db: &Db,
    row: &thegn_core::models::WorktreeRow,
) -> Option<&'static str> {
    if GitLoc::from_db(&row.worktree, Some(&row.location)).is_remote() {
        return Some("provider or remote worktree; sandbox kept");
    }
    if !matches!(
        crate::provider_git::bound_offline_in(cfg, db, &row.worktree),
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

type RemoveWorktree<'a> = dyn FnMut(&str, bool, Option<&str>) -> Result<()> + 'a;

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
    remove: &mut RemoveWorktree<'_>,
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
    remove: &mut RemoveWorktree<'_>,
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
    for (path, decision) in plan {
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
        match remove(
            path,
            delete_branch_enabled && !preserving_wip,
            preserved_tip,
        ) {
            Ok(()) => out.removed += 1,
            Err(_) if !Path::new(path).is_dir() => {
                out.skipped.push((path.clone(), "missing".to_string()));
            }
            Err(why) => out.failed.push((path.clone(), format!("{why:#}"))),
        }
    }
    out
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

    fn commit_file(dir: &Path, name: &str, text: &str) {
        std::fs::write(dir.join(name), text).unwrap();
        git(dir, &["add", name]);
        git(dir, &["commit", "-q", "-m", name]);
    }

    /// The shared walk must agree with the per-branch Git comparison, and must
    /// never itself claim a branch is patch-equivalent.
    #[test]
    fn shared_target_walk_agrees_with_per_branch_comparison() {
        let repo = repo();
        let dir = repo.path();
        commit_file(dir, "shared", "base\n");
        let on_new_branch = |branch: &str| git(dir, &["switch", "-q", "-c", branch, "main"]);
        on_new_branch("new-file");
        commit_file(dir, "only-here", "x\n");
        on_new_branch("same-path-other-change");
        commit_file(dir, "shared", "lane\n");
        on_new_branch("picked");
        commit_file(dir, "picked-file", "picked\n");
        on_new_branch("squashed");
        commit_file(dir, "squash-a", "a\n");
        commit_file(dir, "squash-b", "b\n");
        on_new_branch("empty-commit");
        git(dir, &["commit", "--allow-empty", "-q", "-m", "nothing"]);
        git(dir, &["switch", "-q", "--orphan", "unrelated"]);
        // Same (empty) tree as `root`, a merged ref, but no shared history.
        git(dir, &["commit", "--allow-empty", "-q", "-m", "island"]);
        git(dir, &["branch", "root", "main~1"]);
        // The target goes on: an integration branch later superseded, the
        // picked commit, the squash, and an edit of the shared file.
        git(dir, &["switch", "-q", "main"]);
        git(dir, &["switch", "-q", "-c", "integration"]);
        git(dir, &["cherry-pick", "--allow-empty", "new-file"]);
        git(dir, &["commit", "--amend", "-q", "-m", "integrated"]);
        git(dir, &["switch", "-q", "main"]);
        git(dir, &["merge", "--no-ff", "-q", "integration"]);
        commit_file(dir, "only-here", "superseded\n");
        git(dir, &["cherry-pick", "picked"]);
        git(dir, &["merge", "--squash", "-q", "squashed"]);
        git(dir, &["commit", "-q", "-m", "squash"]);
        commit_file(dir, "shared", "target\n");
        // A lane whose history includes a merge of the target.
        git(dir, &["switch", "-q", "-c", "synced", "new-file"]);
        git(dir, &["merge", "-q", "-s", "ours", "-m", "sync", "main~1"]);

        let target = resolve_commit(dir, "main").unwrap();
        let expected = [
            ("new-file", None, MergeClass::PatchEquivalent, true),
            ("same-path-other-change", None, MergeClass::Unique, false),
            ("picked", None, MergeClass::PatchEquivalent, true),
            ("squashed", None, MergeClass::Unique, true),
            (
                "empty-commit",
                Some(MergeClass::Unique),
                MergeClass::Unique,
                true,
            ),
            (
                "unrelated",
                Some(MergeClass::Unknown),
                MergeClass::Unknown,
                false,
            ),
        ];
        let tips: Vec<String> = expected
            .iter()
            .map(|(branch, ..)| *branch)
            .chain(["synced"])
            .map(|branch| branch_tip(dir, branch).unwrap().unwrap())
            .collect();
        let tips: Vec<&str> = tips.iter().map(String::as_str).collect();
        let inventory = containment_inventory(dir, &target, "main");
        assert_eq!(inventory.refs[0].name, "main");
        let trees: HashMap<String, String> = head_refs(dir, &[])
            .unwrap()
            .into_iter()
            .map(|head| (head.commit, head.tree))
            .collect();
        // With and without the unrelated branch, which has no fork point.
        for skipped in [None, Some(5)] {
            let walked: Vec<&str> = tips
                .iter()
                .enumerate()
                .filter(|(index, _)| Some(*index) != skipped)
                .map(|(_, tip)| *tip)
                .collect();
            let walk = TargetWalk::read(dir, &target, &walked).unwrap();
            assert!(walk.target_is_bounded);
            for tip in &walked {
                let exact = classify_branch_from_tips(dir, tip, &target, false, Some(false));
                let quick = walk.classify(tip);
                assert_ne!(quick, Some(MergeClass::PatchEquivalent));
                assert!(quick.is_none_or(|quick| quick == exact), "{tip}: {quick:?}");
                let one_by_one = inventory
                    .refs
                    .iter()
                    .any(|r| merged_tree(dir, &r.commit, tip).as_ref() == Some(&r.tree));
                let shared = walk.containing_ref(dir, tip, &trees[*tip], &inventory.refs);
                assert_eq!(shared.is_some(), one_by_one, "{tip}: {shared:?}");
            }
            for (index, (branch, quick, exact, contained)) in expected.iter().enumerate() {
                if Some(index) == skipped {
                    continue;
                }
                let tip = tips[index];
                assert!(quick.is_none() || walk.classify(tip) == *quick, "{branch}");
                assert_eq!(classify_branch(dir, branch, &target), *exact, "{branch}");
                let shared = walk.containing_ref(dir, tip, &trees[tip], &inventory.refs);
                assert_eq!(shared.is_some(), *contained, "{branch}: {shared:?}");
            }
        }
    }

    #[test]
    fn batched_merge_trees_match_single_merges_and_survive_conflicts() {
        let repo = repo();
        let dir = repo.path();
        commit_file(dir, "f", "base\n");
        for branch in ["lane", "conflicting", "clean"] {
            git(dir, &["switch", "-q", "-c", branch, "main"]);
            commit_file(dir, if branch == "clean" { "g" } else { "f" }, branch);
        }
        let tip = branch_tip(dir, "lane").unwrap().unwrap();
        let heads = head_refs(dir, &[]).unwrap();
        let refs: Vec<&ContainmentRef> = heads.iter().collect();
        let batched = merged_trees(dir, &refs, &tip).expect("Git supports merge-tree --stdin");
        let single: Vec<_> = refs
            .iter()
            .map(|candidate| merged_tree(dir, &candidate.commit, &tip))
            .collect();
        assert_eq!(batched, single);
        assert_eq!(batched.iter().filter(|tree| tree.is_none()).count(), 1);
        assert_eq!(parse_merged_trees("1\0abc\0", 1), None);
        assert_eq!(parse_merged_trees("1\0abc\0\0", 2), None);
    }

    #[test]
    fn worktrees_are_inspected_concurrently_by_a_bounded_pool() {
        assert_eq!(inspect_workers(0), 0);
        assert_eq!(inspect_workers(1), 1);
        assert!((2..=MAX_INSPECT_WORKERS).contains(&inspect_workers(5000)));
        // A one-CPU quota still gets two workers, so one stalled worktree
        // cannot hold up the rest; never more workers than worktrees.
        assert_eq!(workers_for(1, 5000), 2);
        assert_eq!(workers_for(1, 2), 2);
        assert_eq!(workers_for(64, 5000), MAX_INSPECT_WORKERS);
        assert_eq!(workers_for(8, 3), 3);
        // Three workers each wait for the other two: this only returns if they
        // really run at the same time.
        let barrier = std::sync::Barrier::new(3);
        let items: Vec<usize> = (0..30).collect();
        let mut seen = Vec::new();
        inspect_in_parallel(
            &items,
            vec![0usize; 3],
            |handled, item| {
                if *handled == 0 {
                    barrier.wait();
                }
                *handled += 1;
                item * 2
            },
            |index, doubled| seen.push((index, doubled)),
            || {},
        );
        seen.sort_unstable();
        assert_eq!(seen, (0..30).map(|i| (i, i * 2)).collect::<Vec<_>>());
    }

    /// The calling thread keeps polling while every worker is stuck, so a
    /// signal is seen without waiting for a result.
    #[test]
    fn calling_thread_polls_while_workers_are_busy() {
        let release = std::sync::atomic::AtomicBool::new(false);
        let mut polls = 0usize;
        inspect_in_parallel(
            &[0usize],
            vec![0u8],
            |_state, _item| {
                while !release.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            },
            |_index, _result| {},
            || {
                polls += 1;
                if polls >= 3 {
                    release.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            },
        );
        assert!(polls >= 3);
    }

    #[test]
    fn progress_is_reported_every_twenty_five_and_at_the_end() {
        assert_eq!(inspect_progress(1, 60), None);
        assert_eq!(
            inspect_progress(25, 60).as_deref(),
            Some("Inspected 25/60 worktrees for prune")
        );
        assert!(inspect_progress(50, 60).is_some());
        assert_eq!(
            inspect_progress(60, 60).as_deref(),
            Some("Inspected 60/60 worktrees for prune")
        );
        assert!(inspect_progress(3, 3).is_some());
    }

    #[test]
    fn path_batches_with_a_file_named_like_a_commit_id_are_refused() {
        let ids = ["aaaa", "bbbb"];
        let sets = parse_changed_paths(b"aaaa\0x\0y\0bbbb\0z\0", &ids).unwrap();
        assert_eq!(
            sets,
            vec![
                {
                    let mut both = vec![path_hash(b"x"), path_hash(b"y")];
                    both.sort_unstable();
                    both
                },
                vec![path_hash(b"z")],
            ]
        );
        // A top-level file called `bbbb` in the first commit: the two readings
        // of this output differ, so neither is trusted.
        assert_eq!(parse_changed_paths(b"aaaa\0bbbb\0bbbb\0z\0", &ids), None);
        // The same holds for a file named like the commit's own id.
        assert_eq!(parse_changed_paths(b"aaaa\0aaaa\0bbbb\0", &ids), None);
        // A missing header is not tolerated either.
        assert_eq!(parse_changed_paths(b"aaaa\0x\0", &ids), None);
    }

    #[test]
    fn batched_changed_paths_match_one_commit_at_a_time() {
        let repo = repo();
        let dir = repo.path();
        commit_file(dir, "a", "1\n");
        commit_file(dir, "b", "1\n");
        git(dir, &["switch", "-q", "-c", "side", "main~1"]);
        commit_file(dir, "c", "1\n");
        git(dir, &["switch", "-q", "main"]);
        git(dir, &["merge", "--no-ff", "-q", "side"]);
        let all = rev_list_parents(dir, "main\n").unwrap();
        let batched = changed_paths(dir, &all).unwrap();
        assert_eq!(batched.len(), all.len());
        for (commit, parents) in &all {
            let one = HashMap::from([(commit.clone(), parents.clone())]);
            assert_eq!(changed_paths(dir, &one).unwrap()[commit], batched[commit]);
        }
    }

    /// Many candidates that edit a path the target edited too are all settled
    /// from the one shared walk, without asking Git about any of them: the
    /// classification takes no repository, and each candidate's container
    /// refs are narrowed from the walk alone.
    #[test]
    fn target_side_facts_are_shared_by_many_candidates_on_overlapping_paths() {
        let repo = repo();
        let dir = repo.path();
        commit_file(dir, "shared", "base\n");
        let base = resolve_commit(dir, "main").unwrap();
        for index in 0..30 {
            git(dir, &["switch", "-q", "-c", &format!("lane{index}"), &base]);
            commit_file(dir, "shared", &format!("lane {index}\n"));
        }
        git(dir, &["switch", "-q", "main"]);
        commit_file(dir, "other", "unrelated\n");
        git(dir, &["branch", "before-shared"]);
        commit_file(dir, "shared", "target edit\n");
        git(dir, &["branch", "after-shared"]);
        commit_file(dir, "later", "more\n");

        let target = resolve_commit(dir, "main").unwrap();
        let tips: Vec<String> = (0..30)
            .map(|index| branch_tip(dir, &format!("lane{index}")).unwrap().unwrap())
            .collect();
        let tips: Vec<&str> = tips.iter().map(String::as_str).collect();
        let walk = TargetWalk::read(dir, &target, &tips).unwrap();
        let inventory = containment_inventory(dir, &target, "main");
        assert!(inventory.refs.len() >= 3);
        for tip in &tips {
            // Every lane's commits have patches the target lacks, even though
            // the target edited the same file.
            assert_eq!(walk.classify(tip), Some(MergeClass::Unique));
            // The ref that predates the target's edit of `shared` cannot
            // contain a lane that changes `shared`; the others stay for the
            // exact merge.
            let kept = walk
                .refs_that_may_contain(tip, inventory.refs.iter().collect())
                .unwrap();
            let names: Vec<&str> = kept
                .iter()
                .map(|candidate| candidate.name.as_str())
                .collect();
            assert!(!names.contains(&"before-shared"), "{names:?}");
            assert!(
                names.contains(&"after-shared") && names.contains(&"main"),
                "{names:?}"
            );
        }
    }

    /// With `merge.directoryRenames=true` Git can move a path a lane adds into a
    /// directory the target renamed, where the target already has the same
    /// file: the lane is contained although the target never touched the path
    /// it added. The shared walk must agree with the exact merge.
    #[test]
    fn directory_renames_do_not_hide_a_contained_branch() {
        let repo = repo();
        let dir = repo.path();
        std::fs::create_dir(dir.join("old")).unwrap();
        commit_file(dir, "old/a", "a\n");
        git(dir, &["switch", "-q", "-c", "lane", "main"]);
        commit_file(dir, "old/new", "same\n");
        git(dir, &["switch", "-q", "main"]);
        git(dir, &["mv", "old", "renamed"]);
        std::fs::write(dir.join("renamed/new"), "same\n").unwrap();
        git(dir, &["add", "renamed/new"]);
        git(
            dir,
            &[
                "commit",
                "-q",
                "-m",
                "rename the directory and add the file",
            ],
        );
        git(dir, &["config", "merge.directoryRenames", "true"]);
        assert!(directory_renames_move_paths(dir));

        let target = resolve_commit(dir, "main").unwrap();
        let tip = branch_tip(dir, "lane").unwrap().unwrap();
        let inventory = containment_inventory(dir, &target, "main");
        let exact = contained_by_refs(dir, &tip, inventory.refs.iter());
        let walk = TargetWalk::read(dir, &target, &[tip.as_str()]).unwrap();
        let trees: HashMap<String, String> = head_refs(dir, &[])
            .unwrap()
            .into_iter()
            .map(|head| (head.commit, head.tree))
            .collect();
        let shared = walk.containing_ref(dir, &tip, &trees[&tip], &inventory.refs);
        assert_eq!(shared, exact);
        git(dir, &["config", "merge.directoryRenames", "conflict"]);
        assert!(!directory_renames_move_paths(dir));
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
                &crate::platform::proc::CwdSnapshot::capture(),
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
        if cfg!(any(target_os = "linux", target_os = "macos")) {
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
        git(root, &["merge", "--no-ff", "-q", "-m", "merge", "tg/stale"]);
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
            missing_row_skip_reason(&Config::default(), &Db::open_memory().unwrap(), &row),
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
