//! Git backend seam. `gix` serves local reads: status, diff totals and per-file
//! entries through `native_diff`, refs, and log. The git CLI serves writes and
//! every remote/provider `GitLoc` (gix is local-only), and falls back when
//! native diff cannot represent a path. The `model_scan` and `diff_operations`
//! groups in `benches/git_hot.rs` compare gix with the CLI for status and
//! numstat; file preview measures the CLI-backed route used by both backends.
//! This doc reports no benchmark numbers.

use anyhow::{Context, Result};
use std::path::Path;
use std::time::Duration;
use thegn_core::git_operand as op;
use thegn_core::gitrefs::{BranchInfo, Commit, StashEntry};
use thegn_core::reflog::ReflogEntry;
use thegn_core::remote::GitLoc;

mod background_commit;
mod bisect;
mod branch;
mod branch_meta;
mod cherry;
mod commit;
mod custom;
pub mod filter_process;
mod native_diff;
mod panel_reads;
mod patch;
mod plumbing;
mod read_budget;
mod rebase;
mod stage;
mod stash;
mod submodule;
mod undo;

pub(crate) use background_commit::run as run_background_commit_stdin;
pub use background_commit::{BackgroundCommitFailure, BackgroundCommitTimeout};
pub use bisect::BisectOps;
pub use branch::{BranchOps, ForceMode};
pub use branch_meta::{BranchMeta, META_COUNT_CAP, branch_meta_compute_count};
pub use cherry::CherryOps;
pub use commit::{CommitOps, ResetMode};
pub use custom::{
    CUSTOM_COMMAND_TIMEOUT_SECS, CUSTOM_OUTCOME_CANCELLED, CUSTOM_OUTCOME_CLEANUP,
    CUSTOM_OUTCOME_EXITED, CUSTOM_OUTCOME_READ, CUSTOM_OUTCOME_SPAWN, CUSTOM_OUTCOME_TIMEOUT,
    CUSTOM_OUTCOME_WAIT, CustomOps,
};
pub use panel_reads::{
    PanelGitRead, PanelSubmoduleScan, panel_hunks, panel_submodule_preview, panel_submodule_scan,
};
pub use patch::PatchOps;
pub use plumbing::{CasOutcome, MergeTreeOutcome, PlumbingOps};
pub use read_budget::{ReadPriority, current_read_priority, with_read_priority};
pub use rebase::{
    PauseReason, RebaseOps, RebaseOpts, RebaseOutcome, RebaseState, RebaseStatus,
    validate_author_metadata,
};
pub use stage::StageOps;
pub use stash::StashOps;
pub use undo::{ResetAppliedStashKept, UndoOps};

/// Diff flags for any output that will later be fed to `git apply`: user
/// config (`diff.noprefix`), external diff drivers, and rename headers all
/// produce patches `git apply` rejects, so the panel's stageable diffs pin
/// them off. Textconv is a repo-configurable helper too, and must not execute
/// during a read. `-c` must precede the subcommand, so this replaces the
/// leading `"diff"` arg rather than following it.
pub(crate) const SANITIZED_DIFF: &[&str] = &[
    "-c",
    "diff.noprefix=false",
    "diff",
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--no-renames",
    "-U3",
];

/// F18 audit: UI Git reads must not invoke repository-configured hooks or
/// inherit automatic submodule recursion from repository config. Local
/// commands get the shared fsmonitor override from `util::git_cmd`; remote
/// commands preserve this runner's existing argv contract.
const READ_ONLY_CONFIG: &[&str] = &[
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "submodule.recurse=false",
];

pub(super) fn read_argv<'a>(loc: &GitLoc, args: &[&'a str]) -> Vec<&'a str> {
    // Remote and provider locations run git on the remote host through their
    // own exec contract, which expects the caller's argv unchanged; the fence
    // protects the local host's git, so it applies to local locations only.
    if loc.is_remote() {
        return args.to_vec();
    }
    let mut argv: Vec<&'a str> = Vec::with_capacity(READ_ONLY_CONFIG.len() + args.len());
    argv.extend(READ_ONLY_CONFIG.iter().copied());
    argv.extend(args.iter().copied());
    // Git may inspect a gitlink's worktree while collecting status/diff data,
    // which can start nested Git and load sandbox-controlled config. Status
    // keeps recorded pointer changes; worktree diffs ignore all submodule
    // state. Cached and tree-to-tree diffs (two revisions, or `A..B`) read only
    // superproject objects and the index, never a submodule worktree, so they
    // need no filter and keep their gitlink rows.
    if let Some(command_index) = args
        .iter()
        .position(|arg| matches!(*arg, "status" | "diff"))
    {
        let command = args[command_index];
        let diff_args = || {
            args.iter()
                .skip(command_index + 1)
                .take_while(|arg| **arg != "--")
        };
        let cached_diff = command == "diff" && diff_args().any(|arg| *arg == "--cached");
        let revisions: Vec<&str> = diff_args()
            .filter(|arg| !arg.starts_with('-'))
            .copied()
            .collect();
        let tree_diff = command == "diff"
            && (revisions.len() >= 2 || revisions.iter().any(|rev| rev.contains("..")));
        let policy = if command == "status" {
            Some("--ignore-submodules=dirty")
        } else if cached_diff || tree_diff {
            None
        } else {
            Some("--ignore-submodules=all")
        };
        if let Some(policy) = policy {
            let end = argv
                .iter()
                .position(|arg| *arg == "--")
                .unwrap_or(argv.len());
            argv.insert(end, policy);
        }
    }
    argv
}

/// Bridge commands run through the remote/provider exec contract, which
/// expects the caller's argv. Keep the local read-fence flags out of bridged
/// argv so remote reads retain the command shape the agent accepts.
fn bridge_git_argv(loc: &GitLoc, args: &[&str]) -> Vec<String> {
    let mut argv: Vec<String> = vec!["git".into(), "-C".into(), loc.path()];
    argv.extend(args.iter().map(|s| s.to_string()));
    argv
}

/// The empty tree's object id when `HEAD` is unborn (a repository with no
/// commits yet), else `None`. The id depends on the repository's object format.
fn unborn_head_empty_tree(loc: &GitLoc) -> Result<Option<String>> {
    let (exit, _) = run_status(loc, &["rev-parse", "--verify", "--quiet", "HEAD"])?;
    if classify_presence_exit(exit, "HEAD")? {
        return Ok(None);
    }
    let (exit, format) = run_status(loc, &["rev-parse", "--show-object-format"])?;
    anyhow::ensure!(
        exit == 0,
        "git rev-parse --show-object-format exited with status {exit}"
    );
    Ok(Some(empty_tree_oid(format.trim()).to_string()))
}

/// The well-known empty tree object id for a repository object format.
fn empty_tree_oid(object_format: &str) -> &'static str {
    match object_format {
        "sha256" => "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321",
        _ => "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
    }
}

fn numstat_diff_args(base: &str) -> [&str; 9] {
    [
        "-c",
        "core.quotePath=true",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--numstat",
        "-z",
        "--no-renames",
        base,
    ]
}

// Fetch and push can hold this per-command lock while waiting on a remote.
// Keep the wait long enough for ordinary transfers without blocking forever.
const MUTATION_LOCK_WAIT: Duration = Duration::from_secs(120);

/// A changed file in `git status` terms (porcelain XY + path).
#[derive(Debug, Clone)]
pub struct FileStatus {
    pub path: String,
    pub staged: char,
    pub unstaged: char,
}

/// One entry of a diff against a base ref (added/deleted line counts).
#[derive(Debug, Clone)]
pub struct DiffEntry {
    pub path: String,
    pub added: u32,
    pub deleted: u32,
    pub binary: bool,
}

#[derive(Debug, Clone)]
pub struct Branch {
    pub name: String,
    pub is_head: bool,
}

/// The namespace a row in the Branches panel came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchRefKind {
    Local,
    RemoteTracking,
    Tag,
}

impl BranchRefKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::RemoteTracking => "remote",
            Self::Tag => "tag",
        }
    }
}

/// A Git ref shown in the Branches panel. `full_ref` is the canonical refname
/// (for example `refs/heads/main` or `refs/tags/main`), so equal short names
/// in different namespaces remain distinct through selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchRef {
    pub kind: BranchRefKind,
    pub full_ref: String,
    pub name: String,
    pub sha: String,
    pub date: i64,
    pub subject: String,
}

#[derive(Debug, Clone)]
pub struct WorktreeInfo {
    pub path: String,
    pub head: WorktreeHead,
}

/// Git's observed HEAD state for a linked worktree. `Unavailable` is used by
/// consumers when no matching worktree-list entry exists or the batch failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeHead {
    Branch(String),
    Detached,
    Unborn,
}

/// What kind of multi-step operation the repo is in the middle of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeKind {
    Merge,
    Rebase,
    CherryPick,
    Revert,
}

impl MergeKind {
    /// The statusbar/header chip label.
    pub fn label(self) -> &'static str {
        match self {
            MergeKind::Merge => "MERGING",
            MergeKind::Rebase => "REBASING",
            MergeKind::CherryPick => "CHERRY-PICK",
            MergeKind::Revert => "REVERTING",
        }
    }

    /// The git ref naming the incoming side of the operation, for diffing what
    /// it brings in (`git diff HEAD...<ref>`). Matches the refs probed by
    /// [`GitBackend::merge_state`]. Note `REBASE_HEAD` can dangle after a
    /// resolved rebase — callers treat an empty diff as "no incoming set".
    pub fn head_ref(self) -> &'static str {
        match self {
            MergeKind::Merge => "MERGE_HEAD",
            MergeKind::Rebase => "REBASE_HEAD",
            MergeKind::CherryPick => "CHERRY_PICK_HEAD",
            MergeKind::Revert => "REVERT_HEAD",
        }
    }
}

/// A merge/rebase/cherry-pick in progress.
#[derive(Debug, Clone)]
pub struct MergeInfo {
    pub kind: MergeKind,
    /// Best-effort name of what is being merged/applied (e.g.
    /// "origin/main"). Empty when unresolvable.
    pub onto: String,
}

/// One `git log --graph` row: the graph glyph prefix plus (for commit rows)
/// sha/subject/refs. Pure connector rows carry an empty sha.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRow {
    pub graph: String,
    pub sha: String,
    pub subject: String,
    /// Decorations (`%D`), e.g. "HEAD -> main, origin/main".
    pub refs: String,
}

impl LogRow {
    pub fn is_head(&self) -> bool {
        self.refs.split(',').any(|r| {
            let r = r.trim();
            r == "HEAD" || r.starts_with("HEAD ->")
        })
    }
}

/// One hunk of a unified diff, capped for inline preview rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    /// The `@@ -a,b +c,d @@` range header.
    pub header: String,
    /// The function context after the header (may be empty).
    pub func: String,
    /// `(origin, text)` rows: origin is '+', '-', or ' '.
    pub lines: Vec<(char, String)>,
    /// True when lines were dropped to fit the preview cap.
    pub truncated: bool,
}

/// Count files in conflict (porcelain XY in the unmerged set: DD AU UD UA
/// DU AA UU).
pub fn conflict_count(status: &[FileStatus]) -> usize {
    status.iter().filter(|f| is_conflict(f)).count()
}

/// Whether a porcelain entry is an unmerged (conflicted) path.
pub fn is_conflict(f: &FileStatus) -> bool {
    matches!(
        (f.staged, f.unstaged),
        ('D', 'D') | ('A', 'U') | ('U', 'D') | ('U', 'A') | ('D', 'U') | ('A', 'A') | ('U', 'U')
    )
}

/// Parse `git log --graph --format=%x1f%h%x1f%D%x1f%s` output. Commit rows
/// have a graph prefix containing `*`, a 4–64 digit lowercase hexadecimal
/// short sha, decorations, and the remaining subject (which may contain the
/// unit separator). Connector rows contain only graph characters and spaces.
/// Any malformed row rejects the entire result.
pub fn parse_log_graph(out: &str) -> Result<Vec<LogRow>> {
    if !out.is_empty() && !out.ends_with('\n') {
        anyhow::bail!("log graph output truncated: missing final newline");
    }
    let mut rows = Vec::new();
    for (index, line) in out.lines().enumerate() {
        let row_number = index + 1;
        let Some((graph, rest)) = line.split_once('\u{1f}') else {
            if !line.chars().all(is_graph_char) {
                anyhow::bail!("log graph row {row_number}: unexpected connector text");
            }
            rows.push(LogRow {
                graph: line.trim_end().to_string(),
                sha: String::new(),
                subject: String::new(),
                refs: String::new(),
            });
            continue;
        };
        if !graph.contains('*') || !graph.chars().all(is_graph_char) {
            anyhow::bail!("log graph row {row_number}: invalid graph prefix");
        }
        let mut fields = rest.splitn(3, '\u{1f}');
        let (Some(sha), Some(refs), Some(subject)) = (fields.next(), fields.next(), fields.next())
        else {
            anyhow::bail!("log graph row {row_number}: expected sha, decorations and subject");
        };
        if !(4..=64).contains(&sha.len())
            || !sha
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            anyhow::bail!("log graph row {row_number}: invalid short sha");
        }
        rows.push(LogRow {
            graph: graph.trim_end().to_string(),
            sha: sha.to_string(),
            refs: refs
                .trim()
                .trim_start_matches('(')
                .trim_end_matches(')')
                .to_string(),
            subject: subject.to_string(),
        });
    }
    Ok(rows)
}

fn is_graph_char(ch: char) -> bool {
    matches!(ch, '*' | '|' | '/' | '\\' | '_' | '-' | '.' | ' ')
}

/// `git log --graph` argv for [`parse_log_graph`]. Signature and colour
/// output are disabled for every location (local, remote and provider alike):
/// `log.showSignature` or `color.ui=always` would otherwise splice verifier or
/// ANSI text into the graph and make the parser reject the whole read. Both
/// flags predate every git the remote paths support (`reflog` already passes
/// `--no-show-signature` unconditionally).
fn log_graph_args(n: &str) -> Vec<&str> {
    vec![
        "log",
        "--graph",
        "--no-show-signature",
        "--color=never",
        "--format=%x1f%h%x1f%D%x1f%s",
        "-n",
        n,
    ]
}

/// Parse unified-diff output (`git diff -U3 -- <path>`) into hunks, capping
/// each hunk's content at `max_lines` rows.
pub fn parse_unified_hunks(diff: &str, max_lines: usize) -> Vec<Hunk> {
    let mut hunks: Vec<Hunk> = Vec::new();
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("@@") {
            // "@@ -a,b +c,d @@ func" — the header ends at the second "@@".
            let (range, func) = match rest.split_once("@@") {
                Some((r, f)) => (r.trim(), f.trim()),
                None => (rest.trim(), ""),
            };
            hunks.push(Hunk {
                header: format!("@@ {range} @@"),
                func: func.to_string(),
                lines: Vec::new(),
                truncated: false,
            });
            continue;
        }
        let Some(h) = hunks.last_mut() else { continue };
        let mut chars = line.chars();
        // Only +/-/space rows are hunk content ("\ No newline at end of
        // file" and friends fall through). File headers ("+++ b/…",
        // "--- a/…") also start with +/- but only appear before the first @@.
        if let Some(origin @ ('+' | '-' | ' ')) = chars.next() {
            if h.lines.len() >= max_lines {
                h.truncated = true;
            } else {
                h.lines.push((origin, chars.collect()));
            }
        }
    }
    hunks
}

/// Reads go native (gix) for local locs; writes and remote stay CLI.
pub trait GitBackend: thegn_core::seam::Probe + Send + Sync {
    fn status(&self, loc: &GitLoc) -> Result<Vec<FileStatus>>;
    /// Exact number of changed paths, for list surfaces that display an
    /// uncapped count. Native backends should avoid materializing file rows.
    fn status_count(&self, loc: &GitLoc) -> Result<usize> {
        Ok(self.status(loc)?.len())
    }
    fn dirty_and_count(&self, loc: &GitLoc, cap: u32) -> Result<(bool, Option<u32>)> {
        let status = self.status(loc)?;
        let count = branch_meta::dirty_count(status.len(), cap).unwrap_or_default();
        Ok((count > 0, Some(count)))
    }
    /// Whether the worktree has any local changes — staged, unstaged, or
    /// untracked — i.e. `git status --porcelain` non-emptiness. The boolean
    /// the sidebar's dirty glyph needs, without paying for the full file list.
    fn is_dirty(&self, loc: &GitLoc) -> Result<bool> {
        Ok(!self.status(loc)?.is_empty())
    }
    fn diff_files(&self, loc: &GitLoc, base: &str) -> Result<Vec<DiffEntry>>;
    fn branches(&self, loc: &GitLoc) -> Result<Vec<Branch>>;
    fn current_branch(&self, loc: &GitLoc) -> Result<String>;
    /// The canonical symbolic HEAD ref, or `None` for detached / unborn HEAD.
    fn current_branch_ref(&self, loc: &GitLoc) -> Result<Option<String>> {
        let (exit, reference) = run_status(loc, &["symbolic-ref", "--quiet", "HEAD"])?;
        if exit == 1 {
            return Ok(None);
        }
        anyhow::ensure!(exit == 0, "git symbolic-ref HEAD exited with status {exit}");
        let reference = reference.trim().to_string();
        anyhow::ensure!(
            reference.starts_with("refs/heads/"),
            "HEAD points outside refs/heads"
        );
        Ok(Some(reference))
    }
    /// Commits the current branch is `(ahead, behind)` its upstream tracking
    /// branch. `None` when the branch has no configured upstream (or HEAD is
    /// detached) — the sidebar simply omits the ↑/↓ glyphs in that case.
    fn ahead_behind(&self, loc: &GitLoc) -> Result<Option<(usize, usize)>>;
    /// Counts relative to an explicitly selected base, including detached
    /// HEADs. The pair is `(ahead, behind)`.
    fn ahead_behind_from_base(&self, loc: &GitLoc, base: &str) -> Result<(usize, usize)> {
        let base = op::revision(base)?;
        let output = loc.git_text(&[
            "rev-list",
            "--left-right",
            "--count",
            &format!("{base}...HEAD"),
        ])?;
        let mut counts = output.split_whitespace();
        let behind = counts
            .next()
            .ok_or_else(|| anyhow::anyhow!("invalid git rev-list count output"))?
            .parse::<usize>()?;
        let ahead = counts
            .next()
            .ok_or_else(|| anyhow::anyhow!("invalid git rev-list count output"))?
            .parse::<usize>()?;
        anyhow::ensure!(counts.next().is_none(), "invalid git rev-list count output");
        Ok((ahead, behind))
    }

    /// The sidebar glyph's reads — dirty / ahead-behind / current-branch plus
    /// the two `--numstat` diffs — as one unit, each field independently
    /// `Ok`/`Err` so a partial failure degrades only that glyph. The default
    /// composes this backend's reads; the native engine overrides it to ride
    /// one `exec.batch` over a bridged connection.
    fn glyph_reads(&self, loc: &GitLoc) -> GlyphReads {
        self.glyph_reads_with_submodules(loc, true)
    }
    /// Sidebar reads with an explicit submodule-state policy. Host hydration
    /// uses this switch so `[git] submodules = "off"` avoids the additional
    /// gitlink metadata read.
    fn glyph_reads_with_submodules(&self, loc: &GitLoc, include_submodules: bool) -> GlyphReads {
        local_glyph_reads(self, loc, include_submodules)
    }
    /// Top-level gitlink state from superproject metadata. Nested worktree
    /// cleanliness is unknown unless an authorized sandbox read supplies it.
    fn submodule_states(&self, loc: &GitLoc) -> Result<Vec<thegn_core::submodule::SubmoduleState>> {
        submodule::states(loc)
    }
    /// Raw mode-160000 transitions. This intentionally does not use numstat:
    /// a gitlink is an atomic pointer, not a text file.
    fn submodule_diffs(
        &self,
        loc: &GitLoc,
        base: &str,
    ) -> Result<Vec<thegn_core::submodule::SubmoduleDiff>> {
        submodule::diffs(loc, base)
    }
    /// Bounded local-object summary for a pointer transition. No fetch is
    /// allowed on this read path.
    fn submodule_summary(
        &self,
        loc: &GitLoc,
        _path: &str,
        old: &str,
        new: &str,
        limit: usize,
    ) -> Result<thegn_core::submodule::SubmoduleSummary> {
        submodule::summary(loc, old, new, limit)
    }
    /// Initialize checked-out submodules after creation/clone.
    fn init_submodules(&self, loc: &GitLoc, recursive: bool) -> Result<()> {
        submodule::init(loc, recursive)
    }
    /// Resolve mode-160000 ours/theirs metadata for already-reported paths.
    fn submodule_conflicts(
        &self,
        loc: &GitLoc,
        paths: &[String],
        base: Option<&str>,
        ours: &str,
        theirs: &str,
    ) -> Result<Vec<thegn_core::submodule::SubmoduleConflict>> {
        submodule::conflicts(loc, paths, base, ours, theirs)
    }
    fn worktrees(&self, root: &Path) -> Result<Vec<WorktreeInfo>>;
    fn add_worktree(&self, root: &Path, branch: &str, base: &str, path: &Path) -> Result<()>;
    fn remove_worktree(&self, root: &Path, path: &Path, delete_branch: bool) -> Result<()>;

    /// A merge/rebase/cherry-pick in progress, or `None` when every required
    /// probe successfully observed absence. Every required probe failure is
    /// `Err`, preserving the caller's last-known state. Merge/cherry-pick/
    /// revert are probed via `rev-parse --verify` of their `*_HEAD` pseudo-refs
    /// (git clears those on commit/abort); rebase is probed via the on-disk
    /// state dir, since `REBASE_HEAD` survives a completed rebase. Both work for
    /// remote locs (`rev-parse` over ssh, `read_git_path_checked` cats the file).
    fn merge_state(&self, loc: &GitLoc) -> Result<Option<MergeInfo>> {
        // Route through the persistent bridge when connected, so each probe is a
        // cheap RPC on the live connection rather than a per-op `sprite exec`/ssh
        // spawn (a merge/rebase banner probe was up to 5 spawns per refresh).
        // A plain local worktree on the FILES ref backend answers all four
        // probes with `stat`s of the per-worktree git dir (THE-718: these were 5
        // forks per hydration, run twice). Anything else keeps the CLI probes
        // below (see [`stat_gitdir`]).
        let local_gitdir = stat_gitdir(loc);
        let exists = |what: &str| -> Result<bool> {
            if let Some(gd) = &local_gitdir {
                return probe_file(&gd.join(what));
            }
            let (exit, _) = run_status(loc, &["rev-parse", "-q", "--verify", what])?;
            classify_presence_exit(exit, what)
        };
        let name_of = |what: &str| -> Result<String> {
            let (exit, out) = run_status(loc, &["name-rev", "--name-only", "--always", what])?;
            anyhow::ensure!(exit == 0, "git name-rev {what} exited with status {exit}");
            let name = out.trim();
            anyhow::ensure!(!name.is_empty(), "git name-rev {what} returned no name");
            Ok(name.to_string())
        };
        // Probe a pseudo-ref before reading rebase state files. Besides keeping
        // merge detection first, this makes an invalid repository fail through
        // the typed Git probe instead of a secondary `--git-path` lookup.
        let merge_in_progress = exists("MERGE_HEAD")?;
        // A rebase in progress is marked by the `rebase-merge`/`rebase-apply`
        // state directory — NOT by `REBASE_HEAD`. git leaves `REBASE_HEAD`
        // dangling after a conflicted rebase is resolved and `--continue`d to
        // completion (only the state dir is removed), so probing the ref would
        // pin the "REBASING" banner on forever. The `onto` file exists for the
        // duration of a paused rebase.
        //
        // On a bridged loc, probe the state dir over the live connection instead
        // of `read_git_path`, which for a remote/provider loc spawns a fresh
        // `rev-parse --git-path` + `cat` per file (up to 4 unbounded ssh/`sprite
        // exec` spawns per refresh — the exact per-op cost the bridge routing
        // exists to kill, and unbounded so a stalled connection pins hydration).
        // On a local loc keep the cheap `std::fs` read.
        let rebasing = if let Some(gd) = &local_gitdir {
            let merge = probe_file(&gd.join("rebase-merge/onto"))?;
            let apply = probe_file(&gd.join("rebase-apply/onto"))?;
            merge || apply
        } else if crate::bridge::for_loc(loc).is_some() {
            bridged_rebase_in_progress(loc)?
        } else {
            remote_rebase_marker(|rel| loc.read_git_path_checked(rel))?
        };
        let cherry_pick_in_progress = exists("CHERRY_PICK_HEAD")?;
        let revert_in_progress = exists("REVERT_HEAD")?;
        let kind = if merge_in_progress {
            Some((MergeKind::Merge, "MERGE_HEAD"))
        } else if rebasing {
            Some((MergeKind::Rebase, "REBASE_HEAD"))
        } else if cherry_pick_in_progress {
            Some((MergeKind::CherryPick, "CHERRY_PICK_HEAD"))
        } else if revert_in_progress {
            Some((MergeKind::Revert, "REVERT_HEAD"))
        } else {
            None
        };
        let info = match kind {
            // A rebase paused at a `break`/`exec` stop (or before its first
            // pick) has its state dir but no `REBASE_HEAD`; `name-rev` then
            // prints nothing. The rebase is still live, so keep the banner
            // with an empty (unresolvable) `onto` rather than failing the probe.
            Some((MergeKind::Rebase, head)) if !exists(head)? => Some(MergeInfo {
                kind: MergeKind::Rebase,
                onto: String::new(),
            }),
            Some((kind, head)) => Some(MergeInfo {
                kind,
                onto: name_of(head)?,
            }),
            None => None,
        };
        Ok(info)
    }

    /// The last `n` commits as graph rows (glyph prefix + sha/subject/refs).
    fn log_graph(&self, loc: &GitLoc, n: usize) -> Result<Vec<LogRow>> {
        let n = n.to_string();
        let out = run(loc, &log_graph_args(&n))?;
        parse_log_graph(&out)
    }

    /// Commit timestamps (epoch seconds) for the last `weeks` weeks — the
    /// commit-calendar feed. Cheap: one line per commit.
    fn commit_times(&self, loc: &GitLoc, weeks: usize) -> Result<Vec<i64>> {
        let since = format!("{weeks}.weeks");
        // `log.showSignature` would interleave verifier output with the
        // timestamps (and run the configured gpg program on a read).
        let out = run(
            loc,
            &[
                "log",
                "--no-show-signature",
                "--since",
                &since,
                "--format=%ct",
            ],
        )?;
        parse_commit_times(&out)
    }

    /// The unified-diff hunks of one file against `base`, capped at
    /// `max_lines` content rows per hunk (inline preview).
    fn diff_hunks(
        &self,
        loc: &GitLoc,
        base: &str,
        path: &str,
        max_lines: usize,
    ) -> Result<Vec<Hunk>> {
        // External diff and textconv drivers are repo-configurable helpers that
        // emit output the parser cannot use and must not execute during reads.
        let args = [
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "-U3",
            base,
            "--",
            path,
        ];
        let literal = [("GIT_LITERAL_PATHSPECS", "1")];
        let out = match run_with_env(loc, &literal, &args) {
            Ok(out) => return Ok(parse_unified_hunks(&out, max_lines)),
            Err(diff_error) if base == "HEAD" => {
                // Only probe for an unborn HEAD after the ordinary diff fails;
                // valid HEAD previews stay on their original single Git call.
                let Some(empty_tree) = unborn_head_empty_tree(loc)? else {
                    return Err(diff_error);
                };
                let unborn_args = [
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "-U3",
                    empty_tree.as_str(),
                    "--",
                    path,
                ];
                run_with_env(loc, &literal, &unborn_args)?
            }
            Err(diff_error) => return Err(diff_error),
        };
        Ok(parse_unified_hunks(&out, max_lines))
    }

    /// Stash entry count (0 when the stash is empty or absent). Routes through the
    /// persistent bridge when connected (no per-op spawn).
    fn stash_count(&self, loc: &GitLoc) -> Result<usize> {
        let (exit, out) = run_status(loc, &["stash", "list", "--format=%h"])
            .context("reading git stash count")?;
        if exit != 0 {
            anyhow::bail!("git stash list exited with status {exit}");
        }
        Ok(out.lines().filter(|l| !l.trim().is_empty()).count())
    }

    /// The last `n` commits as structured records (parents included — the
    /// commit-graph / commits-view feed). Signature display is disabled, as
    /// for [`Self::reflog`]: verifier output would corrupt the NUL framing.
    fn log_commits(&self, loc: &GitLoc, n: usize) -> Result<Vec<Commit>> {
        let n = n.to_string();
        let out = run(
            loc,
            &[
                "log",
                "-z",
                "--no-show-signature",
                "--format=%H%x00%h%x00%an%x00%ae%x00%ct%x00%P%x00%D%x00%s",
                "-n",
                &n,
            ],
        )?;
        thegn_core::gitrefs::parse_commits(&out)
    }

    /// One bounded page of commits reachable from the captured `tip`.
    /// Pinning the revision keeps later ref movement from shifting page
    /// boundaries while the caller loads older history.
    fn log_commits_page(
        &self,
        loc: &GitLoc,
        tip: &str,
        offset: usize,
        n: usize,
    ) -> Result<Vec<Commit>> {
        let tip = op::revision(tip)?;
        let offset = offset.to_string();
        let n = n.min(80).to_string();
        let out = run(
            loc,
            &[
                "log",
                "-z",
                "--no-show-signature",
                "--format=%H%x00%h%x00%an%x00%ae%x00%ct%x00%P%x00%D%x00%s",
                "-n",
                &n,
                "--skip",
                &offset,
                tip,
            ],
        )?;
        thegn_core::gitrefs::parse_commits(&out)
    }

    /// The last `n` commits reachable from `refname` — the branches pane's
    /// selected-branch log (same record shape as [`Self::log_commits`], which
    /// is HEAD's).
    fn log_commits_ref(&self, loc: &GitLoc, refname: &str, n: usize) -> Result<Vec<Commit>> {
        let refname = op::revision(refname)?;
        let n = n.to_string();
        let out = run(
            loc,
            &[
                "log",
                "-z",
                "--no-show-signature",
                "--format=%H%x00%h%x00%an%x00%ae%x00%ct%x00%P%x00%D%x00%s",
                "-n",
                &n,
                refname,
            ],
        )?;
        thegn_core::gitrefs::parse_commits(&out)
    }

    /// All local branches with upstream/divergence detail, newest first.
    fn branches_full(&self, loc: &GitLoc) -> Result<Vec<BranchInfo>> {
        // NB: `for-each-ref` uses `%XX` for hex bytes, NOT `git log`'s `%xXX`
        // — `%x1f` would emit the literal text "%x1f". Pass a real 0x1f byte so
        // `parse_branches` finds its separators (see the round-trip test).
        let out = run_text_strict(
            loc,
            &[
                "for-each-ref",
                "refs/heads",
                "--sort=-committerdate",
                "--format=%(HEAD)\u{1f}%(refname)\u{1f}%(upstream:short)\u{1f}%(upstream:track)\u{1f}%(objectname)\u{1f}%(committerdate:unix)\u{1f}%(contents:subject)",
            ],
        )?;
        thegn_core::gitrefs::parse_branches(&out)
    }

    /// All local branches, remote-tracking refs, and tags for the Branches
    /// panel. Ref names stay fully qualified so overlapping short names are
    /// unambiguous to readers and action dispatch.
    fn branch_refs(&self, loc: &GitLoc) -> Result<Vec<BranchRef>> {
        let out = run_text_strict(
            loc,
            &[
                "for-each-ref",
                "refs/heads",
                "refs/remotes",
                "refs/tags",
                "--sort=-committerdate",
                "--format=%(refname)\u{1f}%(objectname)\u{1f}%(committerdate:unix)\u{1f}%(contents:subject)",
            ],
        )?;
        parse_branch_refs(&out)
    }

    /// The stash as structured entries (empty on a stash-less repo). Routes
    /// through `run_status` so it rides the persistent bridge (no per-op spawn)
    /// and is bounded by the read timeout — a wedged git can't pin the hydration
    /// batch forever (matches `stash_count` directly above).
    fn stash_list(&self, loc: &GitLoc) -> Result<Vec<StashEntry>> {
        let (exit, out) = run_status(
            loc,
            &["stash", "list", "-z", "--format=%gd%x00%H%x00%ct%x00%gs"],
        )
        .context("reading git stash list")?;
        if exit != 0 {
            anyhow::bail!("git stash list exited with status {exit}");
        }
        thegn_core::gitrefs::parse_stashes(&out)
    }

    /// The last `n` HEAD reflog entries (the undo planner's feed). Disable
    /// signature display because `log.showSignature` can otherwise prepend
    /// verifier output to the NUL-framed records.
    fn reflog(&self, loc: &GitLoc, n: usize) -> Result<Vec<ReflogEntry>> {
        let n = n.to_string();
        let out = run(
            loc,
            &[
                "reflog",
                "-z",
                "--no-show-signature",
                "--format=%H%x00%gd%x00%ct%x00%gs",
                "-n",
                &n,
            ],
        )?;
        thegn_core::reflog::parse_reflog(&out)
    }

    /// Diffstat between two arbitrary refs (`diff_files` with an `A..B`
    /// base) — named for discoverability.
    fn diff_refs(&self, loc: &GitLoc, from: &str, to: &str) -> Result<Vec<DiffEntry>> {
        self.diff_files(loc, &format!("{from}..{to}"))
    }

    /// One file's worktree-vs-index diff, sanitized for `git apply`
    /// round-trips (see `SANITIZED_DIFF`). Empty string when unchanged.
    fn unstaged_diff(&self, loc: &GitLoc, path: &str) -> Result<String> {
        let mut args = SANITIZED_DIFF.to_vec();
        args.extend(["--", path]);
        run_with_env(loc, &[("GIT_LITERAL_PATHSPECS", "1")], &args)
    }

    /// One file's index-vs-HEAD diff, sanitized for `git apply` round-trips.
    fn staged_diff(&self, loc: &GitLoc, path: &str) -> Result<String> {
        let mut args = SANITIZED_DIFF.to_vec();
        args.extend(["--cached", "--", path]);
        run_with_env(loc, &[("GIT_LITERAL_PATHSPECS", "1")], &args)
    }

    /// A synthesized all-add diff for an untracked worktree file. Unlike
    /// `unstaged_diff`, this is read-only and leaves the index untouched.
    fn untracked_diff(&self, loc: &GitLoc, path: &str) -> Result<String> {
        let args = [
            "-c",
            "diff.noprefix=false",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-index",
            "-U3",
            "--",
            "/dev/null",
            path,
        ];
        let (status, out) = run_status(loc, &args)?;
        match status {
            0 | 1 => Ok(out),
            _ => anyhow::bail!("git diff --no-index failed (exit {status})"),
        }
    }

    /// A commit's patch (optionally narrowed to one path), sanitized for
    /// `git apply` round-trips — the custom-patch builder's feed.
    fn commit_diff(&self, loc: &GitLoc, sha: &str, path: Option<&str>) -> Result<String> {
        let mut args = vec![
            "-c",
            "diff.noprefix=false",
            "show",
            "--no-show-signature",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--diff-merges=first-parent",
            "-U3",
            "--format=",
            sha,
        ];
        if let Some(p) = path {
            args.extend(["--", p]);
        }
        run_with_env(loc, &[("GIT_LITERAL_PATHSPECS", "1")], &args)
    }

    /// Full commit metadata and first-parent diff for the read-only detail region.
    /// `--no-show-signature`: a UI read must not execute the repo's configured
    /// `gpg.program` (honoured via `log.showSignature`), and verifier text is
    /// not part of the detail view.
    fn commit_show(&self, loc: &GitLoc, sha: &str) -> Result<String> {
        run(
            loc,
            &[
                "-c",
                "diff.noprefix=false",
                "show",
                "--no-show-signature",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--diff-merges=first-parent",
                "-U3",
                "--format=fuller",
                sha,
            ],
        )
    }

    /// Diff two refs for the `W` marked-range detail view.
    fn range_patch(&self, loc: &GitLoc, from: &str, to: &str) -> Result<String> {
        run(
            loc,
            &[
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "-U3",
                from,
                to,
            ],
        )
    }

    /// Stage one path (`git add -- <path>`). Routed through the write runner
    /// (`run_w`), not the read runner: these are index mutations, so they take
    /// the cross-process mutation lock and skip the 60s read-timeout SIGKILL that
    /// would leave a stale `index.lock` — matching `StageOps::stage_all`.
    fn stage(&self, loc: &GitLoc, path: &str) -> Result<()> {
        run_w(loc, &[("GIT_LITERAL_PATHSPECS", "1")], &["add", "--", path]).map(|_| ())
    }

    /// Unstage one path (`git reset -q HEAD -- <path>` — works on every git).
    /// Routed through the write runner for the same reason as `stage`.
    fn unstage(&self, loc: &GitLoc, path: &str) -> Result<()> {
        run_w(
            loc,
            &[("GIT_LITERAL_PATHSPECS", "1")],
            &["reset", "-q", "HEAD", "--", path],
        )
        .map(|_| ())
    }
}

fn parse_branch_refs(out: &str) -> Result<Vec<BranchRef>> {
    thegn_core::gitrefs::check_git_output(
        out,
        thegn_core::gitrefs::MAX_GIT_OUTPUT_BYTES,
        thegn_core::gitrefs::MAX_GIT_FIELD_BYTES,
    )?;
    anyhow::ensure!(
        out.is_empty() || out.ends_with('\n'),
        "malformed ref list: missing final newline"
    );
    out.split_terminator('\n')
        .enumerate()
        .map(|(index, line)| {
            let malformed = || anyhow::anyhow!("malformed ref row {}", index + 1);
            let mut fields = line.splitn(4, '\u{1f}');
            let full_ref = fields.next().ok_or_else(malformed)?.to_string();
            let (kind, prefix) = if full_ref.starts_with("refs/heads/") {
                (BranchRefKind::Local, "refs/heads/")
            } else if full_ref.starts_with("refs/remotes/") {
                (BranchRefKind::RemoteTracking, "refs/remotes/")
            } else if full_ref.starts_with("refs/tags/") {
                (BranchRefKind::Tag, "refs/tags/")
            } else {
                anyhow::bail!("unsupported ref namespace on row {}", index + 1);
            };
            let name = full_ref
                .strip_prefix(prefix)
                .filter(|name| !name.is_empty())
                .ok_or_else(malformed)?
                .to_string();
            let sha = fields.next().ok_or_else(malformed)?.to_string();
            anyhow::ensure!(
                matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit()),
                "malformed ref object id on row {}",
                index + 1
            );
            let date = fields
                .next()
                .ok_or_else(malformed)?
                .parse::<i64>()
                .unwrap_or(0);
            let subject = fields.next().ok_or_else(malformed)?.to_string();
            Ok(BranchRef {
                kind,
                full_ref,
                name,
                sha,
                date,
                subject,
            })
        })
        .collect()
}

/// The permanent fallback: every op via the `git` CLI (through `GitLoc`, so it
/// works for both local and remote locs). The native impl composes over this.
pub struct CliGit;

/// Run `git -C <path> <args>` over a live resident bridge (the persistent
/// in-env agent), returning stdout. The CLI output format is unchanged, so every
/// `CliGit` parser works on the result verbatim.
fn run_bridge(
    b: &crate::bridge::BridgeClient,
    loc: &GitLoc,
    args: &[&str],
    env: &[(String, String)],
    read_only: bool,
) -> Result<String> {
    let argv = bridge_git_argv(loc, args);
    let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    // Reads (status/diff/rev-*) take the shorter interactive deadline; writes
    // (fetch/push/pull via `run_w`) keep the long default — a big fetch is slow
    // but legitimate. See `BridgeClient::exec_read` / `exec`.
    let r = if read_only {
        b.exec_read(&refs, None, env)?
    } else {
        b.exec(&refs, None, env)?
    };
    if r.exit != 0 {
        anyhow::bail!("git {} failed: {}", args.join(" "), r.stderr.trim());
    }
    if !read_only {
        return Ok(r.stdout);
    }
    let bytes = r.stdout_bytes()?;
    String::from_utf8(bytes).map_err(|_| {
        anyhow::anyhow!(
            "git {} output from persistent bridge is not valid UTF-8; refusing lossy metadata",
            args.join(" ")
        )
    })
}

fn run(loc: &GitLoc, args: &[&str]) -> Result<String> {
    run_with_env(loc, &[], args)
}

/// Run a read-only Git command with additional environment entries.
pub(super) fn run_with_env(loc: &GitLoc, envs: &[(&str, &str)], args: &[&str]) -> Result<String> {
    // Route through the resident bridge when one is connected for this worktree
    // (no-op/None for local locs — see `bridge::for_loc`'s fast path).
    if let Some(b) = crate::bridge::for_loc(loc) {
        let envs: Vec<(String, String)> = envs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        return run_bridge(&b, loc, args, &envs, true);
    }
    let guarded_args = read_argv(loc, args);
    let command = loc.git_command_env(envs, &guarded_args);
    let out = output_bounded(command, args).with_context(|| format!("git {}", args.join(" ")))?;
    if !out.status.success() {
        anyhow::bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Decode git stdout strictly: a non-UTF-8 byte (for example a non-UTF-8 path
/// in a `-z` NUL-framed read) is an error, never a silent U+FFFD substitution.
/// Applies to local, SSH and provider-exec reads; only the persistent bridge
/// still decodes remotely.
fn decode_strict(bytes: Vec<u8>, args: &[&str]) -> Result<String> {
    String::from_utf8(bytes).map_err(|_| {
        anyhow::anyhow!(
            "git {} output is not valid UTF-8 (path or commit metadata); refusing a lossy decode",
            args.join(" ")
        )
    })
}

/// Like [`run`], but refuses a lossy UTF-8 decode of stdout. For NUL-framed
/// reads where a replaced byte would mismatch the real path, this also uses
/// the byte-exact protocol when a persistent bridge serves the location.
pub(super) fn run_text_strict(loc: &GitLoc, args: &[&str]) -> Result<String> {
    if crate::bridge::for_loc(loc).is_some() {
        let (exit, stdout) = run_status(loc, args)?;
        anyhow::ensure!(exit == 0, "git {} failed with exit {exit}", args.join(" "));
        return Ok(stdout);
    }
    let out = run_status_bytes(loc, args, true)?;
    if !out.status.success() {
        anyhow::bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    decode_strict(out.stdout, args)
}

/// Like [`run`], but returns `(exit_code, stdout)` instead of bailing on a
/// non-zero exit — for reads that treat a non-zero exit as *data* rather than an
/// error (`ahead_behind`: no upstream; `merge_state`: a `*_HEAD` ref is absent;
/// `stash_count`: empty/absent stash). Crucially it routes through the persistent
/// bridge when one is connected, so these no longer pay a per-op `sprite exec` /
/// `ssh` process spawn — the bridge's `exec` already carries the exit code.
fn run_status(loc: &GitLoc, args: &[&str]) -> Result<(i32, String)> {
    run_status_with_env(loc, &[], args)
}

/// Like `run_status`, but adds explicit environment entries to both the bridge
/// and CLI command paths so the override reaches the actual git process.
fn run_status_with_env(
    loc: &GitLoc,
    envs: &[(&str, &str)],
    args: &[&str],
) -> Result<(i32, String)> {
    if let Some(b) = crate::bridge::for_loc(loc) {
        let argv = bridge_git_argv(loc, args);
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        let envs: Vec<(String, String)> = envs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        let r = b.exec_read(&refs, None, &envs)?; // read: no-upstream/absent-ref probes
        return Ok((r.exit, decode_strict(r.stdout_bytes()?, args)?));
    }
    let guarded_args = read_argv(loc, args);
    let command = if envs.is_empty() {
        loc.git_command(&guarded_args)
    } else {
        loc.git_command_env(envs, &guarded_args)
    };
    let out = output_bounded(command, args).with_context(|| format!("git {}", args.join(" ")))?;
    Ok((
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    ))
}

/// Run a local, non-bridged git read while preserving arbitrary stdout bytes.
fn run_status_bytes(
    loc: &GitLoc,
    args: &[&str],
    use_local_cli: bool,
) -> Result<std::process::Output> {
    anyhow::ensure!(
        use_local_cli,
        "raw git output is only available for local CLI locations"
    );
    let guarded_args = read_argv(loc, args);
    output_bounded(loc.git_command(&guarded_args), args)
        .with_context(|| format!("git {}", args.join(" ")))
}

fn local_cli(loc: &GitLoc) -> bool {
    !loc.is_remote() && crate::bridge::for_loc(loc).is_none()
}

/// Probe whether a rebase is in progress over the persistent bridge, for the
/// `merge_state` banner. `merge_state`'s other probes are single `rev-parse`s
/// that ride `run_status`; this one keys off the on-disk `rebase-{merge,apply}/
/// onto` state files, so replicating [`GitLoc::read_git_path`]'s two steps
/// (`rev-parse --git-path` to resolve, then read) over the bridge — rather than
/// letting `read_git_path` spawn a fresh `rev-parse`+`cat` per file on a
/// remote/provider loc (up to 4 unbounded spawns per refresh). Resolves the
/// gitdir once, then one bounded `test -e` over the live connection. Probe
/// failures are returned so callers can preserve last-known state.
///
/// Caller guarantees a bridge is connected for `loc` (checked at the call site).
fn bridged_rebase_in_progress(loc: &GitLoc) -> Result<bool> {
    let b = crate::bridge::for_loc(loc).context("bridge disappeared during rebase-state probe")?;
    // Resolve the private gitdir (a linked worktree's `.git` is a redirect file,
    // so never assume `<path>/.git`).
    let path = loc.path();
    let gitdir_result = b
        .exec_read(
            &["git", "-C", &path, "rev-parse", "--absolute-git-dir"],
            None,
            &[],
        )
        .context("resolve gitdir for bridged rebase-state probe")?;
    let gitdir = String::from_utf8(gitdir_result.stdout_bytes()?)?
        .trim()
        .to_string();
    if gitdir_result.exit != 0 {
        anyhow::bail!(
            "git rev-parse --absolute-git-dir failed with exit {}",
            gitdir_result.exit
        );
    }
    if gitdir.is_empty() {
        anyhow::bail!("git rev-parse --absolute-git-dir returned an empty path");
    }
    // One bounded existence probe for either rebase state file. `test` exits 0
    // when the file exists, 1 when neither exists, and another code on failure.
    let merge = format!("{gitdir}/rebase-merge/onto");
    let apply = format!("{gitdir}/rebase-apply/onto");
    let result = b
        .exec_read(&["test", "-e", &merge, "-o", "-e", &apply], None, &[])
        .context("probe bridged rebase state files")?;
    classify_presence_exit(result.exit, "rebase state files")
}

fn remote_rebase_marker(read: impl Fn(&str) -> std::io::Result<Option<Vec<u8>>>) -> Result<bool> {
    let mut present = false;
    for rel in ["rebase-merge/onto", "rebase-apply/onto"] {
        match read(rel) {
            Ok(Some(_)) => present = true,
            Ok(None) => {}
            Err(error) => {
                return Err(
                    anyhow::Error::new(error).context(format!("read rebase state file {rel}"))
                );
            }
        }
    }
    Ok(present)
}

/// Classify Git's expected absence exit (1) separately from transport,
/// execution, and repository errors.
fn classify_presence_exit(exit: i32, probe: &str) -> Result<bool> {
    match exit {
        0 => Ok(true),
        1 => Ok(false),
        other => anyhow::bail!("{probe} probe failed with exit {other}"),
    }
}

/// Test for a state file while preserving filesystem errors other than absence.
fn probe_file(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(true),
        Ok(_) => anyhow::bail!("git state marker is not a regular file: {}", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("stat git state file {}", path.display())),
    }
}

/// Run an in-process (gix) read under the same budget as the CLI reads
/// (`git_read_timeout`). `f` gets a cooperative interrupt flag that the shared
/// watchdog raises when the deadline passes. A read that honours the flag
/// returns promptly so the shared scan-pool slot is released and the row
/// degrades to last-known. `None` disables the deadline. A read that asks for a
/// deadline fails rather than running unbounded when the watchdog cannot be armed.
fn with_read_deadline<T>(
    timeout: Option<std::time::Duration>,
    f: impl FnOnce(&std::sync::Arc<std::sync::atomic::AtomicBool>) -> Result<T>,
) -> Result<T> {
    read_budget::with_read_deadline(timeout, f)
}

/// Map an interruptible status probe's result: an expired deadline is an error
/// (the caller keeps last-known), never a clean `false`.
fn dirty_or_expired(found: bool, expired: bool) -> Result<bool> {
    if found {
        Ok(true)
    } else if expired {
        anyhow::bail!("gix status exceeded the git read timeout")
    } else {
        Ok(false)
    }
}

/// Upper bound (seconds) on a subprocess git *read* before the child is killed,
/// so a wedged git — a lock held by a crashed process, a hung NFS/SSH mount, a
/// stalled pack negotiation on a remote loc — can't pin a background hydration
/// worker forever (the symptom is a silent, permanently-stale sidebar). Reads
/// and fast local staging flow through [`run`]/`run_status`; writes go through
/// `run_w` and carry their own, much longer bound ([`git_write_timeout`]), so a
/// slow fetch or push is never cut off at the read deadline. Override with
/// `THEGN_GIT_READ_TIMEOUT_SECS`; `0` disables it.
fn git_read_timeout() -> Option<std::time::Duration> {
    let secs = std::env::var("THEGN_GIT_READ_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(thegn_core::git_run::READ_DEADLINE.as_secs());
    (secs > 0).then(|| std::time::Duration::from_secs(secs))
}

/// Git subcommands whose run time is dominated by network transfer; they get the
/// long write bound ([`GIT_WRITE_NETWORK_TIMEOUT`]).
const GIT_NETWORK_VERBS: &[&str] = &[
    "fetch",
    "push",
    "pull",
    "clone",
    "ls-remote",
    "remote",
    "submodule",
    "lfs",
];

/// Write bound for network verbs: a large clone or push over a slow link can
/// legitimately take a long time, but not forever.
const GIT_WRITE_NETWORK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Write bound for every other (local) mutation: commit hooks, rebases and
/// large `add`s can be slow, but a write still running after this is wedged.
const GIT_WRITE_LOCAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// Upper bound on a subprocess git *write* (`run_w`, `run_w_network`,
/// `run_w_locked`) before its process group is killed, so a wedged write — a
/// stalled push, a hook waiting on a terminal, a lock held by a crashed
/// process — can't pin the mutation thread forever. Network verbs
/// ([`GIT_NETWORK_VERBS`]) get one hour, every other write fifteen minutes.
/// `THEGN_GIT_WRITE_TIMEOUT_SECS` overrides both; `0` disables the deadline
/// (the output caps in [`output_bounded_with_input`] still apply).
/// `run_stdin` is covered too (see its doc).
fn git_write_timeout(args: &[&str]) -> Option<std::time::Duration> {
    let env = std::env::var("THEGN_GIT_WRITE_TIMEOUT_SECS");
    git_write_timeout_with(args, env.as_deref().ok())
}

/// [`git_write_timeout`] with the env override injected, so tests never mutate
/// the process-global `THEGN_GIT_WRITE_TIMEOUT_SECS`. An override that does not
/// parse as whole seconds is ignored and the per-verb default applies.
fn git_write_timeout_with(args: &[&str], env_secs: Option<&str>) -> Option<std::time::Duration> {
    if let Some(secs) = env_secs.and_then(|s| s.trim().parse::<u64>().ok()) {
        return (secs > 0).then(|| std::time::Duration::from_secs(secs));
    }
    match git_subcommand(args) {
        Some(verb) if GIT_NETWORK_VERBS.contains(&verb) => Some(GIT_WRITE_NETWORK_TIMEOUT),
        _ => Some(GIT_WRITE_LOCAL_TIMEOUT),
    }
}

/// The git subcommand in `args`, skipping leading global options (`-c k=v`,
/// `-C <dir>`, `--no-pager`, …) so `["-c", "x=y", "fetch"]` classifies as
/// `fetch`.
fn git_subcommand<'a>(args: &[&'a str]) -> Option<&'a str> {
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match *arg {
            "-c" | "-C" | "--git-dir" | "--work-tree" | "--namespace" => {
                it.next();
            }
            a if a.starts_with('-') => {}
            a => return Some(a),
        }
    }
    None
}

/// Run a prepared git `Command` capturing full output, but kill the child if it
/// outruns [`git_read_timeout`]. Both pipes are drained on threads so a large
/// output can't deadlock the wait; the exit is polled with a short adaptive
/// backoff. This always runs on a background worker (hydration / diff watcher),
/// never the compositor loop, so the poll costs nothing the UI can feel.
#[track_caller]
fn output_bounded(cmd: std::process::Command, args: &[&str]) -> Result<std::process::Output> {
    output_bounded_with_input_caps(
        cmd,
        args,
        None,
        git_read_timeout(),
        thegn_core::git_run::READ_STDOUT_CAP,
        GIT_STDERR_CAP,
    )
}

/// Every `git` process this crate has spawned, process-wide.
///
/// `THEGN_PERF`'s per-subsystem CPU accounting measures in-process thread time
/// only, so the single largest cost in the audit that motivated the native diff
/// path — `git diff --numstat <base>...HEAD` at ~88% of a core, ~0.65 times a
/// second — was completely invisible in the rollup while it was happening.
///
/// A spawn *count* rather than child CPU on purpose: `getrusage(RUSAGE_CHILDREN)`
/// would fold in the language servers and other long-lived children the host also
/// owns, and only at reap time, which reports a large spike at exit and nothing
/// before it. The count is the signal that actually distinguishes the regression
/// ("we're shelling out on a hot path again") from normal operation.
static GIT_SPAWNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Monotonic count of spawned `git` processes — see the private `GIT_SPAWNS`
/// counter. The perf
/// rollup samples this per window and reports the rate.
pub fn git_spawn_count() -> u64 {
    GIT_SPAWNS.load(std::sync::atomic::Ordering::Relaxed)
}

/// [`output_bounded`] with the timeout injected — the seam the unit tests drive
/// so they don't have to mutate the process-global `THEGN_GIT_READ_TIMEOUT_SECS`.
#[track_caller]
fn output_bounded_with(
    cmd: std::process::Command,
    args: &[&str],
    timeout: Option<std::time::Duration>,
) -> Result<std::process::Output> {
    output_bounded_with_input(cmd, args, None, timeout)
}

/// Captured-stdout ceiling for a bounded svc git child: 256 MiB. Far above any
/// legitimate git read (the parser-side 64 MiB caps sit below it), so it only
/// trips on a pathological diff or log that would otherwise be buffered whole.
const GIT_STDOUT_CAP: usize = 256 * 1024 * 1024;
/// Captured-stderr ceiling for a bounded svc git child: 8 MiB.
const GIT_STDERR_CAP: usize = 8 * 1024 * 1024;

/// Deadline for a run whose timeout was opted out (`None`): effectively none;
/// thegn_proc needs a finite timeout. The output caps still apply.
const GIT_OPT_OUT_CEILING: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

/// [`output_bounded_with`] with an optional stdin payload. The same bounded
/// child lifecycle and spawn accounting apply to ref transactions and reads.
///
/// Stdout is always capped at [`GIT_STDOUT_CAP`] and stderr at
/// [`GIT_STDERR_CAP`]: more than that ends the run, kills the process group and
/// returns a named "output exceeded" error. `timeout == None` (the explicit
/// `THEGN_GIT_WRITE_TIMEOUT_SECS=0` opt-out) removes the deadline only — it
/// runs under [`GIT_OPT_OUT_CEILING`] — and the output caps still apply.
#[track_caller]
pub(super) fn output_bounded_with_input(
    cmd: std::process::Command,
    args: &[&str],
    input: Option<&[u8]>,
    timeout: Option<std::time::Duration>,
) -> Result<std::process::Output> {
    output_bounded_with_input_caps(cmd, args, input, timeout, GIT_STDOUT_CAP, GIT_STDERR_CAP)
}

/// Render an output cap for the over-cap error: whole MiB when it is one,
/// bytes otherwise (the unit tests inject sub-MiB caps).
fn describe_output_cap(cap: usize) -> String {
    const MIB: usize = 1024 * 1024;
    if cap >= MIB && cap.is_multiple_of(MIB) {
        format!("{} MiB", cap / MIB)
    } else {
        format!("{cap} bytes")
    }
}

/// [`output_bounded_with_input`] with the stream caps injected — the seam the
/// unit tests drive with small caps. A stream producing more than its cap ends
/// the run (the cap itself is allowed). The caps apply whether or not a
/// `timeout` is given; `None` only swaps the deadline for
/// [`GIT_OPT_OUT_CEILING`].
#[track_caller]
fn output_bounded_with_input_caps(
    mut cmd: std::process::Command,
    args: &[&str],
    input: Option<&[u8]>,
    timeout: Option<std::time::Duration>,
    stdout_cap: usize,
    stderr_cap: usize,
) -> Result<std::process::Output> {
    use std::time::Duration;

    GIT_SPAWNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    thegn_core::git_spawn_stats::record(args);
    let timeout = timeout.unwrap_or(GIT_OPT_OUT_CEILING);

    let cancel = std::sync::atomic::AtomicBool::new(false);
    let limits = thegn_proc::Limits {
        quiesce_after_leader: Some(Duration::ZERO),
        term_grace: Duration::from_millis(200),
        reader_grace: Duration::from_millis(100),
        stdout: thegn_proc::Stream::HeadOrFail { cap: stdout_cap },
        stderr: thegn_proc::Stream::HeadOrFail { cap: stderr_cap },
        ..thegn_proc::Limits::silent(timeout)
    };
    let run = match input {
        Some(input) => {
            // A child may close stdin before consuming the payload. Keep the
            // run result so a non-zero exit still reports Git's stderr.
            let (run, _feed) = thegn_proc::run_with_input(&mut cmd, &limits, input, &cancel);
            run
        }
        None => thegn_proc::run(&mut cmd, &limits, &cancel),
    };
    match run.end {
        thegn_proc::End::Spawn(error) => Err(error.into()),
        thegn_proc::End::TimedOut => anyhow::bail!(
            "git {} timed out after {}s (killed)",
            args.join(" "),
            timeout.as_secs()
        ),
        thegn_proc::End::Supervise(error) => {
            anyhow::bail!("git {} could not be supervised: {error}", args.join(" "))
        }
        thegn_proc::End::Cancelled => {
            anyhow::bail!("git {} was unexpectedly cancelled", args.join(" "))
        }
        thegn_proc::End::OutputLimit(which) => {
            let (stream, cap) = match which {
                thegn_proc::Which::Stdout => ("stdout", stdout_cap),
                thegn_proc::Which::Stderr => ("stderr", stderr_cap),
            };
            anyhow::bail!(
                "git {} output exceeded {} on {stream} (killed)",
                args.join(" "),
                describe_output_cap(cap)
            )
        }
        thegn_proc::End::LeaderExited => {
            if run.group == thegn_proc::GroupState::Survivors {
                anyhow::bail!(
                    "git {} left processes that survived termination",
                    args.join(" ")
                );
            }
            match run.leader {
                thegn_proc::Leader::Reaped(status) => Ok(std::process::Output {
                    status,
                    stdout: run.stdout.bytes,
                    stderr: run.stderr.bytes,
                }),
                leader => anyhow::bail!("git {} was not reaped: {leader:?}", args.join(" ")),
            }
        }
    }
}

/// Parse `git status --porcelain=v1 -z --no-renames` output into
/// staged/unstaged/path rows. Shared by [`CliGit::status`] and the batched
/// [`GitBackend::glyph_reads`].
///
/// `--no-renames` is load-bearing: with rename detection on, a rename emits two
/// NUL-separated fields (`R  new\0old`), and splitting on `\0` would treat the
/// `old` path as its own entry — parsing its first two bytes as garbage
/// staged/unstaged flags and truncating the path. Disabling rename detection
/// reports the change as a plain delete + add, each a well-formed XY row, which
/// is exactly what a dirty-flag list wants.
pub(super) fn parse_status_porcelain(out: &str) -> Result<Vec<FileStatus>> {
    if !out.is_empty() && !out.ends_with('\0') {
        anyhow::bail!("status output truncated: missing final NUL");
    }
    let mut v = Vec::new();
    for entry in out.split_terminator('\0') {
        let bytes = entry.as_bytes();
        if bytes.len() < 4 || !bytes[0].is_ascii() || !bytes[1].is_ascii() || bytes[2] != b' ' {
            anyhow::bail!("malformed status record");
        }
        v.push(FileStatus {
            staged: bytes[0] as char,
            unstaged: bytes[1] as char,
            path: entry[3..].to_string(),
        });
    }
    Ok(v)
}

/// Parse NUL-framed `git diff --numstat -z` output without decoding paths lossily.
pub(crate) fn parse_numstat_z(out: &[u8]) -> Result<Vec<DiffEntry>> {
    fn count(bytes: &[u8]) -> Option<u32> {
        if bytes.is_empty() || bytes.len() > 10 || !bytes.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(bytes).ok()?.parse().ok()
    }

    let mut entries = Vec::new();
    let mut cursor = 0;
    while cursor < out.len() {
        let end = out[cursor..]
            .iter()
            .position(|byte| *byte == 0)
            .map(|offset| cursor + offset)
            .context("malformed numstat -z record: missing NUL terminator")?;
        let record = &out[cursor..end];
        cursor = end + 1;
        let first = record
            .iter()
            .position(|byte| *byte == b'\t')
            .context("malformed numstat -z record: missing fields")?;
        let second_rel = record[first + 1..]
            .iter()
            .position(|byte| *byte == b'\t')
            .context("malformed numstat -z record: missing fields")?;
        let second = first + 1 + second_rel;
        let (added, deleted) = (&record[..first], &record[first + 1..second]);
        let mut path = &record[second + 1..];
        if path.is_empty() {
            let old_end = out[cursor..]
                .iter()
                .position(|byte| *byte == 0)
                .map(|offset| cursor + offset)
                .context("malformed numstat -z rename: missing old path")?;
            anyhow::ensure!(
                old_end > cursor,
                "malformed numstat -z rename: empty old path"
            );
            cursor = old_end + 1;
            let new_end = out[cursor..]
                .iter()
                .position(|byte| *byte == 0)
                .map(|offset| cursor + offset)
                .context("malformed numstat -z rename: missing new path")?;
            anyhow::ensure!(
                new_end > cursor,
                "malformed numstat -z rename: empty new path"
            );
            path = &out[cursor..new_end];
            cursor = new_end + 1;
        }
        anyhow::ensure!(!path.is_empty(), "malformed numstat -z record: empty path");
        let path = match std::str::from_utf8(path) {
            Ok(path) => path.to_owned(),
            Err(_) => quote_c_path(path),
        };
        if added == b"-" && deleted == b"-" {
            entries.push(DiffEntry {
                added: 0,
                deleted: 0,
                path,
                binary: true,
            });
        } else {
            let (Some(added), Some(deleted)) = (count(added), count(deleted)) else {
                anyhow::bail!("malformed numstat -z record: bad line counts");
            };
            entries.push(DiffEntry {
                added,
                deleted,
                path,
                binary: false,
            });
        }
    }
    Ok(entries)
}

/// A full SHA-1 or SHA-256 object id in lowercase or uppercase hex.
fn worktree_head_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Strictly parse `git worktree list --porcelain -z` (THE-376 slice d).
///
/// Every field ends with NUL and every record ends with an empty field, so a complete listing ends with two NULs.
/// A record opens with `worktree <path>`; `HEAD <oid>`, `branch <ref>`, `detached`, `bare`, `locked[ <reason>]` and
/// `prunable[ <reason>]` follow. Unknown labels are rejected so a changed
/// grammar cannot be mistaken for a complete record.
/// The head maps as the line parser did: `branch` -> Branch (refs/heads/ stripped), `detached` -> Detached, otherwise
/// Unborn (including a bare entry).
pub(crate) fn parse_worktrees_z(out: &[u8]) -> Result<Vec<WorktreeInfo>> {
    const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
    const MAX_RECORDS: usize = 10_000;
    const MAX_RECORD_BYTES: usize = 64 * 1024;
    const MAX_PATH_BYTES: usize = 32 * 1024;
    anyhow::ensure!(
        out.len() <= MAX_OUTPUT_BYTES,
        "worktree list exceeds byte limit"
    );
    if out.is_empty() {
        return Ok(Vec::new());
    }
    anyhow::ensure!(out.ends_with(b"\0\0"), "truncated worktree list");

    let mut worktrees = Vec::new();
    let mut current: Option<WorktreeInfo> = None;
    let mut has_head = false;
    let mut has_branch = false;
    let mut has_detached = false;
    let mut has_bare = false;
    let mut has_locked = false;
    let mut has_prunable = false;
    let mut record_bytes = 0usize;
    let mut paths = std::collections::HashSet::new();
    for field in out[..out.len() - 1].split(|byte| *byte == 0) {
        record_bytes = record_bytes.saturating_add(field.len() + 1);
        anyhow::ensure!(
            record_bytes <= MAX_RECORD_BYTES,
            "worktree record exceeds byte limit"
        );
        let field = std::str::from_utf8(field).context("worktree list contains non-UTF-8 field")?;
        if field.is_empty() {
            let worktree = current
                .take()
                .context("malformed worktree list: empty record")?;
            anyhow::ensure!(
                (has_head && !has_bare) || (!has_head && has_bare),
                "worktree record has neither HEAD nor bare, or has inconsistent attributes"
            );
            anyhow::ensure!(
                worktrees.len() < MAX_RECORDS,
                "worktree list has too many records"
            );
            worktrees.push(worktree);
            has_head = false;
            has_branch = false;
            has_detached = false;
            has_bare = false;
            has_locked = false;
            has_prunable = false;
            record_bytes = 0;
            continue;
        }
        if let Some(path) = field.strip_prefix("worktree ") {
            anyhow::ensure!(
                current.is_none(),
                "malformed worktree list: nested worktree record"
            );
            anyhow::ensure!(!path.is_empty(), "malformed worktree list: empty path");
            anyhow::ensure!(
                path.len() <= MAX_PATH_BYTES,
                "worktree path exceeds byte limit"
            );
            anyhow::ensure!(paths.insert(path.to_owned()), "duplicate worktree path");
            current = Some(WorktreeInfo {
                path: path.to_string(),
                head: WorktreeHead::Unborn,
            });
            continue;
        }
        anyhow::ensure!(
            field != "worktree",
            "malformed worktree list: missing worktree path"
        );
        let worktree = current
            .as_mut()
            .context("malformed worktree list: field before worktree record")?;
        anyhow::ensure!(field != "HEAD", "malformed worktree HEAD object id");
        if let Some(oid) = field.strip_prefix("HEAD ") {
            anyhow::ensure!(!has_head, "duplicate worktree HEAD field");
            anyhow::ensure!(worktree_head_oid(oid), "malformed worktree HEAD object id");
            has_head = true;
        } else if let Some(branch) = field.strip_prefix("branch ") {
            anyhow::ensure!(has_head && !has_bare, "worktree branch before HEAD");
            anyhow::ensure!(
                !has_branch && !has_detached,
                "duplicate worktree head field"
            );
            anyhow::ensure!(!branch.is_empty(), "malformed worktree branch field");
            let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
            anyhow::ensure!(!branch.is_empty(), "malformed worktree branch field");
            worktree.head = WorktreeHead::Branch(branch.to_string());
            has_branch = true;
        } else if field == "branch" {
            anyhow::bail!("malformed worktree branch field");
        } else if field == "detached" {
            anyhow::ensure!(
                has_head && !has_bare,
                "worktree detached marker before HEAD"
            );
            anyhow::ensure!(
                !has_detached && !has_branch,
                "duplicate worktree head field"
            );
            worktree.head = WorktreeHead::Detached;
            has_detached = true;
        } else if field == "bare" {
            anyhow::ensure!(!has_bare && !has_head, "inconsistent worktree bare field");
            has_bare = true;
        } else if field == "locked" || field.starts_with("locked ") {
            anyhow::ensure!(
                has_head || has_bare,
                "worktree locked field before HEAD or bare"
            );
            anyhow::ensure!(!has_locked, "duplicate worktree locked field");
            has_locked = true;
        } else if field == "prunable" || field.starts_with("prunable ") {
            anyhow::ensure!(
                has_head || has_bare,
                "worktree prunable field before HEAD or bare"
            );
            anyhow::ensure!(!has_prunable, "duplicate worktree prunable field");
            has_prunable = true;
        } else {
            anyhow::bail!("unknown worktree field");
        }
    }
    anyhow::ensure!(current.is_none(), "truncated worktree record");
    anyhow::ensure!(!worktrees.is_empty(), "malformed worktree list");
    Ok(worktrees)
}

/// Strictly parse the legacy line-framed worktree format for compatibility tests.
#[cfg(test)]
pub(crate) fn parse_worktrees_lines(out: &str) -> Result<Vec<WorktreeInfo>> {
    if out.trim().is_empty() {
        return Ok(Vec::new());
    }

    let mut worktrees = Vec::new();
    let mut current: Option<WorktreeInfo> = None;
    let mut has_head = false;
    let mut has_bare = false;
    let mut has_head_field = false;
    let mut previous_was_blank = false;

    let lines = out.strip_suffix('\n').unwrap_or(out);
    for line in lines.split('\n') {
        if line.is_empty() {
            anyhow::ensure!(!previous_was_blank, "malformed worktree list: empty record");
            let worktree = current
                .take()
                .context("malformed worktree list: empty record")?;
            anyhow::ensure!(
                has_head ^ has_bare,
                "worktree record has neither HEAD nor bare"
            );
            worktrees.push(worktree);
            has_head = false;
            has_bare = false;
            has_head_field = false;
            previous_was_blank = true;
            continue;
        }
        previous_was_blank = false;

        if let Some(path) = line.strip_prefix("worktree ") {
            anyhow::ensure!(
                current.is_none(),
                "malformed worktree list: nested worktree record"
            );
            anyhow::ensure!(!path.is_empty(), "malformed worktree list: empty path");
            anyhow::ensure!(
                !path.starts_with('"'),
                "worktree path is quoted; this transport cannot represent it losslessly"
            );
            current = Some(WorktreeInfo {
                path: path.to_string(),
                head: WorktreeHead::Unborn,
            });
            continue;
        }
        anyhow::ensure!(
            line != "worktree",
            "malformed worktree list: missing worktree path"
        );
        let worktree = current
            .as_mut()
            .context("malformed worktree list: field before worktree record")?;
        anyhow::ensure!(line != "HEAD", "malformed worktree HEAD object id");
        anyhow::ensure!(
            has_head || has_bare || line.starts_with("HEAD ") || line == "bare",
            "worktree field before HEAD"
        );
        if let Some(oid) = line.strip_prefix("HEAD ") {
            anyhow::ensure!(!has_head && !has_bare, "duplicate worktree HEAD field");
            anyhow::ensure!(worktree_head_oid(oid), "malformed worktree HEAD object id");
            has_head = true;
        } else if line == "bare" {
            anyhow::ensure!(!has_bare && !has_head, "duplicate worktree bare field");
            has_bare = true;
        } else if let Some(branch) = line.strip_prefix("branch ") {
            anyhow::ensure!(has_head, "worktree head field before HEAD");
            anyhow::ensure!(!has_head_field, "duplicate worktree head field");
            anyhow::ensure!(!branch.is_empty(), "malformed worktree branch field");
            let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
            anyhow::ensure!(!branch.is_empty(), "malformed worktree branch field");
            worktree.head = WorktreeHead::Branch(branch.to_string());
            has_head_field = true;
        } else if line == "branch" {
            anyhow::bail!("malformed worktree branch field");
        } else if line == "detached" {
            anyhow::ensure!(has_head, "worktree head field before HEAD");
            anyhow::ensure!(!has_head_field, "duplicate worktree head field");
            worktree.head = WorktreeHead::Detached;
            has_head_field = true;
        }
    }

    if let Some(worktree) = current {
        anyhow::ensure!(
            has_head ^ has_bare,
            "worktree record has neither HEAD nor bare"
        );
        worktrees.push(worktree);
    }
    anyhow::ensure!(!worktrees.is_empty(), "malformed worktree list");
    Ok(worktrees)
}

fn quote_c_path(bytes: &[u8]) -> String {
    let mut quoted = String::from("\"");
    for byte in bytes {
        match byte {
            b'"' => quoted.push_str("\\\""),
            b'\\' => quoted.push_str("\\\\"),
            b'\x07' => quoted.push_str("\\a"),
            b'\x08' => quoted.push_str("\\b"),
            b'\t' => quoted.push_str("\\t"),
            b'\n' => quoted.push_str("\\n"),
            b'\x0b' => quoted.push_str("\\v"),
            b'\x0c' => quoted.push_str("\\f"),
            b'\r' => quoted.push_str("\\r"),
            0..=0x1f | 0x7f..=u8::MAX => {
                use std::fmt::Write as _;
                write!(quoted, "\\{byte:03o}").unwrap();
            }
            _ => quoted.push(char::from(*byte)),
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
fn unquote_c_path(path: &str) -> Option<Vec<u8>> {
    let bytes = path.as_bytes();
    if !(bytes.len() >= 2 && bytes.first() == Some(&b'"') && bytes.last() == Some(&b'"')) {
        return Some(bytes.to_vec());
    }
    let mut decoded = Vec::with_capacity(bytes.len() - 2);
    let mut i = 1;
    while i + 1 < bytes.len() {
        if bytes[i] != b'\\' {
            // A quote before the final byte means this is not one complete
            // C-quoted token (for example Git's quoted rename spelling).
            if bytes[i] == b'"' {
                return None;
            }
            decoded.push(bytes[i]);
            i += 1;
            continue;
        }
        i += 1;
        let escaped = *bytes.get(i)?;
        match escaped {
            b'"' | b'\\' => decoded.push(escaped),
            b't' => decoded.push(b'\t'),
            b'n' => decoded.push(b'\n'),
            b'r' => decoded.push(b'\r'),
            b'a' => decoded.push(0x07),
            b'b' => decoded.push(0x08),
            b'v' => decoded.push(0x0b),
            b'f' => decoded.push(0x0c),
            b'0'..=b'7' => {
                let mut value = u16::from(escaped - b'0');
                let mut digits = 1;
                while digits < 3 && i + 1 < bytes.len() - 1 && (b'0'..=b'7').contains(&bytes[i + 1])
                {
                    i += 1;
                    value = value * 8 + u16::from(bytes[i] - b'0');
                    digits += 1;
                }
                decoded.push(u8::try_from(value).ok()?);
            }
            _ => return None,
        }
        i += 1;
    }
    Some(decoded)
}

/// A typed line-count observation for a diff total.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffCount {
    Exact(u32),
    Binary,
    Capped,
    Unavailable,
}

impl Default for DiffCount {
    fn default() -> Self {
        Self::Exact(0)
    }
}

/// Convert per-file rows into typed added/deleted totals. Mixed text/binary
/// diffs retain their exact text-line sums; binary-only diffs report `Binary`.
pub fn typed_totals(entries: Result<&[DiffEntry]>) -> (DiffCount, DiffCount) {
    let Ok(entries) = entries else {
        return (DiffCount::Unavailable, DiffCount::Unavailable);
    };
    let mut added = 0u32;
    let mut deleted = 0u32;
    let mut added_capped = false;
    let mut deleted_capped = false;
    let mut text_rows = 0usize;
    let mut binary_rows = 0usize;
    for entry in entries {
        if entry.binary {
            binary_rows += 1;
            continue;
        }
        text_rows += 1;
        match added.checked_add(entry.added) {
            Some(total) => added = total,
            None => {
                added = u32::MAX;
                added_capped = true;
            }
        }
        match deleted.checked_add(entry.deleted) {
            Some(total) => deleted = total,
            None => {
                deleted = u32::MAX;
                deleted_capped = true;
            }
        }
    }
    let added = if added_capped {
        DiffCount::Capped
    } else if text_rows == 0 && binary_rows > 0 {
        DiffCount::Binary
    } else {
        DiffCount::Exact(added)
    };
    let deleted = if deleted_capped {
        DiffCount::Capped
    } else if text_rows == 0 && binary_rows > 0 {
        DiffCount::Binary
    } else {
        DiffCount::Exact(deleted)
    };
    (added, deleted)
}

/// Sum a `git diff --numstat -z` output into `(added, deleted)` line totals.
/// Binary files contribute nothing; malformed output is an error. Totals
/// saturate at `u32::MAX`, exactly like the native backend, so the result never
/// depends on the build profile or backend. Shared by the batched
/// [`GitBackend::glyph_reads`] sidebar diff-stat reads.
#[cfg(test)]
pub(crate) fn sum_numstat(out: &[u8]) -> Result<(u32, u32)> {
    let entries = parse_numstat_z(out)?;
    Ok(sum_entries(&entries))
}

pub(crate) fn typed_numstat_z(out: &[u8]) -> Result<(DiffCount, DiffCount)> {
    let entries = parse_numstat_z(out)?;
    Ok(typed_totals(Ok(&entries)))
}

/// Saturating `(added, deleted)` totals of per-file rows (shared by both backends).
#[cfg(test)]
pub(crate) fn sum_entries(entries: &[DiffEntry]) -> (u32, u32) {
    entries.iter().fold((0u32, 0u32), |(a, d), e| {
        (a.saturating_add(e.added), d.saturating_add(e.deleted))
    })
}

/// Parse `git rev-list --left-right --count @{u}...HEAD` output
/// (`"<behind>\t<ahead>"`) into `(ahead, behind)`. Shared by
/// [`CliGit::ahead_behind`] and the batched [`GitBackend::glyph_reads`].
fn parse_ahead_behind(out: &str) -> Option<(usize, usize)> {
    let mut it = out.split_whitespace();
    let behind = it.next().and_then(|s| s.parse().ok());
    let ahead = it.next().and_then(|s| s.parse().ok());
    match (ahead, behind) {
        (Some(a), Some(b)) => Some((a, b)),
        _ => None,
    }
}

/// Backstop staleness bound for [`glyph_base`]'s per-loc cache. A repo's default
/// branch is effectively immutable, so this only bounds how long a repo that
/// *gained* an `origin/HEAD` mid-session keeps serving the `main`/`master`
/// fallback.
const GLYPH_BASE_TTL: std::time::Duration = std::time::Duration::from_secs(60);
const GLYPH_BASE_FAILURE_BACKOFF: std::time::Duration = std::time::Duration::from_secs(3);
const GLYPH_BASE_CACHE_CAPACITY: usize = 256;
/// Minimum retention for print-validated bases. This must exceed the host's
/// quiet-row rescan gap so a print hit can reuse the cached base instead of
/// spawning origin/HEAD and branch probes on every safety rescan.
const GLYPH_BASE_PRINT_IDLE_TTL: std::time::Duration = std::time::Duration::from_secs(600);
static GLYPH_BASE_RESCAN_BOUND_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Note the longest gap the host may leave between two reads of one row's
/// glyph base. The value only adjusts cache retention; it performs no I/O.
pub fn note_glyph_rescan_bound(bound: std::time::Duration) {
    let bound_ms = bound.as_millis().min(u128::from(u64::MAX)) as u64;
    GLYPH_BASE_RESCAN_BOUND_MS.store(bound_ms, std::sync::atomic::Ordering::Relaxed);
}

/// Process-global cache of [`glyph_base`]'s resolution, keyed by full execution
/// authority and placement path (with sensitive remote fields hashed).
/// The glyph scan re-runs for the active worktree on every hydration, so probing
/// per scan would put a subprocess — and, for a bridged loc, a whole round trip —
/// on the hot path. Mirrors the shape of the host's `branch_cache`.
#[allow(clippy::type_complexity)]
fn base_cache() -> &'static std::sync::Mutex<
    std::collections::HashMap<RepoExecutionIdentity, (Option<String>, std::time::Instant, BaseKey)>,
> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<
            std::collections::HashMap<
                RepoExecutionIdentity,
                (Option<String>, std::time::Instant, BaseKey),
            >,
        >,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn failed_base_cache()
-> &'static std::sync::Mutex<std::collections::HashMap<RepoExecutionIdentity, std::time::Instant>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<RepoExecutionIdentity, std::time::Instant>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Opaque key for one repository execution placement. The digest prevents SSH
/// identity/config and provider control arguments from reaching cache storage.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RepoExecutionIdentity(String);

fn repo_execution_identity(loc: &GitLoc) -> RepoExecutionIdentity {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    let mut feed = |part: &[u8]| {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    };
    match loc {
        GitLoc::Local(path) => {
            feed(b"local");
            let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            feed(canonical.as_os_str().as_encoded_bytes());
            // Resolve linked worktrees' .git pointer, then use the gitdir's
            // stable filesystem identity. Directory mtime/length are unstable:
            // ordinary index refreshes change them.
            let git_entry = canonical.join(".git");
            let git_entry = std::fs::read_to_string(&git_entry)
                .ok()
                .and_then(|contents| {
                    contents
                        .strip_prefix("gitdir: ")
                        .map(|path| path.trim().to_owned())
                })
                .map(std::path::PathBuf::from)
                .map(|path| {
                    if path.is_absolute() {
                        path
                    } else {
                        canonical.join(path)
                    }
                })
                .unwrap_or(git_entry);
            let git_entry = std::fs::canonicalize(&git_entry).unwrap_or(git_entry);
            feed(git_entry.as_os_str().as_encoded_bytes());
            if let Some(identity) = thegn_core::util::file_identity(&git_entry) {
                feed(identity.as_bytes());
            }
        }
        GitLoc::Remote { ssh, path } => {
            feed(b"ssh");
            feed(ssh.host.as_bytes());
            feed(&ssh.port.to_be_bytes());
            feed(&[u8::from(ssh.forward_agent)]);
            feed(ssh.ssh_config.as_deref().unwrap_or("").as_bytes());
            feed(ssh.jump_host.as_deref().unwrap_or("").as_bytes());
            feed(ssh.identity.as_deref().unwrap_or("").as_bytes());
            feed(&(ssh.extra_args.len() as u64).to_be_bytes());
            for arg in &ssh.extra_args {
                feed(arg.as_bytes());
            }
            feed(path.as_bytes());
        }
        GitLoc::Provider {
            control_prefix,
            path,
        } => {
            feed(b"provider");
            feed(&(control_prefix.len() as u64).to_be_bytes());
            for arg in control_prefix {
                feed(arg.as_bytes());
            }
            feed(path.as_bytes());
        }
    }
    RepoExecutionIdentity(thegn_core::util::hex_lower(hash.finalize()))
}

/// Whether the cached base must be re-probed now, or can be served as-is. Pure,
/// so it's unit-tested. Same shape as the host's `branch_cache::should_refetch`.
fn should_reprobe_base(cached_age: Option<std::time::Duration>, ttl: std::time::Duration) -> bool {
    match cached_age {
        None => true,
        Some(age) => age >= ttl,
    }
}

/// Decide the branch-stat base from the two probes. Pure, so it's unit-tested
/// without a repo. Mirrors the order in `thegn_core::worktree::default_branch` /
/// `cmd::diff::default_branch`: `origin/HEAD` with the remote stripped, else
/// `main`/`master`.
///
/// The `origin/`-stripped name is used only when that **local** branch actually
/// exists; otherwise the remote-tracking name is kept, for a repo whose trunk is
/// not checked out locally. `None` means "no base resolvable" — the caller skips
/// the diff and reports no badge.
fn base_from_probe(origin_head: Option<&str>, has_local: impl Fn(&str) -> bool) -> Option<String> {
    // A repository can name a branch starting with `-` (via a hand-edited
    // symref or an unpacked ref), so validate the resolved base before any
    // consumer can place it in git argv.
    if let Some(r) = origin_head.map(str::trim).filter(|s| !s.is_empty()) {
        let local = r.strip_prefix("origin/").unwrap_or(r);
        let selected = if has_local(local) { local } else { r };
        return op::revision(selected).ok().map(str::to_string);
    }
    ["main", "master"]
        .into_iter()
        .find(|b| has_local(b))
        .and_then(|b| op::revision(b).ok())
        .map(str::to_string)
}

/// The base ref the sidebar's branch stat diffs against: the repo's **local**
/// default branch, so the badge means "this branch's own work over the trunk"
/// and agrees with what `thegn diff` and the in-app diff viewer show.
///
/// Deliberately NOT `origin/HEAD`: that is the last-*pushed* trunk, so a local
/// `main` sitting N unpushed commits ahead leaks its whole backlog into every
/// worktree branched off it — every row then shows the same number instead of
/// its own work. (`↑ahead` already carries the unpushed count.)
///
/// Runs through [`run_status`], so it resolves over the bridge as well as
/// locally. Cached per loc ([`GLYPH_BASE_TTL`]) — the probes are cheap but the
/// scan is hot.
fn glyph_base(loc: &GitLoc) -> Option<String> {
    purge_glyph_base_caches(std::time::Instant::now());
    let key = repo_execution_identity(loc);
    // A plain local worktree is validated by what the probe reads (the
    // `origin/HEAD` symref, the candidate loose heads, packed-refs) instead of a
    // clock: an unchanged print means the probe answers the same, so the 60 s
    // re-probe (two forks per active worktree per minute, THE-718) is skipped.
    // No print (remote/bridged loc, reftable, no resolvable git dir) keeps the TTL.
    let print = match loc {
        GitLoc::Local(p) if crate::bridge::for_loc(loc).is_none() => {
            thegn_core::git_memo::base_refs_print(p)
        }
        _ => None,
    };
    {
        let mut cache = base_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(base) =
            cached_glyph_base(&mut cache, &key, print.as_ref(), std::time::Instant::now())
        {
            return base;
        }
    }
    {
        let failed = failed_base_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if failed
            .get(&key)
            .is_some_and(|at| base_probe_backoff_active(at.elapsed()))
        {
            return None;
        }
    }
    let observed_generation = GLYPH_BASE_GENERATION.load(std::sync::atomic::Ordering::Acquire);
    let origin_result = run_status(
        loc,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    );
    let origin_head = match origin_result {
        Ok((0, out)) => Some(out.trim().to_string()),
        Ok((1, _)) => None, // no origin/HEAD is an expected observation
        _ => {
            record_base_probe_failure(key);
            return None;
        }
    };
    let probe_failed = std::cell::Cell::new(false);
    let base = base_from_probe(origin_head.as_deref(), |b| {
        match run_status(
            loc,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{b}"),
            ],
        ) {
            Ok((0, _)) => true,
            Ok((1, _)) => false, // candidate branch absent
            _ => {
                probe_failed.set(true);
                false
            }
        }
    });
    if probe_failed.get() {
        record_base_probe_failure(key);
        return None;
    }
    let mut cache = base_cache().lock().unwrap_or_else(|e| e.into_inner());
    let current_generation = GLYPH_BASE_GENERATION.load(std::sync::atomic::Ordering::Acquire);
    let stored = store_glyph_base(
        &mut cache,
        key.clone(),
        (base.clone(), std::time::Instant::now(), print),
        observed_generation,
        current_generation,
    );
    drop(cache);
    if !stored {
        return base;
    }
    failed_base_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&key);
    base
}

/// Amortised cleanup keeps the bounded caches from retaining unreachable
/// identities indefinitely. The full scan is limited to once per TTL and each
/// cache is capped at 256 entries.
fn purge_glyph_base_caches(now: std::time::Instant) {
    static ORIGIN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    static LAST_PURGE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let origin = ORIGIN.get_or_init(|| now);
    let elapsed_ms = now
        .saturating_duration_since(*origin)
        .as_millis()
        .min(u128::from(u64::MAX)) as u64;
    let ttl_ms = GLYPH_BASE_TTL.as_millis() as u64;
    let mut previous = LAST_PURGE_MS.load(std::sync::atomic::Ordering::Relaxed);
    loop {
        if elapsed_ms.saturating_sub(previous) < ttl_ms {
            return;
        }
        match LAST_PURGE_MS.compare_exchange_weak(
            previous,
            elapsed_ms,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(current) => previous = current,
        }
    }

    let mut bases = base_cache().lock().unwrap_or_else(|e| e.into_inner());
    let mut failures = failed_base_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    purge_expired_glyph_bases(
        &mut bases,
        &mut failures,
        now,
        effective_print_idle_ttl(
            GLYPH_BASE_RESCAN_BOUND_MS.load(std::sync::atomic::Ordering::Relaxed),
        ),
    );
}

/// Keep print-validated entries through the host's quiet-row rescan gap, with
/// one glyph-base TTL of margin for the model tick and purge amortisation.
fn effective_print_idle_ttl(noted_ms: u64) -> std::time::Duration {
    std::time::Duration::from_millis(noted_ms)
        .saturating_add(GLYPH_BASE_TTL)
        .max(GLYPH_BASE_PRINT_IDLE_TTL)
}

fn purge_expired_glyph_bases(
    bases: &mut std::collections::HashMap<
        RepoExecutionIdentity,
        (Option<String>, std::time::Instant, BaseKey),
    >,
    failures: &mut std::collections::HashMap<RepoExecutionIdentity, std::time::Instant>,
    now: std::time::Instant,
    print_idle_ttl: std::time::Duration,
) {
    bases.retain(|_, (_, at, print)| {
        let max_age = if print.is_some() {
            print_idle_ttl
        } else {
            GLYPH_BASE_TTL
        };
        now.saturating_duration_since(*at) < max_age
    });
    failures.retain(|_, at| now.saturating_duration_since(*at) < GLYPH_BASE_FAILURE_BACKOFF);
}

/// Invalidate a repository's cached glyph base after a successful location or
/// repository mutation. The key is opaque and contains no raw authority data.
pub fn invalidate_glyph_base(loc: &GitLoc) {
    invalidate_glyph_base_identity(repo_execution_identity(loc));
}

fn invalidate_glyph_base_identity(key: RepoExecutionIdentity) {
    let mut bases = base_cache().lock().unwrap_or_else(|e| e.into_inner());
    GLYPH_BASE_GENERATION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    bases.remove(&key);
    drop(bases);
    failed_base_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&key);
}

static GLYPH_BASE_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn store_glyph_base(
    cache: &mut std::collections::HashMap<
        RepoExecutionIdentity,
        (Option<String>, std::time::Instant, BaseKey),
    >,
    key: RepoExecutionIdentity,
    entry: (Option<String>, std::time::Instant, BaseKey),
    observed_generation: u64,
    current_generation: u64,
) -> bool {
    if observed_generation != current_generation {
        return false;
    }
    if cache.len() >= GLYPH_BASE_CACHE_CAPACITY
        && !cache.contains_key(&key)
        && let Some(evict) = cache
            .iter()
            .filter(|(_, (_, at, _))| at.elapsed() >= GLYPH_BASE_TTL)
            .min_by_key(|(_, (_, at, _))| *at)
            .or_else(|| cache.iter().min_by_key(|(_, (_, at, _))| *at))
            .map(|(key, _)| key.clone())
    {
        cache.remove(&evict);
    }
    cache.insert(key, entry);
    true
}

fn record_base_probe_failure(key: RepoExecutionIdentity) {
    let mut failed = failed_base_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if failed.len() >= GLYPH_BASE_CACHE_CAPACITY
        && !failed.contains_key(&key)
        && let Some(evict) = failed
            .iter()
            .min_by_key(|(_, at)| *at)
            .map(|(key, _)| key.clone())
    {
        failed.remove(&evict);
    }
    failed.insert(key, std::time::Instant::now());
}

fn base_probe_backoff_active(age: std::time::Duration) -> bool {
    age < GLYPH_BASE_FAILURE_BACKOFF
}

fn cached_glyph_base(
    cache: &mut std::collections::HashMap<
        RepoExecutionIdentity,
        (Option<String>, std::time::Instant, BaseKey),
    >,
    key: &RepoExecutionIdentity,
    print: Option<&thegn_core::git_memo::BaseRefsPrint>,
    now: std::time::Instant,
) -> Option<Option<String>> {
    let (base, at, stored) = cache.get_mut(key)?;
    if !base_entry_valid(print, stored.as_ref(), now.saturating_duration_since(*at)) {
        return None;
    }
    if matches!((print, stored.as_ref()), (Some(current), Some(previous)) if current == previous) {
        *at = now;
    }
    Some(base.clone())
}

/// What a cached default-base resolution was validated by when stored.
type BaseKey = Option<thegn_core::git_memo::BaseRefsPrint>;

/// Whether a cached resolution may be served: by an equal refs print when both
/// sides have one, otherwise by the TTL. Pure.
fn base_entry_valid(
    now: Option<&thegn_core::git_memo::BaseRefsPrint>,
    stored: Option<&thegn_core::git_memo::BaseRefsPrint>,
    age: std::time::Duration,
) -> bool {
    match (now, stored) {
        (Some(a), Some(b)) => a == b,
        _ => !should_reprobe_base(Some(age), GLYPH_BASE_TTL),
    }
}

/// The per-worktree git dir whose pseudo-ref FILES answer `merge_state` by
/// `stat`, or `None` when they cannot be trusted to: a remote/provider/bridged
/// loc, no resolvable `.git`, or the reftable backend (MERGE_HEAD,
/// CHERRY_PICK_HEAD and REVERT_HEAD live in the table there, so a missing file
/// would read as "nothing in progress").
fn stat_gitdir(loc: &GitLoc) -> Option<std::path::PathBuf> {
    match loc {
        GitLoc::Local(p)
            if crate::bridge::for_loc(loc).is_none() && !thegn_core::git_memo::is_reftable(p) =>
        {
            thegn_core::git_memo::git_dir(p)
        }
        _ => None,
    }
}

/// The bridged glyph batch's branch read. `symbolic-ref` (not `rev-parse
/// --abbrev-ref HEAD`) so an unborn branch — a worktree with no commits yet —
/// still names its branch, matching the local CLI/gix reads.
const GLYPH_BRANCH_ARGV: [&str; 4] = ["symbolic-ref", "--quiet", "--short", "HEAD"];

/// Map a `GLYPH_BRANCH_ARGV` result to the branch glyph: exit 0 is the
/// branch name, exit 1 is a detached HEAD (reported as `"HEAD"`, like the
/// other backends), anything else is a failed read. Pure.
fn glyph_branch_from_symbolic_ref(exit: i32, stdout: &str, stderr: &str) -> Result<String> {
    match exit {
        0 => Ok(stdout.trim().to_string()),
        1 => Ok("HEAD".to_string()),
        _ => Err(anyhow::anyhow!(
            "git symbolic-ref HEAD failed (exit {exit}): {}",
            stderr.trim()
        )),
    }
}

/// Classify `git config --get branch.<b>.merge` when the branch has no
/// resolvable tracking ref: exit 1 (key absent) is the genuine no-upstream
/// state, exit 0 (merge ref configured but unmappable) and any other exit (a
/// config read error, e.g. 3 for an unparsable file) are failed reads, so the
/// caller keeps its last-known counts. Pure.
fn no_upstream_from_merge_config(code: i32) -> Result<Option<(usize, usize)>> {
    match code {
        1 => Ok(None),
        0 => anyhow::bail!("configured upstream cannot be resolved to a tracking ref"),
        _ => anyhow::bail!("git config --get branch merge exited with status {code}"),
    }
}

/// The bridged half of [`GitBackend::glyph_reads`]: for a **bridged** loc the
/// reads ride ONE `exec.batch` over the persistent connection instead of two
/// bridge RPCs plus a per-op `sprite exec` spawn for ahead-behind. `None`
/// when the loc has no bridge (the caller composes local reads). A transport
/// failure degrades every field to `Err` so the caller reuses its prior cached
/// row (see the host's `merge_glyph_scan`).
fn bridged_glyph_reads(loc: &GitLoc, include_submodules: bool) -> Option<GlyphReads> {
    // Resolved before the batch is built (cached per loc, so this is a round trip
    // only on a cache miss). `None` = no base resolvable: the diff is skipped
    // entirely rather than run against a ref that doesn't exist.
    let base = glyph_base(loc);
    if let Some(b) = crate::bridge::for_loc(loc) {
        let branch_range = base.as_ref().map(|b| format!("{b}...HEAD"));
        let mut specs: Vec<Vec<&str>> = vec![
            vec![
                "status",
                "--porcelain=v1",
                "-z",
                "--no-renames",
                "--ignore-submodules=dirty",
            ],
            vec!["rev-list", "--left-right", "--count", "@{u}...HEAD"],
            GLYPH_BRANCH_ARGV.to_vec(),
            // Uncommitted working-tree stat (staged + unstaged) vs HEAD.
            vec![
                "diff",
                "--ignore-submodules=all",
                "--no-ext-diff",
                "--no-textconv",
                "--numstat",
                "-z",
                "--no-renames",
                "HEAD",
            ],
        ];
        // Total branch change vs the repo's LOCAL default branch; a non-zero
        // exit is "no base" — data, not an error. Keep its index explicit so
        // the optional submodule read can be omitted without shifting it.
        let branch_diff_idx = if let Some(range) = &branch_range {
            let idx = specs.len();
            specs.push(vec![
                "diff",
                "--ignore-submodules=all",
                "--no-ext-diff",
                "--no-textconv",
                "--numstat",
                "-z",
                "--no-renames",
                range.as_str(),
            ]);
            Some(idx)
        } else {
            None
        };
        let meta_ahead_behind_range = base.as_ref().map(|base| format!("{base}...HEAD"));
        let meta_ahead_behind_idx = meta_ahead_behind_range.as_ref().map(|range| {
            let idx = specs.len();
            specs.push(vec!["rev-list", "--left-right", "--count", range.as_str()]);
            idx
        });
        let meta_log_idx = {
            let idx = specs.len();
            specs.push(vec!["log", "-1", "--format=%ct%x00%an%x00%s", "HEAD"]);
            idx
        };
        let gitlinks_idx = if include_submodules {
            let idx = specs.len();
            specs.push(vec!["ls-files", "--stage", "-z", "--"]);
            Some(idx)
        } else {
            None
        };
        let want = specs.len();
        let cmds: Vec<Vec<String>> = specs
            .iter()
            .map(|args| bridge_git_argv(loc, args))
            .collect();
        match b.exec_batch(&cmds, &[]) {
            Ok(r) if r.len() == want => {
                // A non-zero exit means "no upstream" — data, not an error.
                let ahead_behind = Ok((r[1].exit == 0)
                    .then(|| parse_ahead_behind(&r[1].stdout))
                    .flatten());
                let branch = glyph_branch_from_symbolic_ref(r[2].exit, &r[2].stdout, &r[2].stderr);
                let uncommitted = if r[3].exit == 0 {
                    typed_numstat_z(r[3].stdout.as_bytes())
                } else {
                    Err(anyhow::anyhow!("git diff failed: {}", r[3].stderr.trim()))
                };
                // Absent when no base resolved (the 5th command wasn't sent).
                let branch_diff = if let Some(idx) = branch_diff_idx {
                    r.get(idx)
                        .filter(|res| res.exit == 0)
                        .map(|res| typed_numstat_z(res.stdout.as_bytes()))
                        .transpose()
                } else {
                    Ok(None)
                };
                let submodule_dirty = match gitlinks_idx {
                    None => Ok(false),
                    Some(idx) => match r.get(idx) {
                        Some(res) if res.exit == 0 => submodule::parse_stage_gitlinks(&res.stdout)
                            .map(|gitlinks| !gitlinks.is_empty())
                            .map_err(|error| anyhow::anyhow!(error)),
                        Some(res) => Err(anyhow::anyhow!(
                            "git ls-files --stage failed: {}",
                            res.stderr.trim()
                        )),
                        None => Err(anyhow::anyhow!(
                            "git ls-files --stage result missing from batch"
                        )),
                    },
                };
                let status = if r[0].exit == 0 {
                    parse_status_porcelain(&r[0].stdout)
                } else {
                    Err(anyhow::anyhow!("git status failed: {}", r[0].stderr.trim()))
                };
                let dirty_files = status
                    .as_ref()
                    .map(|status| {
                        branch_meta::dirty_count(status.len(), branch_meta::META_COUNT_CAP)
                    })
                    .map_err(|error| anyhow::anyhow!("{error}"));
                let meta = (|| -> Result<BranchMeta> {
                    let detached = branch.as_ref().is_ok_and(|branch| branch == "HEAD");
                    let meta_ahead_behind = if detached {
                        None
                    } else if let Some(idx) = meta_ahead_behind_idx {
                        let result = r.get(idx).context("git rev-list metadata result missing")?;
                        anyhow::ensure!(
                            result.exit == 0,
                            "git rev-list metadata failed: {}",
                            result.stderr.trim()
                        );
                        Some(
                            branch_meta::parse_ahead_behind(
                                &result.stdout,
                                branch_meta::META_COUNT_CAP,
                            )
                            .context("git rev-list metadata was malformed")?,
                        )
                    } else {
                        None
                    };
                    let log_result = r
                        .get(meta_log_idx)
                        .context("git log metadata result missing")?;
                    anyhow::ensure!(
                        log_result.exit == 0,
                        "git log metadata failed: {}",
                        log_result.stderr.trim()
                    );
                    let log = branch_meta::parse_log_record(log_result.stdout.as_bytes())?;
                    let dirty_files = dirty_files?;
                    Ok(branch_meta::from_parts(meta_ahead_behind, log, dirty_files))
                })();
                return Some(GlyphReads {
                    dirty: status
                        .as_ref()
                        .map(|status| !status.is_empty())
                        .map_err(|error| anyhow::anyhow!("{error}")),
                    ahead_behind,
                    branch,
                    uncommitted,
                    branch_diff,
                    submodule_dirty,
                    meta,
                });
            }
            _ => {
                let err = || anyhow::anyhow!("bridge exec.batch failed");
                return Some(GlyphReads {
                    dirty: Err(err()),
                    ahead_behind: Err(err()),
                    branch: Err(err()),
                    uncommitted: Err(err()),
                    branch_diff: Err(err()),
                    submodule_dirty: Err(err()),
                    meta: Err(err()),
                });
            }
        }
    }
    None
}

/// The local half of [`GitBackend::glyph_reads`]: this backend's own
/// is_dirty / ahead_behind / current_branch plus the CLI `--numstat` diffs
/// (cheap, and run off the loop in the host's `thread::scope` glyph scan).
fn local_glyph_reads(
    git: &(impl GitBackend + ?Sized),
    loc: &GitLoc,
    include_submodules: bool,
) -> GlyphReads {
    let base = glyph_base(loc);
    let branch = git.current_branch(loc);
    let dirty_and_count = git.dirty_and_count(loc, branch_meta::META_COUNT_CAP);
    let detached = branch.as_ref().is_ok_and(|branch| branch == "HEAD");
    let meta = branch_meta::with_dirty(
        if loc.is_remote() || local_cli(loc) {
            branch_meta::cli(loc, base.as_deref(), detached)
        } else {
            branch_meta::gix(loc, base.as_deref())
        },
        dirty_and_count
            .as_ref()
            .map(|(_, count)| *count)
            .map_err(|error| anyhow::anyhow!("{error}")),
    );
    GlyphReads {
        dirty: dirty_and_count.map(|(dirty, _)| dirty),
        ahead_behind: git.ahead_behind(loc),
        branch,
        uncommitted: if local_cli(loc) {
            run_status_bytes(
                loc,
                &[
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--numstat",
                    "-z",
                    "--no-renames",
                    "HEAD",
                ],
                true,
            )
            .and_then(|out| {
                anyhow::ensure!(
                    out.status.success(),
                    "git diff --numstat HEAD failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
                typed_numstat_z(&out.stdout)
            })
        } else {
            run_status(
                loc,
                &[
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--numstat",
                    "-z",
                    "--no-renames",
                    "HEAD",
                ],
            )
            .and_then(|(exit, out)| {
                anyhow::ensure!(exit == 0, "git diff --numstat HEAD failed");
                typed_numstat_z(out.as_bytes())
            })
        },
        branch_diff: match &base {
            Some(b) if local_cli(loc) => run_status_bytes(
                loc,
                &[
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--numstat",
                    "-z",
                    "--no-renames",
                    &format!("{b}...HEAD"),
                ],
                true,
            )
            .and_then(|out| {
                out.status
                    .success()
                    .then(|| typed_numstat_z(&out.stdout))
                    .transpose()
            }),
            Some(b) => run_status(
                loc,
                &[
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--numstat",
                    "-z",
                    "--no-renames",
                    &format!("{b}...HEAD"),
                ],
            )
            .and_then(|(exit, out)| {
                (exit == 0)
                    .then(|| typed_numstat_z(out.as_bytes()))
                    .transpose()
            }),
            // No base resolvable — "no badge", not an error.
            None => Ok(None),
        },
        submodule_dirty: if include_submodules {
            git.submodule_states(loc)
                .map(|states| submodule::dirty_from_states(&states))
        } else {
            Ok(false)
        },
        meta,
    }
}

/// `(added, deleted)` for `spec`, natively where gix can serve it and via the
/// `git` CLI otherwise.
///
/// This is the read that dominated the audit: `git diff --numstat <base>...HEAD`
/// is a merge-base plus a whole-tree diff, and the glyph scan runs it per
/// refresh. See [`native_diff`] for why the native path needs no new dependency.
fn numstat_totals(loc: &GitLoc, spec: &str) -> Result<(DiffCount, DiffCount)> {
    if !loc.is_remote()
        && let Ok(t) = native_diff::totals(loc.path(), spec)
    {
        return Ok(t);
    }
    if local_cli(loc) {
        let out = run_status_bytes(
            loc,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--numstat",
                "-z",
                "--no-renames",
                spec,
            ],
            true,
        )?;
        anyhow::ensure!(
            out.status.success(),
            "git diff --numstat {spec} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        typed_numstat_z(&out.stdout)
    } else {
        let (exit, out) = run_status(
            loc,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--numstat",
                "-z",
                "--no-renames",
                spec,
            ],
        )?;
        anyhow::ensure!(exit == 0, "git diff --numstat {spec} failed");
        typed_numstat_z(out.as_bytes())
    }
}

/// The gix backend's glyph reads: [`local_glyph_reads`]'s shape, but with the
/// two `--numstat` diffs served natively instead of by a subprocess each.
fn gix_glyph_reads(git: &GixGit, loc: &GitLoc, include_submodules: bool) -> GlyphReads {
    let base = glyph_base(loc);
    let branch = git.current_branch(loc);
    let dirty_and_count = git.dirty_and_count(loc, branch_meta::META_COUNT_CAP);
    let meta = branch_meta::with_dirty(
        if loc.is_remote() {
            branch_meta::cli(
                loc,
                base.as_deref(),
                branch.as_ref().is_ok_and(|b| b == "HEAD"),
            )
        } else {
            branch_meta::gix(loc, base.as_deref())
        },
        dirty_and_count
            .as_ref()
            .map(|(_, count)| *count)
            .map_err(|error| anyhow::anyhow!("{error}")),
    );
    GlyphReads {
        dirty: dirty_and_count.map(|(dirty, _)| dirty),
        ahead_behind: git.ahead_behind(loc),
        branch,
        uncommitted: numstat_totals(loc, "HEAD"),
        branch_diff: match &base {
            Some(b) => numstat_totals(loc, &format!("{b}...HEAD")).map(Some),
            // No base resolvable — "no badge", not an error.
            None => Ok(None),
        },
        submodule_dirty: if include_submodules {
            git.submodule_states(loc)
                .map(|states| submodule::dirty_from_states(&states))
        } else {
            Ok(false)
        },
        meta,
    }
}

/// The result of [`GitBackend::glyph_reads`]: each field independently `Ok`/`Err` so a
/// partial failure degrades only that glyph, matching the per-read error handling
/// the host's `merge_glyph_scan` already expects.
pub struct GlyphReads {
    pub dirty: Result<bool>,
    pub ahead_behind: Result<Option<(usize, usize)>>,
    pub branch: Result<String>,
    /// Uncommitted working-tree change (added, deleted) vs HEAD.
    pub uncommitted: Result<(DiffCount, DiffCount)>,
    /// Total branch change (added, deleted) vs the repo's **local** default
    /// branch (see `glyph_base` — deliberately not `origin/HEAD`, so an
    /// unpushed trunk doesn't leak its backlog into every row). `None` when no
    /// base is resolvable.
    pub branch_diff: Result<Option<(DiffCount, DiffCount)>>,
    /// Whether any gitlink is moved, dirty, untracked, diverged, conflicted,
    /// unavailable, or uninitialized. This is independent of ordinary files.
    pub submodule_dirty: Result<bool>,
    pub meta: Result<BranchMeta>,
}

/// The write-op runner: like [`run`] but with extra env, a null stdin, and
/// `GIT_TERMINAL_PROMPT=0` — a credential/gpg prompt must fail fast, never
/// hang the background thread that mutations run on.
#[track_caller]
pub(crate) fn run_w(loc: &GitLoc, envs: &[(&str, &str)], args: &[&str]) -> Result<String> {
    require_remote_mutation_transaction(loc, args)?;
    // Route mutations through the resident bridge when connected (it runs in the
    // env, which owns its own locking — the local lock below is for local locs).
    if let Some(b) = crate::bridge::for_loc(loc) {
        let mut env: Vec<(String, String)> = vec![("GIT_TERMINAL_PROMPT".into(), "0".into())];
        env.extend(envs.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        return run_bridge(&b, loc, args, &env, false);
    }
    // Remote locs do not have a local repository lock; local mutations must
    // fail closed when the advisory lock cannot be acquired.
    let lock = if loc.is_remote() {
        None
    } else {
        Some(require_mutation_lock(
            std::path::Path::new(&loc.path()),
            args,
        )?)
    };
    match lock.as_ref() {
        Some(held) => run_w_locked(loc, envs, args, held),
        None => run_w_unlocked(loc, envs, args),
    }
}

/// Run the write subprocess after the caller has selected the locking policy,
/// bounded by [`git_write_timeout`].
#[track_caller]
fn run_w_unlocked(loc: &GitLoc, envs: &[(&str, &str)], args: &[&str]) -> Result<String> {
    run_w_unlocked_with(loc, envs, args, git_write_timeout(args))
}

/// [`run_w_unlocked`] with the timeout injected — the test seam. On expiry the
/// child's whole process group is killed (via [`output_bounded_with`]) and the
/// error names the timeout; `None` lifts the deadline (the output caps stay).
#[track_caller]
fn run_w_unlocked_with(
    loc: &GitLoc,
    envs: &[(&str, &str)],
    args: &[&str],
    timeout: Option<std::time::Duration>,
) -> Result<String> {
    // Marks the write for snapshot caches of git reads (THE-718); dropped
    // (advancing the epoch) after the subprocess and its lock are done.
    let _epoch = thegn_core::util::GitWriteScope::begin();
    let mut env: Vec<(&str, &str)> = vec![("GIT_TERMINAL_PROMPT", "0")];
    env.extend_from_slice(envs);
    let mut cmd = loc.git_command_env(&env, args);
    // `thegn_proc::run` and `Command::output` both null stdin already; set it
    // explicitly so a credential/gpg prompt can never read the parent's tty.
    cmd.stdin(std::process::Stdio::null());
    let out = output_bounded_with(cmd, args, timeout).map_err(|error| {
        // Spawn failures surface as a bare io::Error: name the command. The
        // runner's own errors (timeout, supervision) already do.
        if error.downcast_ref::<std::io::Error>().is_some() {
            error.context(format!("git {}", args.join(" ")))
        } else {
            error
        }
    })?;
    if !out.status.success() {
        anyhow::bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Run a network write without holding the local mutation lock. This is for
/// commands whose local writes are protected by Git's own ref/config locks
/// (remote-tracking refs, `FETCH_HEAD`, and upstream config); commands that
/// update a local branch must use the locked runner for that update, and
/// deleting thegn-private scratch refs (`refs/thegn/*`), which Git's ref
/// locking protects.
#[track_caller]
pub(crate) fn run_w_network(loc: &GitLoc, envs: &[(&str, &str)], args: &[&str]) -> Result<String> {
    require_remote_mutation_transaction(loc, args)?;
    if let Some(b) = crate::bridge::for_loc(loc) {
        let mut env: Vec<(String, String)> = vec![("GIT_TERMINAL_PROMPT".into(), "0".into())];
        env.extend(envs.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        return run_bridge(&b, loc, args, &env, false);
    }
    run_w_unlocked(loc, envs, args)
}

/// [`run_w`] for a local mutation whose caller already holds the repository
/// mutation lock. The guard is required as proof and must outlive this call.
#[track_caller]
pub(crate) fn run_w_locked(
    loc: &GitLoc,
    envs: &[(&str, &str)],
    args: &[&str],
    _held: &thegn_core::util::GitLock,
) -> Result<String> {
    require_remote_mutation_transaction(loc, args)?;
    run_w_unlocked(loc, envs, args)
}

/// Remote Git writes remain fail-closed until a parent transaction runner
/// composes an owner capability and generation check around the whole logical
/// operation. A bridge connection alone is not mutation authority.
pub(crate) fn require_remote_mutation_transaction(loc: &GitLoc, args: &[&str]) -> Result<()> {
    if loc.is_remote() {
        anyhow::bail!(
            "refusing git {}: owned remote mutation transaction with generation verification is unavailable",
            args.join(" ")
        );
    }
    Ok(())
}

/// [`run_w`] with bytes piped to stdin (`git apply -`, `git commit -F -`).
///
/// Bounded like the other write runners: [`git_write_timeout`] is the deadline
/// (the process group is killed on expiry) and the 256 MiB / 8 MiB output caps
/// of [`output_bounded_with_input`] apply. `THEGN_GIT_WRITE_TIMEOUT_SECS=0`
/// lifts the deadline only; the output caps always apply. Automated commit
/// creation uses [`run_background_commit_stdin`] instead.
#[track_caller]
pub(crate) fn run_stdin(
    loc: &GitLoc,
    envs: &[(&str, &str)],
    args: &[&str],
    stdin: &[u8],
) -> Result<String> {
    run_stdin_with(loc, envs, args, stdin, git_write_timeout(args))
}

/// [`run_stdin`] with the timeout injected — the test seam.
#[track_caller]
fn run_stdin_with(
    loc: &GitLoc,
    envs: &[(&str, &str)],
    args: &[&str],
    stdin: &[u8],
    timeout: Option<std::time::Duration>,
) -> Result<String> {
    require_remote_mutation_transaction(loc, args)?;
    let _lock = if loc.is_remote() {
        None
    } else {
        Some(require_mutation_lock(
            std::path::Path::new(&loc.path()),
            args,
        )?)
    };
    let _epoch = thegn_core::util::GitWriteScope::begin();
    let mut env: Vec<(&str, &str)> = vec![("GIT_TERMINAL_PROMPT", "0")];
    env.extend_from_slice(envs);
    let cmd = loc.git_command_env(&env, args);
    let out = output_bounded_with_input(cmd, args, Some(stdin), timeout).map_err(|error| {
        // Spawn failures surface as a bare io::Error: name the command.
        if error.downcast_ref::<std::io::Error>().is_some() {
            error.context(format!("git {}", args.join(" ")))
        } else {
            error
        }
    })?;
    if !out.status.success() {
        // Pre-commit / commit-msg hooks commonly print to stdout, not stderr,
        // so fold both streams into the error — that's what makes a rejected
        // commit show *why* (item 329).
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let detail = match (stderr.trim(), stdout.trim()) {
            ("", "") => String::new(),
            ("", o) => o.to_string(),
            (e, "") => e.to_string(),
            (e, o) => format!("{e}\n{o}"),
        };
        anyhow::bail!("git {} failed: {}", args.join(" "), detail);
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `-c` flags disabling gpg signing for history rewrites when the user set
/// `[git] override_gpg = true` (a passphrase prompt would stall the op).
pub(crate) fn gpg_args(override_gpg: bool) -> &'static [&'static str] {
    if override_gpg {
        &["-c", "commit.gpgSign=false", "-c", "tag.gpgSign=false"]
    } else {
        &[]
    }
}

fn run_root(root: &Path, args: &[&str]) -> Result<()> {
    let _lock = require_mutation_lock(root, args)?;
    if thegn_core::util::git_ok(root, args) {
        Ok(())
    } else {
        anyhow::bail!("git {} failed in {}", args.join(" "), root.display())
    }
}

fn require_mutation_lock(worktree: &Path, args: &[&str]) -> Result<thegn_core::util::GitLock> {
    require_mutation_lock_within(worktree, args, MUTATION_LOCK_WAIT)
}

fn require_mutation_lock_within(
    worktree: &Path,
    args: &[&str],
    wait: Duration,
) -> Result<thegn_core::util::GitLock> {
    thegn_core::util::try_lock_git_mutations_within(worktree, wait).map_err(|error| {
        tracing::warn!(
            target: "thegn::git",
            worktree = %worktree.display(),
            git_args = %args.join(" "),
            error = %error,
            "could not acquire required git-mutation lock"
        );
        anyhow::anyhow!(
            "refusing git {}: repository mutation lock is unavailable for {}: {} (see thegn log)",
            args.join(" "),
            worktree.display(),
            error
        )
    })
}

/// Multi-step nuke, unstaged-stash, and undo operations retain this transaction;
/// nested `run_w` calls reuse its thread-local lock grant.
pub(crate) fn begin_mutation_txn(
    loc: &GitLoc,
    args: &[&str],
    wait: Duration,
) -> Result<Option<thegn_core::util::MutationTxn>> {
    if loc.is_remote() {
        return Ok(None);
    }
    let path = loc.path();
    let worktree = Path::new(&path);
    thegn_core::util::begin_git_mutation(worktree, wait)
        .map(Some)
        .map_err(|error| {
            tracing::warn!(
                target: "thegn::git",
                worktree = %worktree.display(),
                git_args = %args.join(" "),
                error = %error,
                "could not acquire required git-mutation lock"
            );
            anyhow::anyhow!(
                "refusing git {}: repository mutation lock is unavailable for {}: {} (see thegn log)",
                args.join(" "),
                worktree.display(),
                error
            )
        })
}

fn parse_commit_times(out: &str) -> Result<Vec<i64>> {
    if !out.is_empty() && !out.ends_with('\n') {
        anyhow::bail!("commit timestamp output truncated: missing final newline");
    }
    out.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            line.trim()
                .parse::<i64>()
                .map_err(|_| anyhow::anyhow!("malformed commit timestamp"))
        })
        .collect()
}

fn cli_ahead_behind_with(
    loc: &GitLoc,
    mut run: impl FnMut(&GitLoc, &[&str]) -> Result<(i32, String)>,
) -> Result<Option<(usize, usize)>> {
    // Resolve the symbolic branch and its configured upstream separately so
    // an expected missing upstream stays distinct from a failed count read.
    // Routes through the persistent bridge when connected (no per-op spawn).
    let (exit, branch) = run(loc, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    if exit == 1 {
        return Ok(None);
    }
    anyhow::ensure!(exit == 0, "git symbolic-ref HEAD exited with status {exit}");
    let branch_ref = format!("refs/heads/{}", branch.trim());
    let (exit, upstream) = run(
        loc,
        &[
            "for-each-ref",
            "--format=%(upstream)",
            "--count=1",
            &branch_ref,
        ],
    )?;
    anyhow::ensure!(
        exit == 0,
        "git for-each-ref upstream lookup exited with status {exit}"
    );
    let upstream = upstream.trim();
    if upstream.is_empty() {
        // A configured merge ref the remote cannot map to a tracking ref is
        // a failed read, not the genuine no-upstream state.
        let (code, _) = run(
            loc,
            &[
                "config",
                "--get",
                &format!("branch.{}.merge", branch.trim()),
            ],
        )?;
        return no_upstream_from_merge_config(code);
    }
    let (exit, out) = run(
        loc,
        &[
            "rev-list",
            "--left-right",
            "--count",
            &format!("{upstream}...HEAD"),
        ],
    )?;
    anyhow::ensure!(
        exit == 0,
        "git rev-list upstream count exited with status {exit}"
    );
    // Output is "<behind>\t<ahead>": left side is @{u} (commits we lack),
    // right side is HEAD (commits ahead).
    parse_ahead_behind(&out)
        .map(Some)
        .ok_or_else(|| anyhow::anyhow!("git rev-list returned invalid upstream counts"))
}

impl GitBackend for CliGit {
    fn status(&self, loc: &GitLoc) -> Result<Vec<FileStatus>> {
        parse_status_porcelain(&run(
            loc,
            &["status", "--porcelain=v1", "-z", "--no-renames"],
        )?)
    }

    fn diff_files(&self, loc: &GitLoc, base: &str) -> Result<Vec<DiffEntry>> {
        // Keep Git's raw path spelling so tabs and newlines remain distinct in
        // the status join. Invalid UTF-8 is quoted only at the parser boundary.
        let unborn_base;
        let base = if base == "HEAD"
            && let Some(empty) = unborn_head_empty_tree(loc)?
        {
            // A repository with no commits yet has no HEAD to diff against:
            // everything in the index is new, so diff against the empty tree
            // instead of failing the whole Changes section as "unavailable".
            unborn_base = empty;
            unborn_base.as_str()
        } else {
            op::revision(base)?
        };
        let args = numstat_diff_args(base);
        if local_cli(loc) {
            let out = run_status_bytes(loc, &args, true)?;
            anyhow::ensure!(
                out.status.success(),
                "git diff --numstat {base} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
            parse_numstat_z(&out.stdout)
        } else {
            let out = run(loc, &args)?;
            parse_numstat_z(out.as_bytes())
        }
    }

    fn branches(&self, loc: &GitLoc) -> Result<Vec<Branch>> {
        let out = run(loc, &["branch", "--format=%(HEAD)\t%(refname:short)"])?;
        Ok(out
            .lines()
            .filter_map(|l| {
                let (mark, name) = l.split_once('\t')?;
                // A detached worktree (e.g. the merge-queue's throwaway gate
                // worktree, which runs the test suite) makes `git branch` emit a
                // synthetic HEAD row — `(no branch)` on older git, `(HEAD detached
                // at <oid>)` / `(HEAD detached from <oid>)` on modern git. None is
                // a real branch (a `refname:short` never starts with `(`), and
                // gix's ref walk omits them, so drop any parenthesized pseudo-row
                // to keep the two backends in sync.
                if name.starts_with('(') {
                    return None;
                }
                Some(Branch {
                    name: name.to_string(),
                    is_head: mark.trim() == "*",
                })
            })
            .collect())
    }

    fn current_branch(&self, loc: &GitLoc) -> Result<String> {
        // The full ref avoids Git's short-name disambiguation when a tag has
        // the same name as the checked-out branch; an unborn HEAD errors,
        // matching the gix backend.
        let full = run(loc, &["rev-parse", "--symbolic-full-name", "HEAD"])?;
        let full = full.trim();
        Ok(full.strip_prefix("refs/heads/").unwrap_or(full).to_string())
    }

    fn ahead_behind(&self, loc: &GitLoc) -> Result<Option<(usize, usize)>> {
        cli_ahead_behind_with(loc, run_status)
    }

    fn worktrees(&self, root: &Path) -> Result<Vec<WorktreeInfo>> {
        let loc = GitLoc::for_worktree_checked(root).map_err(anyhow::Error::msg)?;
        if let Some(bridge) = crate::bridge::for_loc(&loc) {
            let argv = bridge_git_argv(&loc, &["worktree", "list", "--porcelain", "-z"]);
            let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
            let output = bridge.exec_read(&refs, None, &[])?;
            anyhow::ensure!(
                !output.stdout_truncated,
                "git worktree list -z exceeded the bridge output limit"
            );
            anyhow::ensure!(
                output.exit == 0,
                "git worktree list -z failed: {}",
                output.stderr.trim()
            );
            return parse_worktrees_z(&output.stdout_bytes()?);
        }
        if local_cli(&loc) {
            let out = run_status_bytes(&loc, &["worktree", "list", "--porcelain", "-z"], true)?;
            anyhow::ensure!(
                out.status.success(),
                "git worktree list -z failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
            return parse_worktrees_z(&out.stdout);
        }
        let output = loc.git_run(
            &["worktree", "list", "--porcelain", "-z"],
            &thegn_core::git_run::GitPolicy::read(thegn_core::remote::GITLOC_READ_DEADLINE),
            &std::sync::atomic::AtomicBool::new(false),
        );
        let stdout = match output {
            thegn_core::git_run::GitOutcome::Ok(stdout) => stdout,
            thegn_core::git_run::GitOutcome::EmptyOk => Vec::new(),
            outcome => anyhow::bail!("git worktree list -z failed: {outcome}"),
        };
        parse_worktrees_z(&stdout)
    }

    fn add_worktree(&self, root: &Path, branch: &str, base: &str, path: &Path) -> Result<()> {
        let (branch, base) = (op::branch_name(branch)?, op::revision(base)?);
        let p = path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("worktree path is not valid UTF-8"))?;
        run_root(root, &["worktree", "add", "-b", branch, p, base])
    }

    fn remove_worktree(&self, root: &Path, path: &Path, delete_branch: bool) -> Result<()> {
        let p = path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("worktree path is not valid UTF-8"))?;
        // Resolve the branch name *before* removal — `git branch -D` needs the
        // branch, not the worktree filesystem path (passing the path just fails,
        // silently no-op'ing the delete). Match the worktree entry by canonical
        // path so a symlinked/relative `path` still resolves.
        let branch = delete_branch
            .then(|| {
                let want = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
                self.worktrees(root).ok().and_then(|wts| {
                    wts.into_iter()
                        .find(|w| {
                            std::fs::canonicalize(&w.path)
                                .map(|c| c == want)
                                .unwrap_or_else(|_| Path::new(&w.path) == path)
                        })
                        .and_then(|w| match w.head {
                            WorktreeHead::Branch(branch) => Some(branch),
                            WorktreeHead::Detached | WorktreeHead::Unborn => None,
                        })
                })
            })
            .flatten();
        // Compute before removal: after the directory disappears, local
        // identity resolution can no longer follow its `.git` pointer.
        let removed_identity = repo_execution_identity(&GitLoc::Local(path.to_path_buf()));
        run_root(root, &["worktree", "remove", "--force", p])?;
        invalidate_glyph_base_identity(removed_identity);
        if let Some(branch) = branch {
            // Best-effort: the branch may still be checked out elsewhere.
            // A dash-named branch is refused by the validator, not reinterpreted.
            if let Ok(b) = op::branch_name(&branch)
                && let Err(error) = run_root(root, &["branch", "-D", b])
            {
                tracing::debug!(target: "thegn::git", %error, "branch delete after worktree removal failed");
            }
        }
        Ok(())
    }
}

/// The native backend: gix for the clean read wins (current branch, branch list)
/// on local locs; everything else — status/diff (gix status semantics can
/// diverge), worktree enumeration, all writes, and every remote loc — delegates
/// to the CLI fallback. This is the plan's "gix is a read engine, not a write
/// engine" stance made concrete.
pub struct GixGit {
    fallback: CliGit,
}

/// Worktree diff memo hits, exposed for the reproducible benchmark harness.
#[doc(hidden)]
pub fn native_diff_memo_hits() -> u64 {
    native_diff::worktree_diff_memo_hits()
}

impl Default for GixGit {
    fn default() -> Self {
        Self { fallback: CliGit }
    }
}

impl GixGit {
    pub fn new() -> Self {
        Self::default()
    }
}

impl GixGit {
    /// Native reads where gix has them, the bridge batch on a bridged loc.
    fn glyph_reads_impl(&self, loc: &GitLoc, include_submodules: bool) -> GlyphReads {
        bridged_glyph_reads(loc, include_submodules)
            .unwrap_or_else(|| gix_glyph_reads(self, loc, include_submodules))
    }
}

impl thegn_core::seam::Probe for GixGit {
    fn probe(&self) -> thegn_core::seam::ProbeReport {
        // gix is linked in, so the native read engine is always present; the
        // write path is the CLI fallback, which is what can be missing.
        let cli = self.fallback.probe();
        let availability = match cli.availability {
            thegn_core::seam::Availability::Ready => thegn_core::seam::Availability::Ready,
            _ => thegn_core::seam::Availability::Degraded(
                "native reads only; `git` missing for writes".into(),
            ),
        };
        thegn_core::seam::ProbeReport::new("git", "gix", availability)
            .note(
                "native reads: status counts, base counts, is_dirty, current_branch, branches, ahead_behind",
            )
            .note("writes + everything else: `git` CLI fallback")
    }
}

impl thegn_core::seam::Probe for CliGit {
    fn probe(&self) -> thegn_core::seam::ProbeReport {
        thegn_core::seam::ProbeReport::new(
            "git",
            "cli",
            crate::seam::registry::binary_availability("git"),
        )
    }
}

impl GitBackend for GixGit {
    fn glyph_reads(&self, loc: &GitLoc) -> GlyphReads {
        self.glyph_reads_impl(loc, true)
    }
    fn glyph_reads_with_submodules(&self, loc: &GitLoc, include_submodules: bool) -> GlyphReads {
        self.glyph_reads_impl(loc, include_submodules)
    }
    fn is_dirty(&self, loc: &GitLoc) -> Result<bool> {
        if loc.is_remote() {
            return self.fallback.is_dirty(loc);
        }
        let (repo, mut status_route) = native_diff::discover_for_routed_status(loc.path())?;
        // The full status iterator (HEAD↔index, index↔worktree, untracked
        // dirwalk), early-exiting on the first entry. Deliberately NOT gix's
        // `Repository::is_dirty()`: that disables the dirwalk and would miss
        // untracked-only worktrees that the CLI fallback (`git status
        // --porcelain`) reports — a silent sidebar-glyph semantics change.
        let status = read_budget::budgeted_status(&repo).context("gix status")?;
        with_read_deadline(git_read_timeout(), |interrupt| {
            let iter = status
                .should_interrupt_owned(interrupt.clone())
                .into_iter(Vec::<gix::bstr::BString>::new())
                .context("gix status iter")?;
            let mut found = false;
            for item in iter {
                let item = item.context("gix status item")?;
                if status_route
                    .as_mut()
                    .map_or(Ok(true), |route| route.keep(&item))?
                {
                    found = true;
                    break;
                }
            }
            // An interrupted iterator ends with `None`, which is
            // indistinguishable from "clean" — so an expired deadline must
            // be an error, never a silent `false`.
            dirty_or_expired(found, interrupt.load(std::sync::atomic::Ordering::SeqCst))
        })
    }

    fn dirty_and_count(&self, loc: &GitLoc, cap: u32) -> Result<(bool, Option<u32>)> {
        if loc.is_remote() {
            return self.fallback.dirty_and_count(loc, cap);
        }
        let dirty = self.is_dirty(loc)?;
        if !dirty {
            return Ok((false, Some(0)));
        }
        let (repo, mut status_route) = native_diff::discover_for_routed_status(loc.path())?;
        let status = read_budget::budgeted_status(&repo).context("gix status")?;
        let count = with_read_deadline(git_read_timeout(), |interrupt| {
            let iter = status
                .should_interrupt_owned(interrupt.clone())
                .into_iter(Vec::<gix::bstr::BString>::new())
                .context("gix status iter")?;
            let mut seen = std::collections::HashSet::<gix::bstr::BString>::new();
            for item in iter {
                let item = item.context("gix status item")?;
                if status_route
                    .as_mut()
                    .map_or(Ok(true), |route| route.keep(&item))?
                {
                    seen.insert(item.location().to_owned());
                    if seen.len() >= cap as usize {
                        break;
                    }
                }
            }
            if interrupt.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("gix status exceeded the git read timeout");
            }
            Ok((seen.len() as u32).min(cap))
        })?;
        Ok((true, Some(count)))
    }

    fn current_branch(&self, loc: &GitLoc) -> Result<String> {
        if loc.is_remote() {
            return self.fallback.current_branch(loc);
        }
        let repo = gix::discover(loc.path()).context("gix discover")?;
        let head = repo.head().context("gix head")?;
        if head.is_unborn() {
            anyhow::bail!("unborn HEAD has no current branch");
        }
        match head.referent_name() {
            Some(name) => Ok(name.shorten().to_string()),
            None => Ok("HEAD".to_string()), // detached
        }
    }

    fn branches(&self, loc: &GitLoc) -> Result<Vec<Branch>> {
        if loc.is_remote() {
            return self.fallback.branches(loc);
        }
        let repo = gix::discover(loc.path()).context("gix discover")?;
        let head = repo
            .head_name()
            .context("gix head_name")?
            .map(|n| n.shorten().to_string());
        let platform = repo.references().context("gix references")?;
        let mut v = Vec::new();
        for r in platform.local_branches().context("gix local_branches")? {
            let r = r.map_err(|e| anyhow::anyhow!("gix branch ref: {e}"))?;
            let name = r.name().shorten().to_string();
            let is_head = head.as_deref() == Some(name.as_str());
            v.push(Branch { name, is_head });
        }
        Ok(v)
    }

    fn ahead_behind(&self, loc: &GitLoc) -> Result<Option<(usize, usize)>> {
        if loc.is_remote() {
            return self.fallback.ahead_behind(loc);
        }
        let repo = gix::discover(loc.path()).context("gix discover")?;
        // The current branch reference; bail to None when detached / unborn.
        let Some(head_ref) = repo.head_ref().context("gix head_ref")? else {
            return Ok(None);
        };
        // Its upstream tracking ref (e.g. refs/remotes/origin/main). Absent =>
        // no upstream configured => no counts.
        let Some(upstream_name) = head_ref
            .remote_tracking_ref_name(gix::remote::Direction::Fetch)
            .transpose()
            .context("resolve upstream tracking ref")?
        else {
            // No resolvable tracking ref. A branch with no upstream
            // configuration at all is the genuine "no upstream" state; one
            // that names a merge ref (but whose remote cannot map it, e.g. the
            // remote is not configured) is a failed read.
            let key = format!("branch.{}.merge", head_ref.name().shorten());
            if repo.config_snapshot().string(key.as_str()).is_some() {
                anyhow::bail!("configured upstream cannot be resolved to a tracking ref");
            }
            return Ok(None);
        };
        let Some(mut upstream) = repo
            .try_find_reference(upstream_name.as_ref())
            .context("find upstream tracking ref")?
        else {
            anyhow::bail!("configured upstream tracking ref is missing");
        };

        let head_id = head_ref.id();
        let upstream_id = upstream.peel_to_id().context("peel upstream ref")?;

        // ahead = commits reachable from HEAD but not from upstream; behind is
        // the symmetric reverse. `with_hidden` paints the opposite tip's
        // ancestry as unwanted so the walk yields exactly the difference.
        let count_excluding = |tip: gix::ObjectId, hidden: gix::ObjectId| -> Result<usize> {
            let walk = repo
                .rev_walk([tip])
                .with_hidden([hidden])
                .all()
                .context("gix rev_walk")?;
            let mut n = 0usize;
            for info in walk {
                info.map_err(|e| anyhow::anyhow!("gix rev_walk item: {e}"))?;
                n += 1;
            }
            Ok(n)
        };

        let ahead = count_excluding(head_id.detach(), upstream_id.detach())?;
        let behind = count_excluding(upstream_id.detach(), head_id.detach())?;
        Ok(Some((ahead, behind)))
    }

    fn status_count(&self, loc: &GitLoc) -> Result<usize> {
        if loc.is_remote() {
            return self.fallback.status_count(loc);
        }
        let (repo, mut status_route) = native_diff::discover_for_routed_status(loc.path())?;
        let status = read_budget::budgeted_status(&repo).context("gix status")?;
        with_read_deadline(git_read_timeout(), |interrupt| {
            let iter = status
                .should_interrupt_owned(interrupt.clone())
                .into_iter(Vec::<gix::bstr::BString>::new())
                .context("gix status iter")?;
            let mut seen = std::collections::HashSet::<gix::bstr::BString>::new();
            for item in iter {
                let item = item.context("gix status item")?;
                if status_route
                    .as_mut()
                    .map_or(Ok(true), |route| route.keep(&item))?
                {
                    seen.insert(item.location().to_owned());
                }
            }
            if interrupt.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("gix status exceeded the git read timeout");
            }
            Ok(seen.len())
        })
    }

    fn ahead_behind_from_base(&self, loc: &GitLoc, base: &str) -> Result<(usize, usize)> {
        if loc.is_remote() {
            return self.fallback.ahead_behind_from_base(loc, base);
        }
        let repo = gix::discover(loc.path()).context("gix discover")?;
        let head = repo.head_id().context("gix head id")?.detach();
        let base = repo
            .rev_parse_single(base)
            .context("gix resolve list base")?
            .detach();
        if head == base {
            return Ok((0, 0));
        }
        let count_excluding = |tip: gix::ObjectId, hidden: gix::ObjectId| -> Result<usize> {
            let walk = repo
                .rev_walk([tip])
                .with_hidden([hidden])
                .all()
                .context("gix rev_walk")?;
            let mut count = 0usize;
            for info in walk {
                info.map_err(|e| anyhow::anyhow!("gix rev_walk item: {e}"))?;
                count += 1;
            }
            Ok(count)
        };
        let ahead = count_excluding(head, base)?;
        let behind = count_excluding(base, head)?;
        Ok((ahead, behind))
    }

    /// Native line counts, CLI on anything gix can't serve. A remote loc has no
    /// local object store to read, and any gix error (an unmodelled revspec, a
    /// bare repo, a corrupt object) must degrade to the previous behavior rather
    /// than to a confidently wrong `+N −M` on screen.
    fn diff_files(&self, loc: &GitLoc, base: &str) -> Result<Vec<DiffEntry>> {
        if loc.is_remote() {
            return self.fallback.diff_files(loc, base);
        }
        match native_diff::diff_entries(loc.path(), base) {
            Ok(v) => Ok(v),
            Err(e) if native_diff::is_unsupported_path(&e) => {
                tracing::debug!(
                    target: "thegn::forge",
                    fallback = "unsupported-path",
                    "native diff cannot represent a non-UTF-8 path; using the coherent CLI result"
                );
                self.fallback.diff_files(loc, base)
            }
            Err(_e) => {
                // Keep the path-bearing error out of ordinary diagnostics: git
                // paths and ref names can contain private repository data.
                tracing::debug!(
                    target: "thegn::forge",
                    fallback = "cli",
                    "native diff unavailable — falling back to the git CLI"
                );
                self.fallback.diff_files(loc, base)
            }
        }
    }

    // --- delegated to the CLI fallback ---
    fn status(&self, loc: &GitLoc) -> Result<Vec<FileStatus>> {
        self.fallback.status(loc)
    }
    fn worktrees(&self, root: &Path) -> Result<Vec<WorktreeInfo>> {
        self.fallback.worktrees(root)
    }
    fn add_worktree(&self, root: &Path, branch: &str, base: &str, path: &Path) -> Result<()> {
        self.fallback.add_worktree(root, branch, base, path)
    }
    fn remove_worktree(&self, root: &Path, path: &Path, delete_branch: bool) -> Result<()> {
        self.fallback.remove_worktree(root, path, delete_branch)
    }
}

/// Shared real-repo fixture helpers for the ops modules' integration tests.
#[cfg(test)]
pub(crate) mod testutil {
    use std::path::{Path, PathBuf};

    /// A throwaway repo under /tmp, removed on drop. `git init -b main` done.
    pub(crate) struct TestRepo {
        pub dir: PathBuf,
    }

    impl TestRepo {
        pub fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tg-git-{tag}-{}-{:x}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .subsec_nanos()
            ));
            let _ = std::fs::remove_dir_all(&dir); // best-effort: test tmp cleanup
            std::fs::create_dir_all(&dir).unwrap();
            git_in(&dir, &["init", "-q", "-b", "main"]);
            TestRepo { dir }
        }

        pub fn loc(&self) -> thegn_core::remote::GitLoc {
            thegn_core::remote::GitLoc::for_worktree(&self.dir)
        }

        /// Write a file and `git add` + commit it.
        pub fn commit_file(&self, path: &str, content: &str, msg: &str) {
            std::fs::write(self.dir.join(path), content).unwrap();
            git_in(&self.dir, &["add", path]);
            git_in(&self.dir, &["commit", "-q", "-m", msg]);
        }

        /// Trimmed stdout of a git command (panics on failure).
        pub fn out(&self, args: &[&str]) -> String {
            String::from_utf8_lossy(&self.out_bytes(args))
                .trim()
                .to_string()
        }

        pub fn out_bytes(&self, args: &[&str]) -> Vec<u8> {
            let out = git_cmd(&self.dir, args).output().unwrap();
            assert!(
                out.status.success(),
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr)
            );
            out.stdout
        }

        /// Commit subjects, newest first.
        pub fn subjects(&self) -> Vec<String> {
            self.out(&["log", "--format=%s"])
                .lines()
                .map(str::to_string)
                .collect()
        }

        pub fn head(&self) -> String {
            self.out(&["rev-parse", "HEAD"])
        }

        /// Sha of a commit by subject (panics if absent/ambiguous).
        pub fn sha_of(&self, subject: &str) -> String {
            let out = self.out(&["log", "--format=%H %s"]);
            let mut hits = out.lines().filter(|l| {
                l.split_once(' ')
                    .map(|(_, s)| s == subject)
                    .unwrap_or(false)
            });
            let sha = hits
                .next()
                .unwrap_or_else(|| panic!("no commit with subject {subject:?}"))
                .split(' ')
                .next()
                .unwrap()
                .to_string();
            assert!(hits.next().is_none(), "ambiguous subject {subject:?}");
            sha
        }
    }

    impl Drop for TestRepo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir); // best-effort: test tmp cleanup
        }
    }

    fn git_cmd(dir: &Path, args: &[&str]) -> std::process::Command {
        // Route through the canonical helper: `git -C dir` with GIT_DIR/
        // GIT_WORK_TREE/etc. scrubbed, so a test running inside a commit hook
        // (where git exports those) can't write to the OUTER repo's shared
        // config — the core.worktree / bogus-identity pollution bug.
        let mut c = thegn_core::util::git_cmd(dir);
        c.args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@e")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@e")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null");
        c
    }

    /// Run `git` in `dir`, panicking on failure.
    pub(crate) fn git_in(dir: &Path, args: &[&str]) {
        let out = git_cmd(dir, args).output().unwrap();
        assert!(
            out.status.success(),
            "git {} failed in {}: {}",
            args.join(" "),
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    pub(crate) fn commit_empty(dir: &Path, msg: &str) {
        git_in(dir, &["commit", "--allow-empty", "-q", "-m", msg]);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn remote_git_writes_refuse_without_a_registered_owner() {
        let dir = tempfile::tempdir().unwrap();
        let loc = GitLoc::provider(
            vec!["synthetic-provider".into()],
            dir.path().to_string_lossy(),
        );
        let error = super::run_w(&loc, &[], &["branch", "not-authorized"]).unwrap_err();
        assert!(error.to_string().contains("generation verification"));
    }

    fn repo_with_unavailable_mutation_lock() -> (tempfile::TempDir, GitLoc) {
        let dir = tempfile::tempdir().unwrap();
        testutil::git_in(dir.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(dir.path().join("tracked.txt"), "before\n").unwrap();
        testutil::git_in(dir.path(), &["add", "--", "tracked.txt"]);
        testutil::git_in(dir.path(), &["commit", "-q", "-m", "initial"]);
        let lock_path = thegn_core::util::git_common_dir(dir.path()).join("thegn-git.lock");
        std::fs::create_dir(lock_path).unwrap();
        let loc = GitLoc::for_worktree(dir.path());
        (dir, loc)
    }

    #[test]
    fn run_w_refuses_when_the_mutation_lock_is_unavailable() {
        let (dir, loc) = repo_with_unavailable_mutation_lock();
        std::fs::write(dir.path().join("new.txt"), "new\n").unwrap();

        let error = super::run_w(&loc, &[], &["add", "--", "new.txt"]).unwrap_err();

        assert!(error.to_string().contains("mutation lock"));
        assert!(error.to_string().contains("see thegn log"));
        assert!(!error.to_string().contains("retry"));
        assert!(
            super::run(&loc, &["diff", "--cached", "--name-only"])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn run_stdin_refuses_when_the_mutation_lock_is_unavailable() {
        let (_dir, loc) = repo_with_unavailable_mutation_lock();
        let patch = b"diff --git a/tracked.txt b/tracked.txt\n--- a/tracked.txt\n+++ b/tracked.txt\n@@ -1 +1 @@\n-before\n+after\n";

        let error = super::run_stdin(&loc, &[], &["apply", "--cached", "-"], patch).unwrap_err();

        assert!(error.to_string().contains("mutation lock"));
        assert!(
            super::run(&loc, &["diff", "--cached", "--name-only"])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn run_root_refuses_when_the_mutation_lock_is_unavailable() {
        let (dir, loc) = repo_with_unavailable_mutation_lock();

        let error = super::run_root(dir.path(), &["branch", "new-branch"]).unwrap_err();

        assert!(error.to_string().contains("mutation lock"));
        assert!(
            super::run(&loc, &["branch", "--list", "new-branch"])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn require_mutation_lock_within_refuses_a_held_lock_without_running_git() {
        let dir = tempfile::tempdir().unwrap();
        testutil::git_in(dir.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(dir.path().join("tracked.txt"), "before\n").unwrap();
        testutil::git_in(dir.path(), &["add", "--", "tracked.txt"]);
        testutil::git_in(dir.path(), &["commit", "-q", "-m", "initial"]);
        let held = thegn_core::util::try_lock_git_mutations(dir.path()).unwrap();
        let worktree = dir.path().to_path_buf();
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = super::require_mutation_lock_within(
                &worktree,
                &["branch", "bounded-lock-test"],
                Duration::from_millis(100),
            )
            .map(|_| ())
            .map_err(|error| error.to_string());
            sender.send(result).unwrap();
        });

        let error = receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("bounded lock acquisition must return promptly")
            .expect_err("the held lock must refuse the required mutation");
        assert!(error.contains("mutation lock"));
        assert!(error.contains("see thegn log"));
        assert!(
            super::run(
                &GitLoc::for_worktree(dir.path()),
                &["branch", "--list", "bounded-lock-test"]
            )
            .unwrap()
            .is_empty(),
            "the mutation command must not run after bounded acquisition fails"
        );
        drop(held);
        worker.join().unwrap();
    }

    #[test]
    fn mutation_txn_lets_nested_run_w_proceed() {
        let dir = tempfile::tempdir().unwrap();
        testutil::git_in(dir.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(dir.path().join("tracked.txt"), "before\n").unwrap();
        testutil::git_in(dir.path(), &["add", "--", "tracked.txt"]);
        testutil::git_in(
            dir.path(),
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "initial",
            ],
        );
        let loc = GitLoc::for_worktree(dir.path());
        let worker_loc = loc.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let txn = super::begin_mutation_txn(
                &worker_loc,
                &["branch", "inside-txn"],
                Duration::from_secs(1),
            )
            .unwrap()
            .unwrap();
            let result = super::run_w(&worker_loc, &[], &["branch", "inside-txn"]);
            let elapsed = started.elapsed();
            drop(txn);
            sender.send((elapsed, result.map(|_| ()))).unwrap();
        });

        let (elapsed, result) = receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("nested run_w must not wait for its own transaction lock");
        result.unwrap();
        assert!(elapsed < Duration::from_secs(5));
        assert!(
            !super::run(&loc, &["branch", "--list", "inside-txn"])
                .unwrap()
                .is_empty(),
            "the nested write must create the branch"
        );
        worker.join().unwrap();
    }

    #[test]
    fn mutation_txn_is_none_for_remote_locations() {
        let loc = GitLoc::provider(vec!["sh".into()], "/remote/repo");
        assert!(
            super::begin_mutation_txn(&loc, &["branch", "x"], Duration::ZERO)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn expired_dirty_probe_is_an_error_not_clean() {
        assert!(super::dirty_or_expired(true, true).unwrap());
        assert!(super::dirty_or_expired(false, true).is_err());
        assert!(!super::dirty_or_expired(false, false).unwrap());
    }

    use super::*;

    #[test]
    fn read_argv_leaves_remote_and_provider_argv_bare() {
        let loc = GitLoc::provider(vec!["sh".into()], "/remote/repo");
        assert_eq!(
            read_argv(&loc, &["rev-parse", "--abbrev-ref", "HEAD"]),
            vec!["rev-parse", "--abbrev-ref", "HEAD"]
        );
    }

    #[test]
    fn read_argv_prefixes_guard_and_keeps_args() {
        assert_eq!(
            read_argv(
                &GitLoc::Local(std::path::PathBuf::from("/tmp/repo")),
                &["status", "--porcelain=v1"]
            ),
            // Read-side Git must not invoke repo-configured hooks, fsmonitor,
            // or recursive submodule commands.
            vec![
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "submodule.recurse=false",
                "status",
                "--porcelain=v1",
                "--ignore-submodules=dirty",
            ]
        );
    }

    #[test]
    fn status_does_not_run_clean_filters_from_a_submodule_config() {
        let dir = tempfile::tempdir().unwrap();
        super::testutil::git_in(dir.path(), &["init", "-q", "-b", "main"]);
        let loc = GitLoc::for_worktree(dir.path());
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        super::testutil::git_in(&sub, &["init", "-q", "-b", "main"]);
        std::fs::write(sub.join("tracked.txt"), "initial\n").unwrap();
        super::testutil::git_in(&sub, &["add", "tracked.txt"]);
        super::testutil::git_in(&sub, &["commit", "-q", "-m", "initial"]);
        std::fs::write(sub.join(".gitattributes"), "tracked.txt filter=canary\n").unwrap();
        super::testutil::git_in(&sub, &["add", ".gitattributes"]);
        super::testutil::git_in(&sub, &["commit", "-q", "-m", "filter attribute"]);

        let marker = dir.path().join("clean-filter-ran");
        let filter = dir.path().join("clean-filter.sh");
        std::fs::write(
            &filter,
            format!("#!/bin/sh\ntouch '{}'\ncat\n", marker.display()),
        )
        .unwrap();
        super::testutil::git_in(
            &sub,
            &[
                "config",
                "filter.canary.clean",
                &format!("sh '{}'", filter.display()),
            ],
        );
        std::fs::write(sub.join("tracked.txt"), "changed\n").unwrap();
        std::fs::write(
            dir.path().join(".gitmodules"),
            "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n",
        )
        .unwrap();
        super::testutil::git_in(dir.path(), &["add", ".gitmodules", "sub"]);
        super::testutil::git_in(dir.path(), &["commit", "-q", "-m", "add submodule"]);
        std::fs::write(sub.join("pointer-change.txt"), "new commit\n").unwrap();
        super::testutil::git_in(&sub, &["add", "pointer-change.txt"]);
        super::testutil::git_in(&sub, &["commit", "-q", "-m", "advance pointer"]);
        let next_sha = super::run(&GitLoc::Local(sub.clone()), &["rev-parse", "HEAD"]).unwrap();
        super::testutil::git_in(
            dir.path(),
            &[
                "update-index",
                "--cacheinfo",
                &format!("160000,{},sub", next_sha.trim()),
            ],
        );

        // Setting up the fixture runs Git inside the submodule, which may run
        // its clean filter itself; only the host reads below are under test.
        if marker.exists() {
            std::fs::remove_file(&marker).unwrap();
        }
        CliGit.status(&loc).unwrap();
        CliGit.submodule_diffs(&loc, "HEAD").unwrap();
        let states = CliGit.submodule_states(&loc).unwrap();
        assert_eq!(states.len(), 1);
        assert!(
            states[0].dirty,
            "uninspected nested state must be conservative"
        );
        assert_eq!(
            states[0].pointer,
            thegn_core::submodule::SubmodulePointer::Moved,
            "staged gitlink pointer changes must survive the read fence"
        );
        let glyphs = CliGit.glyph_reads_with_submodules(&loc, true);
        assert!(
            glyphs.uncommitted.is_ok(),
            "working-tree numstat should remain readable"
        );

        assert!(
            !marker.exists(),
            "host Git reads must not run nested clean filters"
        );
    }

    #[test]
    fn reflog_reads_nul_framed_entries_from_a_real_repo() {
        let dir = tempfile::tempdir().unwrap();
        testutil::git_in(dir.path(), &["init", "-q", "-b", "main"]);
        testutil::git_in(dir.path(), &["config", "log.showSignature", "true"]);
        std::fs::write(dir.path().join("tracked.txt"), "first\n").unwrap();
        testutil::git_in(dir.path(), &["add", "--", "tracked.txt"]);
        testutil::git_in(
            dir.path(),
            &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "first"],
        );
        std::fs::write(dir.path().join("tracked.txt"), "second\n").unwrap();
        testutil::git_in(dir.path(), &["add", "--", "tracked.txt"]);
        testutil::git_in(
            dir.path(),
            &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "second"],
        );
        let loc = GitLoc::for_worktree(dir.path());

        assert_eq!(super::CliGit.log_commits(&loc, 2).unwrap().len(), 2);
        assert_eq!(
            super::CliGit
                .log_commits_page(&loc, "HEAD", 0, 2)
                .unwrap()
                .len(),
            2
        );
        let entries = super::CliGit.reflog(&loc, 10).unwrap();
        let head = super::run(&loc, &["rev-parse", "HEAD"]).unwrap();
        let previous = super::run(&loc, &["rev-parse", "HEAD~1"]).unwrap();

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].sha, head.trim());
        assert_eq!(entries[1].sha, previous.trim());
        assert!(
            entries
                .iter()
                .all(|entry| { entry.action == thegn_core::reflog::ReflogAction::Commit })
        );
        assert_eq!(
            thegn_core::reflog::plan_undo(&entries, &thegn_core::reflog::OurMarks::default()),
            thegn_core::reflog::UndoPlan::HardResetTo {
                sha: previous.trim().to_string(),
                undoing: "commit: second".to_string(),
            }
        );
    }

    #[test]
    fn bridge_git_argv_keeps_provider_read_args_bare() {
        let loc = thegn_core::remote::GitLoc::provider(
            vec!["sprite".into(), "exec".into(), "--".into()],
            "/workspace",
        );

        assert_eq!(
            bridge_git_argv(&loc, &["rev-parse", "--abbrev-ref", "HEAD"]),
            vec![
                String::from("git"),
                String::from("-C"),
                String::from("/workspace"),
                String::from("rev-parse"),
                String::from("--abbrev-ref"),
                String::from("HEAD")
            ]
        );
    }

    #[test]
    fn numstat_z_diff_argv_pins_quote_path_and_framing() {
        assert_eq!(
            numstat_diff_args("HEAD"),
            [
                "-c",
                "core.quotePath=true",
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--numstat",
                "-z",
                "--no-renames",
                "HEAD",
            ]
        );
    }

    /// Guard (SCM workflow customization, task 7.5): every stageable diff MUST
    /// keep the sanitized flags — `--no-ext-diff` above all — so a user's
    /// external diff driver (difftastic, delta) can never rewrite a patch the
    /// panel then feeds to `git apply`. Structural diff is a *read-only* surface
    /// and never touches this path; this pins the invariant regardless of it.
    #[test]
    fn sanitized_diff_pins_no_ext_diff_and_no_prefix() {
        assert!(
            SANITIZED_DIFF.contains(&"--no-ext-diff"),
            "stageable diffs must disable external diff drivers: {SANITIZED_DIFF:?}"
        );
        assert!(SANITIZED_DIFF.contains(&"--no-textconv"));
        assert!(SANITIZED_DIFF.contains(&"--no-color"));
        assert!(SANITIZED_DIFF.contains(&"--no-renames"));
        // `-c diff.noprefix=false` must lead (before the `diff` subcommand).
        let diff_at = SANITIZED_DIFF.iter().position(|a| *a == "diff").unwrap();
        let noprefix_at = SANITIZED_DIFF
            .iter()
            .position(|a| *a == "diff.noprefix=false")
            .unwrap();
        assert!(noprefix_at < diff_at, "-c must precede the subcommand");
    }

    #[cfg(unix)]
    #[test]
    fn run_with_env_reaches_a_remote_git_process() {
        let repo = testutil::TestRepo::new("remote-env-passthrough");
        repo.commit_file("a*.txt", "one", "literal file");
        repo.commit_file("ab.txt", "two", "sibling file");
        // A transport that drops the client process environment, like ssh:
        // the extra env must be carried in the remote command, not set on the
        // local ssh/provider process.
        let loc = GitLoc::provider(
            vec![
                "sh".into(),
                "-c".into(),
                "unset GIT_LITERAL_PATHSPECS; exec \"$@\"".into(),
                "sh".into(),
            ],
            repo.dir.to_string_lossy().into_owned(),
        );
        let out = super::run_with_env(
            &loc,
            &[("GIT_LITERAL_PATHSPECS", "1")],
            &["ls-files", "--", "a*.txt"],
        )
        .unwrap();
        assert_eq!(out.trim(), "a*.txt");
    }

    #[test]
    fn parse_status_porcelain_plain_rows() {
        // `-z` uses NUL terminators, XY flags in the first two columns, a space,
        // then the path. The final NUL terminates the last record.
        let out = "M  src/a.rs\0?? new.txt\0 M lib.rs\0";
        let v = parse_status_porcelain(out).unwrap();
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].staged, 'M');
        assert_eq!(v[0].unstaged, ' ');
        assert_eq!(v[0].path, "src/a.rs");
        assert_eq!(
            (v[1].staged, v[1].unstaged, v[1].path.as_str()),
            ('?', '?', "new.txt")
        );
        assert_eq!(
            (v[2].staged, v[2].unstaged, v[2].path.as_str()),
            (' ', 'M', "lib.rs")
        );
    }

    #[test]
    fn parse_status_porcelain_rejects_truncated_final_record() {
        assert!(parse_status_porcelain("A\0").is_err());
        assert!(parse_status_porcelain("M  path\0??").is_err());
    }

    #[test]
    fn parse_status_porcelain_rejects_missing_final_nul() {
        assert!(parse_status_porcelain("M  path").is_err());
    }

    #[test]
    fn parse_status_porcelain_rejects_non_ascii_flags() {
        assert!(parse_status_porcelain("é path\0").is_err());
    }

    #[test]
    fn parse_status_porcelain_accepts_empty_output() {
        assert!(parse_status_porcelain("").unwrap().is_empty());
    }

    #[test]
    fn submodule_dirty_read_rejects_truncated_ordinary_status() {
        let submodule_output = " aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa vendor/lib\n";
        assert!(submodule::dirty_from_outputs(submodule_output, "M  vendor/lib").is_err());
    }

    #[test]
    fn parse_status_porcelain_no_phantom_row_with_no_renames() {
        // With `--no-renames` a rename is reported as delete(old) + add(new) —
        // two well-formed XY rows, no split-`\0` phantom. This is the shape the
        // status invocations now request; the parser must yield exactly two
        // clean rows with valid status flags.
        let out = "D  old.txt\0A  new.txt\0";
        let v = parse_status_porcelain(out).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!((v[0].staged, v[0].path.as_str()), ('D', "old.txt"));
        assert_eq!((v[1].staged, v[1].path.as_str()), ('A', "new.txt"));
        // No row carries a lowercase-letter staged flag (the tell-tale of a
        // path fragment misparsed as status bytes).
        assert!(v.iter().all(|f| !f.staged.is_ascii_lowercase()));
    }

    #[test]
    fn parse_ahead_behind_valid_and_order() {
        // `rev-list --left-right --count @{u}...HEAD` prints "<behind>\t<ahead>";
        // the parser returns (ahead, behind).
        assert_eq!(parse_ahead_behind("2\t5"), Some((5, 2)));
        assert_eq!(parse_ahead_behind("0\t0"), Some((0, 0)));
    }

    #[test]
    fn output_bounded_fast_command_succeeds() {
        let mut c = std::process::Command::new("printf");
        c.arg("hello");
        let out = output_bounded_with(
            c,
            &["printf", "hello"],
            Some(std::time::Duration::from_secs(5)),
        )
        .unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "hello");
    }

    #[test]
    fn output_bounded_kills_a_hung_command() {
        // A command that would run far longer than the bound must be killed and
        // surface a timeout error — quickly, not after the sleep elapses.
        let start = std::time::Instant::now();
        let mut c = std::process::Command::new("sleep");
        c.arg("30");
        let r = output_bounded_with(
            c,
            &["sleep", "30"],
            Some(std::time::Duration::from_millis(200)),
        );
        assert!(r.is_err(), "expected a timeout error");
        assert!(
            r.unwrap_err().to_string().contains("timed out"),
            "error should mention the timeout"
        );
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "should return shortly after the bound, not after the sleep"
        );
    }

    #[test]
    fn git_write_timeout_bounds_network_verbs_at_one_hour() {
        let hour = Some(std::time::Duration::from_secs(3600));
        for verb in [
            "fetch",
            "push",
            "pull",
            "clone",
            "ls-remote",
            "remote",
            "submodule",
            "lfs",
        ] {
            assert_eq!(
                git_write_timeout_with(&[verb, "origin"], None),
                hour,
                "{verb}"
            );
        }
        assert_eq!(
            git_write_timeout_with(&["-c", "http.lowSpeedLimit=1", "fetch"], None),
            hour
        );
        assert_eq!(
            git_write_timeout_with(&["-C", "/repo", "--no-pager", "push"], None),
            hour
        );
    }

    #[test]
    fn git_write_timeout_bounds_local_writes_at_fifteen_minutes() {
        let quarter = Some(std::time::Duration::from_secs(15 * 60));
        for args in [
            &["commit", "-m", "x"][..],
            &["add", "--", "f"][..],
            &["rebase", "main"][..],
            &["-c", "remote.x=fetch", "update-ref", "refs/x", "HEAD"][..],
            &[][..],
        ] {
            assert_eq!(git_write_timeout_with(args, None), quarter, "{args:?}");
        }
    }

    #[test]
    fn git_write_timeout_env_override_and_zero_disable() {
        let ten = Some(std::time::Duration::from_secs(10));
        assert_eq!(git_write_timeout_with(&["fetch"], Some("10")), ten);
        assert_eq!(git_write_timeout_with(&["commit"], Some(" 10 ")), ten);
        assert_eq!(git_write_timeout_with(&["push"], Some("0")), None);
        assert_eq!(git_write_timeout_with(&["commit"], Some("0")), None);
        // An unparseable override falls back to the per-verb default.
        assert_eq!(
            git_write_timeout_with(&["commit"], Some("soon")),
            Some(std::time::Duration::from_secs(15 * 60))
        );
    }

    #[test]
    fn run_w_unlocked_with_returns_stdout_of_a_finished_write() {
        let repo = testutil::TestRepo::new("w-ok");
        let out = run_w_unlocked_with(
            &repo.loc(),
            &[],
            &["config", "--local", "--get", "core.bare"],
            Some(std::time::Duration::from_secs(30)),
        )
        .unwrap();
        assert_eq!(out.trim(), "false");
    }

    #[test]
    fn run_w_unlocked_with_keeps_the_failed_text_on_nonzero_exit() {
        let repo = testutil::TestRepo::new("w-fail");
        let error = run_w_unlocked_with(
            &repo.loc(),
            &[],
            &["update-ref", "refs/heads/x", "not-a-revision"],
            Some(std::time::Duration::from_secs(30)),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("git update-ref refs/heads/x not-a-revision failed:"),
            "{error}"
        );
    }

    #[test]
    fn run_stdin_with_returns_stdout_of_a_finished_command() {
        let repo = testutil::TestRepo::new("stdin-ok");
        let out = run_stdin_with(
            &repo.loc(),
            &[],
            &["hash-object", "--stdin"],
            b"hello\n",
            Some(std::time::Duration::from_secs(30)),
        )
        .unwrap();
        assert_eq!(out.trim(), "ce013625030ba8dba906f756967f9e9ca394464a");
    }

    #[test]
    fn run_stdin_with_folds_stderr_into_the_error_on_nonzero_exit() {
        let repo = testutil::TestRepo::new("stdin-fail");
        let error = run_stdin_with(
            &repo.loc(),
            &[],
            &["apply", "--check", "-"],
            b"this is not a patch\n",
            Some(std::time::Duration::from_secs(30)),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("git apply --check - failed:"), "{error}");
        assert!(
            error.len() > "git apply --check - failed: ".len(),
            "{error}"
        );
    }

    #[test]
    fn run_stdin_with_kills_a_hung_command() {
        let repo = testutil::TestRepo::new("stdin-hang");
        let start = std::time::Instant::now();
        let error = run_stdin_with(
            &repo.loc(),
            &[],
            &["-c", "alias.hang=!sleep 30", "hang"],
            b"payload",
            Some(std::time::Duration::from_millis(300)),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("timed out after"), "{error}");
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
    }

    #[test]
    fn run_w_unlocked_with_kills_a_hung_write() {
        // A shell alias stands in for a wedged write; its `sleep` is a child of
        // git, so only a process-group kill returns promptly.
        let repo = testutil::TestRepo::new("w-hang");
        let start = std::time::Instant::now();
        let error = run_w_unlocked_with(
            &repo.loc(),
            &[],
            &["-c", "alias.hang=!sleep 30", "hang"],
            Some(std::time::Duration::from_millis(300)),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("timed out after"), "{error}");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "the write must be killed at its bound, not after the sleep"
        );
    }

    #[test]
    fn output_bounded_disabled_timeout_runs_to_completion() {
        let mut c = std::process::Command::new("printf");
        c.arg("ok");
        let out = output_bounded_with(c, &["printf", "ok"], None).unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok");
    }

    #[test]
    fn output_bounded_with_input_captures_echo_byte_exact() {
        let input = b"binary\0payload\xff\n";
        let c = std::process::Command::new("cat");
        let before = git_spawn_count();
        let out = output_bounded_with_input(
            c,
            &["cat"],
            Some(input),
            Some(std::time::Duration::from_secs(5)),
        )
        .unwrap();
        assert_eq!(out.stdout, input);
        assert_eq!(git_spawn_count(), before + 1);
    }

    #[test]
    fn output_bounded_with_input_kills_a_command_that_never_reads_stdin() {
        let start = std::time::Instant::now();
        let mut c = std::process::Command::new("sh");
        c.args(["-c", "sleep 30"]);
        let error = output_bounded_with_input(
            c,
            &["sh", "-c", "sleep 30"],
            Some(b"payload"),
            Some(std::time::Duration::from_secs(1)),
        )
        .expect_err("a sleeping command must hit the input-aware deadline");
        assert_eq!(
            error.to_string(),
            "git sh -c sleep 30 timed out after 1s (killed)"
        );
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn output_bounded_with_input_handles_a_child_that_closes_stdin_early() {
        let c = std::process::Command::new("true");
        let input = vec![b'x'; 1 << 20];
        let out = output_bounded_with_input(
            c,
            &["true"],
            Some(&input),
            Some(std::time::Duration::from_secs(5)),
        )
        .unwrap();
        assert!(out.status.success());
        assert!(out.stdout.is_empty());
    }

    #[test]
    fn output_bounded_with_input_preserves_stderr_after_early_nonzero_exit() {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", "printf failure >&2; exit 1"]);
        let input = vec![b'x'; 1 << 20];
        let out = output_bounded_with_input(
            c,
            &["sh", "-c", "printf failure >&2; exit 1"],
            Some(&input),
            Some(std::time::Duration::from_secs(5)),
        )
        .unwrap();
        assert!(!out.status.success());
        assert_eq!(out.stderr, b"failure");
    }

    #[test]
    fn output_bounded_does_not_wait_for_a_pipe_holding_descendant() {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", "sleep 30 & echo ok"]);
        let start = std::time::Instant::now();
        let out =
            output_bounded_with(c, &["sh"], Some(std::time::Duration::from_secs(20))).unwrap();
        assert_eq!(out.stdout, b"ok\n");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "returned after {:?}, despite git's leader exiting promptly",
            start.elapsed()
        );
    }

    #[test]
    fn output_bounded_keeps_large_output_whole() {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", "head -c 200000 /dev/zero"]);
        let out =
            output_bounded_with(c, &["sh"], Some(std::time::Duration::from_secs(20))).unwrap();
        assert_eq!(out.stdout.len(), 200000);
    }

    #[test]
    fn output_bounded_caps_kill_a_stdout_flood() {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", "head -c 5000 /dev/zero"]);
        let error = output_bounded_with_input_caps(
            c,
            &["sh"],
            None,
            Some(std::time::Duration::from_secs(20)),
            1024,
            256,
        )
        .expect_err("5000 stdout bytes must exceed a 1024-byte cap")
        .to_string();
        assert!(error.contains("exceeded"), "{error}");
        assert!(error.contains("stdout"), "{error}");
        assert!(error.contains("1024 bytes"), "{error}");
    }

    #[test]
    fn output_bounded_caps_kill_a_stderr_flood() {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", "head -c 5000 /dev/zero >&2"]);
        let error = output_bounded_with_input_caps(
            c,
            &["sh"],
            None,
            Some(std::time::Duration::from_secs(20)),
            1024,
            256,
        )
        .expect_err("5000 stderr bytes must exceed a 256-byte cap")
        .to_string();
        assert!(error.contains("exceeded"), "{error}");
        assert!(error.contains("stderr"), "{error}");
    }

    #[test]
    fn output_bounded_caps_allow_output_exactly_at_the_cap() {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", "head -c 1024 /dev/zero; head -c 256 /dev/zero >&2"]);
        let out = output_bounded_with_input_caps(
            c,
            &["sh"],
            None,
            Some(std::time::Duration::from_secs(20)),
            1024,
            256,
        )
        .unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, vec![0u8; 1024]);
        assert_eq!(out.stderr, vec![0u8; 256]);
    }

    #[test]
    fn output_bounded_caps_leave_a_small_run_byte_identical() {
        let mut c = std::process::Command::new("printf");
        c.arg("small\\0run");
        let out = output_bounded_with_input_caps(
            c,
            &["printf"],
            None,
            Some(std::time::Duration::from_secs(5)),
            1024,
            256,
        )
        .unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"small\0run");
        assert!(out.stderr.is_empty());
    }

    #[test]
    fn opt_out_without_timeout_still_caps_stdout() {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", "head -c 2048 /dev/zero"]);
        let error = output_bounded_with_input_caps(c, &["sh"], None, None, 1024, 1024)
            .expect_err("the opt-out must keep the stdout cap")
            .to_string();
        assert!(
            error.contains("output exceeded 1024 bytes on stdout"),
            "{error}"
        );
    }

    #[test]
    fn opt_out_without_timeout_returns_output_under_the_cap() {
        let mut c = std::process::Command::new("printf");
        c.arg("opt\\0out");
        let out = output_bounded_with_input_caps(c, &["printf"], None, None, 1024, 1024).unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"opt\0out");
        assert!(out.stderr.is_empty());
    }

    #[test]
    fn opt_out_with_stdin_still_caps() {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", "cat; head -c 2048 /dev/zero"]);
        let error = output_bounded_with_input_caps(c, &["sh"], Some(b"in"), None, 1024, 1024)
            .expect_err("the opt-out with stdin must keep the stdout cap")
            .to_string();
        assert!(
            error.contains("output exceeded 1024 bytes on stdout"),
            "{error}"
        );
    }

    #[test]
    fn opt_out_with_stdin_round_trips_under_the_cap() {
        let c = std::process::Command::new("cat");
        let out = output_bounded_with_input_caps(c, &["cat"], Some(b"a\0\xff"), None, 1024, 1024)
            .unwrap();
        assert_eq!(out.stdout, b"a\0\xff");
    }

    #[test]
    fn output_cap_is_described_in_mib_when_whole() {
        assert_eq!(describe_output_cap(GIT_STDOUT_CAP), "256 MiB");
        assert_eq!(describe_output_cap(GIT_STDERR_CAP), "8 MiB");
        assert_eq!(describe_output_cap(1024), "1024 bytes");
    }

    #[test]
    fn parse_ahead_behind_malformed_is_none() {
        assert_eq!(parse_ahead_behind(""), None);
        assert_eq!(parse_ahead_behind("garbage"), None);
        assert_eq!(parse_ahead_behind("3"), None); // single field
        assert_eq!(parse_ahead_behind("a\tb"), None); // non-numeric
    }

    #[test]
    fn sum_numstat_totals_added_and_deleted() {
        assert_eq!(sum_numstat(b"").unwrap(), (0, 0));
        // `--numstat -z` is "<added>\t<deleted>\t<path>\0" per record.
        let out = [b"5\t2\tsrc/a.rs\0".as_slice(), b"10\t0\tsrc/b.rs\0"].concat();
        assert_eq!(sum_numstat(&out).unwrap(), (15, 2));
        // Binary files emit "-\t-\t<path>" and contribute nothing.
        let out = b"3\t1\tsrc/a.rs\0-\t-\tlogo.png\0";
        assert_eq!(sum_numstat(out).unwrap(), (3, 1));
        // A path with spaces/tabs remains one NUL-framed record.
        assert_eq!(sum_numstat(b"4\t4\tdir/a b.rs\0").unwrap(), (4, 4));
    }

    #[test]
    fn numstat_binary_rows_are_kept_like_native() {
        let rows = parse_numstat_z(b"1\t2\ta\0-\t-\tb.png\0").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].path, "a");
        assert_eq!(rows[1].path, "b.png");
        assert_eq!((rows[1].added, rows[1].deleted), (0, 0));
        assert!(rows[1].binary);
    }

    #[test]
    fn parse_numstat_z_rejects_output_truncated_inside_the_last_row() {
        let error = parse_numstat_z(b"1\t2\tpath").unwrap_err().to_string();
        assert!(error.contains("missing NUL terminator"));
    }

    #[test]
    fn parse_numstat_z_accepts_empty_output() {
        assert!(parse_numstat_z(b"").unwrap().is_empty());
    }

    #[test]
    fn typed_totals_marks_saturation_binary_and_unavailable() {
        let max = u32::MAX;
        let saturated = [
            DiffEntry {
                path: "a".into(),
                added: max,
                deleted: 0,
                binary: false,
            },
            DiffEntry {
                path: "b".into(),
                added: 1,
                deleted: 0,
                binary: false,
            },
        ];
        assert_eq!(
            typed_totals(Ok(&saturated)),
            (DiffCount::Capped, DiffCount::Exact(0))
        );

        let binary = [DiffEntry {
            path: "image.png".into(),
            added: 0,
            deleted: 0,
            binary: true,
        }];
        assert_eq!(
            typed_totals(Ok(&binary)),
            (DiffCount::Binary, DiffCount::Binary)
        );
        assert_eq!(
            typed_totals(Err(anyhow::anyhow!("numstat failed"))),
            (DiffCount::Unavailable, DiffCount::Unavailable)
        );
        let mixed = [
            DiffEntry {
                path: "code.rs".into(),
                added: 40,
                deleted: 0,
                binary: false,
            },
            DiffEntry {
                path: "image.png".into(),
                added: 0,
                deleted: 0,
                binary: true,
            },
        ];
        assert_eq!(
            typed_totals(Ok(&mixed)),
            (DiffCount::Exact(40), DiffCount::Exact(0))
        );
    }

    #[test]
    fn merge_probe_exit_classifier_distinguishes_absence_from_failure() {
        assert!(classify_presence_exit(0, "probe").unwrap());
        assert!(!classify_presence_exit(1, "probe").unwrap());
        assert!(classify_presence_exit(128, "probe").is_err());
        // A remote transport failure is not an unborn branch, even if a later
        // object-format command might succeed after the connection recovers.
        assert!(classify_presence_exit(255, "HEAD").is_err());
    }

    #[test]
    fn merge_state_reports_non_repository_probe_failure() {
        let fixture = tempfile::tempdir().unwrap();
        std::fs::write(fixture.path().join(".git"), "").unwrap();
        let loc = GitLoc::Local(fixture.path().to_path_buf());
        let error = CliGit.merge_state(&loc).unwrap_err().to_string();
        assert!(
            error.contains("probe failed") || error.contains("not a git repository"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn numstat_malformed_records_are_errors() {
        for bad in [
            &b"1\t2\n\0"[..],           // missing path
            &b"1\t2\t\0"[..],           // empty path
            &b"1\n\0"[..],              // missing fields
            &b"x\t2\tp\0"[..],          // non-numeric
            &b"-\t2\tp\0"[..],          // half binary marker
            &b"+1\t2\tp\0"[..],         // not plain decimal
            &b"4294967296\t0\tp\0"[..], // above u32::MAX
            &b"99999999999999999999999999\t0\tp\0"[..],
        ] {
            assert!(parse_numstat_z(bad).is_err(), "{bad:?} must be an error");
        }
    }

    #[test]
    fn numstat_boundaries_and_aggregate_overflow_saturate() {
        let max = u32::MAX;
        assert_eq!(
            sum_numstat(format!("{}\t{}\tp\0", max - 1, max).as_bytes()).unwrap(),
            (max - 1, max)
        );
        // Two max-sized files overflow the aggregate: saturate, never panic or wrap.
        let mut out = format!("{max}\t{max}\ta\0").into_bytes();
        out.extend_from_slice(b"1\t1\tb\0");
        assert_eq!(sum_numstat(&out).unwrap(), (max, max));
    }

    #[test]
    fn numstat_z_parses_normal_binary_and_rename_records() {
        let rows = parse_numstat_z(
            b"2\t1\tfile\twith-tab\0-\t-\timage.png\x003\t4\t\0old\nname\0new\tname\0",
        )
        .unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(
            (rows[0].added, rows[0].deleted, rows[0].path.as_str()),
            (2, 1, "file\twith-tab")
        );
        assert!(rows[1].binary);
        assert_eq!(rows[1].path, "image.png");
        assert_eq!(
            (rows[2].added, rows[2].deleted, rows[2].path.as_str()),
            (3, 4, "new\tname")
        );
        assert_eq!(
            parse_numstat_z(b"1\t0\tquote\"and\\slash\0").unwrap()[0].path,
            "quote\"and\\slash"
        );
        assert!(parse_numstat_z(b"").unwrap().is_empty());
    }

    #[test]
    fn numstat_z_rejects_truncated_and_malformed_records() {
        for bad in [
            &b"1\t2\tpath"[..],
            &b"1\tpath\0"[..],
            &b"1\t2\t\0"[..],
            &b"1\t2\t\0old\0"[..],
            &b"x\t2\tpath\0"[..],
            &b"4294967296\t0\tpath\0"[..],
            &b"-\t2\tpath\0"[..],
        ] {
            assert!(parse_numstat_z(bad).is_err(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn numstat_z_quote_round_trips_invalid_utf8() {
        let bytes = b"bad\xff\tx";
        let quoted = quote_c_path(bytes);
        assert_eq!(quoted, "\"bad\\377\\tx\"");
        assert_eq!(unquote_c_path(&quoted).as_deref(), Some(bytes.as_slice()));
    }

    #[test]
    fn numstat_z_cli_diff_files_round_trips_tab_and_newline_paths() {
        if cfg!(windows) {
            return;
        }
        let repo = testutil::TestRepo::new("numstat-z-paths");
        let tab_path = "a\tb.txt";
        let newline_path = "line\nbreak.txt";
        let rename_old_path = "rename-old.txt";
        let rename_new_path = "rename-new.txt";
        std::fs::write(repo.dir.join(tab_path), "before\n").unwrap();
        std::fs::write(repo.dir.join(newline_path), "before\n").unwrap();
        std::fs::write(repo.dir.join(rename_old_path), "unchanged\n").unwrap();
        testutil::git_in(
            &repo.dir,
            &["add", "--", tab_path, newline_path, rename_old_path],
        );
        testutil::git_in(
            &repo.dir,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "initial",
            ],
        );
        std::fs::write(repo.dir.join(tab_path), "after\n").unwrap();
        std::fs::write(repo.dir.join(newline_path), "after\n").unwrap();
        testutil::git_in(&repo.dir, &["mv", rename_old_path, rename_new_path]);

        let mut paths = CliGit
            .diff_files(&repo.loc(), "HEAD")
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect::<Vec<_>>();
        paths.sort();
        let mut expected = vec![
            tab_path.to_owned(),
            newline_path.to_owned(),
            rename_old_path.to_owned(),
            rename_new_path.to_owned(),
        ];
        expected.sort();
        assert_eq!(paths, expected);
    }

    #[test]
    fn numstat_z_cli_rename_preserves_new_path() {
        let repo = testutil::TestRepo::new("numstat-z-rename");
        repo.commit_file("old-name.txt", "unchanged\n", "initial");
        testutil::git_in(&repo.dir, &["mv", "old-name.txt", "new-name.txt"]);
        testutil::git_in(&repo.dir, &["commit", "-q", "-m", "rename"]);

        let output = repo.out_bytes(&[
            "diff",
            "--numstat",
            "-z",
            "--find-renames",
            "HEAD~1",
            "HEAD",
        ]);
        let rows = parse_numstat_z(&output).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, "new-name.txt");
    }

    #[test]
    fn diff_files_on_an_unborn_head_lists_staged_files_as_added() {
        let repo = testutil::TestRepo::new("numstat-unborn-head");
        std::fs::write(repo.dir.join("new.txt"), "one\ntwo\n").unwrap();
        testutil::git_in(&repo.dir, &["add", "new.txt"]);
        let entries = CliGit.diff_files(&repo.loc(), "HEAD").unwrap();
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].path, "new.txt");
        assert_eq!(entries[0].added, 2);
        assert_eq!(entries[0].deleted, 0);
    }

    #[test]
    fn diff_hunks_on_an_unborn_head_previews_staged_files() {
        // Regression: the Changes list diffs an unborn HEAD against the empty
        // tree, but the hunk preview passed the literal `HEAD`, so every
        // preview in a fresh repository failed with "bad revision 'HEAD'".
        let repo = testutil::TestRepo::new("hunks-unborn-head");
        std::fs::write(repo.dir.join("new.txt"), "one\ntwo\n").unwrap();
        testutil::git_in(&repo.dir, &["add", "new.txt"]);
        let hunks = CliGit
            .diff_hunks(&repo.loc(), "HEAD", "new.txt", 16)
            .unwrap();
        assert_eq!(hunks.len(), 1, "{hunks:?}");
        assert_eq!(
            hunks[0].lines,
            vec![('+', "one".to_string()), ('+', "two".to_string())]
        );
    }

    #[test]
    fn cli_current_branch_matches_gix_for_unborn_tagged_and_detached_heads() {
        // Both backends refuse an unborn HEAD (see
        // `gix_current_branch_rejects_an_unborn_head_like_the_cli`).
        let repo = testutil::TestRepo::new("current-branch-unborn");
        let loc = repo.loc();
        assert!(CliGit.current_branch(&loc).is_err());
        assert!(GixGit::new().current_branch(&loc).is_err());

        repo.commit_file("a.txt", "a\n", "first");
        // A same-named tag makes `symbolic-ref --short HEAD` ambiguous and
        // can produce `heads/main` instead of the checked-out branch name.
        testutil::git_in(&repo.dir, &["tag", "main"]);
        assert_eq!(CliGit.current_branch(&loc).unwrap(), "main");
        let head = repo.head();
        testutil::git_in(&repo.dir, &["checkout", "-q", "--detach", &head]);
        assert_eq!(CliGit.current_branch(&loc).unwrap(), "HEAD");
        assert_eq!(GixGit::new().current_branch(&loc).unwrap(), "HEAD");
    }

    /// A repository whose HEAD commit carries a `gpgsig` header, with
    /// `log.showSignature` on and a verifier that prints to stderr (which Git
    /// relays onto stdout), so no real gpg is needed.
    #[cfg(unix)]
    fn signed_head_repo(tag: &str) -> testutil::TestRepo {
        use std::os::unix::fs::PermissionsExt as _;
        let repo = testutil::TestRepo::new(tag);
        repo.commit_file("a.txt", "a\n", "base");
        let tree = repo.out(&["rev-parse", "HEAD^{tree}"]);
        let parent = repo.head();
        let object = format!(
            "tree {tree}\nparent {parent}\nauthor t <t@e> 1700000000 +0000\n\
             committer t <t@e> 1700000000 +0000\n\
             gpgsig -----BEGIN PGP SIGNATURE-----\n \n fake\n -----END PGP SIGNATURE-----\n\nsigned\n"
        );
        let object_path = repo.dir.join(".git").join("signed-commit");
        std::fs::write(&object_path, object).unwrap();
        let oid = repo.out(&[
            "hash-object",
            "-t",
            "commit",
            "-w",
            object_path.to_str().unwrap(),
        ]);
        testutil::git_in(&repo.dir, &["update-ref", "refs/heads/main", &oid]);
        let verifier = repo.dir.join(".git").join("fake-gpg");
        std::fs::write(
            &verifier,
            "#!/bin/sh\necho 'gpg: fake verifier output' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&verifier, std::fs::Permissions::from_mode(0o755)).unwrap();
        testutil::git_in(&repo.dir, &["config", "log.showSignature", "true"]);
        testutil::git_in(
            &repo.dir,
            &["config", "gpg.program", verifier.to_str().unwrap()],
        );
        // Fixture self-check: a plain log really does carry verifier output.
        assert!(
            repo.out(&["log", "-1", "--format=%s"])
                .contains("fake verifier output")
        );
        repo
    }

    #[cfg(unix)]
    #[test]
    fn log_reads_ignore_log_show_signature() {
        // Regression: `log_commits`, `log_commits_ref` and `commit_times` did
        // not pass `--no-show-signature` (unlike `reflog`/`log_graph`), so a
        // user with `log.showSignature = true` got verifier text spliced into
        // the records, and the configured gpg program ran on every read.
        let repo = signed_head_repo("log-show-signature");
        let loc = repo.loc();
        let head = repo.head();

        let commits = CliGit.log_commits(&loc, 5).unwrap();
        assert_eq!(commits.len(), 2, "{commits:?}");
        assert_eq!(commits[0].sha, head);
        assert_eq!(commits[0].subject, "signed");

        let commits = CliGit.log_commits_ref(&loc, "main", 5).unwrap();
        assert_eq!(commits.len(), 2, "{commits:?}");
        assert_eq!(commits[0].sha, head);

        let times = CliGit.commit_times(&loc, 100_000).unwrap();
        assert_eq!(times.len(), 2, "{times:?}");
        assert!(times.contains(&1_700_000_000));

        let patch = CliGit.commit_diff(&loc, &head, None).unwrap();
        assert!(!patch.contains("fake verifier output"), "{patch}");
    }

    #[test]
    fn merge_state_reports_a_rebase_paused_without_rebase_head() {
        // Regression: a rebase stopped at a `break` (or a failed `exec`) has
        // its state dir but no `REBASE_HEAD`. `name-rev` then prints nothing,
        // so `merge_state` returned `Err` and the REBASING banner never showed.
        let repo = testutil::TestRepo::new("rebase-break");
        repo.commit_file("a.txt", "a\n", "first");
        repo.commit_file("b.txt", "b\n", "second");
        let editor = repo.dir.join(".git").join("seq-editor.sh");
        std::fs::write(&editor, "#!/bin/sh\necho break > \"$1\"\n").unwrap();
        let out = thegn_core::util::git_cmd(&repo.dir)
            .args(GIT_FIXTURE_OVERRIDES)
            .args(["rebase", "-i", "HEAD~1"])
            .env("GIT_SEQUENCE_EDITOR", "sh .git/seq-editor.sh")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@e")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@e")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(repo.dir.join(".git/rebase-merge/onto").is_file());
        assert!(!repo.dir.join(".git/REBASE_HEAD").exists());

        let state = CliGit
            .merge_state(&repo.loc())
            .unwrap()
            .expect("paused rebase detected");
        assert_eq!(state.kind, MergeKind::Rebase);
        assert_eq!(state.onto, "");
    }

    #[test]
    fn empty_tree_oid_follows_the_object_format() {
        assert_eq!(
            empty_tree_oid("sha1"),
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
        );
        assert_eq!(
            empty_tree_oid("sha256"),
            "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321"
        );
    }

    #[cfg(unix)]
    #[test]
    fn failed_head_probe_does_not_fall_back_to_object_format() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let fake_git = dir.path().join("fake-git");
        std::fs::write(
            &fake_git,
            "#!/bin/sh\ncase \"$3\" in\n  *'rev-parse --verify'*) exit 255 ;;\n  *'--show-object-format'*) echo sha1; exit 0 ;;\nesac\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o755)).unwrap();
        let loc = GitLoc::provider(
            vec![
                "sh".into(),
                "-c".into(),
                "exec \"$0\" \"$@\"".into(),
                fake_git.to_string_lossy().into_owned(),
            ],
            "/remote/repo",
        );

        let error = unborn_head_empty_tree(&loc).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("HEAD probe failed with exit 255")
        );
    }

    #[test]
    fn numstat_z_cli_diff_files_preserves_git_stderr() {
        let repo = testutil::TestRepo::new("numstat-z-stderr");
        repo.commit_file("tracked.txt", "content\n", "initial");

        let error = CliGit.diff_files(&repo.loc(), "bad-revision").unwrap_err();
        // git's own stderr must survive into the error.
        assert!(error.to_string().contains("'bad-revision'"), "{error:#}");
    }

    #[test]
    fn base_prefers_the_local_branch_origin_head_points_at() {
        // The regression this guards: diffing against `origin/HEAD` makes every
        // worktree branched off an unpushed local trunk report the trunk's whole
        // backlog, so all rows show the same number. The base must be LOCAL.
        assert_eq!(
            base_from_probe(Some("origin/main"), |b| b == "main"),
            Some("main".to_string())
        );
        // Trailing whitespace from `symbolic-ref` output is tolerated.
        assert_eq!(
            base_from_probe(Some("origin/main\n"), |b| b == "main"),
            Some("main".to_string())
        );
        // A non-`origin` remote name is stripped only when it is `origin/`.
        assert_eq!(
            base_from_probe(Some("origin/trunk"), |b| b == "trunk"),
            Some("trunk".to_string())
        );
    }

    #[test]
    fn base_keeps_the_remote_ref_when_no_local_branch_exists() {
        // A repo whose trunk isn't checked out locally: the remote-tracking ref
        // is the only resolvable base, so keep it rather than naming a ref that
        // doesn't exist (which would fail the diff and blank the badge).
        assert_eq!(
            base_from_probe(Some("origin/main"), |_| false),
            Some("origin/main".to_string())
        );
    }

    #[test]
    fn base_falls_back_to_main_then_master() {
        assert_eq!(
            base_from_probe(None, |b| b == "main"),
            Some("main".to_string())
        );
        assert_eq!(
            base_from_probe(None, |b| b == "master"),
            Some("master".to_string())
        );
        // `main` wins when both exist.
        assert_eq!(
            base_from_probe(None, |b| b == "main" || b == "master"),
            Some("main".to_string())
        );
    }

    #[test]
    fn base_is_none_when_nothing_resolves() {
        // No base => the caller skips the diff and reports no badge.
        assert_eq!(base_from_probe(None, |_| false), None);
        // An empty/whitespace `symbolic-ref` result is treated as absent, not as
        // a ref named "".
        assert_eq!(base_from_probe(Some(""), |_| false), None);
        assert_eq!(base_from_probe(Some("  \n"), |_| false), None);
    }

    #[test]
    fn base_from_probe_refuses_an_option_shaped_branch() {
        assert_eq!(base_from_probe(Some("--output=pwned"), |_| true), None);
        assert_eq!(
            base_from_probe(Some("origin/--output=pwned"), |b| b == "--output=pwned"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn glyph_reads_never_passes_an_option_shaped_base_to_git() {
        let repo = testutil::TestRepo::new("glyph-base-option");
        repo.commit_file("a.txt", "1", "initial");
        let sha = repo.out(&["rev-parse", "HEAD"]);
        std::fs::write(
            repo.dir.join(".git/refs/heads/--output=pwned"),
            format!("{sha}\n"),
        )
        .unwrap();
        let origin = repo.dir.join(".git/refs/remotes/origin");
        std::fs::create_dir_all(&origin).unwrap();
        std::fs::write(origin.join("HEAD"), "ref: refs/heads/--output=pwned\n").unwrap();
        assert_eq!(
            repo.out(&[
                "symbolic-ref",
                "--quiet",
                "--short",
                "refs/remotes/origin/HEAD"
            ]),
            "--output=pwned"
        );

        let reads = CliGit.glyph_reads(&repo.loc());
        assert!(
            matches!(&reads.branch_diff, Ok(None)),
            "{:?}",
            reads.branch_diff
        );
        assert!(
            !repo.dir.join("pwned...HEAD").exists(),
            "the option-shaped base must not reach git diff"
        );
    }

    #[test]
    fn merge_state_never_stats_a_reftable_repo() {
        let dir = std::env::temp_dir().join(format!("tg-reftable-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let loc = GitLoc::Local(dir.clone());
        assert!(stat_gitdir(&loc).is_some(), "files backend: stat path");
        std::fs::create_dir_all(dir.join(".git/reftable")).unwrap();
        assert!(stat_gitdir(&loc).is_none(), "reftable: CLI probes");
    }

    #[test]
    fn base_entry_is_validated_by_the_refs_print_not_the_clock() {
        let dir = std::env::temp_dir().join(format!("tg-baseprint-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(dir.join(".git/refs/heads")).unwrap();
        std::fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let a = thegn_core::git_memo::base_refs_print(&dir);
        assert!(a.is_some());
        let old = GLYPH_BASE_TTL * 10;
        // Equal prints: valid however old the entry is.
        assert!(base_entry_valid(a.as_ref(), a.as_ref(), old));
        // A moved print: invalid even when brand new.
        std::fs::write(dir.join(".git/refs/heads/main"), "0\n").unwrap();
        let b = thegn_core::git_memo::base_refs_print(&dir);
        let zero = std::time::Duration::ZERO;
        assert!(!base_entry_valid(b.as_ref(), a.as_ref(), zero));
        // No print on either side: the TTL decides, as before.
        assert!(base_entry_valid(None, None, zero));
        assert!(!base_entry_valid(None, None, old));
        assert!(
            !base_entry_valid(a.as_ref(), None, old),
            "mixed falls back to the TTL"
        );
    }

    #[test]
    fn base_cache_refetches_only_past_the_ttl() {
        assert!(should_reprobe_base(None, GLYPH_BASE_TTL));
        assert!(!should_reprobe_base(
            Some(std::time::Duration::ZERO),
            GLYPH_BASE_TTL
        ));
        assert!(!should_reprobe_base(
            Some(GLYPH_BASE_TTL - std::time::Duration::from_millis(1)),
            GLYPH_BASE_TTL
        ));
        assert!(should_reprobe_base(Some(GLYPH_BASE_TTL), GLYPH_BASE_TTL));
    }

    #[test]
    fn base_probe_failure_backoff_is_short_and_expires() {
        assert!(base_probe_backoff_active(std::time::Duration::ZERO));
        assert!(base_probe_backoff_active(
            GLYPH_BASE_FAILURE_BACKOFF - std::time::Duration::from_millis(1)
        ));
        assert!(!base_probe_backoff_active(GLYPH_BASE_FAILURE_BACKOFF));
    }

    #[test]
    fn glyph_base_purge_evicts_expired_success_and_failure_entries() {
        let now = std::time::Instant::now();
        let old = |age| now.checked_sub(age).unwrap();
        let print = Some(thegn_core::git_memo::base_refs_print(&repo_root()).unwrap());
        let mut bases = std::collections::HashMap::from([
            (
                RepoExecutionIdentity("no-print-old".into()),
                (Some("main".into()), old(GLYPH_BASE_TTL), None),
            ),
            (
                RepoExecutionIdentity("print-old".into()),
                (
                    Some("main".into()),
                    old(GLYPH_BASE_PRINT_IDLE_TTL),
                    print.clone(),
                ),
            ),
            (
                RepoExecutionIdentity("print-recent".into()),
                (None, now, print),
            ),
        ]);
        let mut failures = std::collections::HashMap::from([
            (
                RepoExecutionIdentity("failure-old".into()),
                old(GLYPH_BASE_FAILURE_BACKOFF),
            ),
            (RepoExecutionIdentity("failure-recent".into()), now),
        ]);
        purge_expired_glyph_bases(&mut bases, &mut failures, now, GLYPH_BASE_PRINT_IDLE_TTL);
        assert!(!bases.contains_key(&RepoExecutionIdentity("no-print-old".into())));
        assert!(!bases.contains_key(&RepoExecutionIdentity("print-old".into())));
        assert!(bases.contains_key(&RepoExecutionIdentity("print-recent".into())));
        assert!(!failures.contains_key(&RepoExecutionIdentity("failure-old".into())));
        assert!(failures.contains_key(&RepoExecutionIdentity("failure-recent".into())));
    }

    #[test]
    fn glyph_base_print_hit_refreshes_idle_expiry() {
        let now = std::time::Instant::now();
        let print = Some(thegn_core::git_memo::base_refs_print(&repo_root()).unwrap());
        let key = RepoExecutionIdentity("print-used-recently".into());
        let mut bases = std::collections::HashMap::from([(
            key.clone(),
            (
                Some("main".into()),
                now.checked_sub(GLYPH_BASE_PRINT_IDLE_TTL + std::time::Duration::from_secs(1))
                    .unwrap(),
                print.clone(),
            ),
        )]);
        assert_eq!(
            cached_glyph_base(&mut bases, &key, print.as_ref(), now),
            Some(Some("main".into()))
        );

        let mut failures = std::collections::HashMap::new();
        purge_expired_glyph_bases(&mut bases, &mut failures, now, GLYPH_BASE_PRINT_IDLE_TTL);
        assert!(bases.contains_key(&key));
    }

    #[test]
    fn print_validated_entry_survives_a_quiet_row_rescan_gap() {
        let effective = effective_print_idle_ttl(900_000);
        let now = std::time::Instant::now()
            .checked_add(effective + std::time::Duration::from_secs(2))
            .unwrap();
        let print = Some(thegn_core::git_memo::base_refs_print(&repo_root()).unwrap());
        let mut bases = std::collections::HashMap::from([
            (
                RepoExecutionIdentity("quiet-row-gap-kept".into()),
                (
                    Some("main".into()),
                    now.checked_sub(std::time::Duration::from_secs(899))
                        .unwrap(),
                    print.clone(),
                ),
            ),
            (
                RepoExecutionIdentity("past-effective-ttl".into()),
                (
                    Some("main".into()),
                    now.checked_sub(effective + std::time::Duration::from_secs(1))
                        .unwrap(),
                    print,
                ),
            ),
        ]);
        let mut failures = std::collections::HashMap::new();

        purge_expired_glyph_bases(&mut bases, &mut failures, now, effective);

        assert!(bases.contains_key(&RepoExecutionIdentity("quiet-row-gap-kept".into())));
        assert!(!bases.contains_key(&RepoExecutionIdentity("past-effective-ttl".into())));
        assert_eq!(effective_print_idle_ttl(0), GLYPH_BASE_PRINT_IDLE_TTL);
    }

    #[test]
    fn glyph_base_store_is_fenced_by_invalidation_generation() {
        let key = RepoExecutionIdentity("generation-fence".into());
        let entry = (Some("main".into()), std::time::Instant::now(), None);
        let mut cache = std::collections::HashMap::new();
        assert!(store_glyph_base(
            &mut cache,
            key.clone(),
            entry.clone(),
            7,
            7
        ));
        assert_eq!(cache.get(&key), Some(&entry));

        let untouched_key = RepoExecutionIdentity("untouched-generation-fence".into());
        let untouched_entry = (None, std::time::Instant::now(), None);
        cache.insert(untouched_key.clone(), untouched_entry.clone());
        assert!(!store_glyph_base(&mut cache, key, entry, 7, 8));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(&untouched_key), Some(&untouched_entry));
    }

    #[test]
    fn invalidate_glyph_base_advances_generation() {
        let before = GLYPH_BASE_GENERATION.load(std::sync::atomic::Ordering::Acquire);
        invalidate_glyph_base(&GitLoc::Local(
            std::env::temp_dir().join("generation-fence"),
        ));
        let after = GLYPH_BASE_GENERATION.load(std::sync::atomic::Ordering::Acquire);
        assert!(after > before);
    }

    #[test]
    fn commit_times_rejects_malformed_rows_without_shortening_feed() {
        assert!(parse_commit_times("1\nx\n2\n").is_err());
        assert_eq!(parse_commit_times("1\n\n2\n").unwrap(), vec![1, 2]);
    }

    #[test]
    fn parse_commit_times_rejects_output_truncated_without_final_newline() {
        assert!(parse_commit_times("1\n2").is_err());
    }

    #[test]
    fn execution_identity_separates_placements_without_retaining_authority_secrets() {
        let a = GitLoc::provider(
            vec!["sprite".into(), "exec".into(), "-s".into(), "alpha".into()],
            "/workspace",
        );
        let b = GitLoc::provider(
            vec!["sprite".into(), "exec".into(), "-s".into(), "beta".into()],
            "/workspace",
        );
        let key_a = repo_execution_identity(&a);
        assert_ne!(key_a, repo_execution_identity(&b));
        assert!(!key_a.0.contains("alpha"));
        assert!(!key_a.0.contains("workspace"));

        let target = thegn_core::remote::SshTarget {
            host: "same-host-secret".into(),
            port: 22,
            forward_agent: false,
            ssh_config: Some("/secret/config".into()),
            jump_host: Some("secret-jump".into()),
            identity: Some("/secret/key".into()),
            extra_args: vec!["secret-arg".into()],
        };
        let ssh_loc = |target: &thegn_core::remote::SshTarget| {
            GitLoc::from_db(
                "/ignored",
                Some(&GitLoc::remote_db_string_for(target, "/workspace")),
            )
        };
        let original = repo_execution_identity(&ssh_loc(&target));
        let mut variants = Vec::new();
        let mut changed = target.clone();
        changed.host = "other-host".into();
        variants.push(changed);
        let mut changed = target.clone();
        changed.port = 2200;
        variants.push(changed);
        let mut changed = target.clone();
        changed.forward_agent = true;
        variants.push(changed);
        let mut changed = target.clone();
        changed.ssh_config = Some("other-config".into());
        variants.push(changed);
        let mut changed = target.clone();
        changed.jump_host = Some("other-jump".into());
        variants.push(changed);
        let mut changed = target.clone();
        changed.identity = Some("other-key".into());
        variants.push(changed);
        let mut changed = target;
        changed.extra_args = vec!["other-arg".into()];
        variants.push(changed);
        for variant in variants {
            let key = repo_execution_identity(&ssh_loc(&variant));
            assert_ne!(original, key);
            for secret in [
                "same-host-secret",
                "/secret/config",
                "secret-jump",
                "/secret/key",
                "secret-arg",
            ] {
                assert!(!key.0.contains(secret));
            }
        }
    }

    #[test]
    fn local_execution_identity_survives_gitdir_entry_churn() {
        let dir = std::env::temp_dir().join(format!("tg-git-identity-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let loc = GitLoc::Local(dir.clone());
        let before = repo_execution_identity(&loc);
        // Index lock/rename activity changes gitdir mtime and length. It must
        // not invalidate the repository execution identity.
        std::fs::write(dir.join(".git/index.lock"), b"lock").unwrap();
        std::fs::rename(dir.join(".git/index.lock"), dir.join(".git/index")).unwrap();
        assert_eq!(before, repo_execution_identity(&loc));
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn repo_root() -> std::path::PathBuf {
        // The svc crate dir is <root>/crates/thegn-svc; the repo root is two up.
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap()
            .to_path_buf()
    }

    #[test]
    fn cli_and_gix_agree_on_current_branch_and_branches() {
        let loc = GitLoc::for_worktree(&repo_root());
        let cli = CliGit;
        let gix = GixGit::new();

        let cb_cli = cli.current_branch(&loc).unwrap();
        let cb_gix = gix.current_branch(&loc).unwrap();
        assert_eq!(cb_cli, cb_gix, "gix and git disagree on current branch");
        assert!(!cb_cli.is_empty());

        let mut b_cli: Vec<String> = cli
            .branches(&loc)
            .unwrap()
            .into_iter()
            .map(|b| b.name)
            .collect();
        let mut b_gix: Vec<String> = gix
            .branches(&loc)
            .unwrap()
            .into_iter()
            .map(|b| b.name)
            .collect();
        b_cli.sort();
        b_gix.sort();
        assert_eq!(b_cli, b_gix, "gix and git disagree on the branch set");
        // A worktree on a branch has exactly one HEAD branch; a detached worktree
        // (e.g. the merge-queue's throwaway gate worktree, which runs this suite)
        // has none. `current_branch` yields the "HEAD" sentinel when detached.
        let expected_heads = usize::from(cb_cli != "HEAD");
        assert_eq!(
            gix.branches(&loc)
                .unwrap()
                .iter()
                .filter(|b| b.is_head)
                .count(),
            expected_heads
        );
    }

    #[test]
    fn gix_current_branch_rejects_an_unborn_head_like_the_cli() {
        let repo = testutil::TestRepo::new("unborn-current-branch");
        assert!(CliGit.current_branch(&repo.loc()).is_err());
        assert!(GixGit::new().current_branch(&repo.loc()).is_err());
    }

    #[test]
    fn cli_current_branch_ignores_same_named_tag() {
        let repo = testutil::TestRepo::new("branch-tag");
        std::fs::write(repo.dir.join("tracked.txt"), "topic\n").unwrap();
        testutil::git_in(&repo.dir, &["add", "tracked.txt"]);
        testutil::git_in(&repo.dir, &["commit", "-q", "-m", "initial"]);
        testutil::git_in(&repo.dir, &["branch", "-M", "topic"]);
        testutil::git_in(&repo.dir, &["tag", "topic"]);

        assert_eq!(CliGit.current_branch(&repo.loc()).unwrap(), "topic");
    }

    #[test]
    fn branches_full_round_trips_through_for_each_ref() {
        // Regression guard for the command↔parser contract. `for-each-ref`
        // takes `%XX` for a hex byte, NOT `git log`'s `%xXX`: the format once
        // used `%x1f`, which for-each-ref emitted as the literal text "%x1f",
        // so `parse_branches` found no 0x1f separators and dropped every row —
        // the panel showed "no branches" on a repo full of them. A unit test of
        // the parser alone can't catch this; only running the real command
        // through the parser does.
        let repo = testutil::TestRepo::new("branches-full");
        repo.commit_file("a.txt", "1", "first");
        repo.commit_file("b.txt", "2", "second");
        testutil::git_in(&repo.dir, &["branch", "feature/x"]);
        testutil::git_in(&repo.dir, &["branch", "bugfix/y"]);

        let full = CliGit.branches_full(&repo.loc()).unwrap();
        let mut names: Vec<&str> = full.iter().map(|b| b.name.as_str()).collect();
        names.sort();
        assert_eq!(
            names,
            vec!["bugfix/y", "feature/x", "main"],
            "branches_full must list every branch (empty ⇒ format/parse mismatch)"
        );

        // Fields actually landed (the separators parsed): a 40-char sha, a real
        // committer date, and the subject (which rides last, after every sep).
        for b in &full {
            assert_eq!(b.sha.len(), 40, "sha not parsed for {}", b.name);
            assert!(b.date > 0, "committer date not parsed for {}", b.name);
        }
        let head: Vec<&str> = full
            .iter()
            .filter(|b| b.is_head)
            .map(|b| b.name.as_str())
            .collect();
        assert_eq!(head, vec!["main"], "exactly one HEAD, and it's main");
        assert_eq!(
            full.iter().find(|b| b.name == "main").unwrap().subject,
            "second"
        );
    }

    #[test]
    fn branch_refs_keep_overlapping_branch_tag_and_remote_identities() {
        let repo = testutil::TestRepo::new("branch-refs");
        repo.commit_file("a.txt", "1", "first");
        testutil::git_in(&repo.dir, &["branch", "release"]);
        let release_tip = repo.head();
        repo.commit_file("a.txt", "2", "second");
        testutil::git_in(
            &repo.dir,
            &["tag", "-a", "release", "-m", "annotated", "HEAD"],
        );
        testutil::git_in(
            &repo.dir,
            &["update-ref", "refs/remotes/origin/release", &release_tip],
        );
        testutil::git_in(&repo.dir, &["symbolic-ref", "HEAD", "refs/heads/release"]);
        testutil::git_in(&repo.dir, &["config", "remote.origin.url", "."]);
        testutil::git_in(
            &repo.dir,
            &[
                "config",
                "remote.origin.fetch",
                "+refs/heads/*:refs/remotes/origin/*",
            ],
        );
        testutil::git_in(&repo.dir, &["config", "branch.release.remote", "origin"]);
        testutil::git_in(
            &repo.dir,
            &["config", "branch.release.merge", "refs/heads/release"],
        );

        let refs = CliGit.branch_refs(&repo.loc()).unwrap();
        assert!(refs.iter().any(|reference| {
            reference.kind == BranchRefKind::Local
                && reference.full_ref == "refs/heads/release"
                && reference.name == "release"
        }));
        assert!(refs.iter().any(|reference| {
            reference.kind == BranchRefKind::RemoteTracking
                && reference.full_ref == "refs/remotes/origin/release"
                && reference.name == "origin/release"
        }));
        assert!(refs.iter().any(|reference| {
            reference.kind == BranchRefKind::Tag
                && reference.full_ref == "refs/tags/release"
                && reference.name == "release"
                && reference.sha != release_tip
        }));
        let branches = CliGit.branches_full(&repo.loc()).unwrap();
        let current = branches
            .iter()
            .find(|branch| branch.name == "release")
            .unwrap();
        assert!(current.is_head);
        assert_eq!(current.upstream.as_deref(), Some("origin/release"));
        assert_eq!(
            CliGit.current_branch_ref(&repo.loc()).unwrap().as_deref(),
            Some("refs/heads/release")
        );
    }

    #[test]
    fn branch_ref_parser_rejects_oversized_fields_before_building_rows() {
        let oversized = format!(
            "refs/heads/{}\u{1f}{}\u{1f}0\u{1f}subject\n",
            "x".repeat(thegn_core::gitrefs::MAX_GIT_FIELD_BYTES),
            "a".repeat(40)
        );
        assert!(parse_branch_refs(&oversized).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn branch_refs_reject_invalid_utf8_even_when_replacement_character_ref_exists() {
        use std::os::unix::ffi::OsStringExt;

        let repo = testutil::TestRepo::new("branch-refs-invalid-utf8");
        repo.commit_file("a.txt", "1", "first");
        testutil::git_in(&repo.dir, &["branch", "release�"]);
        let invalid_ref = std::ffi::OsString::from_vec(b"refs/heads/release\xff".to_vec());
        let output = thegn_core::util::git_cmd(&repo.dir)
            .arg("update-ref")
            .arg(invalid_ref)
            .arg(repo.head())
            .output()
            .unwrap();
        assert!(output.status.success());

        let error = CliGit.branch_refs(&repo.loc()).unwrap_err();
        assert!(error.to_string().contains("not valid UTF-8"));
    }

    #[test]
    fn cli_worktree_enumeration_includes_the_root() {
        let root = repo_root();
        let wts = CliGit.worktrees(&root).unwrap();
        assert!(!wts.is_empty());
        // The canonical root path should appear among the worktrees.
        let canon = std::fs::canonicalize(&root).unwrap();
        assert!(wts.iter().any(|w| {
            std::fs::canonicalize(&w.path)
                .map(|p| p == canon)
                .unwrap_or(false)
        }));
    }

    #[test]
    fn worktree_list_z_parses_every_real_record_shape() {
        let sha1 = "a".repeat(40);
        let sha256 = "b".repeat(64);
        let listing = format!(
            "worktree /r\0HEAD {sha1}\0branch refs/heads/main\0\0\
             worktree /r/wt\0HEAD {sha1}\0detached\0\0\
             worktree /r.git\0bare\0\0\
             worktree /w\0HEAD {sha1}\0branch refs/heads/x\0locked held\nby ci\0\0\
             worktree /gone\0HEAD {sha1}\0detached\0prunable gitdir file points to non-existent location\0\0\
             worktree /sha256\0HEAD {sha256}\0detached\0\0\
             worktree /unborn\0HEAD {}\0branch refs/heads/main\0\0",
            "0".repeat(40)
        );
        let worktrees = parse_worktrees_z(listing.as_bytes()).unwrap();
        assert_eq!(worktrees.len(), 7);
        assert_eq!(worktrees[0].path, "/r");
        assert_eq!(worktrees[0].head, WorktreeHead::Branch("main".into()));
        assert_eq!(worktrees[1].path, "/r/wt");
        assert_eq!(worktrees[1].head, WorktreeHead::Detached);
        assert_eq!(worktrees[2].path, "/r.git");
        assert_eq!(worktrees[2].head, WorktreeHead::Unborn);
        assert_eq!(worktrees[3].path, "/w");
        assert_eq!(worktrees[3].head, WorktreeHead::Branch("x".into()));
        assert_eq!(worktrees[4].path, "/gone");
        assert_eq!(worktrees[4].head, WorktreeHead::Detached);
        assert_eq!(worktrees[5].path, "/sha256");
        assert_eq!(worktrees[5].head, WorktreeHead::Detached);
        assert_eq!(worktrees[6].path, "/unborn");
        assert_eq!(worktrees[6].head, WorktreeHead::Branch("main".into()));
        assert!(parse_worktrees_z(b"").unwrap().is_empty());
    }

    #[test]
    fn worktree_list_z_rejects_malformed_framing() {
        let oid = "a".repeat(40);
        let cases = [
            format!("worktree /r\0HEAD {oid}\0detached\0"),
            format!("HEAD {oid}\0worktree /r\0detached\0\0"),
            format!("worktree /r\0worktree /s\0HEAD {oid}\0detached\0\0"),
            format!("worktree \0HEAD {oid}\0detached\0\0"),
            format!("worktree /r\0HEAD {}\0detached\0\0", "a".repeat(39)),
            format!("worktree /r\0HEAD {oid}\0branch refs/heads/a\0branch refs/heads/b\0\0"),
            format!("worktree /r\0HEAD {oid}\0branch refs/heads/a\0detached\0\0"),
            format!("worktree /r\0HEAD {oid}\0branch \0\0"),
        ];
        for bad in cases {
            assert!(
                parse_worktrees_z(bad.as_bytes()).is_err(),
                "accepted {bad:?}"
            );
        }
        let mut non_utf8_path = b"worktree /a\xff\0HEAD ".to_vec();
        non_utf8_path.extend_from_slice(oid.as_bytes());
        non_utf8_path.extend_from_slice(b"\0detached\0\0");
        assert!(parse_worktrees_z(&non_utf8_path).is_err());
    }

    #[test]
    fn worktree_list_z_requires_complete_unique_bounded_records() {
        let oid = "a".repeat(40);
        for malformed in [
            "worktree /incomplete\0\0".to_string(),
            format!("worktree /r\0HEAD {oid}\0bare\0\0"),
            "worktree /r\0bare\0bare\0\0".to_string(),
            format!("worktree /r\0HEAD {oid}\0unknown value\0\0"),
            format!("worktree /r\0HEAD {oid}\0locked\0locked again\0\0"),
            format!("worktree /r\0HEAD {oid}\0prunable\0prunable again\0\0"),
            format!("worktree /r\0HEAD {oid}\0branch refs/heads/\0\0"),
            "worktree /r\0bare\0\0worktree /r\0bare\0\0".to_string(),
        ] {
            assert!(
                parse_worktrees_z(malformed.as_bytes()).is_err(),
                "{malformed:?}"
            );
        }

        let long_path = format!("worktree {}\0bare\0\0", "x".repeat(32 * 1024 + 1));
        assert!(parse_worktrees_z(long_path.as_bytes()).is_err());
        let too_many: String = (0..10_001)
            .map(|index| format!("worktree /w{index}\0bare\0\0"))
            .collect();
        assert!(parse_worktrees_z(too_many.as_bytes()).is_err());
        let oversized = vec![b'x'; 4 * 1024 * 1024 + 1];
        assert!(parse_worktrees_z(&oversized).is_err());
    }

    #[test]
    fn worktree_list_lines_parses_every_real_record_shape() {
        let sha1 = "a".repeat(40);
        let sha256 = "b".repeat(64);
        let listing = format!(
            "worktree /r\nHEAD {sha1}\nbranch refs/heads/main\n\n\
             worktree /r/wt\nHEAD {sha1}\ndetached\n\n\
             worktree /r.git\nbare\n\n\
             worktree /w\nHEAD {sha1}\nbranch refs/heads/x\nlocked held by ci\n\n\
             worktree /gone\nHEAD {sha1}\ndetached\nprunable gitdir file points to non-existent location\n\n\
             worktree /sha256\nHEAD {sha256}\ndetached\n\n\
             worktree /unborn\nHEAD {}\nbranch refs/heads/main\n",
            "0".repeat(40)
        );

        let worktrees = parse_worktrees_lines(&listing).unwrap();
        assert_eq!(worktrees.len(), 7);
        assert_eq!(worktrees[0].path, "/r");
        assert_eq!(worktrees[0].head, WorktreeHead::Branch("main".into()));
        assert_eq!(worktrees[1].path, "/r/wt");
        assert_eq!(worktrees[1].head, WorktreeHead::Detached);
        assert_eq!(worktrees[2].path, "/r.git");
        assert_eq!(worktrees[2].head, WorktreeHead::Unborn);
        assert_eq!(worktrees[3].path, "/w");
        assert_eq!(worktrees[3].head, WorktreeHead::Branch("x".into()));
        assert_eq!(worktrees[4].path, "/gone");
        assert_eq!(worktrees[4].head, WorktreeHead::Detached);
        assert_eq!(worktrees[5].path, "/sha256");
        assert_eq!(worktrees[5].head, WorktreeHead::Detached);
        assert_eq!(worktrees[6].path, "/unborn");
        assert_eq!(worktrees[6].head, WorktreeHead::Branch("main".into()));
        assert!(parse_worktrees_lines(" \n\t\n").unwrap().is_empty());

        let cr_path = parse_worktrees_lines(&format!("worktree /a\r\nHEAD {sha1}\n")).unwrap();
        assert_eq!(cr_path[0].path, "/a\r");
    }

    #[test]
    fn worktree_list_lines_rejects_forged_and_ambiguous_records() {
        let oid = "a".repeat(40);
        let cases = [
            "worktree /a\nbranch refs/heads/evil\nbare\n".to_string(),
            format!("worktree /a\nprunable\nHEAD {oid}\nbranch refs/heads/x\n"),
            "worktree /a\nfoo\nbare\n".to_string(),
            format!("worktree /a\nworktree /x\nHEAD {oid}\ndetached\n"),
            format!("worktree /a\n\nworktree /x\nHEAD {oid}\ndetached\n"),
            format!("worktree /r\nHEAD {oid}\nbranch refs/heads/a\nbranch refs/heads/b\n"),
            format!("worktree /r\nHEAD {oid}\nbranch refs/heads/a\ndetached\n"),
            "worktree \nHEAD aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n".to_string(),
            format!("worktree /r\nHEAD {}\ndetached\n", "a".repeat(39)),
            format!("HEAD {oid}\nworktree /r\ndetached\n"),
            "worktree \"/q\\\\nx\"\nHEAD aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\ndetached\n"
                .to_string(),
            format!("worktree /a\nHEAD {oid}\nbare\n"),
            format!("worktree /a\nHEAD {oid}\n\n\nworktree /b\nbare\n"),
            format!("worktree /a\nHEAD {oid}\nHEAD {oid}\n"),
        ];
        for bad in cases {
            assert!(
                parse_worktrees_lines(&bad).is_err(),
                "accepted malformed listing {bad:?}"
            );
        }
    }

    #[test]
    fn worktree_list_lines_matches_real_git_porcelain() {
        let repo = testutil::TestRepo::new("wt-lines-real");
        repo.commit_file("tracked.txt", "content\n", "initial");
        let branch_path = repo.dir.join("feature");
        let branch_path_arg = branch_path.to_string_lossy().into_owned();
        testutil::git_in(
            &repo.dir,
            &["worktree", "add", "-q", "-b", "feature", &branch_path_arg],
        );
        let detached_path = repo.dir.join("detached");
        let detached_path_arg = detached_path.to_string_lossy().into_owned();
        testutil::git_in(
            &repo.dir,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                &detached_path_arg,
                "HEAD",
            ],
        );
        testutil::git_in(
            &repo.dir,
            &[
                "worktree",
                "lock",
                "--reason",
                "held by ci",
                &branch_path_arg,
            ],
        );

        let mut lines_cmd = thegn_core::util::git_cmd(&repo.dir);
        let lines_out = lines_cmd
            .args(["worktree", "list", "--porcelain"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(lines_out.status.success());
        let mut z_cmd = thegn_core::util::git_cmd(&repo.dir);
        let z_out = z_cmd
            .args(["worktree", "list", "--porcelain", "-z"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(z_out.status.success());

        let lines = String::from_utf8(lines_out.stdout).unwrap();
        let line_worktrees = parse_worktrees_lines(&lines).unwrap();
        let z_worktrees = parse_worktrees_z(&z_out.stdout).unwrap();
        assert_eq!(line_worktrees.len(), z_worktrees.len());
        for (line, z) in line_worktrees.iter().zip(&z_worktrees) {
            assert_eq!(line.path, z.path);
            assert_eq!(line.head, z.head);
        }
    }

    #[test]
    fn worktree_list_lines_refuses_a_newline_path_listing() {
        let repo = testutil::TestRepo::new("wt-lines-newline");
        repo.commit_file("f.txt", "one\n", "initial");
        let worktree_path = repo.dir.join("nl\nworktree fake");
        if let Err(error) = CliGit.add_worktree(&repo.dir, "nl", "main", &worktree_path) {
            panic!("could not create newline-path worktree fixture: {error}");
        }

        let mut lines_cmd = thegn_core::util::git_cmd(&repo.dir);
        let lines_out = lines_cmd
            .args(["worktree", "list", "--porcelain"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(lines_out.status.success());
        let mut z_cmd = thegn_core::util::git_cmd(&repo.dir);
        let z_out = z_cmd
            .args(["worktree", "list", "--porcelain", "-z"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(z_out.status.success());

        let lines = String::from_utf8(lines_out.stdout).unwrap();
        assert!(parse_worktrees_lines(&lines).is_err());
        assert!(parse_worktrees_z(&z_out.stdout).is_ok());
    }

    #[test]
    fn worktree_list_z_keeps_a_newline_path_as_one_worktree() {
        let repo = testutil::TestRepo::new("wt-newline");
        repo.commit_file("f.txt", "one\n", "c0");
        let wt = repo.dir.join("nl\nworktree fake");
        if let Err(error) = CliGit.add_worktree(&repo.dir, "nl", "main", &wt) {
            panic!("could not create newline-path worktree fixture: {error}");
        }

        let worktrees = CliGit.worktrees(&repo.dir).unwrap();
        let matching: Vec<_> = worktrees
            .iter()
            .filter(|worktree| {
                std::path::Path::new(&worktree.path).canonicalize().ok() == wt.canonicalize().ok()
            })
            .collect();
        assert_eq!(matching.len(), 1, "newline path must be one exact entry");
        assert_eq!(matching[0].head, WorktreeHead::Branch("nl".into()));
        assert_eq!(
            worktrees.len(),
            2,
            "listing must contain root plus nl worktree"
        );
        let truncated = repo
            .dir
            .join("nl")
            .canonicalize()
            .unwrap_or_else(|_| repo.dir.join("nl"));
        let truncated_unresolved = repo.dir.join("nl");
        assert!(
            !worktrees.iter().any(|worktree| {
                worktree.path == "fake"
                    || std::path::Path::new(&worktree.path) == truncated.as_path()
                    || std::path::Path::new(&worktree.path) == truncated_unresolved.as_path()
            }),
            "listing must not contain the old line parser's truncated entries"
        );
    }

    #[test]
    fn status_and_diff_run_without_error() {
        let loc = GitLoc::for_worktree(&repo_root());
        // Should not error on a normal repo (content is environment-dependent).
        let _ = CliGit.status(&loc).unwrap(); // best-effort: error already surfaced by unwrap; value unused
        let _ = CliGit.diff_files(&loc, "HEAD").unwrap(); // best-effort: error already surfaced by unwrap; value unused
    }

    #[test]
    fn remove_worktree_deletes_the_branch_not_the_path() {
        // Regression: remove_worktree(delete_branch=true) once passed the worktree
        // filesystem PATH to `git branch -D`, which always fails (a path isn't a
        // branch name), silently leaving the branch behind. It must resolve the
        // branch from the worktree list and delete THAT.
        let repo = testutil::TestRepo::new("rm-wt");
        repo.commit_file("f.txt", "one\n", "c0");
        let root = &repo.dir;
        let wt = repo.dir.join("linked-wt");

        // Add a worktree on a fresh branch, then remove it deleting the branch.
        CliGit.add_worktree(root, "feature-x", "main", &wt).unwrap();
        let wt_identity = repo_execution_identity(&GitLoc::Local(wt.clone()));
        base_cache().lock().unwrap().insert(
            wt_identity.clone(),
            (Some("main".into()), std::time::Instant::now(), None),
        );
        failed_base_cache()
            .lock()
            .unwrap()
            .insert(wt_identity.clone(), std::time::Instant::now());
        assert!(
            repo.out(&["branch", "--list", "feature-x"])
                .contains("feature-x"),
            "branch should exist after add_worktree"
        );

        CliGit.remove_worktree(root, &wt, true).unwrap();
        assert!(!base_cache().lock().unwrap().contains_key(&wt_identity));
        assert!(
            !failed_base_cache()
                .lock()
                .unwrap()
                .contains_key(&wt_identity)
        );

        assert!(!wt.exists(), "worktree dir should be gone");
        assert!(
            repo.out(&["branch", "--list", "feature-x"]).is_empty(),
            "branch feature-x must be deleted, not left behind"
        );

        // delete_branch=false leaves the branch alone.
        let wt2 = repo.dir.join("linked-wt-2");
        CliGit
            .add_worktree(root, "feature-y", "main", &wt2)
            .unwrap();
        CliGit.remove_worktree(root, &wt2, false).unwrap();
        assert!(
            repo.out(&["branch", "--list", "feature-y"])
                .contains("feature-y"),
            "branch feature-y must survive delete_branch=false"
        );
    }

    #[test]
    fn stash_list_returns_entries_and_is_empty_when_clean() {
        // stash_list must survive the run_status routing (bounded + bridge) and
        // still parse the same entries the raw command produced.
        let repo = testutil::TestRepo::new("stash-list");
        repo.commit_file("f.txt", "one\n", "c0");
        let loc = repo.loc();

        assert!(CliGit.stash_list(&loc).unwrap().is_empty());

        std::fs::write(repo.dir.join("f.txt"), "two\n").unwrap();
        testutil::git_in(&repo.dir, &["stash", "-q"]);
        let entries = CliGit.stash_list(&loc).unwrap();
        assert_eq!(entries.len(), 1, "one stash entry expected: {entries:?}");
        let outside = GitLoc::Local(repo.dir.join("not-a-repository"));
        assert!(CliGit.stash_list(&outside).is_err());
    }

    #[test]
    fn stash_list_preserves_unit_separator_in_message() {
        let repo = testutil::TestRepo::new("stash-unit-separator");
        repo.commit_file("f.txt", "one\n", "c0");
        std::fs::write(repo.dir.join("f.txt"), "two\n").unwrap();
        testutil::git_in(&repo.dir, &["stash", "push", "-q", "-m", "a\u{1f}b"]);

        let entries = CliGit.stash_list(&repo.loc()).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].message.ends_with("a\u{1f}b"));
    }

    #[test]
    fn stash_count_reports_non_repository_failure() {
        let fixture = tempfile::tempdir().unwrap();
        std::fs::write(fixture.path().join(".git"), "").unwrap();
        let loc = GitLoc::Local(fixture.path().to_path_buf());
        assert!(CliGit.stash_count(&loc).is_err());
    }

    /// Run `git` in `dir`, panicking on failure (test setup helper).
    /// `-c` overrides fixture git calls need when inherited global config
    /// enables developer tooling. Fixtures set their required branch names
    /// explicitly rather than relying on `init.defaultBranch`.
    ///
    /// - **Signing off.** A developer with `commit.gpgsign = true` otherwise
    ///   gets a *hang* on every commit: gpg waits on a pinentry a test runner
    ///   has no terminal for, surfacing as a timeout and a bare "git commit
    ///   failed".
    /// - **git-lfs off.** `filter.lfs.required = true` (what `git lfs install`
    ///   writes) makes git spawn `git-lfs` for every add/checkout of every
    ///   fixture file. None of these fixtures use LFS, so it is pure overhead —
    ///   dozens of extra subprocesses across the git suite, on the same
    ///   fsync-bound path the `git-subprocess` test-group cap exists to protect.
    ///   A broken or slow LFS install would hang these tests exactly as gpg did.
    ///
    /// `-c` rather than a post-init `git config` so it also covers the bare
    /// remotes these tests seed, which have no working tree to configure.
    const GIT_FIXTURE_OVERRIDES: &[&str] = &[
        "-c",
        "commit.gpgsign=false",
        "-c",
        "tag.gpgsign=false",
        "-c",
        "filter.lfs.required=false",
        "-c",
        "filter.lfs.smudge=cat",
        "-c",
        "filter.lfs.clean=cat",
        "-c",
        "filter.lfs.process=",
    ];

    fn git_in(dir: &std::path::Path, args: &[&str]) {
        // `git -C dir` with GIT_DIR/GIT_WORK_TREE/etc. scrubbed (see git_cmd
        // above) so the suite can't leak into the outer repo's shared config.
        // Global git config can still be inherited; fixture branch names and
        // commit identities are explicit so neither requires developer setup.
        //
        // Because the global config IS inherited, signing must be turned off
        // explicitly: a developer with `commit.gpgsign = true` in ~/.gitconfig
        // otherwise gets a *hang* on every commit below (gpg waiting on a
        // pinentry that a test runner has no terminal for), surfacing as a 60s+
        // timeout and a bare "git commit failed". `-c` (not a post-init `git
        // config`) so it also covers the bare remotes these tests seed, which
        // have no working tree to configure.
        let ok = thegn_core::util::git_cmd(dir)
            .args(GIT_FIXTURE_OVERRIDES)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@e")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@e")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(ok, "git {} failed in {}", args.join(" "), dir.display());
    }

    fn commit_empty(dir: &std::path::Path, msg: &str) {
        git_in(dir, &["commit", "--allow-empty", "-q", "-m", msg]);
    }

    #[test]
    fn gix_and_cli_agree_on_is_dirty() {
        let base = std::env::temp_dir().join(format!("tg-dirty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base); // best-effort: test tmp cleanup
        std::fs::create_dir_all(&base).unwrap();
        git_in(&base, &["init", "-q", "-b", "main"]);
        commit_empty(&base, "c0");

        let loc = GitLoc::for_worktree(&base);
        let gix = GixGit::new();
        let cli = CliGit;

        // Clean repo: both clean.
        assert!(!cli.is_dirty(&loc).unwrap());
        assert!(!gix.is_dirty(&loc).unwrap());

        // Untracked-only: porcelain reports `??`; gix must agree (this is the
        // case gix's own `Repository::is_dirty()` would miss).
        std::fs::write(base.join("new.txt"), "hello").unwrap();
        assert!(cli.is_dirty(&loc).unwrap());
        assert!(gix.is_dirty(&loc).unwrap());

        // Staged change: both dirty.
        git_in(&base, &["add", "new.txt"]);
        assert!(cli.is_dirty(&loc).unwrap());
        assert!(gix.is_dirty(&loc).unwrap());

        // Committed: clean again.
        git_in(&base, &["commit", "-q", "-m", "c1"]);
        assert!(!cli.is_dirty(&loc).unwrap());
        assert!(!gix.is_dirty(&loc).unwrap());

        // Unstaged modification of a tracked file: both dirty.
        std::fs::write(base.join("new.txt"), "changed").unwrap();
        assert!(cli.is_dirty(&loc).unwrap());
        assert!(gix.is_dirty(&loc).unwrap());

        let _ = std::fs::remove_dir_all(&base); // best-effort: test tmp cleanup
    }

    #[test]
    fn parse_log_graph_splits_commit_and_connector_rows() {
        let out = "* \u{1f}a3f81c2\u{1f}HEAD -> main, origin/main\u{1f}merge origin/main\n\
                   |\\  \n\
                   | * \u{1f}9c2d11e\u{1f}\u{1f}panel: focus follows zoom\n\
                   * | \u{1f}f44a09b\u{1f}tag: v0.1\u{1f}tabs: dedup titles\n\
                   |/  \n\
                   * \u{1f}77a1f2c\u{1f}\u{1f}host: panel split math\n";
        let rows = parse_log_graph(out).unwrap();
        assert_eq!(rows.len(), 6);
        assert_eq!(rows[0].graph, "*");
        assert_eq!(rows[0].sha, "a3f81c2");
        assert_eq!(rows[0].subject, "merge origin/main");
        assert!(rows[0].is_head());
        assert_eq!(rows[1].graph, "|\\");
        assert!(rows[1].sha.is_empty(), "connector row");
        assert_eq!(rows[2].graph, "| *");
        assert!(!rows[2].is_head());
        assert_eq!(rows[3].refs, "tag: v0.1");
        let spoof = parse_log_graph("* \u{1f}abc123\u{1f}\u{1f}x\u{1f}HEAD -> main\n").unwrap();
        assert_eq!(spoof[0].refs, "");
        assert_eq!(spoof[0].subject, "x\u{1f}HEAD -> main");
        assert!(!spoof[0].is_head());
    }

    #[test]
    fn parse_log_graph_rejects_output_truncated_inside_the_last_row() {
        let truncated = "* \u{1f}abc1234\u{1f}\u{1f}subject";
        let error = parse_log_graph(truncated).unwrap_err().to_string();
        assert!(error.contains("truncated: missing final newline"));
    }

    #[test]
    fn parse_log_graph_accepts_empty_output() {
        assert_eq!(parse_log_graph("").unwrap(), Vec::<LogRow>::new());
    }

    #[test]
    fn parse_log_graph_argv_disables_signature_and_color_output() {
        // One argv for every location: a remote/provider loc with
        // log.showSignature or color.ui=always must not get verifier/ANSI text
        // spliced into the graph (THE-3431).
        assert_eq!(
            log_graph_args("6"),
            vec![
                "log",
                "--graph",
                "--no-show-signature",
                "--color=never",
                "--format=%x1f%h%x1f%D%x1f%s",
                "-n",
                "6",
            ]
        );
    }

    #[test]
    fn glyph_branch_read_names_an_unborn_branch() {
        // The bridged batch's branch spec must name the branch of a worktree
        // with no commits yet, where `rev-parse --abbrev-ref HEAD` exits 128.
        let repo = tempfile::tempdir().unwrap();
        testutil::git_in(repo.path(), &["init", "-q", "-b", "fresh"]);
        let out = thegn_core::util::git_cmd(repo.path())
            .args(GLYPH_BRANCH_ARGV)
            .output()
            .unwrap();
        let branch = glyph_branch_from_symbolic_ref(
            out.status.code().unwrap(),
            &String::from_utf8_lossy(&out.stdout),
            &String::from_utf8_lossy(&out.stderr),
        )
        .unwrap();
        assert_eq!(branch, "fresh");
    }

    #[test]
    fn glyph_branch_mapping_reports_detached_as_head_and_errors_otherwise() {
        assert_eq!(
            glyph_branch_from_symbolic_ref(0, "main\n", "").unwrap(),
            "main"
        );
        assert_eq!(glyph_branch_from_symbolic_ref(1, "", "").unwrap(), "HEAD");
        assert!(glyph_branch_from_symbolic_ref(128, "", "fatal: not a git repository").is_err());
    }

    #[test]
    fn parse_log_graph_keeps_unit_separator_in_subject_and_rejects_short_rows() {
        let rows = parse_log_graph("* \u{1f}abc1234\u{1f}\u{1f}a\u{1f}b\n").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].subject, "a\u{1f}b");
        assert!(parse_log_graph("* \u{1f}abc1234\n").is_err());
    }

    #[test]
    fn parse_log_graph_rejects_non_hex_sha_and_foreign_connector_text() {
        assert!(parse_log_graph("* \u{1f}zzzz\u{1f}\u{1f}s\n").is_err());
        assert!(parse_log_graph("|\\  \nnot a graph\n").is_err());
        let rows = parse_log_graph("|\\  \n|/  \n").unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.sha.is_empty()));
    }

    #[test]
    fn numstat_c_quoted_paths_decode_utf8_and_preserve_invalid_bytes() {
        assert_eq!(unquote_c_path(r#""a\"b""#).unwrap(), b"a\"b");
        assert_eq!(unquote_c_path(r#""a\\b""#).unwrap(), b"a\\b");
        assert_eq!(unquote_c_path(r#""a\tb\n""#).unwrap(), b"a\tb\n");
        assert_eq!(
            unquote_c_path(r#""\a\b\v\f\r""#).unwrap(),
            b"\x07\x08\x0b\x0c\r"
        );
        assert_eq!(unquote_c_path(r#""caf\303\251""#).unwrap(), b"caf\xc3\xa9");
        assert!(unquote_c_path(r#""bad\q""#).is_none());
    }

    #[test]
    fn commit_log_nul_protocol_preserves_unit_separator_in_real_author() {
        let repo = testutil::TestRepo::new("control-author");
        repo.commit_file("first.txt", "one", "first");
        std::fs::write(repo.dir.join("second.txt"), "two").unwrap();
        testutil::git_in(&repo.dir, &["add", "second.txt"]);
        let output = thegn_core::util::git_cmd(&repo.dir)
            .args([
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "control author",
            ])
            .env("GIT_AUTHOR_NAME", "A\u{1f}B")
            .env("GIT_AUTHOR_EMAIL", "control@example.test")
            .env("GIT_COMMITTER_NAME", "Committer")
            .env("GIT_COMMITTER_EMAIL", "committer@example.test")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "commit failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let commits = CliGit.log_commits(&repo.loc(), 10).unwrap();
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].author, "A\u{1f}B");
        assert_eq!(commits[0].email, "control@example.test");
        assert!(commits[0].date > 0);
        assert_eq!(commits[1].subject, "first");
    }

    #[test]
    fn commit_log_pages_are_bounded_ordered_and_pinned_to_the_starting_tip() {
        let repo = testutil::TestRepo::new("commit-log-pages");
        for i in 0..165 {
            repo.commit_file("history.txt", &format!("{i}\n"), &format!("commit {i}"));
        }
        let tip = repo.loc().git_out(&["rev-parse", "HEAD"]).unwrap();
        let tip = tip.trim();
        let first = CliGit.log_commits_page(&repo.loc(), tip, 0, 200).unwrap();
        repo.commit_file("history.txt", "after captured tip\n", "new HEAD");
        let second = CliGit.log_commits_page(&repo.loc(), tip, 80, 80).unwrap();
        let third = CliGit.log_commits_page(&repo.loc(), tip, 160, 80).unwrap();
        assert_eq!(first.len(), 80);
        assert_eq!(second.len(), 80);
        assert_eq!(third.len(), 5);
        assert_ne!(first.last().unwrap().sha, second.first().unwrap().sha);
        assert_eq!(first[0].sha, tip);
        let all: Vec<_> = first.iter().chain(&second).chain(&third).collect();
        assert_eq!(all.len(), 165);
        assert_eq!(
            all.iter()
                .map(|commit| &commit.sha)
                .collect::<std::collections::HashSet<_>>()
                .len(),
            165
        );
        let full = CliGit.log_commits_ref(&repo.loc(), tip, 165).unwrap();
        assert_eq!(
            all.iter().map(|commit| &commit.sha).collect::<Vec<_>>(),
            full.iter().map(|commit| &commit.sha).collect::<Vec<_>>()
        );
        assert_ne!(CliGit.log_commits(&repo.loc(), 1).unwrap()[0].sha, tip);
    }

    #[test]
    fn gix_diff_falls_back_for_invalid_utf8_path_without_lossy_aliasing() {
        let repo = testutil::TestRepo::new("invalid-path-diff");
        repo.commit_file("café.md", "before\n", "initial");
        let object = thegn_core::util::git_cmd(&repo.dir)
            .args(["hash-object", "-w", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut object = object;
        use std::io::Write as _;
        object
            .stdin
            .take()
            .unwrap()
            .write_all(b"invalid path contents\n")
            .unwrap();
        let object = object.wait_with_output().unwrap();
        assert!(object.status.success());
        let oid = String::from_utf8(object.stdout).unwrap().trim().to_owned();
        let mut index_info = format!("100644 {oid}\t").into_bytes();
        index_info.extend_from_slice(b"name\xff\n");
        let update = thegn_core::util::git_cmd(&repo.dir)
            .args(["update-index", "--add", "--index-info"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut update = update;
        update.stdin.take().unwrap().write_all(&index_info).unwrap();
        let update = update.wait_with_output().unwrap();
        assert!(
            update.status.success(),
            "update-index failed: {}",
            String::from_utf8_lossy(&update.stderr)
        );
        testutil::git_in(&repo.dir, &["commit", "-q", "-m", "invalid path"]);
        std::fs::write(repo.dir.join("café.md"), "after\n").unwrap();

        let entries = GixGit::new().diff_files(&repo.loc(), "HEAD").unwrap();
        assert!(entries.iter().any(|entry| entry.path == "café.md"));
        assert!(entries.iter().any(|entry| entry.path.contains(r"name\377")));
        assert!(entries.iter().all(|entry| !entry.path.contains('\u{fffd}')));
    }

    #[test]
    fn is_head_matches_head_decorations_only() {
        let row = |refs: &str| LogRow {
            graph: String::new(),
            sha: "x".into(),
            subject: String::new(),
            refs: refs.into(),
        };
        assert!(row("HEAD -> main, origin/main").is_head());
        assert!(row("HEAD").is_head());
        assert!(row("main, HEAD -> feat").is_head());
        assert!(!row("origin/HEAD-ish, main").is_head());
        assert!(!row("").is_head());
    }

    #[test]
    fn parse_unified_hunks_extracts_headers_lines_and_caps() {
        // Built line-by-line: `\`-continued string literals would strip the
        // leading space that marks a context row.
        let diff = [
            "diff --git a/src/tabs.rs b/src/tabs.rs",
            "index 1111111..2222222 100644",
            "--- a/src/tabs.rs",
            "+++ b/src/tabs.rs",
            "@@ -180,6 +180,14 @@ fn handle_key()",
            " context line",
            "+let idx = self.order.iter()",
            "+    .position(|t| t.id == id)?;",
            "-self.tabs.swap(a, b);",
            "@@ -512,3 +518,9 @@",
            "+filtered",
            "\\ No newline at end of file",
        ]
        .join("\n");
        let diff = diff.as_str();
        let hunks = parse_unified_hunks(diff, 100);
        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[0].header, "@@ -180,6 +180,14 @@");
        assert_eq!(hunks[0].func, "fn handle_key()");
        assert_eq!(
            hunks[0].lines,
            vec![
                (' ', "context line".to_string()),
                ('+', "let idx = self.order.iter()".to_string()),
                ('+', "    .position(|t| t.id == id)?;".to_string()),
                ('-', "self.tabs.swap(a, b);".to_string()),
            ]
        );
        assert!(!hunks[0].truncated);
        assert_eq!(hunks[1].func, "");
        assert_eq!(hunks[1].lines.len(), 1);

        // The cap truncates and flags.
        let capped = parse_unified_hunks(diff, 2);
        assert_eq!(capped[0].lines.len(), 2);
        assert!(capped[0].truncated);

        // File headers before the first @@ never leak into hunks; garbage is
        // tolerated.
        assert!(parse_unified_hunks("not a diff\n+++ b/x\n--- a/x\n", 10).is_empty());
    }

    #[test]
    fn conflict_count_matches_unmerged_xy_codes() {
        let f = |s: char, u: char| FileStatus {
            path: "x".into(),
            staged: s,
            unstaged: u,
        };
        let status = vec![
            f('M', ' '),
            f('U', 'U'),
            f('A', 'A'),
            f('D', 'D'),
            f('A', 'U'),
            f('U', 'D'),
            f('U', 'A'),
            f('D', 'U'),
            f('?', '?'),
            f('A', ' '),
        ];
        assert_eq!(conflict_count(&status), 7);
        assert_eq!(conflict_count(&[]), 0);
    }

    #[test]
    fn merge_state_detects_a_live_merge_and_clears_after_abort() {
        let fixture = tempfile::Builder::new()
            .prefix("tg-merge-")
            .tempdir()
            .unwrap();
        let base = fixture.path().to_path_buf();
        git_in(&base, &["init", "-q", "-b", "main"]);
        std::fs::write(base.join("f.txt"), "base\n").unwrap();
        git_in(&base, &["add", "f.txt"]);
        git_in(&base, &["commit", "-q", "-m", "c0"]);
        git_in(&base, &["checkout", "-q", "-b", "feat"]);
        std::fs::write(base.join("f.txt"), "feat\n").unwrap();
        git_in(&base, &["commit", "-q", "-am", "feat change"]);
        git_in(&base, &["checkout", "-q", "main"]);
        std::fs::write(base.join("f.txt"), "main\n").unwrap();
        git_in(&base, &["commit", "-q", "-am", "main change"]);

        let loc = GitLoc::for_worktree(&base);
        assert!(CliGit.merge_state(&loc).unwrap().is_none());

        // A conflicting merge leaves MERGE_HEAD behind (merge itself fails).
        // Via the scrubbed core `git_cmd` so an inherited GIT_DIR can't make
        // this hit the outer repo's shared config (the core.worktree bug).
        let merge = thegn_core::util::git_cmd(&base)
            .args(GIT_FIXTURE_OVERRIDES)
            .args(["merge", "feat"])
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@e")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@e")
            .output()
            .unwrap();
        assert_eq!(
            merge.status.code(),
            Some(1),
            "expected a merge conflict, stdout: {}, stderr: {}",
            String::from_utf8_lossy(&merge.stdout),
            String::from_utf8_lossy(&merge.stderr),
        );
        let st = CliGit.merge_state(&loc).unwrap().expect("merge detected");
        assert_eq!(st.kind, MergeKind::Merge);
        assert_eq!(st.kind.label(), "MERGING");
        assert!(st.onto.contains("feat"), "onto was {:?}", st.onto);
        // The porcelain conflict set agrees.
        let status = CliGit.status(&loc).unwrap();
        assert_eq!(conflict_count(&status), 1);

        git_in(&base, &["merge", "--abort"]);
        assert!(CliGit.merge_state(&loc).unwrap().is_none());
    }

    #[test]
    fn merge_state_clears_after_a_conflicted_rebase_is_continued_to_completion() {
        // Regression: git leaves `REBASE_HEAD` dangling after a conflicted
        // rebase is resolved and `--continue`d, so detecting rebase via that
        // ref pinned the "REBASING" banner on forever. Detection must key off
        // the on-disk rebase state dir, which git removes when the rebase ends.
        let base = std::env::temp_dir().join(format!("tg-rebase-cont-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base); // best-effort: test tmp cleanup
        std::fs::create_dir_all(&base).unwrap();
        git_in(&base, &["init", "-q", "-b", "main"]);
        std::fs::write(base.join("f.txt"), "base\n").unwrap();
        git_in(&base, &["add", "f.txt"]);
        git_in(&base, &["commit", "-q", "-m", "c0"]);
        git_in(&base, &["checkout", "-q", "-b", "feat"]);
        std::fs::write(base.join("f.txt"), "feat\n").unwrap();
        git_in(&base, &["commit", "-q", "-am", "feat change"]);
        git_in(&base, &["checkout", "-q", "main"]);
        std::fs::write(base.join("f.txt"), "main\n").unwrap();
        git_in(&base, &["commit", "-q", "-am", "main change"]);
        git_in(&base, &["checkout", "-q", "feat"]);

        let loc = GitLoc::for_worktree(&base);

        // Rebase onto main stops on a conflict — exits non-zero, so go through
        // the raw scrubbed git_cmd rather than the asserting `git_in` helper.
        let raw = |args: &[&str]| {
            thegn_core::util::git_cmd(&base)
                .args(GIT_FIXTURE_OVERRIDES)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@e")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@e")
                .env("GIT_EDITOR", "true")
                .output()
                .unwrap()
        };

        let _ = raw(&["rebase", "main"]); // best-effort: paused rebase exits non-zero by design; banner asserted below
        // Paused mid-rebase: the banner is live.
        let st = CliGit.merge_state(&loc).unwrap().expect("rebase detected");
        assert_eq!(st.kind, MergeKind::Rebase);
        assert_eq!(st.kind.label(), "REBASING");

        // Resolve and continue to completion — REBASE_HEAD survives, the state
        // dir does not.
        std::fs::write(base.join("f.txt"), "resolved\n").unwrap();
        git_in(&base, &["add", "f.txt"]);
        let cont = raw(&["rebase", "--continue"]);
        assert!(cont.status.success(), "rebase --continue should finish");

        // The banner must clear even though `REBASE_HEAD` lingers.
        assert!(
            CliGit.merge_state(&loc).unwrap().is_none(),
            "REBASING banner must clear once the rebase state dir is gone"
        );
        let _ = std::fs::remove_dir_all(&base); // best-effort: test tmp cleanup
    }

    #[test]
    fn log_graph_stash_and_stage_roundtrip_on_a_fixture_repo() {
        let base = std::env::temp_dir().join(format!("tg-ops-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base); // best-effort: test tmp cleanup
        std::fs::create_dir_all(&base).unwrap();
        git_in(&base, &["init", "-q", "-b", "main"]);
        git_in(&base, &["config", "color.ui", "always"]);
        commit_empty(&base, "c0");
        commit_empty(&base, "c1");

        let loc = GitLoc::for_worktree(&base);
        let rows = CliGit.log_graph(&loc, 6).unwrap();
        let commits: Vec<&LogRow> = rows.iter().filter(|r| !r.sha.is_empty()).collect();
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].subject, "c1");
        assert!(commits[0].is_head());

        // commit_times sees both commits (they are < 1 week old).
        let times = CliGit.commit_times(&loc, 4).unwrap();
        assert_eq!(times.len(), 2);
        assert!(times.iter().all(|&t| t > 0));

        // stash count: zero, then one.
        assert_eq!(CliGit.stash_count(&loc).unwrap(), 0);
        std::fs::write(base.join("w.txt"), "x").unwrap();
        git_in(&base, &["add", "w.txt"]);
        git_in(&base, &["stash", "-q"]);
        assert_eq!(CliGit.stash_count(&loc).unwrap(), 1);
        git_in(&base, &["stash", "drop", "-q"]);

        // stage/unstage move a file between the porcelain columns.
        std::fs::write(base.join("s.txt"), "y").unwrap();
        let untracked = |st: &[FileStatus]| st.iter().any(|f| f.staged == '?' && f.path == "s.txt");
        assert!(untracked(&CliGit.status(&loc).unwrap()));
        CliGit.stage(&loc, "s.txt").unwrap();
        let st = CliGit.status(&loc).unwrap();
        assert!(
            st.iter().any(|f| f.staged == 'A' && f.path == "s.txt"),
            "{st:?}"
        );
        CliGit.unstage(&loc, "s.txt").unwrap();
        assert!(untracked(&CliGit.status(&loc).unwrap()));

        // diff_hunks on a tracked modification.
        std::fs::write(base.join("h.txt"), "one\n").unwrap();
        git_in(&base, &["add", "h.txt"]);
        git_in(&base, &["commit", "-q", "-m", "h0"]);
        std::fs::write(base.join("h.txt"), "two\n").unwrap();
        let hunks = CliGit.diff_hunks(&loc, "HEAD", "h.txt", 16).unwrap();
        assert_eq!(hunks.len(), 1);
        assert!(hunks[0].lines.iter().any(|(o, t)| *o == '+' && t == "two"));
        let _ = std::fs::remove_dir_all(&base); // best-effort: test tmp cleanup
    }

    #[cfg(unix)]
    #[test]
    fn stage_treats_a_path_as_literal_not_a_pathspec() {
        let repo = testutil::TestRepo::new("stage-literal-pathspec");
        repo.commit_file("a*.txt", "one", "literal file");
        repo.commit_file("ab.txt", "two", "sibling file");
        std::fs::write(repo.dir.join("a*.txt"), "changed").unwrap();
        std::fs::write(repo.dir.join("ab.txt"), "changed").unwrap();

        CliGit.stage(&repo.loc(), "a*.txt").unwrap();
        let status = CliGit.status(&repo.loc()).unwrap();
        assert!(
            status
                .iter()
                .any(|f| f.path == "a*.txt" && f.staged == 'M' && f.unstaged == ' '),
            "{status:?}"
        );
        assert!(
            status
                .iter()
                .any(|f| f.path == "ab.txt" && f.staged == ' ' && f.unstaged == 'M'),
            "the literal path must not stage its wildcard sibling: {status:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unstage_treats_a_path_as_literal_not_a_pathspec() {
        let repo = testutil::TestRepo::new("unstage-literal-pathspec");
        repo.commit_file("a*.txt", "one", "literal file");
        repo.commit_file("ab.txt", "two", "sibling file");
        std::fs::write(repo.dir.join("a*.txt"), "changed").unwrap();
        std::fs::write(repo.dir.join("ab.txt"), "changed").unwrap();
        testutil::git_in(&repo.dir, &["add", "a*.txt", "ab.txt"]);

        CliGit.unstage(&repo.loc(), "a*.txt").unwrap();
        let status = CliGit.status(&repo.loc()).unwrap();
        assert!(
            status
                .iter()
                .any(|f| f.path == "a*.txt" && f.staged == ' ' && f.unstaged == 'M'),
            "{status:?}"
        );
        assert!(
            status
                .iter()
                .any(|f| f.path == "ab.txt" && f.staged == 'M' && f.unstaged == ' '),
            "the literal path must not unstage its wildcard sibling: {status:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn single_path_diffs_treat_the_path_as_literal() {
        let repo = testutil::TestRepo::new("diff-literal-pathspec");
        std::fs::write(repo.dir.join("a*.txt"), "one").unwrap();
        std::fs::write(repo.dir.join("ab.txt"), "two").unwrap();
        testutil::git_in(&repo.dir, &["add", "a*.txt", "ab.txt"]);
        testutil::git_in(&repo.dir, &["commit", "-q", "-m", "add both"]);
        let sha = repo.out(&["rev-parse", "HEAD"]);

        let diff = CliGit
            .commit_diff(&repo.loc(), &sha, Some("a*.txt"))
            .unwrap();
        assert!(diff.contains("a*.txt"), "{diff}");
        assert!(
            !diff.contains("ab.txt"),
            "the literal path must not include its wildcard sibling: {diff}"
        );

        std::fs::write(repo.dir.join("a*.txt"), "one changed").unwrap();
        std::fs::write(repo.dir.join("ab.txt"), "two changed").unwrap();
        let hunks = CliGit
            .diff_hunks(&repo.loc(), "HEAD", "a*.txt", 32)
            .unwrap();
        assert_eq!(hunks.len(), 1, "only the literal file may be diffed");
    }

    #[test]
    fn ahead_behind_from_base_rejects_an_option_shaped_base() {
        let repo = testutil::TestRepo::new("ahead-base-option");
        repo.commit_file("a.txt", "1", "initial");
        let error = CliGit
            .ahead_behind_from_base(&repo.loc(), "--output=pwned")
            .unwrap_err();
        assert!(error.to_string().contains("revision"), "{error:#}");
        assert!(
            !repo.dir.join("pwned...HEAD").exists(),
            "the option-shaped base must be rejected before spawning git"
        );
    }

    #[test]
    fn ahead_behind_counts_divergence_and_is_none_without_upstream() {
        let fixture = tempfile::Builder::new().prefix("tg-ab-").tempdir().unwrap();
        let base = fixture.path().to_path_buf();
        let remote = base.join("remote.git");
        let clone = base.join("clone");

        // A bare "remote" with one commit, cloned locally so the clone's branch
        // has a tracking upstream.
        git_in(
            &base,
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                remote.to_str().unwrap(),
            ],
        );
        let seed = base.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git_in(&seed, &["init", "-q", "-b", "main"]);
        commit_empty(&seed, "c0");
        git_in(
            &seed,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git_in(&seed, &["push", "-q", "origin", "main"]);
        git_in(
            &base,
            &[
                "clone",
                "-q",
                remote.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );

        let loc = GitLoc::for_worktree(&clone);
        let gix = GixGit::new();
        let cli = CliGit;

        // Freshly cloned, in sync with upstream.
        assert_eq!(gix.ahead_behind(&loc).unwrap(), Some((0, 0)));
        assert_eq!(cli.ahead_behind(&loc).unwrap(), Some((0, 0)));

        // Two local commits ahead.
        commit_empty(&clone, "a1");
        commit_empty(&clone, "a2");
        assert_eq!(gix.ahead_behind(&loc).unwrap(), Some((2, 0)));
        assert_eq!(cli.ahead_behind(&loc).unwrap(), Some((2, 0)));

        // Advance the remote by one and refetch: now also 1 behind.
        commit_empty(&seed, "r1");
        git_in(&seed, &["push", "-q", "origin", "main"]);
        git_in(&clone, &["fetch", "-q", "origin"]);
        assert_eq!(gix.ahead_behind(&loc).unwrap(), Some((2, 1)));
        assert_eq!(cli.ahead_behind(&loc).unwrap(), Some((2, 1)));

        // A repo with no upstream reports None.
        let solo = base.join("solo");
        std::fs::create_dir_all(&solo).unwrap();
        git_in(&solo, &["init", "-q", "-b", "main"]);
        commit_empty(&solo, "s0");
        let solo_loc = GitLoc::for_worktree(&solo);
        assert_eq!(gix.ahead_behind(&solo_loc).unwrap(), None);
        assert_eq!(cli.ahead_behind(&solo_loc).unwrap(), None);

        // A configured upstream whose tracking ref cannot be resolved is a
        // failed read, not the genuine no-upstream state above.
        git_in(&solo, &["config", "branch.main.remote", "origin"]);
        git_in(&solo, &["config", "branch.main.merge", "refs/heads/main"]);
        assert!(gix.ahead_behind(&solo_loc).is_err());
        assert!(cli.ahead_behind(&solo_loc).is_err());
    }

    #[test]
    fn missing_upstream_classification_keeps_config_errors_as_errors() {
        // `git config --get` exits 1 only for an absent key; other non-zero
        // exits (3 = unparsable config, 2/4/...) are failed reads, not the
        // genuine no-upstream state (THE-3431).
        assert_eq!(no_upstream_from_merge_config(1).unwrap(), None);
        assert!(no_upstream_from_merge_config(0).is_err());
        assert!(no_upstream_from_merge_config(3).is_err());
        assert!(no_upstream_from_merge_config(128).is_err());
    }

    #[test]
    fn ahead_behind_preserves_config_lookup_errors_and_missing_upstream() {
        let loc = GitLoc::provider(vec!["controlled-runner".into()], "/remote/repo");
        let mut calls = Vec::new();
        let mut run = |_: &GitLoc, args: &[&str]| {
            calls.push(args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>());
            match args.first().copied() {
                Some("symbolic-ref") => Ok((0, "main\n".into())),
                Some("for-each-ref") => Ok((0, String::new())),
                Some("config") => Ok((3, "fatal: bad config line 1".into())),
                _ => unreachable!("unexpected ahead_behind command: {args:?}"),
            }
        };

        assert!(cli_ahead_behind_with(&loc, &mut run).is_err());
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[2][0], "config");

        calls.clear();
        let mut run = |_: &GitLoc, args: &[&str]| {
            calls.push(args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>());
            match args.first().copied() {
                Some("symbolic-ref") => Ok((0, "main\n".into())),
                Some("for-each-ref") => Ok((0, String::new())),
                Some("config") => Ok((1, String::new())),
                _ => unreachable!("unexpected ahead_behind command: {args:?}"),
            }
        };
        assert_eq!(cli_ahead_behind_with(&loc, &mut run).unwrap(), None);
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[2][0], "config");
    }

    #[test]
    fn commit_diff_of_a_merge_matches_first_parent() {
        use super::GitBackend;
        let repo = tempfile::tempdir().unwrap();
        testutil::git_in(repo.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(repo.path().join("base.txt"), "base\n").unwrap();
        testutil::git_in(repo.path(), &["add", "--", "base.txt"]);
        testutil::git_in(repo.path(), &["commit", "-q", "-m", "base"]);
        testutil::git_in(repo.path(), &["checkout", "-q", "-b", "feature"]);
        std::fs::write(repo.path().join("feature.txt"), "feature\n").unwrap();
        testutil::git_in(repo.path(), &["add", "--", "feature.txt"]);
        testutil::git_in(repo.path(), &["commit", "-q", "-m", "feature"]);
        testutil::git_in(repo.path(), &["checkout", "-q", "main"]);
        std::fs::write(repo.path().join("main.txt"), "main\n").unwrap();
        testutil::git_in(repo.path(), &["add", "--", "main.txt"]);
        testutil::git_in(repo.path(), &["commit", "-q", "-m", "main change"]);
        testutil::git_in(
            repo.path(),
            &["merge", "--no-ff", "-q", "feature", "-m", "merge feature"],
        );
        let loc = GitLoc::for_worktree(repo.path());
        let sha = String::from_utf8_lossy(
            &thegn_core::util::git_cmd(repo.path())
                .args(["rev-parse", "HEAD"])
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap()
                .stdout,
        )
        .trim()
        .to_string();
        let listed: Vec<String> = super::CliGit
            .diff_refs(&loc, &format!("{sha}^"), &sha)
            .unwrap()
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        let patch = super::CliGit
            .commit_diff(&loc, &sha, Some("feature.txt"))
            .unwrap();
        assert!(
            !patch.is_empty(),
            "first-parent merge diff must include the merged file"
        );
        let patch_paths: Vec<String> = thegn_core::patch::parse_patch(&patch)
            .into_iter()
            .map(|file| file.new_path)
            .collect();
        assert_eq!(listed, vec!["feature.txt"]);
        assert_eq!(
            patch_paths, listed,
            "per-file diff paths must agree with first-parent file list"
        );
    }
    #[test]
    fn typed_numstat_z_keeps_binary_and_capped() {
        assert_eq!(
            typed_numstat_z(b"-\t-\timage.png\0").unwrap(),
            (DiffCount::Binary, DiffCount::Binary)
        );
        let mut out = format!("{}\t0\ta\0", u32::MAX).into_bytes();
        out.extend_from_slice(b"1\t0\tb\0");
        assert_eq!(
            typed_numstat_z(&out).unwrap(),
            (DiffCount::Capped, DiffCount::Exact(0))
        );
    }

    #[test]
    fn remote_rebase_marker_read_error_is_err() {
        let result = super::remote_rebase_marker(|rel| {
            assert_eq!(rel, "rebase-merge/onto");
            Err(std::io::Error::other("read git path failed"))
        });
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("rebase-merge/onto")
        );
    }

    #[test]
    fn remote_rebase_marker_absent_is_false() {
        let result = super::remote_rebase_marker(|rel| {
            assert!(matches!(rel, "rebase-merge/onto" | "rebase-apply/onto"));
            Ok(None)
        });
        assert!(!result.unwrap());
    }

    #[test]
    fn remote_rebase_marker_present_is_true() {
        let result = super::remote_rebase_marker(|rel| {
            if rel == "rebase-merge/onto" {
                Ok(None)
            } else {
                assert_eq!(rel, "rebase-apply/onto");
                Ok(Some(b"abc".to_vec()))
            }
        });
        assert!(result.unwrap());
    }

    #[test]
    fn remote_rebase_marker_reads_second_candidate_after_first_is_present() {
        let result = super::remote_rebase_marker(|rel| match rel {
            "rebase-merge/onto" => Ok(Some(b"abc".to_vec())),
            "rebase-apply/onto" => Err(std::io::Error::other("injected read failure")),
            _ => unreachable!(),
        });
        assert!(result.is_err());
    }
}

#[cfg(test)]
mod read_fence_tests {
    use super::{CliGit, GitBackend};
    use thegn_core::remote::GitLoc;

    fn private_repo() -> (tempfile::TempDir, GitLoc) {
        let dir = tempfile::tempdir().unwrap();
        super::testutil::git_in(dir.path(), &["init", "-q", "-b", "main"]);
        let loc = GitLoc::for_worktree(dir.path());
        (dir, loc)
    }

    #[test]
    fn status_read_never_runs_repo_fsmonitor_hook() {
        let (dir, loc) = private_repo();
        std::fs::write(dir.path().join("tracked.txt"), "tracked\n").unwrap();
        super::testutil::git_in(dir.path(), &["add", "tracked.txt"]);
        super::testutil::git_in(dir.path(), &["commit", "-q", "-m", "initial"]);
        let marker = dir.path().join("fsmonitor-ran");
        let hook = dir.path().join("fsmonitor.sh");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\ntouch '{}'\nprintf 'token\\n'\n",
                marker.display()
            ),
        )
        .unwrap();
        super::testutil::git_in(
            dir.path(),
            &[
                "config",
                "core.fsmonitor",
                &format!("sh '{}'", hook.display()),
            ],
        );

        CliGit.status(&loc).unwrap();

        assert!(
            !marker.exists(),
            "status must disable the repo-configured fsmonitor hook"
        );
    }

    #[test]
    fn diff_reads_never_run_textconv_drivers() {
        let (dir, loc) = private_repo();
        std::fs::write(dir.path().join("sample.txt"), "before\n").unwrap();
        std::fs::write(dir.path().join(".gitattributes"), "*.txt diff=canary\n").unwrap();
        super::testutil::git_in(dir.path(), &["add", "sample.txt", ".gitattributes"]);
        super::testutil::git_in(dir.path(), &["commit", "-q", "-m", "initial"]);
        std::fs::write(dir.path().join("sample.txt"), "committed change\n").unwrap();
        super::testutil::git_in(dir.path(), &["add", "sample.txt"]);
        super::testutil::git_in(dir.path(), &["commit", "-q", "-m", "changed"]);
        let changed_commit = super::run(&loc, &["rev-parse", "HEAD"]).unwrap();
        std::fs::write(dir.path().join("sample.txt"), "worktree change\n").unwrap();
        let marker = dir.path().join("textconv-ran");
        let driver = dir.path().join("textconv.sh");
        std::fs::write(
            &driver,
            format!("#!/bin/sh\ntouch '{}'\ncat \"$1\"\n", marker.display()),
        )
        .unwrap();
        super::testutil::git_in(
            dir.path(),
            &[
                "config",
                "diff.canary.textconv",
                &format!("sh '{}'", driver.display()),
            ],
        );
        CliGit.diff_hunks(&loc, "HEAD", "sample.txt", 40).unwrap();
        CliGit.unstaged_diff(&loc, "sample.txt").unwrap();
        CliGit.commit_show(&loc, changed_commit.trim()).unwrap();

        assert!(
            !marker.exists(),
            "diff readers must disable configured textconv drivers"
        );
    }

    #[test]
    fn commit_show_never_runs_gpg_program_under_log_show_signature() {
        let (dir, loc) = private_repo();
        let tree = super::run(&loc, &["hash-object", "-t", "tree", "-w", "/dev/null"]).unwrap();
        // A hand-built commit carrying a (fake) gpgsig header, so the
        // verifier would run if signature display were honoured.
        let object = format!(
            "tree {}\nauthor A <a@example.invalid> 0 +0000\ncommitter A <a@example.invalid> 0 +0000\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n fake\n -----END PGP SIGNATURE-----\n\nsigned\n",
            tree.trim()
        );
        let object_path = dir.path().join("commit.obj");
        std::fs::write(&object_path, object).unwrap();
        let sha = super::run(
            &loc,
            &[
                "hash-object",
                "-t",
                "commit",
                "-w",
                object_path.to_str().unwrap(),
            ],
        )
        .unwrap();
        let marker = dir.path().join("gpg-ran");
        let signer = dir.path().join("gpg.sh");
        std::fs::write(
            &signer,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
        )
        .unwrap();
        match thegn_core::fsperm::make_executable_for_test(&signer) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
            Err(error) => panic!("make signer fixture executable: {error}"),
        }
        super::testutil::git_in(
            dir.path(),
            &["config", "gpg.program", signer.to_str().unwrap()],
        );
        super::testutil::git_in(dir.path(), &["config", "log.showSignature", "true"]);

        let shown = CliGit.commit_show(&loc, sha.trim()).unwrap();

        assert!(shown.contains("signed"));
        assert!(
            !marker.exists(),
            "commit detail must not execute the repo's gpg.program"
        );
    }

    #[test]
    fn stageable_diff_reads_never_run_external_diff_or_attribute_drivers() {
        let (dir, loc) = private_repo();
        std::fs::write(dir.path().join("sample.txt"), "base\n").unwrap();
        std::fs::write(dir.path().join(".gitattributes"), "*.txt diff=canary\n").unwrap();
        super::testutil::git_in(dir.path(), &["add", "sample.txt", ".gitattributes"]);
        super::testutil::git_in(dir.path(), &["commit", "-q", "-m", "base"]);
        std::fs::write(dir.path().join("sample.txt"), "committed\n").unwrap();
        super::testutil::git_in(dir.path(), &["add", "sample.txt"]);
        super::testutil::git_in(dir.path(), &["commit", "-q", "-m", "committed change"]);
        std::fs::write(dir.path().join("sample.txt"), "staged\n").unwrap();
        super::testutil::git_in(dir.path(), &["add", "sample.txt"]);
        std::fs::write(dir.path().join("sample.txt"), "worktree\n").unwrap();

        let marker = dir.path().join("external-diff-ran");
        let driver = dir.path().join("external-diff.sh");
        std::fs::write(
            &driver,
            format!(
                "#!/bin/sh\ntouch '{}'\nprintf 'not a patch\\n'\n",
                marker.display()
            ),
        )
        .unwrap();
        super::testutil::git_in(
            dir.path(),
            &[
                "config",
                "diff.external",
                &format!("sh '{}'", driver.display()),
            ],
        );
        super::testutil::git_in(
            dir.path(),
            &[
                "config",
                "diff.canary.command",
                &format!("sh '{}'", driver.display()),
            ],
        );

        let plain_diff = super::run(&loc, &["diff", "HEAD", "--", "sample.txt"]).unwrap();
        assert!(
            marker.exists(),
            "plain git diff positive control did not run external diff"
        );
        assert!(plain_diff.contains("not a patch"));
        std::fs::remove_file(&marker).unwrap();

        let hunks = CliGit.diff_hunks(&loc, "HEAD", "sample.txt", 40).unwrap();
        let unstaged = CliGit.unstaged_diff(&loc, "sample.txt").unwrap();
        let staged = CliGit.staged_diff(&loc, "sample.txt").unwrap();
        let range = CliGit.range_patch(&loc, "HEAD~1", "HEAD").unwrap();

        assert!(!hunks.is_empty(), "hunk reader returned no unified change");
        for (name, patch) in [("unstaged", unstaged), ("staged", staged), ("range", range)] {
            assert!(
                patch.starts_with("diff --git "),
                "{name} output was not a unified patch"
            );
        }
        assert!(
            !marker.exists(),
            "stageable diff readers must disable both repo external diff and attribute drivers"
        );
    }
}

/// The configured git read engine (`[git] backend`). Writes always go
/// through `CliGit` regardless; this selects what serves the sidebar/panel
/// reads. `Auto` is the native engine with its built-in CLI fallback.
pub fn backend_for(kind: thegn_core::config::GitBackendKind) -> std::sync::Arc<dyn GitBackend> {
    use thegn_core::config::GitBackendKind as K;
    match kind {
        K::Auto | K::Gix => std::sync::Arc::new(GixGit::new()),
        K::Cli => std::sync::Arc::new(CliGit),
    }
}

#[cfg(test)]
mod backend_kind_tests {
    use super::*;

    #[test]
    fn every_git_backend_kind_builds() {
        crate::seam::kind_coverage(|k: thegn_core::config::GitBackendKind| Some(backend_for(k)));
        assert_eq!(
            backend_for(thegn_core::config::GitBackendKind::Cli)
                .probe()
                .id,
            "cli"
        );
        assert_eq!(
            backend_for(thegn_core::config::GitBackendKind::Auto)
                .probe()
                .id,
            "gix"
        );
    }
}

#[cfg(test)]
mod strict_text_tests {
    use super::{decode_strict, run, run_text_strict};
    use crate::git::testutil::TestRepo;

    #[test]
    fn strict_matches_run_on_valid_utf8() {
        let repo = TestRepo::new("strict-text-valid");
        let args = ["ls-files", "--stage", "-z", "--"];
        assert_eq!(
            run_text_strict(&repo.loc(), &args).unwrap(),
            run(&repo.loc(), &args).unwrap()
        );
    }

    #[test]
    fn strict_nonzero_exit_has_same_error_text_as_run() {
        let repo = TestRepo::new("strict-text-fail");
        let args = ["rev-parse", "--verify", "refs/heads/does-not-exist-xyz"];
        let a = run(&repo.loc(), &args).unwrap_err().to_string();
        let b = run_text_strict(&repo.loc(), &args).unwrap_err().to_string();
        assert_eq!(a, b);
    }

    #[test]
    fn decode_strict_accepts_utf8_and_refuses_invalid_bytes() {
        assert_eq!(
            decode_strict(b"a\0b\0".to_vec(), &["ls-files", "-z"]).unwrap(),
            "a\0b\0"
        );
        let err = decode_strict(vec![b'a', 0xff, 0], &["ls-files", "-z"])
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "git ls-files -z output is not valid UTF-8 (path or commit metadata); refusing a lossy decode"
        );
    }
}
