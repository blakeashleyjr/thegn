//! The local merge queue ("fold-actor") runner.
//!
//! Folds queued worktree branches onto a repo's `target_branch` entirely in the
//! git object database (no checkout), test-gates the folded tip, and advances the
//! branch with an atomic compare-and-swap. Clean branches land automatically;
//! genuine conflicts are deferred. The pure sequencing lives in
//! [`thegn_core::fold`]; this module is the I/O around it — merge plumbing
//! ([`thegn_svc::git::PlumbingOps`]), the throwaway-worktree gate, and the CAS
//! retry loop.
//!
//! [`run_selected_fold`] is the synchronous, side-effecting batch entrypoint.
//! It retains pre-fold observations through snapshots, folding and publication;
//! callers must run it off the interactive event loop.

use crate::canonical_history::CanonicalHistory;
use crate::platform::gate_path::ScratchDirectory;
use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, atomic::AtomicBool};
use std::time::{Duration, Instant};
use thegn_core::config::MergeQueueConfig;
use thegn_core::db::Db;
use thegn_core::fold::{
    self, Author, Branch, CommitMeta, ConflictKind, FoldGit, FoldPlan, LandOpts, MergeOutcome,
};
use thegn_core::outln;
use thegn_core::remote::GitLoc;
use thegn_core::store::WorktreeAuxStore;
use thegn_core::util;
use thegn_svc::git::{CasOutcome, CliGit, GitBackend, MergeTreeOutcome, PlumbingOps};

pub(crate) const DRIVER_SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RefusedDrivers {
    names: HashSet<String>,
    default: Option<String>,
}
impl RefusedDrivers {
    fn overrides(&self) -> Vec<String> {
        let mut names = self.names.clone();
        if let Some(default) = &self.default {
            names.insert(default.clone());
        }
        let mut overrides: Vec<String> = names
            .iter()
            .map(|name| format!("merge.{name}.driver=false"))
            .collect();
        overrides.sort();
        overrides
    }
    fn is_empty(&self) -> bool {
        self.names.is_empty() && self.default.is_none()
    }
}

fn parse_merge_config(bytes: &[u8]) -> Result<RefusedDrivers> {
    let mut out = RefusedDrivers::default();
    if bytes.is_empty() {
        return Ok(out);
    }
    anyhow::ensure!(
        bytes.last() == Some(&0),
        "truncated git merge config output"
    );
    for record in bytes[..bytes.len() - 1].split(|byte| *byte == 0) {
        // `--null` separates key and value with a newline, but a valueless
        // setting (`[merge] autostash`) is printed as the bare key with no
        // separator. Booleans and unknown metadata may be valueless; string
        // settings Git requires a value for must stay errors so the probe
        // holds the fold instead of letting Git fail lazily mid-merge. Only
        // `merge.default` needs its value decoded; an unrelated key's value
        // (e.g. a non-UTF-8 `merge.<name>.name` description) must not make the
        // whole configuration unreadable.
        let (key, value) = match record.iter().position(|byte| *byte == b'\n') {
            Some(split) => (&record[..split], Some(&record[split + 1..])),
            None => (record, None),
        };
        anyhow::ensure!(!key.is_empty(), "invalid git merge config record");
        let key = std::str::from_utf8(key)?;
        if let Some((name, var)) = key
            .strip_prefix("merge.")
            .and_then(|key| key.rsplit_once('.'))
        {
            // Git registers a custom driver for ANY `merge.<name>.<var>`
            // (`driver`, `name`, `recursive`, ...), even if the `driver`
            // command is missing. In particular, this takes precedence over a
            // built-in named by `merge.default`.
            validate_driver_name(name)?;
            anyhow::ensure!(
                value.is_some() || !matches!(var, "driver" | "name" | "recursive"),
                "valueless git merge driver setting"
            );
            out.names.insert(name.to_owned());
        } else if key == "merge.default" {
            let value = value.ok_or_else(|| anyhow::anyhow!("valueless git merge default"))?;
            let value = std::str::from_utf8(value)?;
            validate_driver_name(value)?;
            out.default = Some(value.to_owned());
        }
    }
    // Git resolves `merge.default` to a configured custom driver first and
    // otherwise to a built-in (`text`, `binary`, `union`) or plain 3-way merge.
    // Only a configured driver is repository-controlled; overriding any other
    // name would define a new always-failing `false` driver and turn every
    // both-sides edit into a conflict.
    if out
        .default
        .as_ref()
        .is_some_and(|name| !out.names.contains(name))
    {
        out.default = None;
    }
    Ok(out)
}
fn validate_driver_name(name: &str) -> Result<()> {
    anyhow::ensure!(
        !name.is_empty() && !name.contains('=') && !name.chars().any(char::is_control),
        "unsafe merge driver name"
    );
    Ok(())
}

fn configured_merge_drivers(dir: &Path) -> Result<RefusedDrivers> {
    use thegn_proc::{End, Leader, Limits, Stream};
    let mut command = git_fence::cmd(dir);
    command.args(["config", "--null", "--get-regexp", r"^merge\."]);
    let limits = Limits {
        stdout: Stream::HeadOrFail { cap: 64 * 1024 },
        stderr: Stream::Tail { cap: 4096 },
        ..Limits::silent(Duration::from_secs(30))
    };
    let result = thegn_proc::run(&mut command, &limits, &AtomicBool::new(false));
    match (&result.end, &result.leader) {
        (End::LeaderExited, Leader::Reaped(status)) if status.success() => {
            parse_merge_config(&result.stdout.bytes)
        }
        (End::LeaderExited, Leader::Reaped(status))
            if status.code() == Some(1) && result.stdout.bytes.is_empty() =>
        {
            Ok(RefusedDrivers::default())
        }
        _ => anyhow::bail!("git merge driver configuration probe failed"),
    }
}

#[path = "integrate_candidates.rs"]
mod candidates;
#[path = "integrate_gate.rs"]
mod gate_runner;
#[path = "integrate_persistence.rs"]
mod persistence;
pub(crate) use persistence::run_selected_fold;
#[cfg(test)]
use persistence::{observe_outcomes, persist};
#[path = "integrate_git_fence.rs"]
mod git_fence;
pub(crate) fn candidate_is_ancestor(repo_root: &Path, candidate: &str, tip: &str) -> bool {
    git_fence::ok(repo_root, &["merge-base", "--is-ancestor", candidate, tip])
}
#[path = "integrate_rerere.rs"]
mod rerere;
pub(crate) use rerere::cache_status as rerere_cache_status;

fn remove_scratch_worktree(repo_root: &Path, scratch: ScratchDirectory) {
    if scratch.verify().is_err() {
        gate_runner::record_external_quarantine(
            scratch.path(),
            "scratch worktree identity changed",
        );
        tracing::warn!(target: "thegn::integrate", path = %scratch.path().display(), "scratch worktree identity changed; preserving it");
        return;
    }
    let path = scratch.path().to_string_lossy().to_string();
    let registration = match gate_runner::capture_scratch_registration(repo_root, scratch.path()) {
        Ok(registration) => registration,
        Err(error) => {
            gate_runner::record_external_quarantine(
                scratch.path(),
                "scratch worktree registration unverifiable",
            );
            tracing::warn!(target: "thegn::integrate", path, %error, "scratch worktree registration unverifiable; preserving it");
            return;
        }
    };
    if let Err(error) = scratch.remove_tree() {
        gate_runner::record_external_quarantine(scratch.path(), "scratch worktree cleanup failed");
        tracing::warn!(target: "thegn::integrate", path, %error, "scratch worktree cleanup failed; preserving it for repair");
        return;
    }
    let admin_path = registration.path().to_path_buf();
    if let Err(error) = registration.remove() {
        gate_runner::record_external_quarantine(
            &admin_path,
            "scratch worktree registration cleanup failed",
        );
        tracing::warn!(target: "thegn::integrate", path, admin_path = %admin_path.display(), %error, "scratch worktree registration cleanup failed; preserving registration for repair");
    }
}

fn cleanup_failed_scratch_add(repo_root: &Path, scratch: ScratchDirectory) {
    let path = scratch.path().to_path_buf();
    if let Err(error) = scratch.verify() {
        if error.kind() == std::io::ErrorKind::NotFound {
            tracing::debug!(target: "thegn::integrate", path = %path.display(), "failed worktree add already removed its scratch directory");
        } else {
            gate_runner::record_external_quarantine(
                &path,
                "scratch identity changed after failed worktree add",
            );
            tracing::warn!(target: "thegn::integrate", path = %path.display(), %error, "failed worktree add scratch identity changed; preserving it; see `thegn doctor` (merge gate quarantines) for repair");
        }
        return;
    }

    let empty = match std::fs::read_dir(&path) {
        Ok(mut entries) => entries.next().is_none(),
        Err(error) => {
            gate_runner::record_external_quarantine(
                &path,
                "failed worktree add scratch contents unverifiable",
            );
            tracing::warn!(target: "thegn::integrate", path = %path.display(), %error, "failed worktree add scratch contents unverifiable; preserving it; see `thegn doctor` (merge gate quarantines) for repair");
            return;
        }
    };
    if empty {
        if let Err(error) = scratch.remove_empty() {
            gate_runner::record_external_quarantine(
                &path,
                "failed worktree add left an empty scratch directory",
            );
            tracing::warn!(target: "thegn::integrate", path = %path.display(), %error, "empty scratch cleanup failed; preserving it; see `thegn doctor` (merge gate quarantines) for repair");
        }
        return;
    }

    let has_gitfile = match std::fs::symlink_metadata(path.join(".git")) {
        Ok(metadata) => metadata.file_type().is_file(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            gate_runner::record_external_quarantine(
                &path,
                "failed worktree add gitfile unverifiable",
            );
            tracing::warn!(target: "thegn::integrate", path = %path.display(), %error, "failed worktree add gitfile unverifiable; preserving it; see `thegn doctor` (merge gate quarantines) for repair");
            return;
        }
    };
    if has_gitfile {
        remove_scratch_worktree(repo_root, scratch);
    } else if let Err(error) = scratch.remove_tree() {
        gate_runner::record_external_quarantine(
            &path,
            "failed worktree add left a partial scratch directory",
        );
        tracing::warn!(target: "thegn::integrate", path = %path.display(), %error, "partial scratch cleanup failed; preserving it; see `thegn doctor` (merge gate quarantines) for repair");
    }
}

/// A fold commit failed to be created while `sign_commits` was on. Carried as a
/// distinct error so the drain can classify it as an infrastructure fault (stop
/// with a reason, never blame the branch, never wake the fixing agent) rather
/// than a merge/gate verdict — a plumbing commit failure is never the branch's
/// fault, and under signing the overwhelmingly likely cause is a
/// gpg/ssh-agent that is locked, missing a key, or would prompt.
#[derive(Debug)]
pub(crate) struct SigningFailed(pub(crate) String);

impl std::fmt::Display for SigningFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "commit signing failed (non-interactive): {}", self.0)
    }
}

impl std::error::Error for SigningFailed {}

/// Resolve a commit object from an explicit ref/OID without allowing Git to
/// reinterpret a leading dash as an option.
pub(crate) fn resolve_commit_oid(repo_root: &Path, reference: &str) -> Result<String> {
    let spec = format!("{reference}^{{commit}}");
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let outcome = thegn_core::git_run::git_run(
        repo_root,
        &["rev-parse", "--verify", "--end-of-options", &spec],
        &thegn_core::git_run::GitPolicy::read(DRIVER_SUBPROCESS_TIMEOUT),
        &cancel,
    );
    let oid = outcome
        .into_text()
        .map_err(|error| anyhow::anyhow!("could not resolve commit {reference}: {error}"))?
        .trim()
        .to_string();
    anyhow::ensure!(
        matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid commit identity resolved for {reference}"
    );
    Ok(oid)
}

fn is_ancestor(repo_root: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    let cancel = std::sync::atomic::AtomicBool::new(false);
    match thegn_core::git_run::git_run(
        repo_root,
        &["merge-base", "--is-ancestor", ancestor, descendant],
        &thegn_core::git_run::GitPolicy::read(DRIVER_SUBPROCESS_TIMEOUT),
        &cancel,
    ) {
        outcome if outcome.is_success() => Ok(true),
        thegn_core::git_run::GitOutcome::Exit { code: Some(1), .. } => Ok(false),
        outcome => anyhow::bail!("could not prove ancestry: {outcome}"),
    }
}

fn git_text(repo_root: &Path, args: &[&str]) -> Result<String> {
    GitLoc::Local(repo_root.to_path_buf())
        .git_text(args)
        .map_err(|error| anyhow::anyhow!("git {}: {error}", args.join(" ")))
}

fn skip_gate_if_tree_unchanged(
    repo_root: &Path,
    base: &str,
    folded_tip: &str,
    branch_tip: &str,
    trusted_base: Option<&str>,
) -> Result<bool> {
    let Some(trusted_base) = trusted_base else {
        return Ok(false);
    };
    if !base.eq_ignore_ascii_case(trusted_base) {
        return Ok(false);
    }
    let folded_spec = format!("{folded_tip}^{{tree}}");
    let folded_tree = git_text(repo_root, &["rev-parse", "--verify", &folded_spec])
        .context("reading folded tree for gate skip")?;
    anyhow::ensure!(!folded_tree.is_empty(), "Git returned an empty folded tree");
    let branch_spec = format!("{branch_tip}^{{tree}}");
    let branch_tree = git_text(repo_root, &["rev-parse", "--verify", &branch_spec])
        .context("reading branch tree for gate skip")?;
    anyhow::ensure!(!branch_tree.is_empty(), "Git returned an empty branch tree");
    Ok(folded_tree == branch_tree)
}

/// Reconstruct the landed commit identity for a branch already integrated into
/// the target. This rebuilds **cache metadata only, never merged-ness**: the
/// ancestry proof runs first and independently, so a failure to derive can never
/// authorise a removal.
///
/// The rule, in one sentence: **the merge commit that integrated the branch tip
/// if one exists, otherwise the branch tip itself** — which is already on the
/// target, or the ancestry check above would have failed.
///
/// Two earlier definitions were wrong on real data and are recorded so they are
/// not reintroduced:
///
/// * `rev-list --ancestry-path --reverse --max-count=1` returns the **newest**
///   commit in the range, because git applies the bound *before* `--reverse`. All
///   four affected rows derived `main`'s own tip.
/// * The oldest commit on the ancestry path is wrong whenever the branch landed
///   by fast-forward, or was absorbed into another branch: the oldest commit in
///   `tip..target` is then an unrelated descendant that merely follows the tip,
///   not the commit that carried the work in.
///
/// Scanning only `--merges` also keeps the materialised output small — merges are
/// a fraction of history — and the walk runs once per swept row.
///
/// Measured on this repository, the rule gives: `tg/spark-radar` → `47aa962e`
/// (an **octopus** merge, where the tip is not parent 2); `tg/bold-petal` →
/// `a3ff446c`; `tg/bold-mango` → `24bafac7`; and `tg/keen-marble` → its own tip,
/// since no merge has it as a parent.
pub(crate) fn derive_landed_commit(
    repo_root: &Path,
    branch_tip: &str,
    target_tip: &str,
) -> Result<String> {
    let branch_tip = resolve_commit_oid(repo_root, branch_tip)?;
    let target_tip = resolve_commit_oid(repo_root, target_tip)?;
    anyhow::ensure!(
        is_ancestor(repo_root, &branch_tip, &target_tip)?,
        "branch tip is not an ancestor of target"
    );
    let range = format!("{branch_tip}..{target_tip}");
    let args = [
        "rev-list",
        "--ancestry-path",
        "--merges",
        "--reverse",
        "--parents",
        &range,
    ];
    // `--parents` prints `<commit> <parent>...` per line. The first line whose
    // parent list contains the tip — in ANY slot, so octopus merges are covered —
    // is the merge that integrated it.
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let outcome = thegn_core::git_run::git_run(
        repo_root,
        &args,
        &thegn_core::git_run::GitPolicy::read(DRIVER_SUBPROCESS_TIMEOUT),
        &cancel,
    );
    let integrated_by = match outcome {
        thegn_core::git_run::GitOutcome::Ok(bytes) => {
            let history = String::from_utf8(bytes).map_err(|_| {
                anyhow::anyhow!("could not walk target ancestry: Git output is not valid UTF-8")
            })?;
            history.lines().find_map(|line| {
                let mut fields = line.split_whitespace();
                let commit = fields.next()?;
                fields
                    .any(|parent| parent == branch_tip)
                    .then(|| commit.to_owned())
            })
        }
        thegn_core::git_run::GitOutcome::EmptyOk => None,
        outcome => anyhow::bail!("could not walk target ancestry: {outcome}"),
    };
    let candidate = resolve_commit_oid(repo_root, &integrated_by.unwrap_or(branch_tip))?;
    anyhow::ensure!(
        is_ancestor(repo_root, &candidate, &target_tip)?,
        "derived landed commit is not an ancestor of target"
    );
    Ok(candidate)
}

/// Drives the pure fold engine over real git plumbing at one repo root.
struct PlumbingAdapter {
    history: CanonicalHistory,
    loc: GitLoc,
    repo_root: PathBuf,
    regenerate_paths: Vec<String>,
    strip_paths: Vec<String>,
    /// Empty disables lockfile regeneration (regenerable conflicts just defer).
    regenerate_command: String,
    /// Where `regenerate_command` runs (`[merge_queue] gate_sandbox`, THE-2200).
    gate_sandbox: thegn_core::config::GateSandbox,
    /// Sign fold/land commits (`[merge_queue] sign_commits`).
    sign: bool,
    /// Enable git rerere in the driver-merge worktree (`[merge_queue] rerere`).
    rerere: bool,
    refused: RefusedDrivers,
    refusals: Mutex<BTreeMap<String, String>>,
}

impl PlumbingAdapter {
    /// Wrap a commit failure as [`SigningFailed`] when signing is on, so the
    /// drain routes it as infrastructure rather than blaming the branch.
    fn commit_err(&self, e: anyhow::Error) -> anyhow::Error {
        if self.sign {
            anyhow::Error::new(SigningFailed(format!("{e:#}")))
        } else {
            e
        }
    }
}

impl FoldGit for PlumbingAdapter {
    fn merge_tree(&self, ours: &str, theirs: &str) -> Result<MergeOutcome> {
        self.history.checked(|| {
            match CliGit.merge_tree_with_config(
                &self.loc,
                &self.refused.overrides(),
                ours,
                theirs,
            )? {
                MergeTreeOutcome::Clean { tree } => Ok(MergeOutcome::Clean {
                    tree: self.strip(tree)?,
                }),
                MergeTreeOutcome::Conflict { tree, paths } => {
                    if self.conflict_is_strip_only(&paths) {
                        return Ok(MergeOutcome::Clean {
                            tree: self.strip(tree)?,
                        });
                    }
                    let base = CliGit.merge_base(&self.loc, ours, theirs)?;
                    Ok(
                        match self.resolve_conflict(base.as_deref(), ours, theirs, tree, paths) {
                            MergeOutcome::Clean { tree } => MergeOutcome::Clean {
                                tree: self.strip(tree)?,
                            },
                            other => other,
                        },
                    )
                }
            }
        })
    }
    fn commit_tree(&self, tree: &str, parents: &[&str], msg: &str) -> Result<String> {
        self.history.checked(|| {
            CliGit
                .commit_tree_opts(&self.loc, tree, parents, msg, self.sign, None)
                .map_err(|e| self.commit_err(e))
        })
    }
    fn merge_tree_base(&self, base: &str, ours: &str, theirs: &str) -> Result<MergeOutcome> {
        self.history.checked(|| {
            match CliGit.merge_tree_base_with_config(
                &self.loc,
                &self.refused.overrides(),
                base,
                ours,
                theirs,
            )? {
                MergeTreeOutcome::Clean { tree } => Ok(MergeOutcome::Clean {
                    tree: self.strip(tree)?,
                }),
                // A per-commit replay conflict is never a lockfile-regeneration
                // case (that only makes sense for a whole-branch merge), so defer.
                MergeTreeOutcome::Conflict { tree, paths } => {
                    if self.conflict_is_strip_only(&paths) {
                        return Ok(MergeOutcome::Clean {
                            tree: self.strip(tree)?,
                        });
                    }
                    if !self.refused.is_empty() {
                        match configured_conflict_drivers(&self.repo_root, &paths, &self.refused) {
                            Ok(matches) if !matches.is_empty() => {
                                if let Ok(mut refusals) = self.refusals.lock() {
                                    refusals.extend(matches);
                                }
                            }
                            Err(_) => {
                                if let Ok(mut refusals) = self.refusals.lock() {
                                    refusals.extend(paths.iter().map(|path| {
                                        (path.clone(), "configuration unreadable".into())
                                    }));
                                }
                            }
                            _ => {}
                        }
                    }
                    match self.submodule_conflicts(Some(base), ours, theirs, &paths) {
                        Ok(conflicts) if !conflicts.is_empty() => {
                            Ok(MergeOutcome::SubmoduleConflict { paths, conflicts })
                        }
                        // Conflict metadata is safety-critical. If the object DB
                        // cannot be read, retain the generic conflict so no later
                        // auto-resolution path can pick a pointer implicitly.
                        Ok(_) | Err(_) => Ok(MergeOutcome::Conflict { paths }),
                    }
                }
            }
        })
    }
    fn commit_tree_author(
        &self,
        tree: &str,
        parents: &[&str],
        msg: &str,
        author: &Author,
    ) -> Result<String> {
        self.history.checked(|| {
            CliGit
                .commit_tree_opts(&self.loc, tree, parents, msg, self.sign, Some(author))
                .map_err(|e| self.commit_err(e))
        })
    }
    fn merge_base(&self, a: &str, b: &str) -> Result<Option<String>> {
        self.history.checked(|| CliGit.merge_base(&self.loc, a, b))
    }
    fn commits(&self, base_excl: &str, tip: &str) -> Result<Vec<CommitMeta>> {
        self.history
            .checked(|| CliGit.commits(&self.loc, base_excl, tip))
    }
}

impl PlumbingAdapter {
    fn strip(&self, tree: String) -> Result<String> {
        strip_tree(&self.repo_root, &tree, &self.strip_paths)
    }

    fn conflict_is_strip_only(&self, paths: &[String]) -> bool {
        !paths.is_empty()
            && paths
                .iter()
                .all(|path| fold::is_strip_path(path, &self.strip_paths))
    }

    fn submodule_conflicts(
        &self,
        base: Option<&str>,
        ours: &str,
        theirs: &str,
        paths: &[String],
    ) -> Result<Vec<thegn_core::submodule::SubmoduleConflict>> {
        CliGit.submodule_conflicts_for_paths(&self.loc, paths, base, ours, theirs)
    }

    /// Try to salvage a conflicting merge before deferring it. In order:
    ///
    /// 1. A conflict confined to regenerable artifacts (e.g. `Cargo.lock`) is
    ///    rebuilt via the throwaway-worktree path and landed.
    /// 2. Configured custom-driver paths are refused before any regeneration or
    ///    worktree merge can execute repository-controlled commands.
    ///
    /// Clean folds never reach here, so they pay none of this cost.
    fn resolve_conflict(
        &self,
        base: Option<&str>,
        ours: &str,
        theirs: &str,
        conflict_tree: String,
        paths: Vec<String>,
    ) -> MergeOutcome {
        // A gitlink is an atomic pointer owned by the superproject. Partition it
        // before regenerate/custom-driver/rerere handling so it can never enter
        // a throwaway real merge or the `git add -A` auto-resolution path.
        match self.submodule_conflicts(base, ours, theirs, &paths) {
            Ok(conflicts) if !conflicts.is_empty() => {
                return MergeOutcome::SubmoduleConflict { paths, conflicts };
            }
            Ok(_) => {}
            // Do not allow an unavailable object-db lookup to fall through to
            // regeneration, custom drivers, rerere, or blanket staging. A
            // generic conflict is the fail-closed result.
            Err(_) => return MergeOutcome::Conflict { paths },
        }
        if !self.refused.is_empty() {
            match configured_conflict_drivers(&self.repo_root, &paths, &self.refused) {
                Ok(matches) if !matches.is_empty() => {
                    if let Ok(mut refusals) = self.refusals.lock() {
                        refusals.extend(matches);
                    }
                    return MergeOutcome::Conflict { paths };
                }
                Err(_) => {
                    if let Ok(mut refusals) = self.refusals.lock() {
                        refusals.extend(
                            paths
                                .iter()
                                .map(|path| (path.clone(), "configuration unreadable".into())),
                        );
                    }
                    return MergeOutcome::Conflict { paths };
                }
                _ => {}
            }
        }
        if !self.regenerate_command.is_empty()
            && fold::classify(&paths, &self.regenerate_paths) == fold::ConflictKind::Regenerable
            && let Some(tree) = regenerate_merge(
                &self.repo_root,
                ours,
                theirs,
                &paths,
                &self.regenerate_command,
                DRIVER_SUBPROCESS_TIMEOUT,
                &self.refused.overrides(),
                self.gate_sandbox,
            )
        {
            return MergeOutcome::Clean { tree };
        }
        // Rerere alone still uses the isolated worktree with built-in merge.
        if self.rerere
            && let Some(cache) = rerere::Cache::open(&self.repo_root)
        {
            rerere::import_shared(&cache, &self.repo_root);
            rerere::train_from_history(
                &cache,
                &self.repo_root,
                ours,
                theirs,
                &self.refused.overrides(),
            );
            if let Some(tree) = driver_merge(
                &self.repo_root,
                ours,
                theirs,
                &conflict_tree,
                &paths,
                DriverMergeOpts {
                    rerere: Some(&cache),
                    timeout: DRIVER_SUBPROCESS_TIMEOUT,
                    overrides: Some(&self.refused.overrides()),
                },
            ) {
                return MergeOutcome::Clean { tree };
            }
        }
        MergeOutcome::Conflict { paths }
    }
}

fn configured_conflict_drivers(
    repo_root: &Path,
    paths: &[String],
    refused: &RefusedDrivers,
) -> Result<BTreeMap<String, String>> {
    use thegn_proc::{End, Leader, Limits, Stream};
    if paths.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut command = git_fence::cmd(repo_root);
    command
        .args(["check-attr", "-z", "merge", "--"])
        .args(paths);
    let limits = Limits {
        stdout: Stream::HeadOrFail { cap: 64 * 1024 },
        stderr: Stream::Tail { cap: 4096 },
        ..Limits::silent(Duration::from_secs(30))
    };
    let result = thegn_proc::run(&mut command, &limits, &AtomicBool::new(false));
    anyhow::ensure!(
        matches!((&result.end, &result.leader), (End::LeaderExited, Leader::Reaped(status)) if status.success()),
        "git check-attr failed"
    );
    // `-z` emits `<path> NUL <attr> NUL <value> NUL` per path, and a value can
    // legitimately be empty (`merge=`). Split on every terminator instead of
    // dropping empty fields, which would misalign every following record.
    let bytes = &result.stdout.bytes;
    let fields: Vec<&[u8]> = match bytes.split_last() {
        None => Vec::new(),
        Some((0, body)) => body.split(|byte| *byte == 0).collect(),
        Some(_) => anyhow::bail!("truncated git check-attr output"),
    };
    anyhow::ensure!(
        fields.len().is_multiple_of(3),
        "invalid git check-attr output"
    );
    let mut matches = BTreeMap::new();
    for item in fields.as_chunks::<3>().0 {
        anyhow::ensure!(!item[0].is_empty(), "invalid git check-attr output");
        let path = std::str::from_utf8(item[0])?.to_owned();
        let value = std::str::from_utf8(item[2])?;
        if refused.names.contains(value) || (value == "unspecified" && refused.default.is_some()) {
            matches.insert(
                path,
                refused
                    .names
                    .contains(value)
                    .then(|| value.to_owned())
                    .or_else(|| refused.default.clone())
                    .unwrap_or_default(),
            );
        }
    }
    Ok(matches)
}

struct DriverMergeOpts<'a> {
    rerere: Option<&'a rerere::Cache>,
    timeout: Duration,
    overrides: Option<&'a [String]>,
}
fn scratch_driver_overrides(dir: &Path, base: &[String]) -> Option<Vec<String>> {
    let scratch = configured_merge_drivers(dir).ok()?.overrides();
    let mut all: std::collections::BTreeSet<String> = base.iter().cloned().collect();
    all.extend(scratch);
    Some(all.into_iter().collect())
}

/// Merge `theirs` onto `ours` in a throwaway detached worktree with a real
/// `git merge`, with configured custom drivers refused, and (when `rerere`) a
/// recorded resolution may auto-apply from the queue-private cache or its
/// read-only shared import. Returns the
/// written tree oid only if the merge ends with NO unmerged paths; otherwise
/// `None` (caller defers). Never leaves a worktree behind.
// off-loop: the fold runs from the CLI / spawn_blocking (see the module doc).
fn driver_merge(
    repo_root: &Path,
    ours: &str,
    theirs: &str,
    conflict_tree: &str,
    approved_paths: &[String],
    opts: DriverMergeOpts<'_>,
) -> Option<String> {
    // Operands sit in option-parsing positions; refuse dash-led ones before spawn.
    thegn_core::git_operand::revision(ours).ok()?;
    thegn_core::git_operand::revision(theirs).ok()?;
    let scratch = ScratchDirectory::create("tg-drivermerge-").ok()?;
    let tmp = scratch.path().to_path_buf();
    let tmp_s = tmp.to_string_lossy().to_string();
    if scratch.verify().is_err()
        || !git_fence::ok(repo_root, &["worktree", "add", "--detach", &tmp_s, ours])
    {
        cleanup_failed_scratch_add(repo_root, scratch);
        return None;
    }
    let mut preserve_scratch = false;
    let tree = (|| -> Option<String> {
        scratch.verify().ok()?;
        let overrides = match opts.overrides {
            Some(base) => scratch_driver_overrides(&tmp, base)?,
            None => Vec::new(),
        };
        let mut args: Vec<&str> = Vec::new();
        for item in &overrides {
            args.push("-c");
            args.push(item);
        }
        args.extend_from_slice(&["-c", "rerere.enabled=false"]);
        // A background merge must never sign or prompt.
        args.extend_from_slice(&[
            "-c",
            "commit.gpgSign=false",
            "merge",
            "--no-commit",
            "--no-ff",
            theirs,
        ]);
        // Git uses exit 1 for a merge with conflicts. That is the sole
        // nonzero result that can proceed to index inspection; other failures
        // (including an already-active merge) are infrastructure errors.
        let (status, log) = match run_driver_merge(&tmp, &args, opts.timeout) {
            DriverRun::Completed { status, log } => (status, log),
            DriverRun::Failed { reason, log } => {
                warn_driver_merge_failure(&reason, &log);
                return None;
            }
            DriverRun::Poisoned { reason, log } => {
                gate_runner::record_external_quarantine(scratch.path(), &reason);
                warn_driver_merge_failure(&reason, &log);
                preserve_scratch = true;
                return None;
            }
        };
        let exit_code = status.code();
        if !status.success() && exit_code != Some(1) {
            warn_driver_merge_failure(&format!("merge failed with status {exit_code:?}"), &log);
            return None;
        }
        // Reject a pre-existing or foreign merge state before trusting the index.
        scratch.verify().ok()?;
        let merge_head = git_fence::out_allow_empty(&tmp, &["rev-parse", "--verify", "MERGE_HEAD"]);
        if merge_head.as_deref() != Some(theirs) {
            warn_driver_merge_failure(
                "merge did not establish the expected MERGE_HEAD",
                &format!("expected {theirs}; observed {merge_head:?}"),
            );
            return None;
        }
        if let Some(cache) = opts.rerere {
            let remaining = match cache.session(|session| {
                session.step(&tmp, &["rerere"])?;
                session.step(&tmp, &["rerere", "remaining"])
            }) {
                Ok(remaining) => remaining,
                Err(error) => {
                    warn_driver_merge_failure("private rerere session failed", &error.to_string());
                    return None;
                }
            };
            if !remaining.trim().is_empty() {
                warn_driver_merge_failure("private rerere left unresolved paths", &remaining);
                return None;
            }
            let unmerged = git_fence::out_allow_empty(&tmp, &["ls-files", "-u", "-z"])?;
            let mut paths = std::collections::BTreeSet::new();
            for record in unmerged.split('\0').filter(|record| !record.is_empty()) {
                let (_, path) = record.split_once('\t')?;
                if !approved_paths.iter().any(|approved| approved == path) {
                    return None;
                }
                paths.insert(path);
            }
            let paths: Vec<&str> = paths.into_iter().collect();
            let mut add_args = vec!["--literal-pathspecs", "add", "--"];
            add_args.extend(paths.iter().copied());
            if !paths.is_empty() && !git_fence::ok(&tmp, &add_args) {
                warn_driver_merge_failure("could not stage rerere paths", &paths.join("\n"));
                return None;
            }
            let mut check_args = vec![
                "-c",
                "core.whitespace=-blank-at-eol,-blank-at-eof,-space-before-tab,-indent-with-non-tab,-tab-in-indent,-cr-at-eol",
                "--literal-pathspecs",
                "diff",
                "--cached",
                "--check",
                "--",
            ];
            check_args.extend(paths.iter().copied());
            if !git_fence::ok(&tmp, &check_args) {
                warn_driver_merge_failure("rerere conflict-marker check failed", &paths.join("\n"));
                return None;
            }
        }
        // Any remaining unmerged path means we couldn't resolve it here → defer.
        scratch.verify().ok()?;
        let Some(unmerged) = git_fence::out_allow_empty(&tmp, &["ls-files", "-u"]) else {
            warn_driver_merge_failure(
                "could not inspect unmerged index entries",
                "git ls-files -u failed",
            );
            return None;
        };
        if !unmerged.is_empty() {
            warn_driver_merge_failure("driver/rerere left unmerged index entries", &unmerged);
            return None;
        }
        scratch.verify().ok()?;
        let tree = git_fence::out(&tmp, &["write-tree"])?;
        let tree = tree.trim().to_string();
        if !tree_changes_confined(&tmp, conflict_tree, &tree, approved_paths) {
            warn_driver_merge_failure(
                "driver/rerere merge changed paths outside the conflict set",
                "written tree diff exceeded the approved conflict paths",
            );
            return None;
        }
        (!tree.is_empty()).then_some(tree)
    })();
    if !preserve_scratch {
        remove_scratch_worktree(repo_root, scratch);
    }
    if tree.is_some() {
        thegn_core::msg::info(
            "merge queue: resolved a conflict via a merge-driver/rerere worktree",
        );
    }
    tree
}

/// Run the one real merge under gate_capture's process group, deadline, and
/// bounded combined diagnostic tail.
fn run_driver_merge(dir: &Path, args: &[&str], timeout: Duration) -> DriverRun {
    use std::process::Stdio;

    let mut command = git_fence::cmd(dir);
    command
        .args(args)
        // `git -C` changes Git's repository context but leaves the process
        // working directory unchanged. Merge drivers inherit that directory,
        // so pin it to the scratch worktree to contain relative side effects.
        .current_dir(dir)
        .stdin(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0");
    run_driver_command(command, timeout)
}

fn run_driver_command(command: std::process::Command, timeout: Duration) -> DriverRun {
    match crate::gate_capture::run(command, timeout) {
        crate::gate_capture::CaptureResult::Completed { status, log } => {
            DriverRun::Completed { status, log }
        }
        crate::gate_capture::CaptureResult::Timeout { log } => DriverRun::Failed {
            reason: "subprocess deadline exceeded".into(),
            log,
        },
        crate::gate_capture::CaptureResult::Cancelled { log } => DriverRun::Failed {
            reason: "cancelled".into(),
            log,
        },
        crate::gate_capture::CaptureResult::Infrastructure { reason, log } => {
            DriverRun::Failed { reason, log }
        }
        crate::gate_capture::CaptureResult::SpawnFailed { reason, log } => {
            DriverRun::Failed { reason, log }
        }
        crate::gate_capture::CaptureResult::Poisoned { reason, log } => {
            DriverRun::Poisoned { reason, log }
        }
        crate::gate_capture::CaptureResult::CancelledPoisoned { reason, log } => {
            DriverRun::Poisoned { reason, log }
        }
    }
}

enum DriverRun {
    Completed {
        status: std::process::ExitStatus,
        log: String,
    },
    Failed {
        reason: String,
        log: String,
    },
    Poisoned {
        reason: String,
        log: String,
    },
}

fn warn_driver_merge_failure(reason: &str, diagnostics: &str) {
    tracing::warn!(
        target: "thegn::integrate",
        reason,
        diagnostics = %tail(diagnostics, 4000),
        "custom merge-driver/rerere merge was deferred"
    );
}

/// Remove every configured scratch path from a fold tree. Errors fail the fold
/// closed so an unstripped tree cannot be committed.
fn strip_tree(repo_root: &Path, tree: &str, strip_paths: &[String]) -> Result<String> {
    if strip_paths.is_empty() {
        return Ok(tree.to_owned());
    }
    thegn_core::git_operand::revision(tree)?;
    let listing = git_fence::out_allow_empty(
        repo_root,
        &["ls-tree", "-r", "-z", "--name-only", "--full-tree", tree],
    )
    .ok_or_else(|| anyhow::anyhow!("strip_paths: could not list fold tree {tree}"))?;
    let hits: Vec<&str> = listing
        .split('\0')
        .filter(|path| !path.is_empty() && fold::is_strip_path(path, strip_paths))
        .collect();
    if hits.is_empty() {
        return Ok(tree.to_owned());
    }

    let scratch = ScratchDirectory::create("tg-foldstrip-")?;
    let result = (|| -> Result<String> {
        scratch.verify()?;
        let index = scratch.path().join("index");
        let env = [("GIT_INDEX_FILE", index.as_os_str())];
        if git_fence::out_with_env(repo_root, &env, &["read-tree", tree]).is_none() {
            anyhow::bail!("strip_paths: could not rewrite fold tree {tree}");
        }
        let mut remove_args = vec!["update-index", "--force-remove", "--"];
        remove_args.extend(hits.iter().copied());
        if git_fence::out_with_env(repo_root, &env, &remove_args).is_none() {
            anyhow::bail!("strip_paths: could not rewrite fold tree {tree}");
        }
        let written = git_fence::out_with_env(repo_root, &env, &["write-tree"])
            .filter(|oid| !oid.is_empty())
            .ok_or_else(|| anyhow::anyhow!("strip_paths: could not rewrite fold tree {tree}"))?;
        Ok(written)
    })();
    let cleanup = scratch.remove_tree();
    cleanup.context("could not remove fold strip scratch directory")?;
    result
}

/// Resolve a regenerable-only merge by replaying it in a throwaway worktree:
/// merge `theirs` onto `ours`, take the incoming side of each regenerate path,
/// run `regenerate_command` to rebuild them, and write the merged tree. The
/// command sees the conflict set as `THEGN_REGENERATE_PATHS` (newline-separated
/// repo-relative paths). Returns the written tree oid, or `None` if anything
/// fails (caller falls back to deferring). Never leaves a worktree behind.
// off-loop: the fold runs from the CLI (`thegn integrate`) or from
// spawn_fold's spawn_blocking (see the module doc) — never on the loop.
#[expect(clippy::disallowed_methods)]
#[expect(
    clippy::too_many_arguments,
    reason = "internal fold seam: each argument is a distinct fold input the two callers and tests pass positionally"
)]
fn regenerate_merge(
    repo_root: &Path,
    ours: &str,
    theirs: &str,
    conflict_paths: &[String],
    regenerate_command: &str,
    timeout: Duration,
    overrides: &[String],
    gate_sandbox: thegn_core::config::GateSandbox,
) -> Option<String> {
    thegn_core::git_operand::revision(ours).ok()?;
    thegn_core::git_operand::revision(theirs).ok()?;
    let scratch = ScratchDirectory::create("tg-foldregen-").ok()?;
    let tmp = scratch.path().to_path_buf();
    let tmp_s = tmp.to_string_lossy().to_string();
    if scratch.verify().is_err()
        || !git_fence::ok(repo_root, &["worktree", "add", "--detach", &tmp_s, ours])
    {
        cleanup_failed_scratch_add(repo_root, scratch);
        return None;
    }
    let mut preserve_scratch = false;
    let tree = (|| -> Option<String> {
        scratch.verify().ok()?;
        // Regeneration only applies to an actual conflicted merge. A clean
        // merge or an infrastructure failure must not be mistaken for a
        // regenerated result based on ours.
        let overrides = scratch_driver_overrides(&tmp, overrides)?;
        let mut args: Vec<String> = Vec::new();
        for item in &overrides {
            args.push("-c".into());
            args.push(item.clone());
        }
        args.extend([
            "-c".into(),
            "commit.gpgSign=false".into(),
            "-c".into(),
            "rerere.enabled=false".into(),
            "merge".into(),
            "--no-commit".into(),
            "--no-ff".into(),
            theirs.into(),
        ]);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let (status, log) = match run_driver_merge(&tmp, &refs, timeout) {
            DriverRun::Completed { status, log } => (status, log),
            DriverRun::Failed { reason, log } => {
                warn_driver_merge_failure(&reason, &log);
                return None;
            }
            DriverRun::Poisoned { reason, log } => {
                gate_runner::record_external_quarantine(scratch.path(), &reason);
                warn_driver_merge_failure(&reason, &log);
                preserve_scratch = true;
                return None;
            }
        };
        if status.code() != Some(1) {
            warn_driver_merge_failure(
                &format!(
                    "regeneration merge did not report conflicts (status {:?})",
                    status.code()
                ),
                &log,
            );
            return None;
        }
        scratch.verify().ok()?;
        let merge_head = git_fence::out_allow_empty(&tmp, &["rev-parse", "--verify", "MERGE_HEAD"]);
        if merge_head.as_deref() != Some(theirs) {
            warn_driver_merge_failure(
                "regeneration merge did not establish the expected MERGE_HEAD",
                &format!("expected {theirs}; observed {merge_head:?}"),
            );
            return None;
        }
        // Take the incoming version of each regenerate path so it's a valid file
        // (not conflict-marked), then the regen command reconciles it.
        for p in conflict_paths {
            scratch.verify().ok()?;
            let _ = git_fence::cmd(&tmp) // best-effort: regenerate paths are rewritten below; the unmerged check catches the rest
                .args(["--literal-pathspecs", "checkout", "--theirs", "--", p])
                .output();
        }
        // Resolve only the declared conflict entries to establish the clean
        // merge baseline before running the configured command.
        let mut add_args = vec!["--literal-pathspecs", "add", "--"];
        add_args.extend(conflict_paths.iter().map(String::as_str));
        let staged = git_fence::cmd(&tmp).args(&add_args).output().ok()?;
        if !staged.status.success() {
            return None;
        }
        scratch.verify().ok()?;
        if !git_fence::out_allow_empty(&tmp, &["ls-files", "-u"])?.is_empty() {
            return None;
        }
        let baseline_tree = git_fence::out(&tmp, &["write-tree"])?;
        // Rebuild the regenerate artifacts from the merged manifests.
        scratch.verify().ok()?;
        use std::process::Stdio;
        let paths_env = conflict_paths.join("\n");
        // A sealed gate runs the repo-influenced regeneration in the sandbox
        // too; a resolve or entry error defers the branch, never a host run.
        let (mut command, _env_file) =
            match crate::gate_sandbox::resolve_mode(repo_root, gate_sandbox) {
                Ok(crate::gate_sandbox::GateExec::Host) => {
                    let mut command = std::process::Command::new("sh");
                    command.arg("-c").arg(regenerate_command);
                    (command, None)
                }
                Ok(crate::gate_sandbox::GateExec::Sealed(spec)) => {
                    let common = git_fence::out(
                        repo_root,
                        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
                    )?;
                    let env = [
                        ("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned()),
                        ("THEGN_REGENERATE_PATHS".to_owned(), paths_env.clone()),
                    ];
                    match crate::gate_sandbox::sealed_argv(
                        &spec,
                        &tmp,
                        None,
                        Path::new(common.trim()),
                        regenerate_command,
                        &env,
                    ) {
                        Ok((argv, env_file)) => {
                            let mut command = std::process::Command::new(&argv[0]);
                            command.args(&argv[1..]);
                            crate::gate_sandbox::scrub_sealed_env(&mut command, &spec.env);
                            (command, env_file)
                        }
                        Err(reason) => {
                            warn_driver_merge_failure(&reason, "");
                            return None;
                        }
                    }
                }
                Err(reason) => {
                    warn_driver_merge_failure(&reason, "");
                    return None;
                }
            };
        command
            .current_dir(&tmp)
            .stdin(Stdio::null())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("THEGN_REGENERATE_PATHS", &paths_env);
        let (status, log) = match run_driver_command(command, timeout) {
            DriverRun::Completed { status, log } => (status, log),
            DriverRun::Failed { reason, log } => {
                warn_driver_merge_failure(&reason, &log);
                return None;
            }
            DriverRun::Poisoned { reason, log } => {
                gate_runner::record_external_quarantine(scratch.path(), &reason);
                warn_driver_merge_failure(&reason, &log);
                preserve_scratch = true;
                return None;
            }
        };
        if !status.success() {
            warn_driver_merge_failure(
                &format!(
                    "regeneration command failed with status {:?}",
                    status.code()
                ),
                &log,
            );
            return None;
        }
        scratch.verify().ok()?;
        let staged = git_fence::cmd(&tmp).args(&add_args).output().ok()?;
        if !staged.status.success() {
            return None;
        }
        // The merge's index-side conflict resolution is expected. Any change
        // left in the worktree, or any untracked output, is outside the exact
        // conflict set and makes this repair unsafe to accept.
        scratch.verify().ok()?;
        // With -z, rename records include a second NUL field containing only
        // the old path. Disable rename detection so every field has a status.
        let status = git_fence::cmd(&tmp)
            .args([
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--ignored=no",
                "--no-renames",
            ])
            .output()
            .ok()?;
        if !status.status.success() {
            return None;
        }
        if status
            .stdout
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
            .any(|entry| {
                let bytes = entry;
                bytes.len() < 3
                    || bytes[2] != b' '
                    || bytes[0] == b'?' && bytes[1] == b'?'
                    || bytes[1] != b' '
            })
        {
            return None;
        }
        // Bail if any path is still unmerged — we only handle regenerable cases.
        scratch.verify().ok()?;
        let unmerged = git_fence::out_allow_empty(&tmp, &["ls-files", "-u"])?;
        if !unmerged.is_empty() {
            return None;
        }
        scratch.verify().ok()?;
        let tree = git_fence::out(&tmp, &["write-tree"])?;
        let tree = tree.trim().to_string();
        if !tree_changes_confined(&tmp, &baseline_tree, &tree, conflict_paths) {
            return None;
        }
        (!tree.is_empty()).then_some(tree)
    })();
    if !preserve_scratch {
        remove_scratch_worktree(repo_root, scratch);
    }
    if let Some(tree) = tree.as_deref() {
        let line = regeneration_audit(conflict_paths, regenerate_command, timeout, tree);
        let conflict_set: Vec<String> = conflict_paths
            .iter()
            .map(|path| crate::merge_sweep::safe_display(path))
            .collect();
        tracing::info!(
            target: "thegn::integrate",
            conflict_set = ?conflict_set,
            timeout_secs = timeout.as_secs(),
            tree = %tree,
            "regenerated lockfile-only merge"
        );
        thegn_core::msg::info(&line);
    }
    tree
}

/// Return whether a tree diff is confined to the explicitly approved paths.
/// This also binds the driver/rerere caller: a merge that changes an approved
/// path's mode now defers to a human. Any invalid tree, malformed record, or
/// failed Git probe rejects the result.
#[expect(clippy::disallowed_methods)]
fn tree_changes_confined(dir: &Path, baseline_tree: &str, tree: &str, approved: &[String]) -> bool {
    let diff = git_fence::cmd(dir)
        .args([
            "diff-tree",
            "--no-commit-id",
            "--raw",
            "--no-renames",
            "-r",
            "-z",
            baseline_tree,
            tree,
        ])
        .output();
    let Ok(diff) = diff else {
        return false;
    };
    if !diff.status.success() {
        return false;
    }
    let Some(changes) = parse_raw_tree_changes(&diff.stdout) else {
        return false;
    };
    let approved: HashSet<&[u8]> = approved.iter().map(|path| path.as_bytes()).collect();
    changes.into_iter().all(|change| {
        approved.contains(change.path.as_slice())
            && (change.status == b'D'
                || (change.old_mode == *b"000000"
                    && (change.new_mode == *b"100644" || change.new_mode == *b"100755"))
                || (change.old_mode != *b"000000" && change.old_mode == change.new_mode))
    })
}

struct RawTreeChange {
    old_mode: [u8; 6],
    new_mode: [u8; 6],
    status: u8,
    path: Vec<u8>,
}

fn parse_raw_tree_changes(stdout: &[u8]) -> Option<Vec<RawTreeChange>> {
    if stdout.is_empty() {
        return Some(Vec::new());
    }
    if stdout.last() != Some(&0) {
        return None;
    }
    let fields: Vec<&[u8]> = stdout.split(|byte| *byte == 0).collect();
    if fields.len().is_multiple_of(2) || fields.last() != Some(&&[][..]) {
        return None;
    }
    let mut changes = Vec::with_capacity(fields.len() / 2);
    for record in fields[..fields.len() - 1].as_chunks::<2>().0 {
        let metadata = record[0];
        let path = record[1];
        if path.is_empty() || metadata.first() != Some(&b':') {
            return None;
        }
        let parts: Vec<&[u8]> = metadata[1..].split(|byte| *byte == b' ').collect();
        if parts.len() != 5
            || parts.iter().any(|part| part.is_empty())
            || parts[0].len() != 6
            || parts[1].len() != 6
            || !parts[0].iter().all(|byte| (b'0'..=b'7').contains(byte))
            || !parts[1].iter().all(|byte| (b'0'..=b'7').contains(byte))
            || !parts[2].iter().all(u8::is_ascii_hexdigit)
            || !parts[3].iter().all(u8::is_ascii_hexdigit)
            || !matches!(parts[2].len(), 40 | 64)
            || !matches!(parts[3].len(), 40 | 64)
            || parts[4].len() != 1
            || !matches!(parts[4][0], b'A' | b'D' | b'M' | b'T')
        {
            return None;
        }
        let old_mode: [u8; 6] = parts[0].try_into().ok()?;
        let new_mode: [u8; 6] = parts[1].try_into().ok()?;
        let status = parts[4][0];
        if (status == b'A' && old_mode != *b"000000")
            || (status == b'D' && new_mode != *b"000000")
            || (matches!(status, b'M' | b'T') && (old_mode == *b"000000" || new_mode == *b"000000"))
        {
            return None;
        }
        changes.push(RawTreeChange {
            old_mode,
            new_mode,
            status,
            path: path.to_vec(),
        });
    }
    Some(changes)
}

fn regeneration_audit(
    conflict_paths: &[String],
    command: &str,
    timeout: Duration,
    tree: &str,
) -> String {
    let paths = conflict_paths
        .iter()
        .map(|path| crate::merge_sweep::safe_display(path))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "merge queue: regenerated {paths} (approved outputs: exactly the conflict set) with command `{}` (timeout {}s) -> tree {}",
        crate::merge_sweep::safe_display(command),
        timeout.as_secs(),
        crate::merge_sweep::safe_display(tree)
    )
}

/// What the test-gate decided about the folded tip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateOutcome {
    /// Nothing landed to gate.
    Skipped,
    /// The folded tip built/tested green.
    Passed,
    /// The gate went red. `offender` names the branch bisect isolated as the
    /// cause, if it could localize one (else the whole batch was held back).
    Failed { offender: Option<String> },
    /// The gate could not RUN (missing binary, unprovisioned worktree, killed).
    /// Distinct from `Failed`: it is a fact about the environment, so no branch
    /// is blamed and no bisect is attempted. Phase and class are absent only
    /// when the fold exhausted its CAS retry budget without a gate verdict.
    Errored {
        reason: String,
        phase: Option<GatePhase>,
        class: Option<GateErrorClass>,
    },
}

/// The presentation label for a gate result produced by the host runner.
pub(crate) const UNTRUSTED_GATE_LABEL: &str = "untrusted: ran on host, not isolated";

pub(crate) fn gate_isolated(sandbox: thegn_core::config::GateSandbox) -> bool {
    sandbox == thegn_core::config::GateSandbox::Sealed
}

#[cfg(test)]
pub(crate) fn gate_result_label(sandbox: thegn_core::config::GateSandbox) -> Option<&'static str> {
    (!gate_isolated(sandbox)).then_some(UNTRUSTED_GATE_LABEL)
}

/// A branch that landed in this fold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandedReport {
    pub branch: String,
    pub commit: String,
}

/// A branch that did not land, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeferredReport {
    pub branch: String,
    pub paths: Vec<String>,
    pub kind: ConflictKind,
    /// Typed pointer conflicts retained separately from raw paths so reports
    /// and handoffs can name both object IDs without changing git targets.
    pub submodule_conflicts: Vec<thegn_core::submodule::SubmoduleConflict>,
    /// True when this branch was deferred by the test-gate (bisected offender),
    /// not by a textual merge conflict.
    pub gate_failed: bool,
    pub driver_refusal: Option<String>,
}

/// The outcome of one batch fold.
#[derive(Debug, Clone)]
pub struct FoldReport {
    pub target_branch: String,
    pub original: String,
    pub final_tip: String,
    pub advanced: bool,
    pub landed: Vec<LandedReport>,
    /// Exact ordered source tips included in the fold (gated when a gate ran).
    pub gated_sources: Vec<(String, String)>,
    /// Object-DB folds not committed to the target. Never authorizes cleanup.
    pub prepared: Vec<LandedReport>,
    /// Candidates held before a complete fold plan could be produced.
    pub unprepared: Vec<String>,
    pub deferred: Vec<DeferredReport>,
    pub gate: GateOutcome,
    /// Bounded union/base/prefix diagnostics, including failures before CAS.
    pub diagnostics: String,
    /// Git may have advanced even when final cache persistence was refused.
    pub bookkeeping_error: Option<String>,
    /// How many CAS attempts it took (main moving under the fold forces a re-fold).
    pub cas_attempts: u32,
    /// What happened to each live checkout of the target branch when the ref
    /// advanced. Advisory, like `Candidates::skipped_dirty`: the caller reports
    /// the ones we could not fast-forward, so a stale working tree is never a
    /// silent surprise. Empty when nothing advanced.
    pub resyncs: Vec<util::CheckoutResync>,
}

impl FoldReport {
    /// A no-op is successful; any requested branch still held is not.
    pub(crate) fn request_result(&self) -> Result<()> {
        match &self.gate {
            GateOutcome::Errored {
                reason,
                phase,
                class,
            } => {
                if let (Some(phase), Some(class)) = (phase, class) {
                    anyhow::bail!(
                        "integration held ({}/{}): {reason}",
                        phase.as_str(),
                        class.as_str()
                    );
                }
                anyhow::bail!("integration held: {reason}");
            }
            GateOutcome::Failed { .. } => anyhow::bail!("integration held: gate failed"),
            _ if !self.prepared.is_empty()
                || !self.unprepared.is_empty()
                || !self.deferred.is_empty()
                || (!self.advanced && !self.landed.is_empty()) =>
            {
                anyhow::bail!("integration incomplete: requested branches remain held")
            }
            _ if self.bookkeeping_error.is_some() => anyhow::bail!(
                "queue bookkeeping unavailable: {}",
                self.bookkeeping_error.as_deref().unwrap_or_default()
            ),
            _ => Ok(()),
        }
    }
}

/// Preserve readable text without executable terminal controls or bidi formatting.
fn diagnostic_char(c: char) -> bool {
    (!c.is_control() || matches!(c, '\n' | '\t'))
        && !matches!(
            c,
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

/// Preserve early union/base evidence even if a long bisect exhausts the budget.
fn record_gate(diagnostics: &mut String, phase: &str, verdict: &GateVerdict) {
    const MAX_DIAGNOSTICS: usize = 32 * 1024;
    const TRUNCATED: &str = "\n[additional gate diagnostics omitted]\n";
    if diagnostics.ends_with(TRUNCATED) {
        return;
    }
    let (headline, mut log) = match verdict {
        GateVerdict::Passed => ("passed".to_string(), ""),
        GateVerdict::Failed { log } => ("failed".to_string(), log.as_str()),
        GateVerdict::Error {
            reason,
            log,
            phase,
            class,
        } => (
            format!("{reason} ({}/{})", phase.as_str(), class.as_str()),
            log.as_str(),
        ),
    };
    let host_execution_header = thegn_core::gate::HOST_EXECUTION_LOG_HEADER;
    let has_host_execution_header = log.starts_with(host_execution_header);
    if has_host_execution_header {
        log = &log[host_execution_header.len()..];
        if !diagnostics.starts_with(host_execution_header) {
            let mut prefixed =
                String::with_capacity(host_execution_header.len() + diagnostics.len());
            prefixed.push_str(host_execution_header);
            prefixed.push_str(diagnostics);
            diagnostics.clear();
            append_bounded_diagnostic(diagnostics, &prefixed, MAX_DIAGNOSTICS, TRUNCATED);
        }
    }
    let entry = format!("[{phase}] {headline}\n{}\n", tail(log, 4000));
    let mut clean = String::new();
    for c in entry.chars().take(5000) {
        if diagnostic_char(c) {
            clean.push(c);
        }
    }
    append_bounded_diagnostic(diagnostics, &clean, MAX_DIAGNOSTICS, TRUNCATED);
}

/// Bind the union gate diagnostics to the target base and ordered captured
/// source tips. Keep this one line bounded even for unusually large queues.
fn record_gate_sources(diagnostics: &mut String, base: &str, plan: &FoldPlan) {
    const MAX_LINE: usize = 4000;
    const MAX_DIAGNOSTICS: usize = 32 * 1024;
    const TRUNCATED: &str = "\n[additional gate diagnostics omitted]\n";
    if diagnostics.ends_with(TRUNCATED) {
        return;
    }
    let heading = format!("[union provenance] target base {base}; sources");
    let remaining = MAX_DIAGNOSTICS.saturating_sub(diagnostics.len());
    let full_line_budget = MAX_LINE.min(remaining);
    let mut complete = heading.clone();
    let mut complete_fits = complete.len() < full_line_budget;
    for landed in &plan.landed {
        let item = format!(" {}={}", landed.branch.name, landed.branch.tip);
        let sanitized: String = item.chars().filter(|c| diagnostic_char(*c)).collect();
        if complete.len() + sanitized.len() + 1 > full_line_budget {
            complete_fits = false;
            break;
        }
        complete.push_str(&sanitized);
    }
    if complete_fits {
        complete.push('\n');
        append_bounded_diagnostic(diagnostics, &complete, MAX_DIAGNOSTICS, TRUNCATED);
        return;
    }

    // Leave room for both the global omission marker and the source-list
    // notice. Append only whole source pairs so neither marker is cut in half.
    let line_budget = MAX_LINE.min(
        MAX_DIAGNOSTICS
            .saturating_sub(diagnostics.len())
            .saturating_sub(TRUNCATED.len()),
    );
    let source_marker = " [source list truncated]";
    let mut line = heading;
    let mut truncated = false;
    for landed in &plan.landed {
        let item = format!(" {}={}", landed.branch.name, landed.branch.tip);
        let sanitized: String = item.chars().filter(|c| diagnostic_char(*c)).collect();
        if line.len() + sanitized.len() + source_marker.len() + 1 > line_budget {
            truncated = true;
            break;
        }
        line.push_str(&sanitized);
    }
    if truncated && line.len() + source_marker.len() < line_budget {
        line.push_str(source_marker);
    }
    line.push('\n');
    append_bounded_diagnostic(diagnostics, &line, MAX_DIAGNOSTICS, TRUNCATED);
}

fn append_bounded_diagnostic(
    diagnostics: &mut String,
    line: &str,
    max_bytes: usize,
    truncation_marker: &str,
) {
    if diagnostics.ends_with(truncation_marker) {
        return;
    }
    if diagnostics.len() + line.len() <= max_bytes {
        diagnostics.push_str(line);
        return;
    }

    let keep = max_bytes.saturating_sub(truncation_marker.len());
    if diagnostics.len() > keep {
        let mut boundary = keep;
        while !diagnostics.is_char_boundary(boundary) {
            boundary -= 1;
        }
        diagnostics.truncate(boundary);
    }
    let remaining = keep.saturating_sub(diagnostics.len()).min(line.len());
    let mut boundary = remaining;
    while !line.is_char_boundary(boundary) {
        boundary -= 1;
    }
    diagnostics.push_str(&line[..boundary]);
    diagnostics.push_str(truncation_marker);
}

/// Render raw conflict paths while replacing typed gitlink paths with their
/// pointer-specific detail. Mixed text/gitlink conflicts therefore retain the
/// ordinary paths instead of losing them when typed metadata is available.
pub(crate) fn conflict_details(
    paths: &[String],
    conflicts: &[thegn_core::submodule::SubmoduleConflict],
) -> Vec<String> {
    let typed: std::collections::HashSet<&str> = conflicts
        .iter()
        .map(|conflict| conflict.path.as_str())
        .collect();
    paths
        .iter()
        .filter(|path| !typed.contains(path.as_str()))
        .cloned()
        .chain(
            conflicts
                .iter()
                .map(thegn_core::submodule::format_submodule_conflict),
        )
        .collect()
}

/// Resolve the branch the fold advances. `"auto"` (or empty) → the repo's
/// default branch; otherwise the configured name verbatim.
pub fn resolve_target(cfg: &MergeQueueConfig, repo_root: &Path) -> String {
    resolve_target_checked(cfg, repo_root).unwrap_or_else(|error| {
        tracing::warn!(
            target: "thegn::merge",
            repo = %repo_root.display(),
            %error,
            "could not resolve merge target; using HEAD"
        );
        "HEAD".to_string()
    })
}

/// Resolve the branch the fold advances, preserving failures from the default
/// branch probe. Fold entry points use this form so a broken repository cannot
/// silently turn into a fold against `HEAD`.
pub fn resolve_target_checked(cfg: &MergeQueueConfig, repo_root: &Path) -> Result<String, String> {
    if cfg.target_branch.is_empty() || cfg.target_branch == "auto" {
        thegn_core::worktree::default_branch_checked(repo_root)
    } else {
        Ok(cfg.target_branch.clone())
    }
}

/// A repo's foldable worktree branches plus the bookkeeping the queue/UI needs.
pub struct Candidates {
    /// Branches to fold, in worktree-list order.
    pub branches: Vec<Branch>,
    /// Branches skipped because their worktree is dirty and `snapshot_dirty` is
    /// off — surfaced so the caller can warn rather than silently dropping work.
    pub skipped_dirty: Vec<String>,
    /// branch name → its worktree path (the DB is keyed by worktree).
    pub worktrees: HashMap<String, String>,
    /// Local Git identities captured during read-only discovery, never DB-routed.
    pub(crate) identities: HashMap<String, candidates::LocalIdentity>,
    /// Dirty candidates whose snapshot is pending explicit fold admission.
    pub(crate) pending_snapshots: HashSet<String>,
}

/// The main checkout (first `git worktree list` entry) reachable from any path
/// inside the repo. The fold advances the repo's target branch, so it operates
/// from the main checkout regardless of which worktree the caller is in.
///
/// The first entry is derived from the repo's common dir alone, so a local path
/// with a `.git` entry is answered from a memo keyed on that entry
/// ([`thegn_core::git_memo`]) instead of forking `git worktree list` on every
/// merge-queue membership test (THE-718). A path with no `.git` entry (a
/// subdirectory, a bare repo) cannot be fingerprinted and still asks git.
pub fn main_checkout(start: &Path) -> Option<PathBuf> {
    static MEMO: std::sync::Mutex<Option<thegn_core::git_memo::Memo<Option<PathBuf>>>> =
        std::sync::Mutex::new(None);
    thegn_core::git_memo::memoised_checked(
        &MEMO,
        512,
        start,
        thegn_core::git_memo::fingerprint(start),
        || {
            // off-loop: callers are merge-queue / CLI paths already off the loop.
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let outcome = thegn_core::git_run::git_run(
                start,
                &util::WORKTREE_LIST_Z,
                &thegn_core::git_run::GitPolicy::read(thegn_core::git_run::READ_DEADLINE),
                &cancel,
            );
            let porc = match outcome {
                thegn_core::git_run::GitOutcome::Ok(bytes) => {
                    String::from_utf8_lossy(&bytes).into_owned()
                }
                thegn_core::git_run::GitOutcome::EmptyOk => String::new(),
                thegn_core::git_run::GitOutcome::Spawn(_)
                | thegn_core::git_run::GitOutcome::Supervise(_)
                | thegn_core::git_run::GitOutcome::Timeout
                | thegn_core::git_run::GitOutcome::Cancelled
                | thegn_core::git_run::GitOutcome::OutputLimit(_) => return (None, false),
                thegn_core::git_run::GitOutcome::Exit { .. }
                | thegn_core::git_run::GitOutcome::EmptyRefused => return (None, true),
            };
            let Some(worktrees) = util::parse_worktree_branches(&porc) else {
                return (None, true);
            };
            (worktrees.first().map(|(path, _)| PathBuf::from(path)), true)
        },
    )
}

/// Why `root`'s effective merge-queue policy refuses queue work: a refused
/// (ambiguous) trusted overlay, or a repo-resolved `merge_queue.enabled = false`.
/// Used by every entry point, including the shared fold and queue-aware land
/// paths so a failed preliminary checkout lookup cannot fail open.
pub(crate) fn repo_queue_refusal(cfg: &thegn_core::config::Config, root: &Path) -> Option<String> {
    if let Some(refusal) = cfg.workspace_overlay_refusal(root) {
        return Some(format!("{}: {refusal}", root.display()));
    }
    (!cfg.repo_merge_queue(root).enabled).then(|| {
        format!(
            "Merge queue disabled for {} by its [project.*.merge_queue] block",
            root.display()
        )
    })
}

/// One-shot fold of the repo containing `any_path`: resolve the main checkout +
/// target branch, gather candidate branches, fold/gate/CAS-advance, and mirror
/// the outcome into the queue cache. The shared entry point for both the CLI
/// command and the in-app (off-loop) runner.
pub fn fold_active_repo(cfg: &thegn_core::config::Config, any_path: &Path) -> Result<FoldReport> {
    let repo_root = main_checkout(any_path).context("not inside a git repository")?;
    // THE-515 + repo enablement: refuse HERE, on the actual repository and its
    // effective policy, before any DB access or candidate discovery. The in-app
    // Integrate action is armed on the GLOBAL `enabled` flag and this fold lands
    // even with `auto_land` off, so a handler-level pre-check cannot be the only
    // gate (and must not fail open if checkout resolution transiently fails).
    if let Some(refusal) = repo_queue_refusal(cfg, &repo_root) {
        anyhow::bail!("{refusal}");
    }
    // Resolved here (off the loop — this runs inside spawn_fold's blocking task)
    // because the per-repo `[merge_queue]` layer needs the repo root.
    let mq = &cfg.repo_merge_queue(&repo_root);
    let db = Db::open()
        .context("merge queue database unavailable during preparation; integration held")?;
    let push_mode = mq.remote_mode == thegn_core::config::MergeRemoteMode::Push;
    if let Some(message) = crate::merge_ops::target_guard_for_mode(&db, &repo_root, push_mode)? {
        anyhow::bail!("{message}");
    }
    let target = resolve_target_checked(mq, &repo_root).map_err(anyhow::Error::msg)?;
    let override_gpg = cfg.repo_git(&repo_root).override_gpg;
    let mut cands = candidate_branches(mq, &repo_root, &target)?;
    // The in-app `integrate` action reaches this too, so the opt-in guard lives
    // here rather than in the CLI: one keypress must not be able to land a branch
    // nobody nominated. A DB that won't open means we cannot prove anything was
    // enqueued — fold nothing rather than fold everything.
    if mq.require_enqueue {
        let enqueued = enqueued_worktrees(&db, &target)
            .context("merge queue read failed during preparation; integration held")?;
        hold_unenqueued(&mut cands, &enqueued);
    }
    run_selected_fold(mq, &repo_root, &cands, override_gpg, false)
}

/// Hold back every candidate that was not explicitly enqueued, returning the
/// names withheld (in candidate order) so the caller can name them.
///
/// Pure over the membership set — the DB read is the caller's — because this is
/// the guard that decides whether someone's in-progress branch gets landed, and
/// a guard worth having is a guard worth unit-testing.
///
/// `enqueued` holds worktree PATHS, matching `merge_queue`'s key: a branch can be
/// renamed while its worktree stays put, and the queue row survives that.
pub fn hold_unenqueued(cands: &mut Candidates, enqueued: &HashSet<String>) -> Vec<String> {
    let mut held = Vec::new();
    cands.branches.retain(|b| {
        let queued = cands
            .worktrees
            .get(&b.name)
            .is_some_and(|wt| enqueued.contains(wt));
        if !queued {
            held.push(b.name.clone());
        }
        queued
    });
    held
}

/// The worktree paths currently sitting in this repo's queue awaiting a fold.
///
/// Only `queued` counts. A `landed` row is history, and a `deferred` /
/// `gate_failed` one is a branch that already had its turn and stopped — those
/// re-enter through `thegn merge retry`, which is the explicit "I fixed it, try
/// again" gesture, rather than by being silently retried forever.
pub fn enqueued_worktrees(db: &Db, target_branch: &str) -> Result<HashSet<String>> {
    Ok(db
        .list_merge_queue()?
        .into_iter()
        .filter(|r| r.status == "queued" && r.target_branch == target_branch)
        .map(|r| r.worktree)
        .collect())
}

/// Collect a repo's foldable worktree branches: every linked worktree (not the
/// main checkout, not the target branch itself). This discovery never snapshots.
/// Dirty worktrees are included for later admission when `snapshot_dirty`, else skipped.
///
/// NOTE: "eligible" here means only *foldable* — clean, and not already the
/// target. It carries no notion of whether the branch was meant to land. Callers
/// that fold rather than merely enumerate must pass the result through
/// [`hold_unenqueued`] when `require_enqueue` is on.
pub fn candidate_branches(
    cfg: &MergeQueueConfig,
    repo_root: &Path,
    target_branch: &str,
) -> Result<Candidates> {
    let (_, history) = CanonicalHistory::worktree_loc(repo_root)?;
    let listed_worktrees = util::worktree_branches(repo_root).context("git worktree list")?;
    let main = repo_root.to_string_lossy().to_string();
    let mut branches = Vec::new();
    let mut skipped_dirty = Vec::new();
    let mut worktrees = HashMap::new();
    let mut identities = HashMap::new();
    let mut pending_snapshots = HashSet::new();
    for (wt_path, branch) in listed_worktrees
        .into_iter()
        .filter_map(|(path, branch)| branch.map(|branch| (path, branch)))
    {
        if wt_path != main && branch != target_branch {
            let loc = GitLoc::Local(PathBuf::from(&wt_path));
            let dirty = CliGit
                .is_dirty(&loc)
                .context("candidate dirty-state lookup failed")?;
            if dirty && !cfg.snapshot_dirty {
                skipped_dirty.push(branch.clone());
                continue;
            }
            if dirty {
                pending_snapshots.insert(branch.clone());
            }
            let tip = if cfg.snapshot_dirty {
                let identity =
                    candidates::LocalIdentity::read(repo_root, Path::new(&wt_path), &branch)?;
                let tip = identity.tip.clone();
                identities.insert(branch.clone(), identity);
                tip
            } else {
                // Existing snapshot-disabled discovery stays a read-only
                // local tip lookup; it never needs snapshot-only authority.
                CliGit.rev_parse(&loc, "HEAD")?
            };
            worktrees.insert(branch.clone(), wt_path.clone());
            branches.push(Branch { name: branch, tip });
        }
    }
    history.revalidate()?;
    Ok(Candidates {
        branches,
        skipped_dirty,
        worktrees,
        identities,
        pending_snapshots,
    })
}

/// A stable per-repo directory for the reused gate build cache, keyed on the
/// verified Git common-directory identity. The key is a stable SHA-256 digest
/// rather than Rust's process/toolchain-dependent `DefaultHasher`, so linked
/// worktrees share one root and a toolchain upgrade cannot orphan the lock.
fn gate_base(repository_id_hex: &str) -> PathBuf {
    util::xdg_state_home()
        .join("thegn/gate")
        .join(format!("repo-{repository_id_hex}"))
}

pub(crate) fn gate_quarantines() -> Vec<(PathBuf, String)> {
    gate_runner::poisoned_gate_workspaces()
}

#[cfg(test)]
fn gate_base_for_repo(repo_root: &Path) -> PathBuf {
    let identity = thegn_core::repo::repository_id(repo_root)
        .expect("test repository must have a canonical Git common directory");
    gate_base(&identity.hex())
}

/// The queue stage in which an infrastructure error occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GatePhase {
    Preparation,
    Setup,
    Gate,
}

impl GatePhase {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Preparation => "preparation",
            Self::Setup => "setup",
            Self::Gate => "gate",
        }
    }
}

/// Stable machine-readable category for a gate infrastructure error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GateErrorClass {
    Timeout,
    Spawn,
    Killed,
    SetupFailed,
    Capture,
    Poisoned,
    Preparation,
    Signing,
    SourceMoved,
    Cancelled,
}

impl GateErrorClass {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Spawn => "spawn",
            Self::Killed => "killed",
            Self::SetupFailed => "setup_failed",
            Self::Capture => "capture",
            Self::Poisoned => "poisoned",
            Self::Preparation => "preparation",
            Self::Signing => "signing",
            Self::SourceMoved => "source_moved",
            Self::Cancelled => "cancelled",
        }
    }
}

/// What one gate invocation established. The distinction between `Failed` and
/// `Error` is load-bearing, not cosmetic: only `Failed` is a verdict about the
/// *branch*. An `Error` (missing binary, non-executable, killed, unprovisioned
/// worktree) says nothing about the code, so it must never reach the fixing
/// agent and must never be bisected — see [`thegn_core::gate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GateVerdict {
    /// The gate ran and went green (or no gate was configured).
    Passed,
    /// The gate ran and went red. `log` is the tail of its output.
    Failed { log: String },
    /// The gate could not run. `reason` is the short headline, `log` whatever
    /// output there was.
    Error {
        reason: String,
        log: String,
        phase: GatePhase,
        class: GateErrorClass,
    },
}

impl GateVerdict {
    /// Did the folded tip clear the gate?
    pub(crate) fn passed(&self) -> bool {
        matches!(self, GateVerdict::Passed)
    }
}

/// Gate the exact commit in a verified, exclusively owned local checkout.
/// Admission/setup/identity failures are infrastructure holds, never branch blame.
pub(crate) fn gate_tip(repo_root: &Path, oid: &str, cfg: &MergeQueueConfig) -> Result<GateVerdict> {
    if cfg.gate_command.is_empty() {
        return Ok(GateVerdict::Passed);
    }
    Ok(
        gate_runner::run(repo_root, oid, cfg).unwrap_or_else(|error| {
            let detail = format!("{error:#}")
                .chars()
                .filter(|c| diagnostic_char(*c))
                .collect::<String>();
            let log = tail(&detail, 4000);
            let reason = gate_error_headline(&detail);
            GateVerdict::Error {
                reason,
                log,
                phase: GatePhase::Preparation,
                class: GateErrorClass::Preparation,
            }
        }),
    )
}

/// A bounded single-line headline for a gate preparation error. `tail`'s
/// truncation marker carries its own newline, so flatten after bounding too.
fn gate_error_headline(detail: &str) -> String {
    tail(&detail.replace('\n', " | "), 1200).replace('\n', " ")
}

fn gate_refusal_reason(cfg: &MergeQueueConfig) -> String {
    if !cfg.gate_on {
        "merge gate is disabled (`gate_on = false`); landing requires a matching trusted attestation"
            .to_owned()
    } else {
        "no `[merge_queue] gate_command` configured; landing requires a matching trusted attestation"
            .to_owned()
    }
}

/// Keep the last `max` bytes of `s` on a char boundary (gate logs can be huge; the
/// tail — where the failure is — is what a fixing agent needs).
fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut cut = s.len() - max;
    while cut < s.len() && !s.is_char_boundary(cut) {
        cut += 1;
    }
    format!("…\n{}", &s[cut..])
}

/// On a red gate, re-fold growing prefixes of the landed branches; the first
/// prefix whose gate goes red names its last branch as the offender. Returns
/// `None` when it can't localize one (e.g. a flaky gate), in which case the
/// whole batch is held back.
///
/// Aborts on a [`GateVerdict::Error`]: an environment failure reproduces at
/// every prefix, so bisecting one would burn a full gate run per branch and
/// then blame whichever branch happened to be first. The error is returned so
/// the caller reports the environment, not a branch.
fn bisect_offender(
    repo_root: &Path,
    adapter: &PlumbingAdapter,
    base: &str,
    landed: &[Branch],
    cfg: &MergeQueueConfig,
    opts: &LandOpts,
    diagnosis: &mut DiagnosisState<'_>,
) -> Result<Option<String>> {
    let DiagnosisState {
        diagnostics,
        budget,
    } = diagnosis;
    if crate::fold_cancel::requested() {
        return Err(BisectAborted(cancelled_gate_verdict(GatePhase::Gate)).into());
    }
    // A red base says nothing about any candidate. Establish this before any
    // prefix can be blamed; retain its diagnostic alongside the union failure.
    let base_verdict = if let Some(verdict) = budget.base_verdicts.get(base).cloned() {
        verdict
    } else {
        if crate::fold_cancel::requested() {
            return Err(BisectAborted(cancelled_gate_verdict(GatePhase::Gate)).into());
        }
        let Some(()) = budget.take_gate(diagnostics) else {
            return Ok(None);
        };
        let verdict = diagnosed_gate(
            repo_root,
            base,
            cfg,
            "base",
            diagnostics,
            &adapter.history,
            Some(budget),
        );
        budget.remember_base_verdict(base, &verdict);
        verdict
    };
    match base_verdict {
        GateVerdict::Passed => {}
        GateVerdict::Failed { .. } => return Ok(None),
        verdict @ GateVerdict::Error { .. } => {
            if budget.deadline_reached() {
                budget.record_exhaustion(diagnostics);
                return Ok(None);
            }
            return Err(BisectAborted(verdict).into());
        }
    }
    let mut prefix: Vec<Branch> = Vec::new();
    for branch in landed {
        if crate::fold_cancel::requested() {
            return Err(BisectAborted(cancelled_gate_verdict(GatePhase::Preparation)).into());
        }
        if budget.exhausted() {
            budget.record_exhaustion(diagnostics);
            return Ok(None);
        }
        // Re-fold the exact candidate object tested in the union. A branch ref
        // may have moved during the union/base gate; re-reading it would test
        // different code and attribute that verdict to the original snapshot.
        prefix.push(branch.clone());
        let plan = fold::fold(adapter, base, prefix.clone(), &cfg.regenerate_paths, opts)
            .map_err(|error| aborted_bisect(error, diagnostics))?;
        if plan.advanced() {
            if crate::fold_cancel::requested() {
                return Err(BisectAborted(cancelled_gate_verdict(GatePhase::Gate)).into());
            }
            let Some(()) = budget.take_gate(diagnostics) else {
                return Ok(None);
            };
            let verdict = diagnosed_gate(
                repo_root,
                &plan.final_tip,
                cfg,
                &format!("prefix {}", prefix.len()),
                diagnostics,
                &adapter.history,
                Some(budget),
            );
            match verdict {
                GateVerdict::Passed => {}
                GateVerdict::Failed { .. } => return Ok(Some(branch.name.clone())),
                // Environmental: identical at every prefix, so stop rather than
                // blame this candidate for a missing binary.
                v @ GateVerdict::Error { .. } => {
                    if budget.deadline_reached() {
                        budget.record_exhaustion(diagnostics);
                        return Ok(None);
                    }
                    return Err(BisectAborted(v).into());
                }
            }
        }
    }
    Ok(None)
}

fn cancelled_gate_verdict(phase: GatePhase) -> GateVerdict {
    let reason = match phase {
        GatePhase::Preparation => "integration cancelled".to_string(),
        GatePhase::Setup => "gate_setup_command cancelled".to_string(),
        GatePhase::Gate => "gate_command cancelled".to_string(),
    };
    GateVerdict::Error {
        reason,
        log: String::new(),
        phase,
        class: GateErrorClass::Cancelled,
    }
}

struct DiagnosisState<'a> {
    diagnostics: &'a mut String,
    budget: &'a mut DiagnosisBudget,
}

struct DiagnosisBudget {
    gates_left: usize,
    deadline: Instant,
    base_verdicts: HashMap<String, GateVerdict>,
    exhausted_recorded: bool,
}

impl DiagnosisBudget {
    fn new(gates: usize, duration: Duration) -> Self {
        let now = Instant::now();
        // `diagnosis_timeout_secs` is user config: a huge value means
        // "effectively unbounded" and must not overflow `Instant` (a panic).
        let deadline = now
            .checked_add(duration)
            .or_else(|| now.checked_add(Duration::from_secs(100 * 365 * 24 * 60 * 60)))
            .unwrap_or(now);
        Self {
            gates_left: gates,
            deadline,
            base_verdicts: HashMap::new(),
            exhausted_recorded: false,
        }
    }

    fn exhausted(&self) -> bool {
        self.gates_left == 0 || Instant::now() >= self.deadline
    }

    fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    fn deadline_reached(&self) -> bool {
        self.remaining().is_zero()
    }

    fn take_gate(&mut self, diagnostics: &mut String) -> Option<()> {
        if self.exhausted() {
            self.record_exhaustion(diagnostics);
            return None;
        }
        self.gates_left -= 1;
        Some(())
    }

    fn remember_base_verdict(&mut self, base: &str, verdict: &GateVerdict) {
        if matches!(verdict, GateVerdict::Passed | GateVerdict::Failed { .. }) {
            self.base_verdicts.insert(base.to_owned(), verdict.clone());
        }
    }

    fn record_exhaustion(&mut self, diagnostics: &mut String) {
        if !self.exhausted_recorded {
            append_bounded_diagnostic(
                diagnostics,
                "[diagnosis] failure not localized within budget\n",
                32 * 1024,
                "\n[additional gate diagnostics omitted]\n",
            );
            self.exhausted_recorded = true;
        }
    }
}

fn aborted_bisect(error: anyhow::Error, diagnostics: &mut String) -> BisectAborted {
    let verdict = GateVerdict::Error {
        reason: "bisect prefix preparation unavailable".into(),
        log: tail(&format!("{error:#}"), 4000),
        phase: GatePhase::Preparation,
        class: GateErrorClass::Preparation,
    };
    record_gate(diagnostics, "prefix preparation", &verdict);
    BisectAborted(verdict)
}

fn diagnosed_gate(
    repo_root: &Path,
    tip: &str,
    cfg: &MergeQueueConfig,
    phase: &str,
    diagnostics: &mut String,
    history: &CanonicalHistory,
    budget: Option<&DiagnosisBudget>,
) -> GateVerdict {
    let bounded_cfg = budget.map_or_else(
        || cfg.clone(),
        |budget| MergeQueueConfig {
            gate_timeout_secs: diagnosis_timeout(cfg.gate_timeout_secs, budget.remaining()),
            gate_setup_timeout_secs: diagnosis_timeout(
                cfg.gate_setup_timeout_secs,
                budget.remaining(),
            ),
            ..cfg.clone()
        },
    );
    let verdict = history
        .checked(|| gate_tip(repo_root, tip, &bounded_cfg))
        .unwrap_or_else(|error| GateVerdict::Error {
            reason: "gate preparation unavailable".into(),
            log: tail(&format!("{error:#}"), 4000),
            phase: GatePhase::Preparation,
            class: GateErrorClass::Preparation,
        });
    record_gate(diagnostics, phase, &verdict);
    verdict
}

/// Bound a gate phase by the remaining diagnosis budget. A configured zero
/// means unbounded outside diagnosis, so the diagnosis budget supplies it.
fn diagnosis_timeout(configured_secs: u64, remaining: Duration) -> u64 {
    let remaining_secs = remaining
        .as_secs()
        .saturating_add(u64::from(remaining.subsec_nanos() > 0))
        .max(1);
    if configured_secs == 0 {
        remaining_secs
    } else {
        configured_secs.min(remaining_secs)
    }
}

/// A bisect that stopped because the gate could not run. Carries the verdict so
/// the caller can report the environment failure verbatim.
#[derive(Debug)]
pub(crate) struct BisectAborted(pub(crate) GateVerdict);

impl std::fmt::Display for BisectAborted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            GateVerdict::Error {
                reason,
                phase,
                class,
                ..
            } => {
                write!(f, "{}/{}: {reason}", phase.as_str(), class.as_str())
            }
            _ => write!(f, "gate could not run"),
        }
    }
}

impl std::error::Error for BisectAborted {}

/// Compose a [`FoldReport`] from a plan plus any gate offenders. `advanced` is
/// left false; callers set it after a successful CAS.
fn build_report(
    target_branch: &str,
    original: &str,
    plan: &FoldPlan,
    gate_offenders: &[String],
    gate: GateOutcome,
    cas_attempts: u32,
    diagnostics: &str,
) -> FoldReport {
    let mut deferred: Vec<DeferredReport> = plan
        .deferred
        .iter()
        .map(|d| DeferredReport {
            branch: d.branch.name.clone(),
            paths: d.paths.clone(),
            kind: d.kind,
            submodule_conflicts: d.submodule_conflicts.clone(),
            gate_failed: false,
            driver_refusal: deferral_refusal(d),
        })
        .collect();
    for off in gate_offenders {
        deferred.push(DeferredReport {
            branch: off.clone(),
            paths: Vec::new(),
            kind: ConflictKind::Textual,
            submodule_conflicts: Vec::new(),
            gate_failed: true,
            driver_refusal: None,
        });
    }
    let prepared: Vec<LandedReport> = plan
        .landed
        .iter()
        .map(|l| LandedReport {
            branch: l.branch.name.clone(),
            commit: l.commit.clone(),
        })
        .collect();
    let gated_sources = plan
        .landed
        .iter()
        .map(|landed| (landed.branch.name.clone(), landed.branch.tip.clone()))
        .collect();
    FoldReport {
        resyncs: Vec::new(),
        target_branch: target_branch.to_string(),
        original: original.to_string(),
        final_tip: plan.final_tip.clone(),
        advanced: false,
        landed: Vec::new(),
        gated_sources,
        prepared,
        unprepared: Vec::new(),
        deferred,
        gate,
        diagnostics: diagnostics.to_string(),
        bookkeeping_error: None,
        cas_attempts,
    }
}

/// The [`LandOpts`] for a fold: the configured land strategy + message template,
/// with `target` bound for `{target}` rendering. One place so every fold call
/// site lands identically.
fn land_opts<'a>(cfg: &'a MergeQueueConfig, target: &'a str) -> LandOpts<'a> {
    LandOpts {
        strategy: cfg.land_strategy,
        message_template: &cfg.land_message,
        target,
        stop_at_first_conflict: false,
    }
}

/// A no-op plan (nothing landed/deferred) at `tip` — for reports produced when a
/// fold aborts before any branch is processed (e.g. a signing failure).
fn empty_plan(tip: &str) -> FoldPlan {
    FoldPlan {
        original: tip.to_string(),
        final_tip: tip.to_string(),
        landed: Vec::new(),
        deferred: Vec::new(),
    }
}

fn cancelled_report(
    target: &str,
    original: &str,
    candidates: &[Branch],
    offenders: &[String],
    phase: GatePhase,
    attempts: u32,
    diagnostics: &str,
) -> FoldReport {
    let mut report = build_report(
        target,
        original,
        &empty_plan(original),
        offenders,
        GateOutcome::Errored {
            reason: "integration cancelled".into(),
            phase: Some(phase),
            class: Some(GateErrorClass::Cancelled),
        },
        attempts,
        diagnostics,
    );
    report.unprepared = candidates
        .iter()
        .map(|branch| branch.name.clone())
        .collect();
    report
}

struct PreparationFailure<'a> {
    reason: &'a str,
    label: &'a str,
}

fn history_failure_report(
    target: &str,
    original: &str,
    candidates: &[Branch],
    attempts: u32,
    error: anyhow::Error,
    earlier_diagnostics: &str,
    failure: PreparationFailure<'_>,
) -> FoldReport {
    let mut diagnostics = earlier_diagnostics.to_owned();
    let reason = failure.reason.to_string();
    record_gate(
        &mut diagnostics,
        failure.label,
        &GateVerdict::Error {
            reason: reason.clone(),
            log: tail(&format!("{error:#}"), 4000),
            phase: GatePhase::Preparation,
            class: GateErrorClass::Preparation,
        },
    );
    let mut report = build_report(
        target,
        original,
        &empty_plan(original),
        &[],
        GateOutcome::Errored {
            reason,
            phase: Some(GatePhase::Preparation),
            class: Some(GateErrorClass::Preparation),
        },
        attempts,
        &diagnostics,
    );
    report.unprepared = candidates
        .iter()
        .map(|branch| branch.name.clone())
        .collect();
    report
}

fn refusal_summary(paths: &[String], refusals: &BTreeMap<String, String>) -> Option<String> {
    let details: Vec<String> = paths
        .iter()
        .filter_map(|path| {
            refusals
                .get(path)
                .map(|name| format!("{path} (merge={name})"))
        })
        .collect();
    (!details.is_empty()).then(|| {
        format!(
            "custom merge driver not run by folds: {}; resolve by hand",
            details.join(", ")
        )
    })
}

fn deferral_refusal(deferred: &fold::Deferred) -> Option<String> {
    (deferred.kind == ConflictKind::UnsupportedMergeHistory).then(|| {
        "branch history is not a linear descendant of the target (merge commits or unrelated history); the rebase land strategy only replays linear history: land it with the merge or squash strategy, or linearize the branch"
            .to_string()
    })
}

fn attach_driver_refusals(report: &mut FoldReport, refusals: &Mutex<BTreeMap<String, String>>) {
    if let Ok(refusals) = refusals.lock() {
        for deferred in &mut report.deferred {
            deferred.driver_refusal = refusal_summary(&deferred.paths, &refusals)
                .or_else(|| deferred.driver_refusal.take());
        }
    }
}

/// Fold `candidates` onto the repo's target branch: merge clean branches in the
/// object DB, gate the union, and CAS-advance the target ref. Clean branches
/// land; conflicts and gate-offenders are deferred. No working tree is touched
/// except the throwaway gate worktree and — after a successful advance — a
/// guarded fast-forward of the repo's own main checkout (see
/// [`util::resync_ff_checkout`]) so `git status` there stays coherent.
#[cfg(test)]
pub fn run_fold(
    cfg: &MergeQueueConfig,
    repo_root: &Path,
    candidates: Vec<Branch>,
) -> Result<FoldReport> {
    run_fold_with_cas(cfg, repo_root, candidates, advance_with_source_fence)
}

fn advance_with_source_fence(
    loc: &GitLoc,
    target: &str,
    tip: &str,
    base: &str,
    sources: &[Branch],
) -> Result<bool> {
    let source_refs: Vec<(String, String)> = sources
        .iter()
        .map(|branch| (format!("refs/heads/{}", branch.name), branch.tip.clone()))
        .collect();
    match CliGit.update_ref_cas_with_sources(loc, target, tip, base, &source_refs)? {
        CasOutcome::Advanced => Ok(true),
        CasOutcome::Moved { .. } => Ok(false),
        CasOutcome::SourceMoved { name, actual } => {
            anyhow::bail!("source ref {name} moved to {actual} after gate; fold must be retried")
        }
        CasOutcome::SourceMissing { name } => {
            anyhow::bail!("source ref {name} disappeared after gate; fold must be retried")
        }
        CasOutcome::Missing => anyhow::bail!("target ref disappeared during fold"),
        CasOutcome::Other(message) => anyhow::bail!("fenced ref transaction failed: {message}"),
    }
}

/// The mutation seam is injectable only through this private function, so
/// exhaustion can be tested without racing or modifying a real target branch.
#[cfg(test)]
fn run_fold_with_cas(
    cfg: &MergeQueueConfig,
    repo_root: &Path,
    candidates: Vec<Branch>,
    advance: impl FnMut(&GitLoc, &str, &str, &str, &[Branch]) -> Result<bool>,
) -> Result<FoldReport> {
    let (loc, history) = CanonicalHistory::worktree_loc(repo_root)?;
    run_fold_admitted(cfg, repo_root, candidates, loc, history, advance, false)
}

fn run_fold_observed(
    cfg: &MergeQueueConfig,
    repo_root: &Path,
    candidates: Vec<Branch>,
    history: CanonicalHistory,
    stop_at_first_conflict: bool,
) -> Result<FoldReport> {
    anyhow::ensure!(
        history.worktree_path() == repo_root,
        "observed fold repository identity mismatch"
    );
    run_fold_admitted(
        cfg,
        repo_root,
        candidates,
        GitLoc::Local(repo_root.to_path_buf()),
        history,
        advance_with_source_fence,
        stop_at_first_conflict,
    )
}

fn run_fold_admitted(
    cfg: &MergeQueueConfig,
    repo_root: &Path,
    candidates: Vec<Branch>,
    loc: GitLoc,
    history: CanonicalHistory,
    mut advance: impl FnMut(&GitLoc, &str, &str, &str, &[Branch]) -> Result<bool>,
    stop_at_first_conflict: bool,
) -> Result<FoldReport> {
    history.revalidate()?;
    let target_branch = resolve_target_checked(cfg, repo_root).map_err(anyhow::Error::msg)?;
    let target_ref = format!("refs/heads/{target_branch}");
    let original = CliGit.rev_parse(&loc, &target_ref)?;
    let refused = match configured_merge_drivers(repo_root) {
        Ok(refused) => refused,
        Err(error) => {
            return Ok(history_failure_report(
                &target_branch,
                &original,
                &candidates,
                0,
                error,
                "",
                PreparationFailure {
                    reason: "merge driver configuration unreadable",
                    label: "merge driver configuration",
                },
            ));
        }
    };
    let adapter = PlumbingAdapter {
        history,
        loc: loc.clone(),
        repo_root: repo_root.to_path_buf(),
        regenerate_paths: cfg.regenerate_paths.clone(),
        strip_paths: cfg.strip_paths.clone(),
        regenerate_command: cfg.regenerate_command.clone(),
        gate_sandbox: cfg.gate_sandbox,
        sign: cfg.sign_commits,
        rerere: cfg.rerere,
        refused,
        refusals: Mutex::new(BTreeMap::new()),
    };
    let mut opts = land_opts(cfg, &target_branch);
    opts.stop_at_first_conflict = stop_at_first_conflict;

    let gate_on = cfg.gate_on && !cfg.gate_command.trim().is_empty();
    let mut excluded: HashSet<String> = HashSet::new();
    let mut gate_offenders: Vec<String> = Vec::new();
    let mut cas_attempts = 0u32;
    let mut diagnostics = String::new();
    let mut diagnosis_budget = DiagnosisBudget::new(
        cfg.diagnosis_max_gates,
        Duration::from_secs(cfg.diagnosis_timeout_secs),
    );

    loop {
        if crate::fold_cancel::requested() {
            return Ok(cancelled_report(
                &target_branch,
                &original,
                &candidates,
                &gate_offenders,
                GatePhase::Preparation,
                cas_attempts,
                &diagnostics,
            ));
        }
        if let Err(error) = adapter.history.revalidate() {
            return Ok(history_failure_report(
                &target_branch,
                &original,
                &candidates,
                cas_attempts,
                error,
                &diagnostics,
                PreparationFailure {
                    reason: "canonical Git history unavailable",
                    label: "history admission",
                },
            ));
        }
        // Re-read the tip each round so a CAS retry folds onto the moved branch.
        let base = CliGit.rev_parse(&loc, &target_ref)?;
        // Skip branches bisect held back, and ones already in the target
        // (an already-merged tip would otherwise produce a no-op merge commit).
        // An unknown ancestry probe aborts before any fold: it is neither "in"
        // nor "not in" the target.
        let mut to_fold: Vec<Branch> = Vec::new();
        for b in candidates.iter().filter(|b| !excluded.contains(&b.name)) {
            match util::git_is_ancestor(repo_root, &b.tip, &base) {
                Some(true) => {}
                Some(false) => to_fold.push(b.clone()),
                None => anyhow::bail!(
                    "ancestry of candidate branch {} (tip {}) is unknown; nothing folded",
                    b.name,
                    b.tip
                ),
            }
        }
        let attempted: Vec<String> = to_fold.iter().map(|branch| branch.name.clone()).collect();
        let plan = match fold::fold(&adapter, &base, to_fold, &cfg.regenerate_paths, &opts) {
            Ok(p) => p,
            // Any preparation failure (including signing) holds the requested
            // candidates without inventing prepared commits or branch blame.
            Err(e) => {
                let reason = "fold preparation unavailable".to_string();
                record_gate(
                    &mut diagnostics,
                    "fold preparation",
                    &GateVerdict::Error {
                        reason: reason.clone(),
                        log: tail(&format!("{e:#}"), 4000),
                        phase: GatePhase::Preparation,
                        class: GateErrorClass::Preparation,
                    },
                );
                let empty = empty_plan(&original);
                let mut report = build_report(
                    &target_branch,
                    &original,
                    &empty,
                    &gate_offenders,
                    GateOutcome::Errored {
                        reason,
                        phase: Some(GatePhase::Preparation),
                        class: Some(GateErrorClass::Preparation),
                    },
                    cas_attempts,
                    &diagnostics,
                );
                report.unprepared = attempted;
                return Ok(report);
            }
        };

        if crate::fold_cancel::requested() {
            return Ok(cancelled_report(
                &target_branch,
                &original,
                &candidates,
                &gate_offenders,
                GatePhase::Preparation,
                cas_attempts,
                &diagnostics,
            ));
        }

        if let Err(error) = adapter.history.revalidate() {
            return Ok(history_failure_report(
                &target_branch,
                &original,
                &candidates,
                cas_attempts,
                error,
                &diagnostics,
                PreparationFailure {
                    reason: "canonical Git history unavailable",
                    label: "history admission",
                },
            ));
        }

        if !plan.advanced() {
            // Nothing merged clean. If bisect held branches back, the gate is the
            // reason nothing advanced; otherwise everything just conflicted.
            let gate = if gate_offenders.is_empty() {
                GateOutcome::Skipped
            } else {
                GateOutcome::Failed { offender: None }
            };
            let mut report = build_report(
                &target_branch,
                &original,
                &plan,
                &gate_offenders,
                gate,
                cas_attempts,
                &diagnostics,
            );
            attach_driver_refusals(&mut report, &adapter.refusals);
            return Ok(report);
        }

        // Test-gate the union before blessing it.
        let gate = if gate_on {
            if crate::fold_cancel::requested() {
                return Ok(cancelled_report(
                    &target_branch,
                    &original,
                    &candidates,
                    &gate_offenders,
                    GatePhase::Gate,
                    cas_attempts,
                    &diagnostics,
                ));
            }
            let verdict = diagnosed_gate(
                repo_root,
                &plan.final_tip,
                cfg,
                "union",
                &mut diagnostics,
                &adapter.history,
                None,
            );
            record_gate_sources(&mut diagnostics, &base, &plan);
            // The gate could not run: report the environment and hold everything
            // back. Never bisect — the failure is identical at every prefix.
            if let GateVerdict::Error {
                reason,
                phase,
                class,
                ..
            } = &verdict
            {
                if *class == GateErrorClass::Cancelled {
                    return Ok(cancelled_report(
                        &target_branch,
                        &original,
                        &candidates,
                        &gate_offenders,
                        *phase,
                        cas_attempts,
                        &diagnostics,
                    ));
                }
                let mut report = build_report(
                    &target_branch,
                    &original,
                    &plan,
                    &gate_offenders,
                    GateOutcome::Errored {
                        reason: reason.clone(),
                        phase: Some(*phase),
                        class: Some(*class),
                    },
                    cas_attempts,
                    &diagnostics,
                );
                attach_driver_refusals(&mut report, &adapter.refusals);
                return Ok(report);
            }
            if verdict.passed() {
                GateOutcome::Passed
            } else if cfg.bisect_on_red {
                let landed: Vec<Branch> = plan
                    .landed
                    .iter()
                    .map(|landed| landed.branch.clone())
                    .collect();
                let bisected = match bisect_offender(
                    repo_root,
                    &adapter,
                    &base,
                    &landed,
                    cfg,
                    &opts,
                    &mut DiagnosisState {
                        diagnostics: &mut diagnostics,
                        budget: &mut diagnosis_budget,
                    },
                ) {
                    Ok(o) => o,
                    // The gate stopped being runnable mid-bisect: report the
                    // environment rather than blaming whichever branch was next.
                    Err(e) => {
                        let (reason, phase, class) = match e.downcast_ref::<BisectAborted>() {
                            Some(b) => {
                                let GateVerdict::Error {
                                    reason,
                                    phase,
                                    class,
                                    ..
                                } = &b.0
                                else {
                                    return Err(e);
                                };
                                (reason.clone(), Some(*phase), Some(*class))
                            }
                            None => return Err(e),
                        };
                        if class == Some(GateErrorClass::Cancelled) {
                            return Ok(cancelled_report(
                                &target_branch,
                                &original,
                                &candidates,
                                &gate_offenders,
                                phase.unwrap_or(GatePhase::Gate),
                                cas_attempts,
                                &diagnostics,
                            ));
                        }
                        let mut report = build_report(
                            &target_branch,
                            &original,
                            &plan,
                            &gate_offenders,
                            GateOutcome::Errored {
                                reason,
                                phase,
                                class,
                            },
                            cas_attempts,
                            &diagnostics,
                        );
                        attach_driver_refusals(&mut report, &adapter.refusals);
                        return Ok(report);
                    }
                };
                if let Some(off) = bisected {
                    excluded.insert(off.clone());
                    gate_offenders.push(off);
                    continue; // re-fold without the offender
                }
                let mut report = build_report(
                    &target_branch,
                    &original,
                    &plan,
                    &gate_offenders,
                    GateOutcome::Failed { offender: None },
                    cas_attempts,
                    &diagnostics,
                );
                attach_driver_refusals(&mut report, &adapter.refusals);
                return Ok(report);
            } else {
                let mut report = build_report(
                    &target_branch,
                    &original,
                    &plan,
                    &gate_offenders,
                    GateOutcome::Failed { offender: None },
                    cas_attempts,
                    &diagnostics,
                );
                attach_driver_refusals(&mut report, &adapter.refusals);
                return Ok(report);
            }
        } else {
            let reason = gate_refusal_reason(cfg);
            let mut report = build_report(
                &target_branch,
                &original,
                &plan,
                &gate_offenders,
                GateOutcome::Errored {
                    reason,
                    phase: Some(GatePhase::Gate),
                    class: Some(GateErrorClass::SetupFailed),
                },
                cas_attempts,
                &diagnostics,
            );
            attach_driver_refusals(&mut report, &adapter.refusals);
            return Ok(report);
        };

        if crate::fold_cancel::requested() {
            return Ok(cancelled_report(
                &target_branch,
                &original,
                &candidates,
                &gate_offenders,
                if gate_on {
                    GatePhase::Gate
                } else {
                    GatePhase::Preparation
                },
                cas_attempts,
                &diagnostics,
            ));
        }

        // Green (or no gate) → atomically advance the target ref.
        if let Err(error) = adapter.history.revalidate() {
            return Ok(history_failure_report(
                &target_branch,
                &original,
                &candidates,
                cas_attempts,
                error,
                &diagnostics,
                PreparationFailure {
                    reason: "canonical Git history unavailable",
                    label: "history admission",
                },
            ));
        }
        cas_attempts += 1;
        let landed_sources: Vec<Branch> = plan
            .landed
            .iter()
            .map(|landed| landed.branch.clone())
            .collect();
        let advanced = match advance(&loc, &target_ref, &plan.final_tip, &base, &landed_sources) {
            Ok(advanced) => advanced,
            Err(error) => {
                let reason = "target CAS operation failed".to_string();
                record_gate(
                    &mut diagnostics,
                    "target CAS",
                    &GateVerdict::Error {
                        reason: reason.clone(),
                        log: tail(&format!("{error:#}"), 4000),
                        phase: GatePhase::Preparation,
                        class: GateErrorClass::Preparation,
                    },
                );
                let mut report = build_report(
                    &target_branch,
                    &original,
                    &plan,
                    &gate_offenders,
                    GateOutcome::Errored {
                        reason,
                        phase: Some(GatePhase::Preparation),
                        class: Some(GateErrorClass::Preparation),
                    },
                    cas_attempts,
                    &diagnostics,
                );
                attach_driver_refusals(&mut report, &adapter.refusals);
                return Ok(report);
            }
        };
        if advanced {
            // The fold moved the ref via pure plumbing, so the repo's MAIN
            // checkout (which is *on* this branch) now has a `HEAD` resolving to
            // the new tip while its index+tree still hold `base` — `git status`
            // there shows the folded files as pending, and a read-only sandbox
            // mount of it can't self-heal. Fast-forward it host-side (a safe
            // no-op when the checkout has real uncommitted work; see the guards).
            let resyncs =
                util::resync_branch_checkouts(repo_root, &target_branch, &base, &plan.final_tip);
            for r in &resyncs {
                match &r.outcome {
                    util::ResyncOutcome::Healed => thegn_core::msg::info(&format!(
                        "merge queue: synced {} to {}",
                        r.path.display(),
                        &plan.final_tip[..plan.final_tip.len().min(9)]
                    )),
                    // NOT silent any more — the caller renders these on stdout.
                    util::ResyncOutcome::Skipped(why) => tracing::debug!(
                        target: "thegn::integrate",
                        why,
                        path = %r.path.display(),
                        "left checkout working tree as-is"
                    ),
                    util::ResyncOutcome::Failed => tracing::warn!(
                        target: "thegn::integrate",
                        path = %r.path.display(),
                        "could not fast-forward the checkout"
                    ),
                }
            }
            let mut report = build_report(
                &target_branch,
                &original,
                &plan,
                &gate_offenders,
                gate,
                cas_attempts,
                &diagnostics,
            );
            attach_driver_refusals(&mut report, &adapter.refusals);
            report.advanced = true;
            tracing::info!(
                target: "thegn::integrate",
                sources = ?report.gated_sources,
                "fold advanced with captured source tips"
            );
            report.landed = std::mem::take(&mut report.prepared);
            report.resyncs = resyncs;
            return Ok(report);
        }
        if cas_attempts >= 5 {
            let mut report = build_report(
                &target_branch,
                &original,
                &plan,
                &gate_offenders,
                GateOutcome::Errored {
                    reason: format!(
                        "{target_branch} kept moving under the fold; CAS retry budget exhausted"
                    ),
                    phase: None,
                    class: None,
                },
                cas_attempts,
                &diagnostics,
            );
            attach_driver_refusals(&mut report, &adapter.refusals);
            return Ok(report);
        }
        // Lost the race — loop, re-read, re-fold.
    }
}

/// Print a warning for every checkout of `branch` the fold could NOT
/// fast-forward, with the exact command that syncs it.
///
/// The ref moved under those working trees, so `git status` there now shows the
/// whole fold as pending deletions — which reads as a catastrophic accidental
/// deletion, and which `git commit` would turn into a revert of the merge that
/// just landed. Deriving the recovery is the hard part, so we spell it out
/// rather than leaving the user to work it out from a wall of `D ` lines.
///
/// Goes to stdout, deliberately: this used to be a `tracing::warn!` that was
/// invisible without `THEGN_LOG`, and a `Skipped` outcome was dropped entirely.
pub(crate) fn report_resyncs(branch: &str, resyncs: &[util::CheckoutResync]) {
    for r in resyncs {
        let why = match &r.outcome {
            // Healed is the happy path and needs no warning.
            util::ResyncOutcome::Healed => continue,
            util::ResyncOutcome::Skipped(why) => *why,
            util::ResyncOutcome::Failed => "the fast-forward could not be applied",
        };
        outln!(
            "! {} is on {branch} and was NOT resynced ({why}).",
            r.path.display()
        );
        outln!("  Its working tree still holds the pre-fold content, so `git status`");
        outln!("  there mixes this fold in with your own changes — don't commit it");
        outln!("  blindly. Reconcile your changes, then sync it with:");
        outln!("    {}", r.manual_fix());
    }
}

/// What the driver's single-branch land attempt decided.
#[derive(Debug, Clone)]
pub(crate) enum AttemptOutcome {
    /// Merged clean, gated green, and CAS-advanced the target. `commit` is the
    /// fold tip now at the target ref. `resyncs` reports what happened to each
    /// live checkout of the target branch (see `util::resync_branch_checkouts`).
    Landed {
        commit: String,
        old_oid: String,
        resyncs: Vec<util::CheckoutResync>,
    },
    /// Merged clean and gated green, but `auto_land` is off — held for a manual
    /// land. `tip` is the (unreferenced) fold commit in the object DB.
    Ready { tip: String },
    /// A textual (or unresolved regenerable) conflict against the current target.
    Conflict {
        /// Target base commit OID against which this fold was planned.
        base: String,
        paths: Vec<String>,
        submodule_conflicts: Vec<thegn_core::submodule::SubmoduleConflict>,
        driver_refusal: Option<String>,
    },
    /// Merged clean but the gate went red. `log` is the tail of the gate output.
    /// A verdict about the *branch* — this is the one a fixing agent can act on.
    GateFailed {
        /// Target base commit OID against which the red gate's fold was made.
        base: String,
        log: String,
    },
    /// Merged clean, but the gate could not RUN (missing binary, unprovisioned
    /// gate worktree, killed). A fact about the *environment*, so the branch is
    /// not blamed and the fixing agent is never dispatched — it cannot help.
    GateError {
        reason: String,
        log: String,
        phase: GatePhase,
        class: GateErrorClass,
    },
    /// The branch tip is already an ancestor of the target — nothing to do.
    UpToDate { commit: String },
    /// The branch lives on another host and its tip could not be fetched into
    /// the target store (host unreachable / bundle or fetch failed). `detail`
    /// is the reason. Held (deferred) rather than dropped, so a transient
    /// network blip is retryable on the next drain.
    Unreachable { detail: String },
}

/// Attempt to land a *single* branch onto the repo's current target tip, the way
/// the queue driver drains one at a time. Mirrors [`run_fold_admitted`]'s fold→gate→CAS
/// path (re-reading the tip and re-folding on a lost CAS race), but for one branch
/// and with a richer per-outcome result the driver can route to an agent. Never
/// touches a working tree except the throwaway gate worktree and — on a successful
/// advance — the guarded main-checkout fast-forward.
pub(crate) fn attempt_land(
    cfg: &MergeQueueConfig,
    repo_root: &Path,
    branch_name: &str,
    branch_loc: &GitLoc,
) -> Result<AttemptOutcome> {
    attempt_land_admitted(cfg, repo_root, branch_name, branch_loc, None, None).or_else(|error| {
        Ok(AttemptOutcome::GateError {
            reason: "merge preparation or canonical history unavailable".into(),
            log: tail(&format!("{error:#}"), 4000),
            phase: GatePhase::Preparation,
            class: GateErrorClass::Preparation,
        })
    })
}

/// Like [`attempt_land`], but only lands when the branch tip still equals `expected_tip`,
/// the commit the queue verified.
pub(crate) fn attempt_land_pinned(
    cfg: &MergeQueueConfig,
    repo_root: &Path,
    branch_name: &str,
    branch_loc: &GitLoc,
    expected_tip: &str,
) -> Result<AttemptOutcome> {
    attempt_land_admitted(
        cfg,
        repo_root,
        branch_name,
        branch_loc,
        Some(expected_tip),
        None,
    )
    .or_else(|error| {
        Ok(AttemptOutcome::GateError {
            reason: "merge preparation or canonical history unavailable".into(),
            log: tail(&format!("{error:#}"), 4000),
            phase: GatePhase::Preparation,
            class: GateErrorClass::Preparation,
        })
    })
}

/// Like `attempt_land_pinned`, but only skips the gate while the target is
/// still the trusted base and the fold remains a fast-forward of the attested
/// branch tree.
pub(crate) fn attempt_land_trusted(
    cfg: &MergeQueueConfig,
    repo_root: &Path,
    branch_name: &str,
    branch_loc: &GitLoc,
    expected_tip: &str,
    trusted_base: &str,
) -> Result<AttemptOutcome> {
    attempt_land_admitted(
        cfg,
        repo_root,
        branch_name,
        branch_loc,
        Some(expected_tip),
        Some(trusted_base),
    )
    .or_else(|error| {
        Ok(AttemptOutcome::GateError {
            reason: "merge preparation or canonical history unavailable".into(),
            log: tail(&format!("{error:#}"), 4000),
            phase: GatePhase::Preparation,
            class: GateErrorClass::Preparation,
        })
    })
}

fn attempt_land_admitted(
    cfg: &MergeQueueConfig,
    repo_root: &Path,
    branch_name: &str,
    branch_loc: &GitLoc,
    expected_tip: Option<&str>,
    trusted_base: Option<&str>,
) -> Result<AttemptOutcome> {
    let (loc, history) = CanonicalHistory::worktree_loc(repo_root)?;
    // A target-store observation is not proof about a remote/provider source.
    let source_history = history.local_child(branch_loc)?;
    let target_branch = resolve_target_checked(cfg, repo_root).map_err(anyhow::Error::msg)?;
    let target_ref = format!("refs/heads/{target_branch}");
    // Cross-host: if the branch's worktree lives on another machine, fetch its
    // tip into the target store first and fold that synthetic ref — a bare
    // `refs/heads/<branch>` only exists in the branch host's own object store.
    // A same-store branch just yields `refs/heads/<branch>` (no I/O).
    let ingested = match crate::merge_remote::ingest_tip(&loc, branch_name, branch_loc) {
        Ok(r) => r,
        Err(e) => {
            if crate::fold_cancel::requested() {
                return Ok(AttemptOutcome::GateError {
                    reason: "integration cancelled".into(),
                    log: String::new(),
                    phase: GatePhase::Preparation,
                    class: GateErrorClass::Cancelled,
                });
            }
            return Ok(AttemptOutcome::Unreachable {
                detail: format!("{e:#}"),
            });
        }
    };
    let branch_ref = ingested.ref_name.clone();
    let refused = match configured_merge_drivers(repo_root) {
        Ok(refused) => refused,
        Err(error) => {
            return Ok(AttemptOutcome::GateError {
                reason: format!("merge driver configuration unreadable: {error:#}"),
                log: String::new(),
                phase: GatePhase::Preparation,
                class: GateErrorClass::Preparation,
            });
        }
    };
    let adapter = PlumbingAdapter {
        history,
        loc: loc.clone(),
        repo_root: repo_root.to_path_buf(),
        regenerate_paths: cfg.regenerate_paths.clone(),
        strip_paths: cfg.strip_paths.clone(),
        regenerate_command: cfg.regenerate_command.clone(),
        gate_sandbox: cfg.gate_sandbox,
        sign: cfg.sign_commits,
        rerere: cfg.rerere,
        refused,
        refusals: Mutex::new(BTreeMap::new()),
    };
    let opts = land_opts(cfg, &target_branch);
    let gate_on = cfg.gate_on && !cfg.gate_command.trim().is_empty();
    let mut cas_attempts = 0u32;
    loop {
        if crate::fold_cancel::requested() {
            return Ok(AttemptOutcome::GateError {
                reason: "integration cancelled".into(),
                log: String::new(),
                phase: GatePhase::Preparation,
                class: GateErrorClass::Cancelled,
            });
        }
        adapter.history.revalidate()?;
        source_history.revalidate()?;
        let base = CliGit.rev_parse(&loc, &target_ref)?;
        let branch_tip = CliGit.rev_parse(&loc, &branch_ref)?;
        if let Some(expected) = expected_tip
            && !branch_tip.eq_ignore_ascii_case(expected)
        {
            return Ok(AttemptOutcome::GateError {
                reason: "branch moved after the queue verified it; re-enqueue it with `thegn merge add` so the queue verifies the new commits".into(),
                log: format!("expected {expected}, found {branch_tip}"),
                phase: GatePhase::Preparation,
                class: GateErrorClass::SourceMoved,
            });
        }
        if let Some(ingested_oid) = &ingested.oid
            && branch_tip != *ingested_oid
        {
            return Ok(AttemptOutcome::GateError {
                reason: "ingested source ref changed in the target store; retry".into(),
                log: format!("ingested ref {branch_ref} moved to {branch_tip}"),
                phase: GatePhase::Gate,
                class: GateErrorClass::SourceMoved,
            });
        }
        let already_landed =
            util::git_is_ancestor(repo_root, &branch_tip, &base).with_context(|| {
                format!(
                    "ancestry of branch {branch_name} (tip {branch_tip}) is unknown; nothing folded"
                )
            })?;
        if already_landed {
            adapter.history.revalidate()?;
            source_history.revalidate()?;
            return Ok(AttemptOutcome::UpToDate {
                commit: derive_landed_commit(repo_root, &branch_tip, &base)?,
            });
        }
        let branch = Branch {
            name: branch_name.to_string(),
            tip: branch_tip.clone(),
        };
        adapter.history.revalidate()?;
        source_history.revalidate()?;
        let plan = match fold::fold(&adapter, &base, vec![branch], &cfg.regenerate_paths, &opts) {
            Ok(p) => p,
            // Signing failure ⇒ infrastructure error: stop with a reason, keep
            // the branch's status, never dispatch the fixing agent (GateError's
            // routing does exactly this).
            Err(e) => {
                let sf = e.downcast::<SigningFailed>()?;
                return Ok(AttemptOutcome::GateError {
                    reason: sf.to_string(),
                    log: String::new(),
                    phase: GatePhase::Preparation,
                    class: GateErrorClass::Signing,
                });
            }
        };
        if crate::fold_cancel::requested() {
            return Ok(AttemptOutcome::GateError {
                reason: "integration cancelled".into(),
                log: String::new(),
                phase: GatePhase::Preparation,
                class: GateErrorClass::Cancelled,
            });
        }
        adapter.history.revalidate()?;
        source_history.revalidate()?;
        if !plan.advanced() {
            // One branch that didn't advance the tip ⇒ it was deferred (conflict).
            let deferred = plan.deferred.first();
            let paths = deferred.map(|d| d.paths.clone()).unwrap_or_default();
            let submodule_conflicts = deferred
                .map(|d| d.submodule_conflicts.clone())
                .unwrap_or_default();
            let driver_refusal = adapter
                .refusals
                .lock()
                .ok()
                .and_then(|refusals| refusal_summary(&paths, &refusals))
                .or_else(|| deferred.and_then(deferral_refusal));
            return Ok(AttemptOutcome::Conflict {
                base,
                paths,
                submodule_conflicts,
                driver_refusal,
            });
        }
        let folded_tip = plan.final_tip.clone();
        let skip_gate =
            skip_gate_if_tree_unchanged(repo_root, &base, &folded_tip, &branch_tip, trusted_base)?;
        if !gate_on && !skip_gate {
            return Ok(AttemptOutcome::GateError {
                reason: gate_refusal_reason(cfg),
                log: String::new(),
                phase: GatePhase::Gate,
                class: GateErrorClass::SetupFailed,
            });
        }
        if gate_on && !skip_gate {
            if crate::fold_cancel::requested() {
                return Ok(AttemptOutcome::GateError {
                    reason: "integration cancelled".into(),
                    log: String::new(),
                    phase: GatePhase::Gate,
                    class: GateErrorClass::Cancelled,
                });
            }
            let verdict = adapter
                .history
                .checked(|| gate_tip(repo_root, &folded_tip, cfg))?;
            source_history.revalidate()?;
            match verdict {
                GateVerdict::Passed => {}
                GateVerdict::Failed { log } => {
                    return Ok(AttemptOutcome::GateFailed {
                        base: base.clone(),
                        log,
                    });
                }
                GateVerdict::Error {
                    reason,
                    log,
                    phase,
                    class,
                } => {
                    return Ok(AttemptOutcome::GateError {
                        reason,
                        log,
                        phase,
                        class,
                    });
                }
            }
        }
        if crate::fold_cancel::requested() {
            return Ok(AttemptOutcome::GateError {
                reason: "integration cancelled".into(),
                log: String::new(),
                phase: if gate_on && !skip_gate {
                    GatePhase::Gate
                } else {
                    GatePhase::Preparation
                },
                class: GateErrorClass::Cancelled,
            });
        }
        adapter.history.revalidate()?;
        source_history.revalidate()?;
        if !cfg.auto_land {
            return Ok(AttemptOutcome::Ready { tip: folded_tip });
        }
        cas_attempts += 1;
        adapter.history.revalidate()?;
        source_history.revalidate()?;
        let source_refs = [(branch_ref.clone(), branch_tip.clone())];
        if let Some(ingested_oid) = &ingested.oid {
            match crate::merge_remote::verify_source_unchanged(
                branch_loc,
                branch_name,
                ingested_oid,
            ) {
                crate::merge_remote::SourceCheck::Unchanged => {}
                crate::merge_remote::SourceCheck::Moved { actual } => {
                    return Ok(AttemptOutcome::GateError {
                        reason: "source moved on its host after the gate; retry".into(),
                        log: format!("source refs/heads/{branch_name} moved to {actual}"),
                        phase: GatePhase::Gate,
                        class: GateErrorClass::SourceMoved,
                    });
                }
                crate::merge_remote::SourceCheck::Unreachable(detail) => {
                    return Ok(AttemptOutcome::Unreachable { detail });
                }
            }
        }
        match CliGit.update_ref_cas_with_sources(
            &loc,
            &target_ref,
            &folded_tip,
            &base,
            &source_refs,
        )? {
            CasOutcome::Advanced => {
                // Every live checkout of the target, not just the main one — and the
                // outcomes ride out on the result so the caller can report the ones
                // left stale. Dropping `Skipped` here is what made the desync silent.
                let resyncs =
                    util::resync_branch_checkouts(repo_root, &target_branch, &base, &folded_tip);
                return Ok(AttemptOutcome::Landed {
                    commit: folded_tip,
                    old_oid: base,
                    resyncs,
                });
            }
            CasOutcome::Moved { .. } => {}
            CasOutcome::SourceMoved { name, actual } => {
                return Ok(AttemptOutcome::GateError {
                    reason: "source moved after gate; retry".into(),
                    log: format!("source ref {name} moved to {actual}"),
                    phase: GatePhase::Gate,
                    class: GateErrorClass::SourceMoved,
                });
            }
            CasOutcome::SourceMissing { name } => {
                return Ok(AttemptOutcome::GateError {
                    reason: "source moved after gate; retry".into(),
                    log: format!("source ref {name} disappeared"),
                    phase: GatePhase::Gate,
                    class: GateErrorClass::SourceMoved,
                });
            }
            CasOutcome::Missing => anyhow::bail!("target ref disappeared during fold"),
            CasOutcome::Other(message) => anyhow::bail!("fenced ref transaction failed: {message}"),
        }
        if cas_attempts >= 5 {
            anyhow::bail!("merge queue: {target_branch} kept moving under the fold");
        }
        // Lost the CAS race — loop, re-read, re-fold onto the moved tip.
    }
}

/// The opt-in guard. Kept apart from the git-fixture tests below because it is
/// pure: the whole point of `hold_unenqueued` taking a set is that the rule that
/// decides whether someone's branch gets landed is testable without a repo.
#[cfg(test)]
mod enqueue_guard_tests {
    use super::*;

    pub(super) fn cands(pairs: &[(&str, &str)]) -> Candidates {
        Candidates {
            branches: pairs
                .iter()
                .map(|(b, _)| Branch {
                    name: (*b).to_string(),
                    tip: format!("{b}-tip"),
                })
                .collect(),
            skipped_dirty: Vec::new(),
            identities: HashMap::new(),
            pending_snapshots: HashSet::new(),
            worktrees: pairs
                .iter()
                .map(|(b, w)| ((*b).to_string(), (*w).to_string()))
                .collect(),
        }
    }

    #[test]
    fn only_enqueued_branches_survive() {
        let mut c = cands(&[("feat/a", "/wt/a"), ("feat/b", "/wt/b")]);
        let held = hold_unenqueued(&mut c, &HashSet::from(["/wt/a".to_string()]));
        assert_eq!(
            c.branches.iter().map(|b| &b.name).collect::<Vec<_>>(),
            ["feat/a"]
        );
        assert_eq!(held, ["feat/b"]);
    }

    /// The regression this whole guard exists for: an empty queue must fold
    /// NOTHING. The old behavior folded every clean worktree branch in the repo,
    /// so a branch nobody nominated was landed and (with `on_landed = "remove"`)
    /// its worktree deleted.
    #[test]
    fn an_empty_queue_folds_nothing() {
        let mut c = cands(&[("wip/mine", "/wt/mine"), ("wip/yours", "/wt/yours")]);
        let held = hold_unenqueued(&mut c, &HashSet::new());
        assert!(c.branches.is_empty(), "an empty queue must fold nothing");
        assert_eq!(held.len(), 2, "and must name what it held back");
    }

    /// Membership is keyed by worktree path, not branch name — a rename must not
    /// silently drop a branch out of the queue it is sitting in.
    #[test]
    fn membership_follows_the_worktree_not_the_branch_name() {
        let mut c = cands(&[("renamed/later", "/wt/a")]);
        let held = hold_unenqueued(&mut c, &HashSet::from(["/wt/a".to_string()]));
        assert_eq!(c.branches.len(), 1);
        assert!(held.is_empty());
    }

    /// A candidate with no worktree mapping cannot be proven enqueued, so it is
    /// held rather than folded: unknown provenance fails closed.
    #[test]
    fn a_candidate_without_a_worktree_is_held() {
        let mut c = cands(&[("feat/a", "/wt/a")]);
        c.branches.push(Branch {
            name: "orphan".into(),
            tip: "orphan-tip".into(),
        });
        let held = hold_unenqueued(&mut c, &HashSet::from(["/wt/a".to_string()]));
        assert_eq!(held, ["orphan"]);
        assert_eq!(c.branches.len(), 1);
    }

    #[test]
    fn holding_preserves_candidate_order() {
        let mut c = cands(&[("a", "/1"), ("b", "/2"), ("c", "/3"), ("d", "/4")]);
        let held = hold_unenqueued(&mut c, &HashSet::from(["/1".to_string(), "/3".to_string()]));
        assert_eq!(
            c.branches.iter().map(|b| &b.name).collect::<Vec<_>>(),
            ["a", "c"]
        );
        assert_eq!(held, ["b", "d"]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use thegn_core::store::WorkspaceStore;

    #[test]
    fn host_gate_result_label_is_untrusted_and_sealed_gate_is_not() {
        assert_eq!(
            gate_result_label(thegn_core::config::GateSandbox::Off),
            Some("untrusted: ran on host, not isolated")
        );
        assert_eq!(
            gate_result_label(thegn_core::config::GateSandbox::Sealed),
            None
        );
    }

    #[test]
    fn parse_merge_config_collects_driver_names_and_default() {
        let parsed = parse_merge_config(
            b"merge.foo.driver\ncommand\0merge.dotted.name.driver\nother\0merge.metadata-only.name\nMetadata only\0merge.default\nfallback\0",
        )
        .unwrap();
        assert_eq!(
            parsed.names,
            HashSet::from(["foo".into(), "dotted.name".into(), "metadata-only".into()])
        );
        // `fallback` names no configured driver, so Git falls back to its
        // built-in merge and there is nothing to refuse.
        assert_eq!(parsed.default, None);
        let custom =
            parse_merge_config(b"merge.default\nfoo\0merge.foo.driver\ncommand\0").unwrap();
        assert_eq!(custom.default.as_deref(), Some("foo"));
        let builtin = parse_merge_config(b"merge.default\ntext\0").unwrap();
        assert!(builtin.is_empty(), "{builtin:?}");
        assert!(builtin.overrides().is_empty());
        assert!(parse_merge_config(b"").unwrap().is_empty());
        assert!(parse_merge_config(b"merge.bad=name.driver\ncmd\0").is_err());
        assert!(parse_merge_config(b"merge.bad.driver\ncmd\0merge.bad.driver\ncmd=evil\0").is_ok());
    }

    /// `git config --null` prints a valueless boolean as the bare key with no
    /// newline. That valid configuration used to fail the probe and hold
    /// every candidate; a non-UTF-8 description did the same. String settings
    /// Git requires a value for must still fail the probe.
    #[test]
    fn parse_merge_config_accepts_valueless_boolean_and_rejects_valueless_strings() {
        let parsed = parse_merge_config(
            b"merge.autostash\0merge.foo.driver\ncmd\0merge.foo.name\n\xff\xfe\0merge.log\n5\0",
        )
        .unwrap();
        assert_eq!(parsed.names, HashSet::from(["foo".into()]));
        assert_eq!(parsed.default, None);
        for setting in [
            &b"merge.bare.driver\0"[..],
            &b"merge.foo.name\0"[..],
            &b"merge.foo.recursive\0"[..],
            &b"merge.default\0"[..],
        ] {
            assert!(parse_merge_config(setting).is_err(), "{setting:?}");
        }
        assert!(parse_merge_config(b"\0").is_err());
        assert!(parse_merge_config(b"merge.default\n\xff\0").is_err());
    }

    /// Any `merge.<name>.<var>` registers a custom driver in Git, not just
    /// `driver` and `name`; a `recursive`-only subsection made Git die with
    /// "lacks command line" and the fold reported an infrastructure hold.
    #[test]
    fn parse_merge_config_registers_any_driver_subsection_key() {
        let parsed = parse_merge_config(
            b"merge.foo.recursive\ntext\0merge.default\nfoo\0merge.renormalize\ntrue\0",
        )
        .unwrap();
        assert_eq!(parsed.names, HashSet::from(["foo".into()]));
        assert_eq!(parsed.default.as_deref(), Some("foo"));
    }

    #[test]
    fn recursive_only_custom_driver_defers_branch_with_refusal() {
        let repo = Repo::new("recursive-only-driver");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.commit(".gitattributes", "data.txt merge=foo\n", "attrs");
        repo.commit("data.txt", "base\n", "seed");
        repo.feature("feat", "data.txt", "feature\n");
        repo.commit("data.txt", "main\n", "main edit");
        git(&repo.dir, &["config", "merge.foo.recursive", "text"]);

        let report = run_fold(&cfg("true"), &repo.dir, repo.branch_set()).unwrap();
        assert!(
            !matches!(report.gate, GateOutcome::Errored { .. }),
            "{report:?}"
        );
        assert!(!report.advanced, "{report:?}");
        assert_eq!(report.deferred.len(), 1, "{report:?}");
        assert!(
            report.deferred[0]
                .driver_refusal
                .as_deref()
                .is_some_and(|reason| reason.contains("data.txt") && reason.contains("foo")),
            "{report:?}"
        );
    }

    #[test]
    fn valueless_merge_boolean_does_not_hold_the_fold() {
        let repo = Repo::new("valueless-merge-bool");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("feat", "feat.txt", "feature\n");
        let config = repo.dir.join(".git/config");
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str("[merge]\n\tautostash\n");
        std::fs::write(&config, text).unwrap();
        assert!(configured_merge_drivers(&repo.dir).unwrap().is_empty());

        let report = run_fold(&cfg("true"), &repo.dir, repo.branch_set()).unwrap();
        assert!(report.advanced, "{report:?}");
        assert_eq!(report.landed.len(), 1, "{report:?}");
    }

    /// Git defers validating a valueless string setting until it needs a
    /// content merge, so a clean candidate could otherwise land on a broken
    /// config and only the next both-sides edit would fail.
    #[test]
    fn valueless_merge_default_holds_clean_candidate() {
        let repo = Repo::new("valueless-merge-default");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("feat", "feat.txt", "feature\n");
        let config = repo.dir.join(".git/config");
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str("[merge]\n\tdefault\n");
        std::fs::write(&config, text).unwrap();
        assert!(configured_merge_drivers(&repo.dir).is_err());

        let original = repo.out(&["rev-parse", "main"]);
        let report = run_fold(&cfg("true"), &repo.dir, repo.branch_set()).unwrap();
        assert!(!report.advanced, "{report:?}");
        assert!(report.landed.is_empty(), "{report:?}");
        assert!(
            matches!(
                &report.gate,
                GateOutcome::Errored { reason, .. }
                    if reason == "merge driver configuration unreadable"
            ),
            "{report:?}"
        );
        assert_eq!(repo.out(&["rev-parse", "main"]), original);
    }

    #[test]
    fn gate_skip_tree_probe_reports_a_git_failure() {
        let dir = tempfile::tempdir().unwrap();
        let error = skip_gate_if_tree_unchanged(dir.path(), "main", "HEAD", "HEAD", Some("main"))
            .unwrap_err();
        assert!(error.to_string().contains("folded tree"), "{error}");
        assert!(format!("{error:#}").contains("Git"), "{error:#}");
    }

    #[test]
    fn gate_skip_tree_probe_skips_probes_when_bases_differ() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            !skip_gate_if_tree_unchanged(dir.path(), "main", "HEAD", "HEAD", Some("other"))
                .unwrap()
        );
    }

    #[test]
    fn fold_entry_rejects_malformed_target_metadata_before_folding() {
        let repo = Repo::new("malformed-target-location");
        repo.feature("feature", "feature.txt", "feature\n");
        let db = Db::open().unwrap();
        let root = repo.dir.to_string_lossy();
        db.put_worktree("main", &root, &root, "main", Some("not-json"), None)
            .unwrap();
        let main_before = repo.out(&["rev-parse", "refs/heads/main"]);
        let feature_before = repo.out(&["rev-parse", "refs/heads/feature"]);

        let error =
            fold_active_repo(&thegn_core::config::Config::default(), &repo.dir).unwrap_err();

        assert!(
            error
                .chain()
                .any(|cause| { cause.is::<crate::merge_ops::InvalidTargetLocation>() })
        );
        assert_eq!(repo.out(&["rev-parse", "refs/heads/main"]), main_before);
        assert_eq!(
            repo.out(&["rev-parse", "refs/heads/feature"]),
            feature_before
        );
    }

    /// Minimal real-git fixture: a repo with `main` plus N branches each adding
    /// one file, created via the worktree-less `git branch` + index plumbing so
    /// we exercise `run_fold` against actual object-DB merges.
    struct Repo {
        dir: PathBuf,
        _worktree: tempfile::TempDir,
        _env: thegn_core::testenv::EnvGuard,
        _state: tempfile::TempDir,
    }
    impl Repo {
        fn new(tag: &str) -> Self {
            // GitLoc::for_worktree opens the process state DB even for local
            // fixtures. Keep every test's implicit reads/migrations off live
            // state, and do not execute the operator's Git hooks/configuration.
            let state = tempfile::Builder::new()
                .prefix("thegn-integ-state-")
                .tempdir_in(std::fs::canonicalize(std::env::temp_dir()).unwrap())
                .unwrap();
            let state_path = state.path().to_str().unwrap();
            let empty_git_config = state.path().join("absent.gitconfig");
            let env = thegn_core::testenv::EnvGuard::set(&[
                ("XDG_STATE_HOME", state_path),
                ("XDG_CONFIG_HOME", state_path),
                ("LOCALAPPDATA", state_path),
                ("THEGN_DIR", state_path),
                ("THEGN_PROFILE", ""),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_CONFIG_GLOBAL", empty_git_config.to_str().unwrap()),
            ]);
            let worktree = tempfile::Builder::new()
                .prefix(&format!("tg-integ-{tag}-"))
                .tempdir_in(std::fs::canonicalize(std::env::temp_dir()).unwrap())
                .unwrap();
            let dir = worktree.path().to_path_buf();
            git(&dir, &["init", "-q", "-b", "main"]);
            git(&dir, &["config", "user.name", "t"]);
            git(&dir, &["config", "user.email", "t@e"]);
            git(&dir, &["config", "commit.gpgsign", "false"]);
            let r = Repo {
                dir,
                _worktree: worktree,
                _env: env,
                _state: state,
            };
            r.commit("base.txt", "base\n", "c0");
            Db::open().unwrap(); // owned private registry; no lossy location fallback
            r
        }
        fn commit(&self, file: &str, body: &str, msg: &str) {
            std::fs::write(self.dir.join(file), body).unwrap();
            git(&self.dir, &["add", file]);
            git(
                &self.dir,
                &["-c", "commit.gpgsign=false", "commit", "-q", "-m", msg],
            );
        }
        /// Create `branch` off main with one extra commit touching `file`.
        fn feature(&self, branch: &str, file: &str, body: &str) {
            git(&self.dir, &["checkout", "-q", "-b", branch]);
            self.commit(file, body, &format!("{branch} work"));
            git(&self.dir, &["checkout", "-q", "main"]);
        }
        /// Create `branch` off main with one commit per `(file, body, msg)`.
        fn feature_multi(&self, branch: &str, commits: &[(&str, &str, &str)]) {
            git(&self.dir, &["checkout", "-q", "-b", branch]);
            for (file, body, msg) in commits {
                self.commit(file, body, msg);
            }
            git(&self.dir, &["checkout", "-q", "main"]);
        }
        // test code: fixture plumbing, never on the event loop.
        #[expect(clippy::disallowed_methods)]
        fn out(&self, args: &[&str]) -> String {
            String::from_utf8_lossy(&util::git_cmd(&self.dir).args(args).output().unwrap().stdout)
                .trim()
                .to_string()
        }
        fn branch_set(&self) -> Vec<Branch> {
            // All local branches except main, as (name, tip).
            self.out(&["for-each-ref", "--format=%(refname:short)", "refs/heads"])
                .lines()
                .filter(|b| *b != "main")
                .map(|b| Branch {
                    name: b.to_string(),
                    tip: self.out(&["rev-parse", &format!("refs/heads/{b}")]),
                })
                .collect()
        }

        /// Keep real nonempty-gate tests truthful on platforms where verified
        /// local admission is unavailable. Windows exercises the native unique
        /// path once, then skips Unix-specific shared-state assertions.
        fn gate_supported_or_refused(&self, config: &MergeQueueConfig) -> bool {
            if thegn_core::sandbox_backend::host_os()
                != thegn_core::sandbox_backend::HostOs::Windows
            {
                return true;
            }
            assert!(!config.gate_command.is_empty());
            let refs = self.out(&["for-each-ref", "--format=%(refname) %(objectname)"]);
            let index = std::fs::read(self.dir.join(".git/index")).unwrap();
            let tracked: Vec<_> = self
                .out(&["ls-files"])
                .lines()
                .map(|name| {
                    let path = self.dir.join(name);
                    let bytes = std::fs::read(&path).unwrap();
                    (path, bytes)
                })
                .collect();
            let sentinel = self._state.path().join("gate-refusal-sentinel");
            std::fs::write(&sentinel, "must remain").unwrap();
            let mut isolated = config.clone();
            isolated.gate_command = match thegn_core::shellinv::flavor_of(&thegn_core::util::shell())
            {
                thegn_core::shellinv::ShellFlavor::Cmd => "exit /b 0".into(),
                _ => "exit 0".into(),
            };
            assert!(matches!(
                gate_tip(&self.dir, &self.out(&["rev-parse", "HEAD"]), &isolated).unwrap(),
                GateVerdict::Passed
            ));
            assert!(!gate_base_for_repo(&self.dir).exists());
            let disabled = cfg("");
            assert!(run_fold(&disabled, &self.dir, self.branch_set()).is_err());
            assert_eq!(
                self.out(&["for-each-ref", "--format=%(refname) %(objectname)"]),
                refs
            );
            assert_eq!(std::fs::read(self.dir.join(".git/index")).unwrap(), index);
            for (path, bytes) in tracked {
                assert_eq!(std::fs::read(path).unwrap(), bytes);
            }
            assert_eq!(std::fs::read_to_string(sentinel).unwrap(), "must remain");
            false
        }

        fn history_supported_or_refused(&self) -> bool {
            self.gate_supported_or_refused(&cfg("true"))
        }
    }
    // test code: fixture plumbing, never on the event loop.
    #[expect(clippy::disallowed_methods)]
    fn git(dir: &Path, args: &[&str]) {
        let ok = util::git_cmd(dir)
            .args(args)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(ok, "git {} failed in {}", args.join(" "), dir.display());
    }
    fn cfg(gate: &str) -> MergeQueueConfig {
        let gate_command = if gate == "true" {
            match thegn_core::shellinv::flavor_of(&thegn_core::util::shell()) {
                thegn_core::shellinv::ShellFlavor::Cmd => "exit /b 0",
                _ => "exit 0",
            }
        } else {
            gate
        };
        MergeQueueConfig {
            enabled: true,
            gate_sandbox: thegn_core::config::GateSandbox::Off,
            target_branch: "main".into(),
            gate_command: gate_command.into(),
            gate_on: !gate_command.is_empty(),
            bisect_on_red: true,
            snapshot_dirty: false,
            regenerate_paths: vec!["Cargo.lock".into()],
            regenerate_command: String::new(),
            conflict_handoff: Default::default(),
            agent_command: String::new(),
            auto_land: true,
            agent_max_attempts: 2,
            agent_timeout_secs: 0,
            // Throwaway gate worktree (a unique /tmp path) rather than the
            // reused one, which lives under `$XDG_STATE_HOME`. Rust runs these
            // tests as threads in ONE process, and `testenv::EnvVarGuard`
            // repoints `XDG_STATE_HOME` process-globally — its lock only
            // excludes other ENV_LOCK-respecting tests, which these are not. So
            // a reused gate would be built inside a *different* test's temp dir
            // and vanish under it when that test's guard dropped. Depending on
            // ambient env here is the bug; not depending on it is the fix.
            gate_reuse_worktree: false,
            ..MergeQueueConfig::default()
        }
    }

    #[test]
    fn cancelled_fold_holds_without_advancing_the_target() {
        let repo = Repo::new("cancelled-fold");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "a\n");
        let before = repo.out(&["rev-parse", "main"]);
        let _scope = crate::fold_cancel::scope(|| true);
        let report = run_fold(&cfg("true"), &repo.dir, repo.branch_set()).unwrap();
        assert!(!report.advanced);
        assert!(matches!(
            &report.gate,
            GateOutcome::Errored {
                class: Some(GateErrorClass::Cancelled),
                ..
            }
        ));
        assert_eq!(repo.out(&["rev-parse", "main"]), before);
        assert!(report.deferred.iter().all(|branch| !branch.gate_failed));
    }

    #[test]
    fn cancellation_during_regeneration_reports_candidates_as_unprepared() {
        if thegn_core::sandbox_backend::host_os() == thegn_core::sandbox_backend::HostOs::Windows {
            return;
        }
        let repo = regen_repo("cancelled-regeneration");
        if !repo.history_supported_or_refused() {
            return;
        }
        let marker = repo.dir.join("regeneration-started");
        let mut config = cfg("");
        config.regenerate_command = format!(
            "printf x >> {}; sleep 30",
            thegn_core::util::sh_quote(&marker.to_string_lossy()),
        );
        let marker_path = marker.clone();
        let _scope = crate::fold_cancel::scope(move || {
            std::fs::metadata(&marker_path).is_ok_and(|metadata| metadata.len() > 0)
        });

        let report = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();

        assert_eq!(report.unprepared, ["b1"]);
        assert!(report.prepared.is_empty());
        assert!(report.deferred.is_empty());
        assert!(matches!(
            report.gate,
            GateOutcome::Errored {
                class: Some(GateErrorClass::Cancelled),
                ..
            }
        ));
    }

    fn gate_that_moves_branch(repo: &Repo, branch: &str) -> String {
        let moved_branch = format!("{branch}-gate-move");
        git(&repo.dir, &["checkout", "-q", "-b", &moved_branch, branch]);
        repo.commit(
            &format!("{moved_branch}.txt"),
            "advanced during gate\n",
            "gate source advance",
        );
        let moved_tip = repo.out(&["rev-parse", "HEAD"]);
        git(&repo.dir, &["checkout", "-q", "main"]);
        git(&repo.dir, &["branch", "-D", &moved_branch]);
        format!(
            "git -C {} update-ref refs/heads/{branch} {moved_tip}",
            util::sh_quote(&repo.dir.to_string_lossy())
        )
    }

    #[test]
    fn run_fold_bails_without_moving_main_when_a_candidate_tip_is_unknown() {
        let repo = Repo::new("anc-unknown-fold");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "a\n");
        let mut branches = repo.branch_set();
        let bogus = "1234567890123456789012345678901234567890".to_string();
        branches[0].tip = bogus.clone();
        let before = repo.out(&["rev-parse", "main"]);
        let err = run_fold(&cfg(""), &repo.dir, branches).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("is unknown"), "{msg}");
        assert!(msg.contains("b1") && msg.contains(&bogus), "{msg}");
        assert_eq!(repo.out(&["rev-parse", "main"]), before, "target unmoved");
    }

    #[test]
    fn attempt_land_bails_without_moving_main_when_the_branch_tip_object_is_gone() {
        let repo = Repo::new("anc-unknown-land");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "a\n");
        let tip = repo.out(&["rev-parse", "refs/heads/b1"]);
        // Remove the tip commit's loose object: the ref still resolves but the
        // commit cannot be read.
        let obj = repo
            .dir
            .join(".git/objects")
            .join(&tip[..2])
            .join(&tip[2..]);
        // best-effort: loose objects are read-only; unlinking needs only the dir.
        let _ = std::fs::remove_file(&obj);
        assert!(!obj.exists(), "tip object removed");
        let before = repo.out(&["rev-parse", "main"]);
        let c = cfg("");
        // `attempt_land` reports a failed precondition as a GateError (never a
        // landed/held verdict), carrying the bail message in `log`.
        let out = attempt_land(&c, &repo.dir, "b1", &GitLoc::Local(repo.dir.clone())).unwrap();
        match out {
            AttemptOutcome::GateError { log, .. } => {
                assert!(log.contains("is unknown"), "{log}");
                assert!(log.contains("b1") && log.contains(&tip), "{log}");
            }
            _ => panic!("an unknown ancestry must bail as a GateError"),
        }
        assert_eq!(repo.out(&["rev-parse", "main"]), before, "target unmoved");
    }

    #[test]
    fn clean_disjoint_branches_all_land_and_advance_main() {
        let repo = Repo::new("clean");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "a\n");
        repo.feature("b2", "b.txt", "b\n");
        let expected_sources: Vec<(String, String)> = repo
            .branch_set()
            .into_iter()
            .map(|branch| (branch.name, branch.tip))
            .collect();
        let before = repo.out(&["rev-parse", "main"]);

        let report = run_fold(&cfg("true"), &repo.dir, repo.branch_set()).unwrap();
        assert!(report.advanced);
        assert_eq!(report.landed.len(), 2);
        assert!(report.deferred.is_empty());
        assert_eq!(report.gated_sources, expected_sources);
        assert!(
            report
                .diagnostics
                .contains(&format!("target base {before}"))
        );
        for (_, tip) in &expected_sources {
            assert!(report.diagnostics.contains(tip), "{}", report.diagnostics);
        }
        // main moved and now contains both files.
        assert_ne!(repo.out(&["rev-parse", "main"]), before);
        let files = repo.out(&["ls-tree", "-r", "--name-only", "main"]);
        assert!(
            files.contains("a.txt") && files.contains("b.txt"),
            "{files}"
        );
    }

    #[test]
    fn fold_report_keeps_typed_submodule_conflict_and_formats_both_shas() {
        let conflict = thegn_core::submodule::SubmoduleConflict {
            path: "vendor/lib".into(),
            ours_sha: "abc1234".into(),
            theirs_sha: "def5678".into(),
        };
        let plan = FoldPlan {
            original: "base".into(),
            final_tip: "base".into(),
            landed: Vec::new(),
            deferred: vec![thegn_core::fold::Deferred {
                branch: Branch {
                    name: "feature".into(),
                    tip: "tip".into(),
                },
                paths: vec![conflict.path.clone()],
                kind: ConflictKind::Textual,
                submodule_conflicts: vec![conflict.clone()],
            }],
        };
        let report = build_report("main", "base", &plan, &[], GateOutcome::Skipped, 0, "");
        assert_eq!(report.deferred[0].paths, ["vendor/lib"]);
        assert_eq!(
            report.deferred[0].submodule_conflicts,
            std::slice::from_ref(&conflict)
        );
        assert_eq!(
            conflict_details(
                &["src/lib.rs".into(), "vendor/lib".into()],
                &report.deferred[0].submodule_conflicts,
            ),
            [
                "src/lib.rs",
                "submodule pointer conflict: vendor/lib (abc1234 vs def5678)",
            ]
        );
        assert_eq!(
            thegn_core::submodule::format_submodule_conflicts(
                &report.deferred[0].submodule_conflicts
            ),
            "submodule pointer conflict: vendor/lib (abc1234 vs def5678)"
        );
    }

    #[test]
    fn squash_strategy_lands_one_single_parent_commit() {
        let repo = Repo::new("squash");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature_multi(
            "feat",
            &[
                ("a.txt", "a\n", "add a"),
                ("b.txt", "b\n", "add b"),
                ("c.txt", "c\n", "add c"),
            ],
        );
        let before = repo.out(&["rev-parse", "main"]);
        let mut c = cfg("true");
        c.land_strategy = thegn_core::config::LandStrategy::Squash;

        let report = run_fold(&c, &repo.dir, repo.branch_set()).unwrap();
        assert!(report.advanced);
        assert_eq!(report.landed.len(), 1);
        let head = repo.out(&["rev-parse", "main"]);
        // Exactly one commit ahead of the previous tip, and its SOLE parent is
        // that tip (single-parent squash, no 2-parent merge).
        assert_eq!(
            repo.out(&["rev-list", "--count", &format!("{before}..{head}")]),
            "1"
        );
        assert_eq!(
            repo.out(&["rev-list", "--parents", "-n", "1", "main"])
                .split_whitespace()
                .count(),
            2
        );
        // The squashed tree carries all three files.
        let files = repo.out(&["ls-tree", "-r", "--name-only", "main"]);
        assert!(
            files.contains("a.txt") && files.contains("b.txt") && files.contains("c.txt"),
            "{files}"
        );
        // Default squash message lists the folded subjects.
        let msg = repo.out(&["log", "-1", "--format=%B", "main"]);
        assert!(
            msg.contains("Squash branch 'feat'") && msg.contains("- add a"),
            "{msg}"
        );
    }

    #[test]
    fn rebase_strategy_replays_commits_linearly_preserving_author() {
        let repo = Repo::new("rebase");
        if !repo.history_supported_or_refused() {
            return;
        }
        // A commit by a different author, to prove authorship is preserved.
        git(&repo.dir, &["checkout", "-q", "-b", "feat"]);
        std::fs::write(repo.dir.join("a.txt"), "a\n").unwrap();
        git(&repo.dir, &["add", "a.txt"]);
        git(
            &repo.dir,
            &[
                "-c",
                "user.name=Ada",
                "-c",
                "user.email=ada@x",
                "commit",
                "-q",
                "-m",
                "add a",
            ],
        );
        repo.commit("b.txt", "b\n", "add b");
        git(&repo.dir, &["checkout", "-q", "main"]);
        // Advance main so the replay is non-trivial (rebase onto a moved tip).
        repo.commit("main.txt", "m\n", "main moves");

        let before = repo.out(&["rev-parse", "main"]);
        let mut c = cfg("true");
        c.land_strategy = thegn_core::config::LandStrategy::Rebase;
        let report = run_fold(&c, &repo.dir, repo.branch_set()).unwrap();
        assert!(report.advanced, "{report:?}");

        let head = repo.out(&["rev-parse", "main"]);
        // Two replayed commits, linear (every commit single-parent — no merge).
        assert_eq!(
            repo.out(&["rev-list", "--count", &format!("{before}..{head}")]),
            "2"
        );
        let merges = repo.out(&["rev-list", "--merges", &format!("{before}..{head}")]);
        assert!(
            merges.is_empty(),
            "rebase must not create merge commits: {merges}"
        );
        // The first replayed commit keeps Ada's authorship.
        let authors = repo.out(&["log", &format!("{before}..{head}"), "--format=%an"]);
        assert!(authors.contains("Ada"), "author not preserved: {authors}");
        let files = repo.out(&["ls-tree", "-r", "--name-only", "main"]);
        assert!(files.contains("a.txt") && files.contains("b.txt") && files.contains("main.txt"));
    }

    #[test]
    fn rebase_merge_history_holds_without_moving_main() {
        let repo = Repo::new("rebase-merge-history");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("feat", "feat.txt", "feature\n");
        repo.commit("main.txt", "main\n", "main moves");
        let before = repo.out(&["rev-parse", "main"]);
        git(&repo.dir, &["checkout", "-q", "feat"]);
        git(
            &repo.dir,
            &[
                "-c",
                "commit.gpgsign=false",
                "merge",
                "--no-ff",
                "-q",
                "-m",
                "merge main",
                "main",
            ],
        );
        git(&repo.dir, &["checkout", "-q", "main"]);

        let mut c = cfg("");
        c.land_strategy = thegn_core::config::LandStrategy::Rebase;
        let report = run_fold(&c, &repo.dir, repo.branch_set()).unwrap();

        assert!(!report.advanced, "merge history must hold: {report:?}");
        assert_eq!(repo.out(&["rev-parse", "main"]), before, "target unmoved");
        assert_eq!(report.deferred.len(), 1, "branch has a typed hold");
        assert_eq!(
            report.deferred[0].kind,
            ConflictKind::UnsupportedMergeHistory
        );
        assert!(
            report.deferred[0]
                .driver_refusal
                .as_deref()
                .is_some_and(|reason| reason.contains("merge commits"))
        );
    }

    #[test]
    fn rebase_merge_history_attempt_land_is_a_refusal() {
        let repo = Repo::new("rebase-merge-history-attempt");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("feat", "feat.txt", "feature\n");
        repo.commit("main.txt", "main\n", "main moves");
        git(&repo.dir, &["checkout", "-q", "feat"]);
        git(
            &repo.dir,
            &[
                "-c",
                "commit.gpgsign=false",
                "merge",
                "--no-ff",
                "-q",
                "-m",
                "merge main",
                "main",
            ],
        );
        git(&repo.dir, &["checkout", "-q", "main"]);

        let mut c = cfg("");
        c.land_strategy = thegn_core::config::LandStrategy::Rebase;
        match attempt_land(&c, &repo.dir, "feat", &GitLoc::Local(repo.dir.clone())).unwrap() {
            AttemptOutcome::Conflict {
                driver_refusal: Some(reason),
                ..
            } => assert!(reason.contains("merge commits"), "{reason}"),
            outcome => panic!("expected typed merge-history refusal, got {outcome:?}"),
        }
    }

    #[test]
    fn rebase_unrelated_history_holds_without_moving_main() {
        let repo = Repo::new("rebase-unrelated-history");
        if !repo.history_supported_or_refused() {
            return;
        }
        git(&repo.dir, &["checkout", "-q", "--orphan", "feat"]);
        repo.commit("orphan.txt", "orphan\n", "orphan root");
        git(&repo.dir, &["checkout", "-q", "main"]);
        let before = repo.out(&["rev-parse", "main"]);

        let mut c = cfg("");
        c.land_strategy = thegn_core::config::LandStrategy::Rebase;
        let report = run_fold(&c, &repo.dir, repo.branch_set()).unwrap();

        assert!(!report.advanced, "unrelated history must hold: {report:?}");
        assert_eq!(repo.out(&["rev-parse", "main"]), before, "target unmoved");
        assert_eq!(report.deferred.len(), 1);
        assert_eq!(
            report.deferred[0].kind,
            ConflictKind::UnsupportedMergeHistory
        );
        assert!(report.deferred[0].paths.is_empty());
        assert!(
            report.deferred[0]
                .driver_refusal
                .as_deref()
                .is_some_and(|reason| reason.contains("unrelated history"))
        );
        match attempt_land(&c, &repo.dir, "feat", &GitLoc::Local(repo.dir.clone())).unwrap() {
            AttemptOutcome::Conflict {
                driver_refusal: Some(reason),
                ..
            } => assert!(reason.contains("unrelated history"), "{reason}"),
            outcome => panic!("expected typed unrelated-history refusal, got {outcome:?}"),
        }
    }

    #[test]
    fn rebase_octopus_history_holds_without_moving_main() {
        // Positive control: the existing merge-parent check already holds an octopus merge.
        let repo = Repo::new("rebase-octopus-history");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("feat", "feat.txt", "feature\n");
        git(&repo.dir, &["checkout", "-q", "feat", "-b", "b1"]);
        repo.commit("b1.txt", "one\n", "b1 work");
        git(&repo.dir, &["checkout", "-q", "feat", "-b", "b2"]);
        repo.commit("b2.txt", "two\n", "b2 work");
        git(&repo.dir, &["checkout", "-q", "feat"]);
        git(
            &repo.dir,
            &[
                "-c",
                "commit.gpgsign=false",
                "merge",
                "--no-ff",
                "-q",
                "-m",
                "octopus",
                "b1",
                "b2",
            ],
        );
        git(&repo.dir, &["branch", "-q", "-D", "b1"]);
        git(&repo.dir, &["branch", "-q", "-D", "b2"]);
        let before = repo.out(&["rev-parse", "main"]);

        let mut c = cfg("");
        c.land_strategy = thegn_core::config::LandStrategy::Rebase;
        let report = run_fold(&c, &repo.dir, repo.branch_set()).unwrap();

        assert!(!report.advanced, "octopus history must hold: {report:?}");
        assert_eq!(repo.out(&["rev-parse", "main"]), before, "target unmoved");
        assert_eq!(report.deferred.len(), 1);
        assert_eq!(
            report.deferred[0].kind,
            ConflictKind::UnsupportedMergeHistory
        );
    }

    #[test]
    fn rebase_nested_merge_history_holds_without_moving_main() {
        // Positive control: a nested merge still contains a multi-parent commit in the walk.
        let repo = Repo::new("rebase-nested-merge-history");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("feat", "feat.txt", "feature\n");
        git(&repo.dir, &["checkout", "-q", "feat", "-b", "inner"]);
        repo.commit("inner.txt", "inner\n", "inner work");
        git(&repo.dir, &["checkout", "-q", "feat", "-b", "nested"]);
        repo.commit("nested.txt", "nested\n", "nested work");
        git(
            &repo.dir,
            &[
                "-c",
                "commit.gpgsign=false",
                "merge",
                "--no-ff",
                "-q",
                "-m",
                "inner merge",
                "inner",
            ],
        );
        git(&repo.dir, &["checkout", "-q", "feat"]);
        git(
            &repo.dir,
            &[
                "-c",
                "commit.gpgsign=false",
                "merge",
                "--no-ff",
                "-q",
                "-m",
                "nested merge",
                "nested",
            ],
        );
        git(&repo.dir, &["branch", "-q", "-D", "inner"]);
        git(&repo.dir, &["branch", "-q", "-D", "nested"]);
        let before = repo.out(&["rev-parse", "main"]);

        let mut c = cfg("");
        c.land_strategy = thegn_core::config::LandStrategy::Rebase;
        let report = run_fold(&c, &repo.dir, repo.branch_set()).unwrap();

        assert!(
            !report.advanced,
            "nested merge history must hold: {report:?}"
        );
        assert_eq!(repo.out(&["rev-parse", "main"]), before, "target unmoved");
        assert_eq!(report.deferred.len(), 1);
        assert_eq!(
            report.deferred[0].kind,
            ConflictKind::UnsupportedMergeHistory
        );
    }

    #[test]
    fn rebase_criss_cross_history_holds_without_moving_main() {
        // Positive control: two independent merge commits with reversed parent order create criss-cross ancestry.
        let repo = Repo::new("rebase-criss-cross-history");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("feat", "feat.txt", "feature\n");
        repo.feature("side", "side.txt", "side\n");

        git(&repo.dir, &["checkout", "-q", "-b", "combined", "main"]);
        git(&repo.dir, &["checkout", "-q", "feat", "--", "feat.txt"]);
        git(&repo.dir, &["checkout", "-q", "side", "--", "side.txt"]);
        git(&repo.dir, &["add", "-A"]);
        let merge_tree = repo.out(&["write-tree"]);
        git(&repo.dir, &["checkout", "-q", "-f", "main"]);
        git(&repo.dir, &["branch", "-q", "-D", "combined"]);

        let forward_merge = repo.out(&[
            "-c",
            "commit.gpgsign=false",
            "commit-tree",
            &merge_tree,
            "-p",
            "feat",
            "-p",
            "side",
            "-m",
            "feat merge",
        ]);
        let reverse_merge = repo.out(&[
            "-c",
            "commit.gpgsign=false",
            "commit-tree",
            &merge_tree,
            "-p",
            "side",
            "-p",
            "feat",
            "-m",
            "side merge",
        ]);
        let criss_cross_merge = repo.out(&[
            "-c",
            "commit.gpgsign=false",
            "commit-tree",
            &merge_tree,
            "-p",
            &forward_merge,
            "-p",
            &reverse_merge,
            "-m",
            "criss-cross merge",
        ]);
        git(
            &repo.dir,
            &["update-ref", "refs/heads/feat", &criss_cross_merge],
        );
        git(
            &repo.dir,
            &["update-ref", "refs/heads/side", &reverse_merge],
        );
        git(&repo.dir, &["branch", "-q", "-D", "side"]);
        let before = repo.out(&["rev-parse", "main"]);

        let mut c = cfg("");
        c.land_strategy = thegn_core::config::LandStrategy::Rebase;
        let report = run_fold(&c, &repo.dir, repo.branch_set()).unwrap();

        assert!(
            !report.advanced,
            "criss-cross history must hold: {report:?}"
        );
        assert_eq!(repo.out(&["rev-parse", "main"]), before, "target unmoved");
        assert_eq!(report.deferred.len(), 1);
        assert!(
            report
                .deferred
                .iter()
                .all(|deferred| deferred.kind == ConflictKind::UnsupportedMergeHistory)
        );
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum HistoryDecision {
        HeldUnsupportedMergeHistory,
        Unexpected,
    }

    fn local_history_decision(report: &FoldReport) -> HistoryDecision {
        if report.deferred.len() == 1
            && !report.advanced
            && report.deferred[0].kind == ConflictKind::UnsupportedMergeHistory
        {
            HistoryDecision::HeldUnsupportedMergeHistory
        } else {
            HistoryDecision::Unexpected
        }
    }

    fn remote_history_decision(outcome: &AttemptOutcome) -> HistoryDecision {
        match outcome {
            AttemptOutcome::Conflict {
                driver_refusal: Some(reason),
                ..
            } if reason.contains("merge commits or unrelated history") => {
                HistoryDecision::HeldUnsupportedMergeHistory
            }
            _ => HistoryDecision::Unexpected,
        }
    }

    fn assert_rebase_history_parity(name: &str, build: impl FnOnce(&Repo)) {
        let repo = Repo::new(name);
        if !repo.history_supported_or_refused() {
            return;
        }
        build(&repo);

        let mut config = cfg("");
        config.land_strategy = thegn_core::config::LandStrategy::Rebase;
        let local = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();
        let remote =
            attempt_land(&config, &repo.dir, "feat", &GitLoc::Local(repo.dir.clone())).unwrap();

        assert_eq!(
            local_history_decision(&local),
            remote_history_decision(&remote),
            "local and remote fold seams disagreed for {name}: local={local:?}, remote={remote:?}"
        );
        assert_eq!(
            local_history_decision(&local),
            HistoryDecision::HeldUnsupportedMergeHistory,
            "history fixture must remain held: {name}"
        );
    }

    #[test]
    fn rebase_merge_history_local_and_remote_fold_seams_have_parity() {
        assert_rebase_history_parity("rebase-parity-orphan", |repo| {
            git(&repo.dir, &["checkout", "-q", "--orphan", "feat"]);
            repo.commit("orphan.txt", "orphan\n", "orphan root");
            git(&repo.dir, &["checkout", "-q", "main"]);
        });

        assert_rebase_history_parity("rebase-parity-octopus", |repo| {
            repo.feature("feat", "feat.txt", "feature\n");
            git(&repo.dir, &["checkout", "-q", "feat", "-b", "b1"]);
            repo.commit("b1.txt", "one\n", "b1 work");
            git(&repo.dir, &["checkout", "-q", "feat", "-b", "b2"]);
            repo.commit("b2.txt", "two\n", "b2 work");
            git(&repo.dir, &["checkout", "-q", "feat"]);
            git(
                &repo.dir,
                &[
                    "-c",
                    "commit.gpgsign=false",
                    "merge",
                    "--no-ff",
                    "-q",
                    "-m",
                    "octopus",
                    "b1",
                    "b2",
                ],
            );
            git(&repo.dir, &["branch", "-q", "-D", "b1"]);
            git(&repo.dir, &["branch", "-q", "-D", "b2"]);
        });

        assert_rebase_history_parity("rebase-parity-criss-cross", |repo| {
            repo.feature("feat", "feat.txt", "feature\n");
            repo.feature("side", "side.txt", "side\n");

            git(&repo.dir, &["checkout", "-q", "-b", "combined", "main"]);
            git(&repo.dir, &["checkout", "-q", "feat", "--", "feat.txt"]);
            git(&repo.dir, &["checkout", "-q", "side", "--", "side.txt"]);
            git(&repo.dir, &["add", "-A"]);
            let merge_tree = repo.out(&["write-tree"]);
            git(&repo.dir, &["checkout", "-q", "-f", "main"]);
            git(&repo.dir, &["branch", "-q", "-D", "combined"]);

            let forward_merge = repo.out(&[
                "-c",
                "commit.gpgsign=false",
                "commit-tree",
                &merge_tree,
                "-p",
                "feat",
                "-p",
                "side",
                "-m",
                "feat merge",
            ]);
            let reverse_merge = repo.out(&[
                "-c",
                "commit.gpgsign=false",
                "commit-tree",
                &merge_tree,
                "-p",
                "side",
                "-p",
                "feat",
                "-m",
                "side merge",
            ]);
            let criss_cross_merge = repo.out(&[
                "-c",
                "commit.gpgsign=false",
                "commit-tree",
                &merge_tree,
                "-p",
                &forward_merge,
                "-p",
                &reverse_merge,
                "-m",
                "criss-cross merge",
            ]);
            git(
                &repo.dir,
                &["update-ref", "refs/heads/feat", &criss_cross_merge],
            );
            git(
                &repo.dir,
                &["update-ref", "refs/heads/side", &reverse_merge],
            );
            git(&repo.dir, &["branch", "-q", "-D", "side"]);
        });
    }

    #[test]
    fn rebase_octopus_history_still_lands_under_merge_and_squash() {
        // Positive control: merge and squash retain their existing octopus behaviour.
        for strategy in [
            thegn_core::config::LandStrategy::Merge,
            thegn_core::config::LandStrategy::Squash,
        ] {
            let repo = Repo::new("rebase-octopus-non-rebase");
            if !repo.history_supported_or_refused() {
                return;
            }
            repo.feature("feat", "feat.txt", "feature\n");
            git(&repo.dir, &["checkout", "-q", "feat", "-b", "b1"]);
            repo.commit("b1.txt", "one\n", "b1 work");
            git(&repo.dir, &["checkout", "-q", "feat", "-b", "b2"]);
            repo.commit("b2.txt", "two\n", "b2 work");
            git(&repo.dir, &["checkout", "-q", "feat"]);
            git(
                &repo.dir,
                &[
                    "-c",
                    "commit.gpgsign=false",
                    "merge",
                    "--no-ff",
                    "-q",
                    "-m",
                    "octopus",
                    "b1",
                    "b2",
                ],
            );
            git(&repo.dir, &["branch", "-q", "-D", "b1"]);
            git(&repo.dir, &["branch", "-q", "-D", "b2"]);

            let strategy_label = format!("{strategy:?}");
            let mut c = cfg("true");
            c.land_strategy = strategy;
            let report = run_fold(&c, &repo.dir, repo.branch_set()).unwrap();

            assert!(
                report.advanced,
                "octopus must land under {strategy_label}: {report:?}"
            );
            assert!(report.deferred.is_empty(), "{strategy_label}: {report:?}");
        }
    }

    #[test]
    fn signing_failure_is_infrastructure_not_a_branch_verdict() {
        let repo = Repo::new("signfail");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "a\n");
        let before = repo.out(&["rev-parse", "main"]);
        // Force signing on, with a signer that fails fast (stands in for a locked
        // agent / a pinentry that would hang a headless fold).
        git(&repo.dir, &["config", "gpg.program", "false"]);
        let mut c = cfg("");
        c.sign_commits = true;

        let out = attempt_land(&c, &repo.dir, "b1", &GitLoc::Local(repo.dir.clone())).unwrap();
        match out {
            // Routed as an infrastructure error: the branch is never blamed and
            // the fixing agent is never dispatched (GateError's semantics).
            AttemptOutcome::GateError { reason, .. } => {
                assert!(reason.contains("signing"), "{reason}");
            }
            other => panic!("expected GateError for a signing failure, got {other:?}"),
        }
        // main did not move — nothing landed.
        assert_eq!(repo.out(&["rev-parse", "main"]), before);
    }

    /// Real signing proof, not a fake signer: generate an isolated throwaway
    /// OpenPGP key with loopback pinentry, fold one branch, and have gpg verify
    /// the resulting commit. A capable host must run this; only a genuinely
    /// absent `gpg` binary skips it.
    #[test]
    #[expect(clippy::disallowed_methods)]
    fn signed_fold_has_gpgsig_and_verifies_with_loopback_pinentry() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let availability = std::process::Command::new("gpg")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        match availability {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => panic!("gpg exists but could not be probed: {error}"),
            Ok(status) if !status.success() => panic!("gpg --version failed: {status}"),
            Ok(_) => {}
        }

        let repo = Repo::new("signed-fold");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "signed.txt", "signed\n");
        let gpg_home = repo.dir.join("gnupg-fixture");
        std::fs::create_dir(&gpg_home).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&gpg_home, std::fs::Permissions::from_mode(0o700)).unwrap();
        let identity = "Thegn Fixture <thegn-fixture@example.invalid>";
        let generated = std::process::Command::new("gpg")
            .args([
                "--homedir",
                gpg_home.to_str().unwrap(),
                "--batch",
                "--pinentry-mode",
                "loopback",
                "--passphrase",
                "",
                "--quick-generate-key",
                identity,
                "ed25519",
                "sign",
                "0",
            ])
            .output()
            .expect("gpg was already proved present");
        assert!(
            generated.status.success(),
            "throwaway key generation failed: {}",
            String::from_utf8_lossy(&generated.stderr)
        );
        let listed = std::process::Command::new("gpg")
            .args([
                "--homedir",
                gpg_home.to_str().unwrap(),
                "--batch",
                "--with-colons",
                "--list-secret-keys",
                identity,
            ])
            .output()
            .unwrap();
        assert!(listed.status.success());
        let listing = String::from_utf8_lossy(&listed.stdout);
        let fingerprint = listing
            .lines()
            .find_map(|line| {
                let fields: Vec<_> = line.split(':').collect();
                (fields.first() == Some(&"fpr"))
                    .then(|| fields.get(9).copied())
                    .flatten()
            })
            .expect("generated key has a fingerprint");
        #[cfg(unix)]
        let (wrapper, wrapper_script) = (
            repo.dir.join("gpg-loopback.sh"),
            format!(
                "#!/bin/sh\nexec gpg --homedir {} --batch --pinentry-mode loopback --passphrase '' \"$@\"\n",
                thegn_core::util::sh_quote(&gpg_home.to_string_lossy())
            ),
        );
        #[cfg(windows)]
        let (wrapper, wrapper_script) = (
            repo.dir.join("gpg-loopback.cmd"),
            format!(
                "@echo off\r\ngpg --homedir \"{}\" --batch --pinentry-mode loopback --passphrase \"\" %*\r\n",
                gpg_home.display()
            ),
        );
        std::fs::write(&wrapper, wrapper_script).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        git(
            &repo.dir,
            &["config", "gpg.program", wrapper.to_str().unwrap()],
        );
        git(&repo.dir, &["config", "user.signingkey", fingerprint]);

        let before = repo.out(&["rev-parse", "main"]);
        let mut config = cfg("true");
        config.sign_commits = true;
        let outcome =
            attempt_land(&config, &repo.dir, "b1", &GitLoc::Local(repo.dir.clone())).unwrap();
        assert!(
            matches!(outcome, AttemptOutcome::Landed { .. }),
            "{outcome:?}"
        );
        assert_ne!(repo.out(&["rev-parse", "main"]), before);
        let raw = repo.out(&["cat-file", "-p", "main"]);
        assert!(raw.contains("gpgsig"), "signed commit lacks gpgsig: {raw}");

        let verified = util::git_cmd(&repo.dir)
            .args([
                "-c",
                &format!("gpg.program={}", wrapper.display()),
                "verify-commit",
                "main",
            ])
            .output()
            .unwrap();
        assert!(
            verified.status.success(),
            "git verify-commit failed: {}{}",
            String::from_utf8_lossy(&verified.stdout),
            String::from_utf8_lossy(&verified.stderr)
        );
    }

    #[test]
    fn custom_merge_driver_is_refused_and_never_runs() {
        let repo = Repo::new("driver");
        if !repo.history_supported_or_refused() {
            return;
        }
        // Count invocations and write a relative stray file. The fold result
        // must contain only the driver's staged resolution, not that file.
        let counter = repo.dir.join("driver-count");
        let driver = format!(
            "printf x >> {}; printf stray > stray.txt; true %O %A %B %L %P",
            thegn_core::util::sh_quote(&counter.to_string_lossy()),
        );
        repo.commit(".gitattributes", "data.txt merge=takeours\n", "attrs");
        repo.commit("data.txt", "base\n", "seed");
        // Two textually-conflicting edits to the driver-governed file.
        git(&repo.dir, &["checkout", "-q", "-b", "feat"]);
        repo.commit("data.txt", "feat\n", "feat edit");
        git(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit("data.txt", "main\n", "main edit");

        let ours = repo.out(&["rev-parse", "main"]);
        let theirs = repo.out(&["rev-parse", "feat"]);
        assert!(matches!(
            CliGit
                .merge_tree(&GitLoc::Local(repo.dir.clone()), &ours, &theirs)
                .unwrap(),
            MergeTreeOutcome::Conflict { .. }
        ));
        git(&repo.dir, &["config", "merge.takeours.driver", &driver]);

        let original = repo.out(&["rev-parse", "main"]);
        let report = run_fold(&cfg(""), &repo.dir, repo.branch_set()).unwrap();
        assert!(!report.advanced, "{report:?}");
        assert!(report.landed.is_empty(), "{report:?}");
        assert_eq!(report.deferred.len(), 1, "{report:?}");
        assert!(
            report.deferred[0]
                .driver_refusal
                .as_deref()
                .is_some_and(|why| why.contains("data.txt") && why.contains("takeours")),
            "{report:?}"
        );
        assert_eq!(repo.out(&["rev-parse", "main"]), original);
        assert!(!counter.exists(), "refused custom driver ran");
        assert!(
            !repo.dir.join("stray.txt").exists(),
            "driver side effect escaped"
        );
        assert!(
            !repo
                .out(&["worktree", "list", "--porcelain"])
                .contains("tg-drivermerge-")
        );
    }

    /// `merge.default = text` names Git's built-in merge, not a custom driver.
    /// Refusing it used to inject `merge.text.driver=false`, which defines a
    /// user driver that always fails, so a clean both-sides edit was deferred.
    #[test]
    fn builtin_merge_default_does_not_turn_clean_merges_into_conflicts() {
        let repo = Repo::new("builtin-default");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.commit("data.txt", "one\ntwo\nthree\nfour\nfive\n", "seed");
        repo.feature("feat", "data.txt", "ONE\ntwo\nthree\nfour\nfive\n");
        repo.commit("data.txt", "one\ntwo\nthree\nfour\nFIVE\n", "main edit");
        git(&repo.dir, &["config", "merge.default", "text"]);

        let report = run_fold(&cfg("true"), &repo.dir, repo.branch_set()).unwrap();
        assert!(report.advanced, "{report:?}");
        assert_eq!(report.landed.len(), 1, "{report:?}");
        assert!(report.deferred.is_empty(), "{report:?}");
    }

    #[test]
    fn union_attribute_folds_two_ratchet_additions_at_the_same_spot() {
        let repo = Repo::new("union-ratchet");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.commit(".gitattributes", "*-ratchet.txt merge=union\n", "attrs");
        repo.commit("demo-ratchet.txt", "a.rs\nm.rs\nz.rs\n", "seed");
        repo.feature("one", "demo-ratchet.txt", "a.rs\nb.rs\nm.rs\nz.rs\n");
        repo.feature("two", "demo-ratchet.txt", "a.rs\nc.rs\nm.rs\nz.rs\n");

        let report = run_fold(&cfg("true"), &repo.dir, repo.branch_set()).unwrap();
        assert!(report.advanced, "{report:?}");
        assert_eq!(report.landed.len(), 2, "{report:?}");
        assert!(report.deferred.is_empty(), "{report:?}");
        let contents = repo.out(&["show", "main:demo-ratchet.txt"]);
        assert!(contents.lines().any(|line| line == "b.rs"), "{contents:?}");
        assert!(contents.lines().any(|line| line == "c.rs"), "{contents:?}");
    }

    #[test]
    fn metadata_only_custom_driver_with_builtin_default_defers_branch() {
        let repo = Repo::new("metadata-only-driver-default");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.commit("data.txt", "base\n", "seed");
        repo.feature("feat", "data.txt", "feature\n");
        repo.commit("data.txt", "main\n", "main edit");
        git(&repo.dir, &["config", "merge.default", "text"]);
        git(&repo.dir, &["config", "merge.text.name", "Text driver"]);

        let report = run_fold(&cfg("true"), &repo.dir, repo.branch_set()).unwrap();
        assert!(!report.advanced, "{report:?}");
        assert!(report.landed.is_empty(), "{report:?}");
        assert_eq!(report.deferred.len(), 1, "{report:?}");
        assert!(
            report.deferred[0]
                .driver_refusal
                .as_deref()
                .is_some_and(|reason| reason.contains("data.txt") && reason.contains("text")),
            "{report:?}"
        );
    }

    /// An empty attribute value (`merge=`) is a real `-z` field. Dropping it
    /// misaligned the records, so the probe failed (or misread later paths)
    /// and an ordinary conflict was reported as a refused custom driver.
    #[test]
    fn conflict_driver_probe_keeps_empty_attribute_values_aligned() {
        let repo = Repo::new("empty-merge-attr");
        git(&repo.dir, &["config", "merge.custom.driver", "false"]);
        repo.commit(
            ".gitattributes",
            "a.txt merge=\nb.txt merge=\nc.txt merge=\nd.txt merge=custom\n",
            "attrs",
        );
        let refused = configured_merge_drivers(&repo.dir).unwrap();
        let one = configured_conflict_drivers(&repo.dir, &["a.txt".into()], &refused).unwrap();
        assert!(one.is_empty(), "{one:?}");
        let paths: Vec<String> = ["a.txt", "b.txt", "c.txt", "d.txt"]
            .into_iter()
            .map(String::from)
            .collect();
        let all = configured_conflict_drivers(&repo.dir, &paths, &refused).unwrap();
        assert_eq!(
            all,
            BTreeMap::from([("d.txt".to_string(), "custom".to_string())])
        );
    }

    #[test]
    fn conflict_driver_probe_never_refuses_builtin_union() {
        let repo = Repo::new("builtin-union-driver-probe");
        git(&repo.dir, &["config", "merge.custom.driver", "false"]);
        git(&repo.dir, &["config", "merge.default", "custom"]);
        repo.commit(
            ".gitattributes",
            "r.txt merge=union\nd.txt merge=custom\n",
            "attrs",
        );
        let refused = configured_merge_drivers(&repo.dir).unwrap();
        let paths: Vec<String> = ["r.txt", "d.txt", "u.txt"]
            .into_iter()
            .map(String::from)
            .collect();
        let all = configured_conflict_drivers(&repo.dir, &paths, &refused).unwrap();
        assert!(!all.contains_key("r.txt"), "{all:?}");
        assert!(all.contains_key("d.txt"), "{all:?}");
        assert!(all.contains_key("u.txt"), "{all:?}");
    }

    /// A long multi-line preparation error is truncated for its headline;
    /// the truncation marker must not reintroduce a line break.
    #[test]
    fn gate_error_headline_stays_single_line_when_truncated() {
        let detail = "setup could not start\n".repeat(200);
        let headline = gate_error_headline(&detail);
        assert!(!headline.contains('\n'), "{headline:?}");
        assert!(headline.starts_with('…'), "{headline:?}");
        assert!(headline.len() <= 1200 + "… ".len(), "{}", headline.len());
        assert_eq!(
            gate_error_headline("short\nerror"),
            "short | error".to_string()
        );
    }

    #[test]
    fn huge_diagnosis_timeout_is_unbounded_not_a_panic() {
        let max_toml = Duration::from_secs(i64::MAX as u64);
        let budget = DiagnosisBudget::new(1, max_toml);
        assert!(!budget.exhausted());
        assert!(!budget.deadline_reached());
        let budget = DiagnosisBudget::new(1, Duration::MAX);
        assert!(!budget.exhausted());
    }

    #[test]
    fn attempt_land_reports_driver_refusal() {
        let repo = Repo::new("driver-land-refusal");
        if !repo.history_supported_or_refused() {
            return;
        }
        let counter = repo.dir.join("driver-count");
        let driver = format!(
            "printf x >> {}; true %O %A %B %L %P",
            thegn_core::util::sh_quote(&counter.to_string_lossy())
        );
        repo.commit(".gitattributes", "data.txt merge=takeours\n", "attrs");
        repo.commit("data.txt", "base\n", "seed");
        git(&repo.dir, &["checkout", "-q", "-b", "feat"]);
        repo.commit("data.txt", "feature\n", "feature edit");
        git(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit("data.txt", "main\n", "main edit");
        git(&repo.dir, &["config", "merge.takeours.driver", &driver]);
        let outcome = attempt_land(
            &cfg(""),
            &repo.dir,
            "feat",
            &GitLoc::Local(repo.dir.clone()),
        )
        .unwrap();
        assert!(
            matches!(outcome, AttemptOutcome::Conflict { driver_refusal: Some(ref reason), .. } if reason.contains("data.txt") && reason.contains("takeours")),
            "{outcome:?}"
        );
        assert!(!counter.exists(), "refused custom driver ran");
    }

    #[test]
    fn refused_driver_also_blocks_a_clean_driver_merge() {
        let repo = Repo::new("driver-clean-refusal");
        if !repo.history_supported_or_refused() {
            return;
        }
        let counter = repo.dir.join("driver-count");
        let driver = format!(
            "printf x >> {}; printf driver > %A",
            thegn_core::util::sh_quote(&counter.to_string_lossy())
        );
        repo.commit(".gitattributes", "data.txt merge=takeours\n", "attrs");
        repo.commit("data.txt", "one\ntwo\nthree\n", "seed");
        git(&repo.dir, &["checkout", "-q", "-b", "feat"]);
        repo.commit("data.txt", "ONE\ntwo\nthree\n", "feature edit");
        git(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit("data.txt", "one\ntwo\nTHREE\n", "main edit");
        git(&repo.dir, &["config", "merge.takeours.driver", &driver]);
        let original = repo.out(&["rev-parse", "main"]);
        let report = run_fold(&cfg(""), &repo.dir, repo.branch_set()).unwrap();
        assert!(
            !report.advanced,
            "driver-governed path must defer: {report:?}"
        );
        assert!(report.landed.is_empty(), "{report:?}");
        assert_eq!(report.deferred.len(), 1, "{report:?}");
        assert!(
            report.deferred[0]
                .driver_refusal
                .as_deref()
                .is_some_and(|reason| reason.contains("data.txt") && reason.contains("takeours"))
        );
        assert!(
            !counter.exists(),
            "configured custom driver ran during merge-tree"
        );
        assert_eq!(repo.out(&["rev-parse", "main"]), original);
    }

    #[test]
    fn tree_change_confinement_requires_successful_approved_diff() {
        let repo = Repo::new("tree-confinement");
        let baseline = repo.out(&["rev-parse", "HEAD^{tree}"]);
        repo.commit("approved.txt", "approved\n", "approved change");
        let approved_tree = repo.out(&["rev-parse", "HEAD^{tree}"]);
        assert!(tree_changes_confined(
            &repo.dir,
            &baseline,
            &approved_tree,
            &["approved.txt".into()]
        ));

        repo.commit("stray.txt", "stray\n", "unapproved change");
        let stray_tree = repo.out(&["rev-parse", "HEAD^{tree}"]);
        assert!(!tree_changes_confined(
            &repo.dir,
            &approved_tree,
            &stray_tree,
            &["approved.txt".into()]
        ));
        assert!(!tree_changes_confined(
            &repo.dir,
            &baseline,
            "not-a-tree-oid",
            &["approved.txt".into()]
        ));
    }

    #[test]
    fn tree_change_confinement_rejects_mode_change_of_an_approved_path() {
        let repo = Repo::new("tree-mode");
        repo.commit("approved.txt", "approved\n", "approved file");
        let baseline = repo.out(&["rev-parse", "HEAD^{tree}"]);
        git(&repo.dir, &["update-index", "--chmod=+x", "approved.txt"]);
        let tree = repo.out(&["write-tree"]);
        assert!(!tree_changes_confined(
            &repo.dir,
            &baseline,
            &tree,
            &["approved.txt".into()]
        ));
    }

    #[test]
    fn tree_change_confinement_rejects_symlink_replacement() {
        let repo = Repo::new("tree-symlink");
        repo.commit("approved.txt", "approved\n", "approved file");
        let baseline = repo.out(&["rev-parse", "HEAD^{tree}"]);
        git(&repo.dir, &["read-tree", &baseline]);
        let blob = repo.out(&["rev-parse", "HEAD:approved.txt"]);
        let cacheinfo = format!("120000,{blob},approved.txt");
        git(&repo.dir, &["update-index", "--cacheinfo", &cacheinfo]);
        let tree = repo.out(&["write-tree"]);
        assert!(!tree_changes_confined(
            &repo.dir,
            &baseline,
            &tree,
            &["approved.txt".into()]
        ));
    }

    #[test]
    fn tree_change_confinement_rejects_gitlink_replacement() {
        let repo = Repo::new("tree-gitlink");
        repo.commit("approved.txt", "approved\n", "approved file");
        let baseline = repo.out(&["rev-parse", "HEAD^{tree}"]);
        git(&repo.dir, &["read-tree", &baseline]);
        let commit = repo.out(&["rev-parse", "HEAD"]);
        let cacheinfo = format!("160000,{commit},approved.txt");
        git(&repo.dir, &["update-index", "--cacheinfo", &cacheinfo]);
        let tree = repo.out(&["write-tree"]);
        assert!(!tree_changes_confined(
            &repo.dir,
            &baseline,
            &tree,
            &["approved.txt".into()]
        ));
    }

    #[test]
    fn tree_change_confinement_accepts_content_only_change_and_deletion() {
        let repo = Repo::new("tree-content-delete");
        repo.commit("approved.txt", "before\n", "approved file");
        let baseline = repo.out(&["rev-parse", "HEAD^{tree}"]);
        repo.commit("approved.txt", "after\n", "content edit");
        let content_tree = repo.out(&["rev-parse", "HEAD^{tree}"]);
        let approved = &["approved.txt".into()];
        assert!(tree_changes_confined(
            &repo.dir,
            &baseline,
            &content_tree,
            approved
        ));
        git(&repo.dir, &["rm", "--cached", "approved.txt"]);
        let deletion_tree = repo.out(&["write-tree"]);
        assert!(tree_changes_confined(
            &repo.dir,
            &content_tree,
            &deletion_tree,
            approved
        ));
    }

    #[test]
    fn regeneration_audit_names_conflict_set_command_and_tree() {
        let tree = "a".repeat(40);
        let audit = regeneration_audit(
            &["Cargo.lock".into()],
            "cargo generate-lockfile\u{1b}[2J",
            Duration::from_secs(120),
            &tree,
        );
        assert!(audit.contains("Cargo.lock"));
        assert!(audit.contains("cargo generate-lockfile"));
        assert!(audit.contains("120s"));
        assert!(audit.contains(&tree));
        assert!(!audit.contains('\u{1b}'));
    }

    #[test]
    fn parse_raw_tree_changes_rejects_malformed_records() {
        assert!(parse_raw_tree_changes(b"").is_some_and(|changes| changes.is_empty()));
        let oid = "a".repeat(40);
        let valid = format!(":100644 100644 {oid} {oid} M\0approved.txt\0");
        let parsed = parse_raw_tree_changes(valid.as_bytes()).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].status, b'M');
        assert_eq!(parsed[0].path, b"approved.txt");

        for malformed in [
            format!("100644 100644 {oid} {oid} M\0approved.txt\0"),
            format!(":10064x 100644 {oid} {oid} M\0approved.txt\0"),
            format!(":100644 100644 {oid} {oid} R100\0approved.txt\0"),
            format!(":100644 100644 {oid} {oid} M\0\0"),
        ] {
            assert!(parse_raw_tree_changes(malformed.as_bytes()).is_none());
        }
    }

    #[test]
    fn driver_merge_rejects_missing_merge_head_and_unresolved_rerere() {
        let repo = Repo::new("driver-invalid-state");
        if !repo.history_supported_or_refused() {
            return;
        }
        let ancestor = repo.out(&["rev-parse", "main"]);
        repo.feature("feat", "other.txt", "other\n");
        let ours = repo.out(&["rev-parse", "main"]);
        let ours_tree = repo.out(&["rev-parse", "main^{tree}"]);
        assert!(
            driver_merge(
                &repo.dir,
                &ours,
                &ancestor,
                &ours_tree,
                &[],
                DriverMergeOpts {
                    rerere: None,
                    timeout: Duration::from_secs(3),
                    overrides: None
                },
            )
            .is_none()
        );

        repo.feature("conflict", "base.txt", "feature\n");
        repo.commit("base.txt", "mainline\n", "main conflict");
        let ours = repo.out(&["rev-parse", "main"]);
        let theirs = repo.out(&["rev-parse", "conflict"]);
        let MergeTreeOutcome::Conflict { tree, paths } = CliGit
            .merge_tree(&GitLoc::Local(repo.dir.clone()), &ours, &theirs)
            .unwrap()
        else {
            panic!("fixture must produce a merge-tree conflict");
        };
        assert!(
            driver_merge(
                &repo.dir,
                &ours,
                &theirs,
                &tree,
                &paths,
                DriverMergeOpts {
                    rerere: rerere::Cache::open(&repo.dir).as_ref(),
                    timeout: Duration::from_secs(3),
                    overrides: None
                },
            )
            .is_none()
        );
        let worktrees = repo.out(&["worktree", "list", "--porcelain"]);
        assert!(!worktrees.contains("tg-drivermerge-"), "{worktrees}");
    }

    #[test]
    fn driver_merge_rejects_resolved_paths_outside_approval_set() {
        let repo = Repo::new("driver-unapproved-output");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.commit(".gitattributes", "data.txt merge=stage-stray\n", "attrs");
        repo.commit("data.txt", "base\n", "seed");
        git(&repo.dir, &["checkout", "-q", "-b", "feat"]);
        repo.commit("data.txt", "feature\n", "feature edit");
        git(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit("data.txt", "mainline\n", "main edit");
        let ours = repo.out(&["rev-parse", "main"]);
        let theirs = repo.out(&["rev-parse", "feat"]);
        #[expect(clippy::disallowed_methods)]
        let merge_tree = util::git_cmd(&repo.dir)
            .args(["merge-tree", "--write-tree", &ours, &theirs])
            .output()
            .unwrap();
        assert_eq!(
            merge_tree.status.code(),
            Some(1),
            "fixture must produce a merge-tree conflict: {}",
            String::from_utf8_lossy(&merge_tree.stderr)
        );
        let MergeTreeOutcome::Conflict { tree, paths } = CliGit
            .merge_tree(&GitLoc::Local(repo.dir.clone()), &ours, &theirs)
            .unwrap()
        else {
            panic!("fixture must produce a merge-tree conflict");
        };
        git(
            &repo.dir,
            &[
                "config",
                "merge.stage-stray.driver",
                "printf stray > stray.txt; true %O %A %B %L %P",
            ],
        );
        assert!(
            driver_merge(
                &repo.dir,
                &ours,
                &theirs,
                &tree,
                &paths,
                DriverMergeOpts {
                    rerere: None,
                    timeout: Duration::from_secs(3),
                    overrides: None
                },
            )
            .is_some(),
            "the driver should resolve the approved conflict path",
        );
        assert!(
            driver_merge(
                &repo.dir,
                &ours,
                &theirs,
                &tree,
                &[],
                DriverMergeOpts {
                    rerere: None,
                    timeout: Duration::from_secs(3),
                    overrides: None
                },
            )
            .is_none(),
            "the resolved data.txt change must be rejected when no paths are approved",
        );
        let worktrees = repo.out(&["worktree", "list", "--porcelain"]);
        assert!(!worktrees.contains("tg-drivermerge-"), "{worktrees}");
    }

    #[test]
    fn failing_custom_driver_defers_and_removes_its_scratch_worktree() {
        let repo = Repo::new("driver-failure");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.commit(".gitattributes", "data.txt merge=fail\n", "attrs");
        repo.commit("data.txt", "base\n", "seed");
        git(&repo.dir, &["checkout", "-q", "-b", "feat"]);
        repo.commit("data.txt", "feat\n", "feature edit");
        git(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit("data.txt", "main\n", "main edit");

        let ours = repo.out(&["rev-parse", "main"]);
        let theirs = repo.out(&["rev-parse", "feat"]);
        assert!(matches!(
            CliGit
                .merge_tree(&GitLoc::Local(repo.dir.clone()), &ours, &theirs)
                .unwrap(),
            MergeTreeOutcome::Conflict { .. }
        ));
        let counter = repo.dir.join("driver-count");
        let failing_driver = format!(
            "printf x >> {}; false %O %A %B %L %P",
            thegn_core::util::sh_quote(&counter.to_string_lossy())
        );
        git(&repo.dir, &["config", "merge.fail.driver", &failing_driver]);

        let report = run_fold(&cfg(""), &repo.dir, repo.branch_set()).unwrap();
        assert_eq!(
            report.landed.len(),
            0,
            "a failed driver must not resolve: {report:?}"
        );
        assert_eq!(report.deferred.len(), 1, "failed driver branch must defer");
        assert!(report.deferred[0].driver_refusal.is_some(), "{report:?}");
        assert!(!counter.exists(), "refused custom driver ran");
        let worktrees = repo.out(&["worktree", "list", "--porcelain"]);
        assert!(
            !worktrees.contains("tg-drivermerge-"),
            "driver scratch worktree leaked: {worktrees}"
        );
    }

    #[test]
    fn slow_custom_driver_obeys_the_subprocess_deadline() {
        let repo = Repo::new("driver-timeout");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.commit(".gitattributes", "data.txt merge=slow\n", "attrs");
        repo.commit("data.txt", "base\n", "seed");
        git(&repo.dir, &["checkout", "-q", "-b", "feat"]);
        repo.commit("data.txt", "feat\n", "feature edit");
        git(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit("data.txt", "main\n", "main edit");

        let ours = repo.out(&["rev-parse", "main"]);
        let theirs = repo.out(&["rev-parse", "feat"]);
        #[expect(clippy::disallowed_methods)]
        let merge_tree = util::git_cmd(&repo.dir)
            .args(["merge-tree", "--write-tree", &ours, &theirs])
            .output()
            .unwrap();
        assert_eq!(
            merge_tree.status.code(),
            Some(1),
            "fixture must produce a merge-tree conflict: {}",
            String::from_utf8_lossy(&merge_tree.stderr)
        );
        let MergeTreeOutcome::Conflict { tree, paths } = CliGit
            .merge_tree(&GitLoc::Local(repo.dir.clone()), &ours, &theirs)
            .unwrap()
        else {
            panic!("fixture must produce a merge-tree conflict");
        };
        git(
            &repo.dir,
            &[
                "config",
                "merge.slow.driver",
                "sleep 30; true %O %A %B %L %P",
            ],
        );
        let started = Instant::now();
        assert!(
            driver_merge(
                &repo.dir,
                &ours,
                &theirs,
                &tree,
                &paths,
                DriverMergeOpts {
                    rerere: None,
                    timeout: Duration::from_secs(1),
                    overrides: None
                },
            )
            .is_none()
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        let worktrees = repo.out(&["worktree", "list", "--porcelain"]);
        assert!(!worktrees.contains("tg-drivermerge-"), "{worktrees}");
    }

    #[test]
    fn conflicting_branch_is_deferred_clean_one_still_lands() {
        let repo = Repo::new("conflict");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("clean", "ok.txt", "ok\n");
        // Both edit base.txt → conflicts against main once nothing else, but
        // here main is unchanged so the conflict is branch-vs-base.
        repo.feature("bad", "base.txt", "changed\n");
        // Advance main's base.txt so `bad` truly conflicts.
        repo.commit("base.txt", "mainline\n", "main edits base");

        let report = run_fold(&cfg("true"), &repo.dir, repo.branch_set()).unwrap();
        assert!(report.advanced, "the clean branch should land");
        assert_eq!(
            report
                .landed
                .iter()
                .map(|l| l.branch.as_str())
                .collect::<Vec<_>>(),
            ["clean"]
        );
        assert_eq!(report.deferred.len(), 1);
        assert_eq!(report.deferred[0].branch, "bad");
        assert!(!report.deferred[0].gate_failed);
        assert!(
            report.request_result().is_err(),
            "partial success reports held branches"
        );
    }

    #[test]
    fn fold_strips_lane_scratch_added_by_incoming_branch() {
        let repo = Repo::new("strip-lane-add");
        if !repo.history_supported_or_refused() {
            return;
        }
        git(&repo.dir, &["checkout", "-q", "-b", "lane"]);
        std::fs::create_dir_all(repo.dir.join(".lane")).unwrap();
        repo.commit("ok.txt", "ok\n", "lane output");
        repo.commit(".lane/report.md", "scratch\n", "lane scratch");
        git(&repo.dir, &["checkout", "-q", "main"]);

        let report = run_fold(&cfg("true"), &repo.dir, repo.branch_set()).unwrap();
        assert!(report.advanced);
        let tree = repo.out(&["ls-tree", "-r", "--name-only", "main"]);
        assert!(tree.lines().any(|path| path == "ok.txt"));
        assert!(!tree.lines().any(|path| path.starts_with(".lane/")));
    }

    #[test]
    fn fold_treats_modify_delete_on_lane_scratch_as_clean() {
        let repo = Repo::new("strip-lane-modify-delete");
        if !repo.history_supported_or_refused() {
            return;
        }
        std::fs::create_dir_all(repo.dir.join(".lane")).unwrap();
        repo.commit(".lane/report.md", "base scratch\n", "base scratch");
        git(&repo.dir, &["checkout", "-q", "-b", "lane"]);
        repo.commit(".lane/report.md", "incoming scratch\n", "modify scratch");
        repo.commit("ok.txt", "ok\n", "lane output");
        git(&repo.dir, &["checkout", "-q", "main"]);
        git(&repo.dir, &["rm", "-q", ".lane/report.md"]);
        git(
            &repo.dir,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "delete scratch",
            ],
        );

        let report = run_fold(&cfg("true"), &repo.dir, repo.branch_set()).unwrap();
        assert!(report.advanced);
        assert!(report.deferred.is_empty());
        let tree = repo.out(&["ls-tree", "-r", "--name-only", "main"]);
        assert!(tree.lines().any(|path| path == "ok.txt"));
        assert!(!tree.lines().any(|path| path.starts_with(".lane/")));
    }

    #[test]
    fn fold_still_defers_real_conflict_alongside_lane_scratch() {
        let repo = Repo::new("strip-lane-mixed-conflict");
        if !repo.history_supported_or_refused() {
            return;
        }
        std::fs::create_dir_all(repo.dir.join(".lane")).unwrap();
        repo.commit(".lane/report.md", "base scratch\n", "base scratch");
        git(&repo.dir, &["checkout", "-q", "-b", "lane"]);
        repo.commit(".lane/report.md", "incoming scratch\n", "modify scratch");
        repo.commit("base.txt", "incoming base\n", "incoming base conflict");
        git(&repo.dir, &["checkout", "-q", "main"]);
        git(&repo.dir, &["rm", "-q", ".lane/report.md"]);
        repo.commit("base.txt", "main base\n", "main base conflict");

        let report = run_fold(&cfg("true"), &repo.dir, repo.branch_set()).unwrap();
        assert!(!report.advanced);
        assert_eq!(report.deferred.len(), 1);
        assert!(
            report.deferred[0]
                .paths
                .iter()
                .any(|path| path == "base.txt")
        );
    }

    #[test]
    fn empty_strip_paths_preserves_lane_scratch_add() {
        let added = Repo::new("strip-lane-disabled-add");
        if !added.history_supported_or_refused() {
            return;
        }
        git(&added.dir, &["checkout", "-q", "-b", "lane"]);
        std::fs::create_dir_all(added.dir.join(".lane")).unwrap();
        added.commit(".lane/report.md", "scratch\n", "lane scratch");
        git(&added.dir, &["checkout", "-q", "main"]);
        let mut config = cfg("true");
        config.strip_paths.clear();
        let report = run_fold(&config, &added.dir, added.branch_set()).unwrap();
        assert!(report.advanced);
        assert!(
            added
                .out(&["ls-tree", "-r", "--name-only", "main"])
                .lines()
                .any(|path| path == ".lane/report.md")
        );
    }

    #[test]
    fn empty_strip_paths_preserves_lane_scratch_modify_delete_conflict() {
        let modified = Repo::new("strip-lane-disabled-modify-delete");
        if !modified.history_supported_or_refused() {
            return;
        }
        std::fs::create_dir_all(modified.dir.join(".lane")).unwrap();
        modified.commit(".lane/report.md", "base scratch\n", "base scratch");
        git(&modified.dir, &["checkout", "-q", "-b", "lane"]);
        modified.commit(".lane/report.md", "incoming scratch\n", "modify scratch");
        git(&modified.dir, &["checkout", "-q", "main"]);
        git(&modified.dir, &["rm", "-q", ".lane/report.md"]);
        git(
            &modified.dir,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "delete scratch",
            ],
        );
        let mut config = cfg("true");
        config.strip_paths.clear();
        let report = run_fold(&config, &modified.dir, modified.branch_set()).unwrap();
        assert!(!report.advanced);
        assert_eq!(report.deferred.len(), 1);
    }

    #[test]
    fn rebase_strategy_strips_lane_scratch() {
        let repo = Repo::new("strip-lane-rebase");
        if !repo.history_supported_or_refused() {
            return;
        }
        git(&repo.dir, &["checkout", "-q", "-b", "lane"]);
        std::fs::create_dir_all(repo.dir.join(".lane")).unwrap();
        repo.commit("ok.txt", "ok\n", "lane output");
        repo.commit(".lane/report.md", "scratch\n", "lane scratch");
        git(&repo.dir, &["checkout", "-q", "main"]);
        let mut config = cfg("true");
        config.land_strategy = thegn_core::config::LandStrategy::Rebase;

        let report = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();
        assert!(report.advanced);
        let tree = repo.out(&["ls-tree", "-r", "--name-only", "main"]);
        assert!(tree.lines().any(|path| path == "ok.txt"));
        assert!(!tree.lines().any(|path| path.starts_with(".lane/")));
    }

    #[test]
    fn green_gate_advances_red_gate_holds_back() {
        let repo = Repo::new("gate");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "a\n");
        let before = repo.out(&["rev-parse", "main"]);

        if !repo.gate_supported_or_refused(&cfg("true")) {
            assert!(!repo.gate_supported_or_refused(&cfg("false")));
            return;
        }

        // Green gate → advances.
        let report = run_fold(&cfg("true"), &repo.dir, repo.branch_set()).unwrap();
        assert!(report.advanced);
        assert_eq!(report.gate, GateOutcome::Passed);
        assert_ne!(repo.out(&["rev-parse", "main"]), before);

        // A universally red gate also fails at base: no branch can be blamed.
        let mid = repo.out(&["rev-parse", "main"]);
        repo.feature("b2", "b.txt", "b\n");
        let report = run_fold(&cfg("false"), &repo.dir, repo.branch_set()).unwrap();
        assert!(!report.advanced);
        assert_eq!(
            repo.out(&["rev-parse", "main"]),
            mid,
            "red gate must not move main"
        );
        assert!(matches!(report.gate, GateOutcome::Failed { .. }));
        assert!(report.landed.is_empty());
        assert_eq!(report.prepared[0].branch, "b2");
        assert!(report.deferred.is_empty());
        assert!(report.diagnostics.contains("[base] failed"));
    }

    #[test]
    fn disabled_gate_holds_a_batch_before_target_advance() {
        let repo = Repo::new("gate-disabled");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "a\n");
        let before = repo.out(&["rev-parse", "main"]);

        let report = run_fold(&cfg(""), &repo.dir, repo.branch_set()).unwrap();

        assert!(!report.advanced);
        assert!(report.landed.is_empty());
        match &report.gate {
            GateOutcome::Errored {
                reason,
                class: Some(GateErrorClass::SetupFailed),
                ..
            } => {
                assert!(reason.contains("`gate_on = false`"));
                assert!(reason.contains("trusted attestation"));
            }
            other => panic!("expected disabled-gate refusal, got {other:?}"),
        }
        assert_eq!(repo.out(&["rev-parse", "main"]), before);
    }

    #[test]
    fn empty_configured_gate_names_the_missing_command() {
        let repo = Repo::new("gate-empty-command");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "a\n");
        let before = repo.out(&["rev-parse", "main"]);
        let mut config = cfg("");
        config.gate_on = true;

        let report = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();

        assert!(!report.advanced);
        assert!(matches!(
            &report.gate,
            GateOutcome::Errored { reason, .. }
                if reason.contains("no `[merge_queue] gate_command` configured")
        ));
        assert_eq!(repo.out(&["rev-parse", "main"]), before);
    }

    #[test]
    #[cfg(unix)]
    #[expect(
        clippy::disallowed_methods,
        reason = "owned actual Git integration fixture"
    )]
    fn configured_cleanup_runs_only_after_real_target_advance_and_committed_outcome() {
        // One environment lock for the entire fold/persist/cleanup chain. Repo::new
        // also owns that non-reentrant lock, so it must not be nested here.
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let private = tempfile::tempdir().unwrap();
        let base = private.path().canonicalize().unwrap();
        let root = base.join("selected-repository");
        let foreign = base.join("foreign-repository");
        let checkout = base.join("selected-checkout");
        let foreign_checkout = base.join("foreign-checkout");
        let git = |cwd: &Path, args: &[&str]| {
            let output = isolation.git(cwd).args(args).output().unwrap();
            assert!(
                output.status.success(),
                "private git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout)
                .unwrap()
                .trim_end_matches('\n')
                .to_owned()
        };
        for (repository, worktree, branch) in [
            (&root, &checkout, "candidate"),
            (&foreign, &foreign_checkout, "foreign-candidate"),
        ] {
            std::fs::create_dir(repository).unwrap();
            git(repository, &["init", "-q", "-b", "main"]);
            git(repository, &["config", "user.name", "private-fixture"]);
            git(
                repository,
                &["config", "user.email", "private@example.invalid"],
            );
            git(repository, &["config", "commit.gpgsign", "false"]);
            std::fs::write(repository.join("base.txt"), "base\n").unwrap();
            git(repository, &["add", "base.txt"]);
            git(repository, &["commit", "-q", "-m", "base"]);
            git(
                repository,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    branch,
                    worktree.to_str().unwrap(),
                ],
            );
            std::fs::write(worktree.join("owned.txt"), format!("{branch} payload\n")).unwrap();
            git(worktree, &["add", "owned.txt"]);
            git(worktree, &["commit", "-q", "-m", "distinct candidate"]);
        }
        // Implicit GitLoc registry reads and explicit persistence use this same
        // fresh private state database. No final outcome is seeded for candidate.
        let db = Db::open().unwrap();
        let wt = checkout.to_str().unwrap();
        let foreign_wt = foreign_checkout.to_str().unwrap();
        db.enqueue_merge(wt, "candidate", "main").unwrap();
        db.set_merge_agent_attempts(wt, 2).unwrap();
        db.enqueue_merge(foreign_wt, "foreign-candidate", "main")
            .unwrap();
        let foreign_tip = git(&foreign, &["rev-parse", "foreign-candidate"]);
        db.update_merge_status(
            foreign_wt,
            "landed",
            Some(&foreign_tip),
            None,
            Some("foreign evidence"),
        )
        .unwrap();
        let queued = db.list_merge_queue().unwrap();
        let selected_before = queued
            .iter()
            .find(|row| row.worktree == wt)
            .unwrap()
            .clone();
        let foreign_before = queued
            .iter()
            .find(|row| row.worktree == foreign_wt)
            .unwrap()
            .clone();
        let foreign_refs = git(
            &foreign,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        );
        let foreign_registrations = git(&foreign, &["worktree", "list", "--porcelain"]);
        let foreign_bytes = std::fs::read(foreign_checkout.join("owned.txt")).unwrap();
        let target_before = git(&root, &["rev-parse", "main"]);
        let source_tip = git(&root, &["rev-parse", "candidate"]);
        assert_ne!(
            target_before, source_tip,
            "must land a distinct unmerged commit"
        );
        let candidates = Candidates {
            branches: vec![Branch {
                name: "candidate".into(),
                tip: source_tip.clone(),
            }],
            skipped_dirty: Vec::new(),
            identities: HashMap::new(),
            pending_snapshots: HashSet::new(),
            worktrees: HashMap::from([("candidate".into(), wt.into())]),
        };
        let observations = observe_outcomes(&db, &candidates).unwrap();
        let mut config = cfg("printf 'private-positive-cleanup-gate\\n'");
        config.land_strategy = thegn_core::config::LandStrategy::Merge;
        config.organize_folders = true;
        config.on_landed = thegn_core::config::OnLanded::Remove;
        let report = run_fold(&config, &root, candidates.branches.clone()).unwrap();
        assert!(report.advanced && report.gate == GateOutcome::Passed);
        assert_eq!(report.landed.len(), 1);
        assert_eq!(report.landed[0].branch, "candidate");
        let landed = &report.landed[0].commit;
        assert_ne!(landed, &target_before);
        assert_eq!(git(&root, &["rev-parse", "main"]), *landed);
        git(&root, &["merge-base", "--is-ancestor", &source_tip, "main"]);
        assert!(
            checkout.join("owned.txt").is_file(),
            "fold alone must not perform lifecycle cleanup"
        );
        assert_eq!(
            db.list_merge_queue()
                .unwrap()
                .iter()
                .find(|row| row.worktree == wt)
                .unwrap(),
            &selected_before
        );
        assert!(report.request_result().is_ok());

        // The actual production persistence function commits Landed before
        // invoking apply_landed with the configured automatic Remove policy.
        persist(&config, &root, &db, &candidates, &report, &observations).unwrap();
        assert_eq!(
            std::fs::symlink_metadata(&checkout).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        let registrations = git(&root, &["worktree", "list", "--porcelain"]);
        assert!(
            !registrations
                .lines()
                .any(|line| line == format!("worktree {wt}"))
        );
        assert_eq!(git(&root, &["rev-parse", "main"]), *landed);
        assert_eq!(
            git(&root, &["rev-parse", "candidate"]),
            source_tip,
            "THE596 keeps the branch ref"
        );
        let rows = db.list_merge_queue().unwrap();
        let held = rows.iter().find(|row| row.worktree == wt).unwrap();
        assert_eq!(held.status, "landed");
        assert_eq!(held.result_oid.as_deref(), Some(landed.as_str()));
        assert_eq!(
            held.error_detail.as_deref(),
            Some(thegn_core::merge_sweep::CleanupHold::BranchRetained.marker())
        );
        assert!(held.conflict_paths.is_none());
        assert_eq!(held.agent_attempts, selected_before.agent_attempts);
        assert_eq!(held.queued_at, selected_before.queued_at);
        assert_eq!(
            rows.iter().find(|row| row.worktree == foreign_wt).unwrap(),
            &foreign_before
        );
        assert_eq!(
            git(
                &foreign,
                &["for-each-ref", "--format=%(refname) %(objectname)"]
            ),
            foreign_refs
        );
        assert_eq!(
            git(&foreign, &["worktree", "list", "--porcelain"]),
            foreign_registrations
        );
        assert_eq!(
            std::fs::read(foreign_checkout.join("owned.txt")).unwrap(),
            foreign_bytes
        );
        drop(db);
        private.close().expect("private real-land fixture cleanup");
    }

    /// Every failed case is exercised with a real linked worktree and a private
    /// DB. Destructive on-land policy is intentionally armed: speculative
    /// persistence must never reach it. Implicit state access is isolated by Repo.
    fn assert_held_persistence(repo: &Repo, mut config: MergeQueueConfig, report: &FoldReport) {
        let private = tempfile::tempdir().unwrap();
        let worktree = private.path().join("candidate");
        git(
            &repo.dir,
            &["worktree", "add", worktree.to_str().unwrap(), "b1"],
        );
        let original_tip = repo.out(&["rev-parse", "b1"]);
        let wt = worktree.to_string_lossy().to_string();
        let db = Db::open_at(&private.path().join("test.db")).unwrap();
        db.enqueue_merge(&wt, "b1", "main").unwrap();
        // Prove stale optimistic result_oid is cleared, not retained by the
        // nullable update API's COALESCE behavior.
        db.update_merge_status(&wt, "queued", Some("stale-result"), None, None)
            .unwrap();
        config.organize_folders = true;
        config.on_landed = thegn_core::config::OnLanded::Remove;
        let branches = repo.branch_set();
        let mut worktrees = HashMap::from([("b1".into(), wt.clone())]);
        for (index, branch) in branches
            .iter()
            .filter(|branch| branch.name != "b1")
            .enumerate()
        {
            let other = private.path().join(format!("candidate-other-{index}"));
            git(
                &repo.dir,
                &["worktree", "add", other.to_str().unwrap(), &branch.name],
            );
            worktrees.insert(branch.name.clone(), other.to_string_lossy().into_owned());
        }
        let candidates = Candidates {
            branches,
            skipped_dirty: Vec::new(),
            identities: HashMap::new(),
            pending_snapshots: HashSet::new(),
            worktrees,
        };
        let observations = observe_outcomes(&db, &candidates).unwrap();
        persist(&config, &repo.dir, &db, &candidates, report, &observations).unwrap();
        let rows = db.list_merge_queue().unwrap();
        let row = rows.iter().find(|row| row.worktree == wt).unwrap();
        assert!(
            rows.iter().all(|row| row.branch != "already-in-target"),
            "bystanders are not published"
        );
        assert_eq!(row.status, "gate_error");
        assert!(row.result_oid.is_none(), "never persist speculative commit");
        assert!(row.error_detail.as_deref().unwrap().contains("not landed"));
        assert!(worktree.join("a.txt").exists());
        assert_eq!(repo.out(&["rev-parse", "b1"]), original_tip);
        assert!(report.request_result().is_err());
    }

    #[test]
    fn failed_union_cannot_persist_a_land_or_run_landed_lifecycle() {
        let repo = Repo::new("failed-persist");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "candidate\n");
        let original = repo.out(&["rev-parse", "main"]);
        let mut config = cfg("printf 'union-failure-proof\\n'; exit 1");
        config.bisect_on_red = false;
        if !repo.gate_supported_or_refused(&cfg("true")) {
            return;
        }
        let report = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();
        assert!(!report.advanced);
        assert!(report.landed.is_empty());
        assert_eq!(report.prepared.len(), 1);
        assert!(
            report
                .diagnostics
                .contains("[union] failed\nunion-failure-proof")
        );
        assert_eq!(repo.out(&["rev-parse", "main"]), original);
        assert_held_persistence(&repo, config, &report);
    }

    #[test]
    fn infrastructure_gate_holds_without_branch_blame_and_keeps_output() {
        let repo = Repo::new("infra-persist");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "candidate\n");
        let original = repo.out(&["rev-parse", "main"]);
        let config = cfg("printf 'infrastructure-proof\\n'; exit 127");
        if !repo.gate_supported_or_refused(&cfg("true")) {
            return;
        }
        let report = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();
        assert!(matches!(report.gate, GateOutcome::Errored { .. }));
        assert!(report.deferred.is_empty());
        assert!(report.landed.is_empty());
        assert!(report.diagnostics.contains("infrastructure-proof"));
        assert!(!report.diagnostics.contains("[base]"));
        assert_eq!(repo.out(&["rev-parse", "main"]), original);
        assert_held_persistence(&repo, config, &report);
    }

    #[test]
    fn red_base_is_not_a_candidate_failure_and_keeps_both_gate_phases() {
        let repo = Repo::new("base-persist");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "candidate\n");
        let original = repo.out(&["rev-parse", "main"]);
        let config =
            cfg("if test -f a.txt; then printf union-red; else printf base-red; fi; exit 1");
        if !repo.gate_supported_or_refused(&cfg("true")) {
            return;
        }
        let report = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();
        assert!(report.deferred.is_empty());
        assert!(report.diagnostics.contains("[union] failed\nunion-red"));
        assert!(report.diagnostics.contains("[base] failed\nbase-red"));
        assert!(!report.diagnostics.contains("[prefix"));
        assert_eq!(repo.out(&["rev-parse", "main"]), original);
        assert_held_persistence(&repo, config, &report);
    }

    #[test]
    fn prefix_infrastructure_error_keeps_union_base_and_prefix_diagnostics() {
        let repo = Repo::new("prefix-infra");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "candidate\n");
        repo.feature("b2", "b.txt", "candidate\n");
        let original = repo.out(&["rev-parse", "main"]);
        let config = cfg(
            "if test -f b.txt; then printf union-red; exit 1; fi; if test -f a.txt; then printf prefix-infra; exit 127; fi; exit 0",
        );
        if !repo.gate_supported_or_refused(&config) {
            return;
        }
        let report = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();
        assert!(matches!(report.gate, GateOutcome::Errored { .. }));
        assert!(report.deferred.is_empty());
        assert!(report.landed.is_empty());
        assert!(report.diagnostics.contains("union-red"));
        assert!(report.diagnostics.contains("[base] passed"));
        assert!(report.diagnostics.contains("[prefix 1]"));
        assert!(report.diagnostics.contains("prefix-infra"));
        assert_eq!(repo.out(&["rev-parse", "main"]), original);
        assert_held_persistence(&repo, config, &report);
    }

    #[test]
    fn bisect_tests_original_candidate_when_live_ref_moves_during_union_gate() {
        let repo = Repo::new("bisect-pinned-input");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "original red snapshot\n");
        let base = repo.out(&["rev-parse", "main"]);
        let original_candidate = repo.out(&["rev-parse", "b1"]);
        let candidates = repo.branch_set();
        // Every gate runs in a detached private worktree sharing only this
        // fixture's Git store. Move the candidate to green base while the red
        // union is being tested: a live-ref re-read would now test other code.
        let config = cfg(&format!(
            "if test -f a.txt; then git update-ref refs/heads/b1 {base} || exit 127; printf original-snapshot-red; exit 1; fi; exit 0"
        ));
        if !repo.gate_supported_or_refused(&config) {
            return;
        }
        let report = run_fold(&config, &repo.dir, candidates).unwrap();
        assert_ne!(original_candidate, base);
        assert_eq!(
            repo.out(&["rev-parse", "b1"]),
            base,
            "gate actually moved live ref"
        );
        assert_eq!(repo.out(&["rev-parse", "main"]), base);
        assert!(!report.advanced);
        assert!(report.landed.is_empty());
        assert!(report.prepared.is_empty());
        assert_eq!(report.deferred.len(), 1);
        assert_eq!(report.deferred[0].branch, "b1");
        assert!(
            report.deferred[0].gate_failed,
            "verdict belongs to original pinned snapshot"
        );
        assert!(report.diagnostics.contains("[base] passed"));
        assert!(
            report
                .diagnostics
                .contains("[prefix 1] failed\noriginal-snapshot-red")
        );
        assert!(report.request_result().is_err());
    }

    #[test]
    fn cas_exhaustion_is_an_unadvanced_report_and_preserves_candidates() {
        let repo = Repo::new("cas-hold");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "candidate\n");
        let original = repo.out(&["rev-parse", "main"]);
        let config = cfg("printf green; exit 0");
        if !repo.gate_supported_or_refused(&config) {
            return;
        }
        let mut calls = 0;
        let report = run_fold_with_cas(&config, &repo.dir, repo.branch_set(), |_, _, _, _, _| {
            calls += 1;
            Ok(false)
        })
        .unwrap();
        assert_eq!(calls, 5);
        assert_eq!(report.cas_attempts, 5);
        assert!(!report.advanced);
        assert!(report.landed.is_empty());
        assert!(
            report
                .request_result()
                .unwrap_err()
                .to_string()
                .contains("CAS retry budget")
        );
        assert_eq!(repo.out(&["rev-parse", "main"]), original);
        assert_held_persistence(&repo, config, &report);
    }

    #[test]
    fn cas_io_error_keeps_prepared_candidate_and_gate_diagnostics() {
        let repo = Repo::new("cas-error");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "candidate\n");
        let original = repo.out(&["rev-parse", "main"]);
        let config = cfg("true");
        if !repo.gate_supported_or_refused(&config) {
            return;
        }
        let report = run_fold_with_cas(&config, &repo.dir, repo.branch_set(), |_, _, _, _, _| {
            anyhow::bail!("private-cas-error-proof")
        })
        .unwrap();
        assert!(!report.advanced);
        assert_eq!(report.cas_attempts, 1);
        assert!(report.landed.is_empty());
        assert_eq!(report.prepared.len(), 1);
        assert!(report.diagnostics.contains("[union] passed"));
        assert!(report.diagnostics.contains("private-cas-error-proof"));
        assert_eq!(repo.out(&["rev-parse", "main"]), original);
        assert_held_persistence(&repo, config, &report);
    }

    #[test]
    fn run_fold_fences_landed_source_moved_by_gate() {
        let repo = Repo::new("fold-source-moved");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "candidate.txt", "candidate\n");
        let original = repo.out(&["rev-parse", "main"]);
        let config = cfg(&gate_that_moves_branch(&repo, "b1"));
        if !repo.gate_supported_or_refused(&config) {
            return;
        }
        let report = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();
        assert!(!report.advanced);
        assert!(report.landed.is_empty());
        assert_eq!(repo.out(&["rev-parse", "main"]), original);
        assert!(report.diagnostics.contains("refs/heads/b1"));
        assert!(
            report
                .diagnostics
                .contains("after gate; fold must be retried")
        );
    }

    #[test]
    fn run_fold_fences_landed_source_deleted_by_gate() {
        let repo = Repo::new("fold-source-missing");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "candidate.txt", "candidate\n");
        let original = repo.out(&["rev-parse", "main"]);
        let command = format!(
            "git -C {} update-ref -d refs/heads/b1",
            util::sh_quote(&repo.dir.to_string_lossy())
        );
        let config = cfg(&command);
        if !repo.gate_supported_or_refused(&config) {
            return;
        }

        let report = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();
        assert!(!report.advanced);
        assert!(report.landed.is_empty());
        assert_eq!(repo.out(&["rev-parse", "main"]), original);
        assert!(report.diagnostics.contains("refs/heads/b1"));
        assert!(
            report
                .diagnostics
                .contains("disappeared after gate; fold must be retried")
        );
    }

    #[test]
    fn run_fold_does_not_fence_conflict_deferred_source() {
        let repo = Repo::new("fold-deferred-source");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "shared.txt", "b1\n");
        repo.feature("b2", "shared.txt", "b2\n");
        let config = cfg(&gate_that_moves_branch(&repo, "b2"));
        if !repo.gate_supported_or_refused(&config) {
            return;
        }
        let report = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();
        assert!(report.advanced);
        assert_eq!(
            report
                .landed
                .iter()
                .map(|landed| landed.branch.as_str())
                .collect::<Vec<_>>(),
            ["b1"]
        );
        assert_eq!(
            report
                .deferred
                .iter()
                .map(|deferred| deferred.branch.as_str())
                .collect::<Vec<_>>(),
            ["b2"]
        );
    }

    #[test]
    fn attempt_land_does_not_land_source_moved_by_gate() {
        let repo = Repo::new("single-source-moved");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "candidate.txt", "candidate\n");
        let original = repo.out(&["rev-parse", "main"]);
        let config = cfg(&gate_that_moves_branch(&repo, "b1"));
        if !repo.gate_supported_or_refused(&config) {
            return;
        }
        let loc = GitLoc::Local(repo.dir.clone());
        let outcome = attempt_land(&config, &repo.dir, "b1", &loc).unwrap();
        assert!(
            matches!(&outcome, AttemptOutcome::GateError { reason, log, class, .. }
                if reason.contains("source moved after gate; retry")
                    && log.contains("refs/heads/b1")
                    && *class == GateErrorClass::SourceMoved)
        );
        assert_eq!(repo.out(&["rev-parse", "main"]), original);
    }

    #[test]
    fn signing_failure_preserves_unprepared_candidates_without_inventing_commits() {
        let repo = Repo::new("signing-hold");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "candidate\n");
        git(&repo.dir, &["branch", "already-in-target", "main"]);
        let original = repo.out(&["rev-parse", "main"]);
        let missing_signer = repo.dir.join("absent-signing-program");
        git(
            &repo.dir,
            &["config", "gpg.program", missing_signer.to_str().unwrap()],
        );
        let mut config = cfg("");
        config.sign_commits = true;
        let report = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();
        assert!(!report.advanced);
        assert!(report.landed.is_empty());
        assert!(report.prepared.is_empty());
        assert_eq!(report.unprepared, ["b1"]);
        assert!(matches!(report.gate, GateOutcome::Errored { .. }));
        assert!(report.diagnostics.contains("signing failed"));
        assert_eq!(repo.out(&["rev-parse", "main"]), original);
        assert_held_persistence(&repo, config, &report);
    }

    #[test]
    fn prefix_signing_error_keeps_phase_diagnostics_instead_of_blame() {
        let repo = Repo::new("prefix-signing");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "candidate\n");
        let missing_signer = repo.dir.join("absent-signing-program");
        git(
            &repo.dir,
            &["config", "gpg.program", missing_signer.to_str().unwrap()],
        );
        let config = cfg("true");
        if !repo.gate_supported_or_refused(&config) {
            return;
        }
        let adapter = PlumbingAdapter {
            history: CanonicalHistory::capture(&repo.dir).unwrap(),
            loc: GitLoc::Local(repo.dir.clone()),
            repo_root: repo.dir.clone(),
            regenerate_paths: Vec::new(),
            strip_paths: Vec::new(),
            regenerate_command: String::new(),
            gate_sandbox: thegn_core::config::GateSandbox::Off,
            sign: true,
            rerere: false,
            refused: RefusedDrivers::default(),
            refusals: Mutex::new(BTreeMap::new()),
        };
        let mut diagnostics = String::new();
        let error = bisect_offender(
            &repo.dir,
            &adapter,
            &repo.out(&["rev-parse", "main"]),
            &repo.branch_set(),
            &config,
            &land_opts(&config, "main"),
            &mut DiagnosisState {
                diagnostics: &mut diagnostics,
                budget: &mut DiagnosisBudget::new(8, Duration::from_secs(3600)),
            },
        )
        .unwrap_err();
        assert!(error.downcast_ref::<BisectAborted>().is_some());
        assert!(diagnostics.contains("[base] passed"));
        assert!(diagnostics.contains("[prefix preparation]"));
        assert!(diagnostics.contains("signing failed"));
    }

    #[test]
    fn offender_diagnosis_stops_at_the_aggregate_gate_budget() {
        let repo = Repo::new("prefix-budget");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "one.txt", "one\n");
        repo.feature("b2", "two.txt", "two\n");
        repo.feature("b3", "three.txt", "three\n");
        repo.feature("b4", "bad.txt", "bad\n");
        let counter = repo.dir.join("gate-count");
        let command = format!(
            "printf x >> {}; test ! -e bad.txt",
            thegn_core::util::sh_quote(&counter.to_string_lossy()),
        );
        let config = cfg(&command);
        if !repo.gate_supported_or_refused(&config) {
            return;
        }
        let adapter = PlumbingAdapter {
            history: CanonicalHistory::capture(&repo.dir).unwrap(),
            loc: GitLoc::Local(repo.dir.clone()),
            repo_root: repo.dir.clone(),
            regenerate_paths: Vec::new(),
            strip_paths: Vec::new(),
            regenerate_command: String::new(),
            gate_sandbox: thegn_core::config::GateSandbox::Off,
            sign: false,
            rerere: false,
            refused: RefusedDrivers::default(),
            refusals: Mutex::new(BTreeMap::new()),
        };
        let mut diagnostics = String::new();
        let mut budget = DiagnosisBudget::new(2, Duration::from_secs(3600));
        let result = bisect_offender(
            &repo.dir,
            &adapter,
            &repo.out(&["rev-parse", "main"]),
            &repo.branch_set(),
            &config,
            &land_opts(&config, "main"),
            &mut DiagnosisState {
                diagnostics: &mut diagnostics,
                budget: &mut budget,
            },
        )
        .unwrap();
        assert_eq!(result, None, "budget exhaustion must blame no branch");
        assert_eq!(std::fs::read_to_string(counter).unwrap().len(), 2);
        assert!(diagnostics.contains("[diagnosis] failure not localized within budget"));
    }

    #[test]
    fn cancel_between_prefixes_blames_no_branch() {
        let repo = Repo::new("prefix-cancel");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "one.txt", "one\n");
        repo.feature("b2", "two.txt", "two\n");
        repo.feature("b3", "three.txt", "three\n");
        repo.feature("b4", "bad.txt", "bad\n");
        let counter = repo.dir.join("gate-count");
        let command = format!(
            "printf x >> {}; test ! -e bad.txt",
            thegn_core::util::sh_quote(&counter.to_string_lossy()),
        );
        let config = cfg(&command);
        if !repo.gate_supported_or_refused(&config) {
            return;
        }
        std::fs::write(&counter, "").unwrap();
        let adapter = PlumbingAdapter {
            history: CanonicalHistory::capture(&repo.dir).unwrap(),
            loc: GitLoc::Local(repo.dir.clone()),
            repo_root: repo.dir.clone(),
            regenerate_paths: Vec::new(),
            strip_paths: Vec::new(),
            regenerate_command: String::new(),
            gate_sandbox: thegn_core::config::GateSandbox::Off,
            sign: false,
            rerere: false,
            refused: RefusedDrivers::default(),
            refusals: Mutex::new(BTreeMap::new()),
        };
        let count_path = counter.clone();
        let _scope = crate::fold_cancel::scope(move || {
            std::fs::metadata(&count_path).is_ok_and(|metadata| metadata.len() >= 2)
        });
        let mut diagnostics = String::new();
        let mut budget = DiagnosisBudget::new(8, Duration::from_secs(3600));
        let error = bisect_offender(
            &repo.dir,
            &adapter,
            &repo.out(&["rev-parse", "main"]),
            &repo.branch_set(),
            &config,
            &land_opts(&config, "main"),
            &mut DiagnosisState {
                diagnostics: &mut diagnostics,
                budget: &mut budget,
            },
        )
        .unwrap_err();
        assert!(matches!(
            error
                .downcast_ref::<BisectAborted>()
                .map(|aborted| &aborted.0),
            Some(GateVerdict::Error {
                class: GateErrorClass::Cancelled,
                ..
            })
        ));
        assert_eq!(std::fs::read_to_string(counter).unwrap().len(), 2);
    }

    #[test]
    fn diagnosis_deadline_bounds_an_active_prefix_gate() {
        let repo = Repo::new("prefix-deadline");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "slow.txt", "slow\n");
        let config = cfg("test ! -e slow.txt || sleep 30");
        if !repo.gate_supported_or_refused(&config) {
            return;
        }
        let adapter = PlumbingAdapter {
            history: CanonicalHistory::capture(&repo.dir).unwrap(),
            loc: GitLoc::Local(repo.dir.clone()),
            repo_root: repo.dir.clone(),
            regenerate_paths: Vec::new(),
            strip_paths: Vec::new(),
            regenerate_command: String::new(),
            gate_sandbox: thegn_core::config::GateSandbox::Off,
            sign: false,
            rerere: false,
            refused: RefusedDrivers::default(),
            refusals: Mutex::new(BTreeMap::new()),
        };
        let config = MergeQueueConfig {
            gate_timeout_secs: 0,
            gate_setup_timeout_secs: 0,
            ..config
        };
        let mut diagnostics = String::new();
        let mut budget = DiagnosisBudget::new(8, Duration::from_secs(2));
        let started = Instant::now();
        let result = bisect_offender(
            &repo.dir,
            &adapter,
            &repo.out(&["rev-parse", "main"]),
            &repo.branch_set(),
            &config,
            &land_opts(&config, "main"),
            &mut DiagnosisState {
                diagnostics: &mut diagnostics,
                budget: &mut budget,
            },
        )
        .unwrap();
        assert_eq!(result, None, "a budget timeout must blame no branch");
        assert!(started.elapsed() < Duration::from_secs(15));
        assert!(diagnostics.contains("[diagnosis] failure not localized within budget"));
    }

    #[test]
    fn diagnosis_timeout_uses_the_smaller_nonzero_limit_and_rounds_up() {
        assert_eq!(diagnosis_timeout(0, Duration::from_millis(1)), 1);
        assert_eq!(diagnosis_timeout(0, Duration::from_millis(1001)), 2);
        assert_eq!(diagnosis_timeout(5, Duration::from_secs(2)), 2);
        assert_eq!(diagnosis_timeout(1, Duration::from_secs(2)), 1);
    }

    #[test]
    fn base_gate_errors_are_not_cached_but_determinate_verdicts_are() {
        let mut budget = DiagnosisBudget::new(8, Duration::from_secs(3600));
        let base = "base-oid";
        let error = GateVerdict::Error {
            reason: "gate capture unavailable".into(),
            log: String::new(),
            phase: GatePhase::Gate,
            class: GateErrorClass::Capture,
        };

        budget.remember_base_verdict(base, &error);
        assert!(!budget.base_verdicts.contains_key(base));

        let passed = GateVerdict::Passed;
        budget.remember_base_verdict(base, &passed);
        assert_eq!(budget.base_verdicts.get(base), Some(&passed));

        let failed = GateVerdict::Failed { log: "red".into() };
        budget.remember_base_verdict(base, &failed);
        assert_eq!(budget.base_verdicts.get(base), Some(&failed));
    }

    #[test]
    fn persist_defensively_refuses_legacy_speculative_landed_entries() {
        let repo = Repo::new("malformed-report");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "candidate\n");
        let mut config = cfg("false");
        config.bisect_on_red = false;
        let mut report = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();
        report.landed = std::mem::take(&mut report.prepared);
        assert!(!report.advanced);
        assert_held_persistence(&repo, config, &report);
    }

    #[test]
    fn diagnostics_are_aggregate_bounded_and_keep_early_failure_context() {
        let mut diagnostics = String::new();
        record_gate(
            &mut diagnostics,
            "union",
            &GateVerdict::Failed {
                log: "union-marker".into(),
            },
        );
        record_gate(
            &mut diagnostics,
            "base",
            &GateVerdict::Failed {
                log: "base-marker".into(),
            },
        );
        for _ in 0..1000 {
            record_gate(
                &mut diagnostics,
                "prefix",
                &GateVerdict::Failed {
                    log: "\x1b\0\u{9b}é".repeat(5000),
                },
            );
        }
        assert!(diagnostics.len() <= 32 * 1024);
        assert!(diagnostics.contains("union-marker"));
        assert!(diagnostics.contains("base-marker"));
        assert!(diagnostics.contains("omitted"));
        assert!(
            !diagnostics
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
        );
    }

    #[test]
    fn diagnostic_marker_reservation_holds_at_exact_byte_boundaries() {
        // Exercise every UTF-8 alignment and near-boundary remaining capacity.
        for remaining in 0..100 {
            let marker = "\n[additional gate diagnostics omitted]\n";
            let target = 32 * 1024 - marker.len() - remaining;
            let mut diagnostics = "x".repeat(target);
            record_gate(
                &mut diagnostics,
                "union",
                &GateVerdict::Failed {
                    log: "é".repeat(60),
                },
            );
            record_gate(
                &mut diagnostics,
                "base",
                &GateVerdict::Failed { log: "tail".into() },
            );
            assert!(diagnostics.len() <= 32 * 1024, "remaining={remaining}");
            assert!(diagnostics.ends_with(marker));
        }
    }

    #[test]
    fn union_provenance_reserves_a_truncation_marker() {
        let mut diagnostics = "x".repeat(32 * 1024 - 10);
        let plan = empty_plan("tip");

        record_gate_sources(&mut diagnostics, "base", &plan);

        assert!(diagnostics.len() <= 32 * 1024);
        assert!(diagnostics.ends_with("\n[additional gate diagnostics omitted]\n"));
    }

    #[test]
    fn union_provenance_keeps_complete_sources_and_its_truncation_notice_near_the_cap() {
        let mut diagnostics = "u".repeat(30 * 1024);
        let mut plan = empty_plan("tip");
        for index in 0..36 {
            plan.landed.push(thegn_core::fold::Landed {
                branch: Branch {
                    name: format!("source-branch-{index:02}"),
                    tip: format!("{index:040x}"),
                },
                commit: "commit".into(),
            });
        }

        record_gate_sources(&mut diagnostics, "base", &plan);

        assert!(diagnostics.len() <= 32 * 1024);
        assert!(diagnostics.contains("[union provenance] target base base; sources"));
        assert!(diagnostics.contains("source-branch-00="));
        assert!(diagnostics.contains("[source list truncated]"));
        // The source line reserves the omission marker's room, so it fits whole.
        assert!(diagnostics.ends_with("[source list truncated]\n"));
    }

    #[test]
    fn exhaustion_then_gate_append_stays_bounded_at_a_utf8_boundary() {
        let mut diagnostics = format!("{}é", "x".repeat(32 * 1024 - 62));
        let mut budget = DiagnosisBudget::new(0, Duration::from_secs(3600));

        budget.record_exhaustion(&mut diagnostics);
        record_gate(
            &mut diagnostics,
            "union",
            &GateVerdict::Failed {
                log: "é".repeat(40),
            },
        );

        assert!(diagnostics.len() <= 32 * 1024);
        assert!(diagnostics.ends_with("\n[additional gate diagnostics omitted]\n"));
        assert!(std::str::from_utf8(diagnostics.as_bytes()).is_ok());
    }

    #[test]
    fn host_execution_header_is_included_in_the_diagnostic_byte_budget() {
        let mut diagnostics = "x".repeat(32 * 1024 - 20);
        record_gate(
            &mut diagnostics,
            "union",
            &GateVerdict::Failed {
                log: format!(
                    "{}{}",
                    thegn_core::gate::HOST_EXECUTION_LOG_HEADER,
                    "gate output"
                ),
            },
        );

        assert!(diagnostics.len() <= 32 * 1024);
        assert!(diagnostics.starts_with(thegn_core::gate::HOST_EXECUTION_LOG_HEADER));
        assert!(diagnostics.ends_with("\n[additional gate diagnostics omitted]\n"));
    }

    #[test]
    fn diagnosis_exhaustion_is_bounded_near_the_diagnostic_cap() {
        let mut diagnostics = "x".repeat(32 * 1024 - 60);
        let mut budget = DiagnosisBudget::new(0, Duration::from_secs(3600));

        budget.record_exhaustion(&mut diagnostics);

        assert!(diagnostics.len() <= 32 * 1024);
        // 48 bytes fit within the 60 left, so the line is kept whole, unmarked.
        assert!(diagnostics.ends_with("[diagnosis] failure not localized within budget\n"));
        assert!(budget.exhausted_recorded);
    }

    #[test]
    fn gate_diagnostics_drop_bidi_formatting_and_preserve_readable_unicode() {
        for c in [
            '\u{061c}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}',
            '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ] {
            let mut diagnostics = String::new();
            record_gate(
                &mut diagnostics,
                "union",
                &GateVerdict::Failed {
                    log: format!("before{c}after\n\t日本語 café"),
                },
            );
            assert!(diagnostics.contains("beforeafter"));
            assert!(!diagnostics.contains(c));
            assert!(diagnostics.contains("\n\t日本語 café"));
        }
    }

    #[test]
    fn explicit_manual_fold_can_land_with_auto_land_disabled_and_noop_succeeds() {
        let repo = Repo::new("manual-auto-off");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "candidate\n");
        let mut config = cfg("true");
        config.auto_land = false;
        let report = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();
        assert!(report.advanced);
        assert!(report.prepared.is_empty());
        assert_eq!(report.landed.len(), 1);
        assert!(report.request_result().is_ok());
        let private = tempfile::tempdir().unwrap();
        let worktree = private.path().join("candidate");
        git(
            &repo.dir,
            &["worktree", "add", worktree.to_str().unwrap(), "b1"],
        );
        let db = Db::open_at(&private.path().join("test.db")).unwrap();
        let candidates = Candidates {
            branches: repo.branch_set(),
            skipped_dirty: Vec::new(),
            identities: HashMap::new(),
            pending_snapshots: HashSet::new(),
            worktrees: HashMap::from([("b1".into(), worktree.to_string_lossy().into_owned())]),
        };
        config.organize_folders = false;
        let observations = observe_outcomes(&db, &candidates).unwrap();
        persist(&config, &repo.dir, &db, &candidates, &report, &observations).unwrap();
        let rows = db.list_merge_queue().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, "landed");
        assert_eq!(
            rows[0].result_oid.as_deref(),
            Some(report.final_tip.as_str())
        );
        assert_eq!(repo.out(&["rev-parse", "main"]), report.final_tip);
        let noop = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();
        assert!(!noop.advanced);
        assert!(noop.landed.is_empty());
        assert!(noop.prepared.is_empty());
        assert!(noop.request_result().is_ok());
    }

    /// Build a repo where branch `b1` and `main` both bump `Cargo.lock` (so the
    /// fold conflicts ONLY on the lockfile), plus a disjoint file on `b1`.
    fn regen_repo(tag: &str) -> Repo {
        let repo = Repo::new(tag);
        repo.commit("Cargo.lock", "base\n", "c0 lock");
        git(&repo.dir, &["checkout", "-q", "-b", "b1"]);
        repo.commit("a.txt", "a\n", "b1 add");
        repo.commit("Cargo.lock", "b1\n", "b1 lock");
        git(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit("Cargo.lock", "mainline\n", "main lock"); // diverge the lockfile
        repo
    }

    #[test]
    fn driver_capture_combines_both_output_streams() {
        use std::process::Stdio;

        let mut command = std::process::Command::new("sh");
        command
            .args(["-c", "printf stdout-marker; printf stderr-marker >&2"])
            .stdin(Stdio::null());

        let DriverRun::Completed { status, log } =
            run_driver_command(command, Duration::from_secs(5))
        else {
            panic!("capture should complete");
        };
        assert!(status.success());
        assert!(log.contains("stdout-marker"));
        assert!(log.contains("stderr-marker"));
    }

    #[test]
    fn regeneration_rejects_an_unrelated_history_merge_and_cleans_up() {
        let repo = Repo::new("regen-unrelated");
        repo.commit("Cargo.lock", "main lock\n", "main lock");
        let main_oid = repo.out(&["rev-parse", "main"]);

        git(&repo.dir, &["checkout", "--orphan", "other"]);
        repo.commit("Cargo.lock", "other lock\n", "other lock");
        let other_oid = repo.out(&["rev-parse", "HEAD"]);

        let tree = regenerate_merge(
            &repo.dir,
            &main_oid,
            &other_oid,
            &["Cargo.lock".into()],
            "true",
            DRIVER_SUBPROCESS_TIMEOUT,
            &[],
            Default::default(),
        );
        assert!(
            tree.is_none(),
            "unrelated histories must not return ours' tree"
        );
        let worktrees = repo.out(&["worktree", "list", "--porcelain"]);
        assert!(
            !worktrees.contains("tg-foldregen-"),
            "regeneration scratch worktree leaked: {worktrees}"
        );
    }

    #[test]
    fn regeneration_checkout_treats_pathspec_magic_filename_literally() {
        let repo = Repo::new("regen-literal-pathspec");
        if !repo.history_supported_or_refused() {
            return;
        }
        let path = ":(glob)*.lock";
        std::fs::write(repo.dir.join(path), "base\n").unwrap();
        git(&repo.dir, &["--literal-pathspecs", "add", "--", path]);
        git(
            &repo.dir,
            &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "seed"],
        );
        git(&repo.dir, &["checkout", "-q", "-b", "incoming"]);
        std::fs::write(repo.dir.join(path), "incoming\n").unwrap();
        git(&repo.dir, &["--literal-pathspecs", "add", "--", path]);
        git(
            &repo.dir,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "incoming",
            ],
        );
        let theirs = repo.out(&["rev-parse", "HEAD"]);
        git(&repo.dir, &["checkout", "-q", "main"]);
        std::fs::write(repo.dir.join(path), "ours\n").unwrap();
        git(&repo.dir, &["--literal-pathspecs", "add", "--", path]);
        git(
            &repo.dir,
            &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "ours"],
        );
        let ours = repo.out(&["rev-parse", "HEAD"]);

        let tree = regenerate_merge(
            &repo.dir,
            &ours,
            &theirs,
            &[path.into()],
            // Output must stay inside the conflict set (regenerate_merge
            // refuses untracked output), so rewrite the conflicted file itself.
            "test \"$(cat -- ':(glob)*.lock')\" = incoming && printf 'regenerated\\n' > ':(glob)*.lock'",
            DRIVER_SUBPROCESS_TIMEOUT,
            &[],
            // Host execution: the sealed default needs an admitted gate config.
            thegn_core::config::GateSandbox::Off,
        );
        let tree = tree.expect("regeneration should observe the incoming file");
        assert_eq!(
            repo.out(&["show", &format!("{tree}:{path}")]),
            "regenerated"
        );
    }

    #[test]
    fn slow_regeneration_command_obeys_the_subprocess_deadline() {
        let repo = regen_repo("regen-timeout");
        if !repo.history_supported_or_refused() {
            return;
        }
        let ours = repo.out(&["rev-parse", "main"]);
        let theirs = repo.out(&["rev-parse", "b1"]);
        let started = Instant::now();
        let tree = regenerate_merge(
            &repo.dir,
            &ours,
            &theirs,
            &["Cargo.lock".into()],
            "sleep 30",
            Duration::from_secs(1),
            &[],
            Default::default(),
        );
        assert!(tree.is_none());
        assert!(started.elapsed() < Duration::from_secs(10));
        let worktrees = repo.out(&["worktree", "list", "--porcelain"]);
        assert!(!worktrees.contains("tg-foldregen-"), "{worktrees}");
    }

    #[test]
    fn regenerable_lockfile_conflict_auto_lands_with_regenerate_command() {
        let repo = regen_repo("regen-land");
        if !repo.history_supported_or_refused() {
            return;
        }
        let mut c = cfg("true");
        c.regenerate_command = "printf 'regenerated\\n' > Cargo.lock".into();

        let report = run_fold(&c, &repo.dir, repo.branch_set()).unwrap();
        assert!(report.advanced, "the regenerable branch should land");
        assert_eq!(
            report
                .landed
                .iter()
                .map(|l| l.branch.as_str())
                .collect::<Vec<_>>(),
            ["b1"]
        );
        assert!(report.deferred.is_empty());
        // main carries the regenerated lockfile and the disjoint file.
        assert_eq!(repo.out(&["show", "main:Cargo.lock"]), "regenerated");
        let files = repo.out(&["ls-tree", "-r", "--name-only", "main"]);
        assert!(files.contains("a.txt"), "{files}");
    }

    #[test]
    fn snapshot_only_conflict_lands_through_regenerate_command() {
        let repo = Repo::new("regen-snapshot");
        if !repo.history_supported_or_refused() {
            return;
        }
        let snapshot = "docs/api/control-v1.json";
        std::fs::create_dir_all(repo.dir.join("docs/api")).unwrap();
        repo.commit(snapshot, "base\n", "c0 snapshot");
        repo.feature("b1", snapshot, "b1\n");
        repo.commit(snapshot, "mainline\n", "main snapshot");
        let mut c = cfg("true");
        c.regenerate_paths = vec![snapshot.into()];
        // The guard fails the command, and so defers b1, when the conflict set
        // does not arrive.
        c.regenerate_command = format!(
            "[ \"$THEGN_REGENERATE_PATHS\" = {snapshot} ] && printf '{{}}\\n' > {snapshot}"
        );

        let report = run_fold(&c, &repo.dir, repo.branch_set()).unwrap();
        assert!(report.advanced, "the snapshot conflict should land");
        assert_eq!(
            report
                .landed
                .iter()
                .map(|l| l.branch.as_str())
                .collect::<Vec<_>>(),
            ["b1"]
        );
        assert!(report.deferred.is_empty());
        assert_eq!(repo.out(&["show", &format!("main:{snapshot}")]), "{}");
    }

    #[test]
    fn regenerate_command_receives_every_conflicted_path() {
        let repo = Repo::new("regen-conflict-set");
        if !repo.history_supported_or_refused() {
            return;
        }
        let paths = ["Cargo.lock", "gen.json"];
        for path in paths {
            repo.commit(path, "base\n", "seed");
        }
        repo.feature_multi(
            "b1",
            &[
                ("Cargo.lock", "b1\n", "b1 lock"),
                ("gen.json", "b1\n", "b1 gen"),
            ],
        );
        for path in paths {
            repo.commit(path, "mainline\n", "main change");
        }

        let tree = regenerate_merge(
            &repo.dir,
            &repo.out(&["rev-parse", "main"]),
            &repo.out(&["rev-parse", "b1"]),
            &paths.map(String::from),
            "printf '%s' \"$THEGN_REGENERATE_PATHS\" > Cargo.lock",
            DRIVER_SUBPROCESS_TIMEOUT,
            &[],
            thegn_core::config::GateSandbox::Off,
        )
        .expect("the regeneration should succeed");
        assert_eq!(
            repo.out(&["show", &format!("{tree}:Cargo.lock")]),
            "Cargo.lock\ngen.json"
        );
    }

    #[test]
    fn configured_driver_on_unrelated_path_still_regenerates_lockfile_conflict() {
        let repo = regen_repo("regen-unrelated-driver");
        if !repo.history_supported_or_refused() {
            return;
        }
        git(
            &repo.dir,
            &["config", "merge.unrelated.driver", "false %O %A %B %L %P"],
        );
        repo.commit(
            ".gitattributes",
            "unrelated.txt merge=unrelated\n",
            "unrelated driver path",
        );
        let mut config = cfg("true");
        config.regenerate_command = "printf 'regenerated\\n' > Cargo.lock".into();

        let report = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();
        assert!(
            report.advanced,
            "lockfile conflict should regenerate: {report:?}"
        );
        assert_eq!(repo.out(&["show", "main:Cargo.lock"]), "regenerated");
        assert!(report.deferred.is_empty(), "{report:?}");
    }

    #[test]
    fn driver_config_probe_failure_holds_every_candidate() {
        let repo = Repo::new("driver-probe-failure");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("feat", "feature.txt", "feature\n");
        let original = repo.out(&["rev-parse", "main"]);
        use std::io::Write;
        let mut config_file = std::fs::OpenOptions::new()
            .append(true)
            .open(repo.dir.join(".git/config"))
            .unwrap();
        writeln!(config_file, "\n[merge \"bad=name\"]\n\tdriver = false").unwrap();
        let candidates = repo.branch_set();
        let report = run_fold(&cfg(""), &repo.dir, candidates.clone()).unwrap();
        assert!(
            !report.advanced,
            "probe failure must hold the fold: {report:?}"
        );
        assert_eq!(
            report.unprepared,
            candidates
                .iter()
                .map(|branch| branch.name.clone())
                .collect::<Vec<_>>()
        );
        assert!(
            matches!(
                report.gate,
                GateOutcome::Errored {
                    class: Some(GateErrorClass::Preparation),
                    ..
                }
            ),
            "{report:?}"
        );
        assert_eq!(repo.out(&["rev-parse", "main"]), original);
        assert!(matches!(
            attempt_land(
                &cfg(""),
                &repo.dir,
                "feat",
                &GitLoc::Local(repo.dir.clone())
            )
            .unwrap(),
            AttemptOutcome::GateError {
                class: GateErrorClass::Preparation,
                phase: GatePhase::Preparation,
                ..
            }
        ));
    }

    #[test]
    fn private_rerere_replays_a_trained_resolution() {
        let repo = Repo::new("private-rerere-replay");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.commit("data.txt", "base\n", "seed data");
        git(&repo.dir, &["checkout", "-q", "-b", "feat"]);
        repo.commit("data.txt", "feature\n", "feature edit");
        let theirs = repo.out(&["rev-parse", "HEAD"]);
        git(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit("data.txt", "main\n", "main edit");
        let ours = repo.out(&["rev-parse", "HEAD"]);
        let cache = rerere::Cache::open(&repo.dir).expect("private cache should open");
        let scratch = ScratchDirectory::create("tg-rerere-fixture-").unwrap();
        let path = scratch.path().to_path_buf();
        let path_s = path.to_string_lossy().to_string();
        assert!(util::git_ok(
            &repo.dir,
            &["worktree", "add", "--detach", &path_s, &ours]
        ));
        let merge_run = run_driver_merge(
            &path,
            &[
                "-c",
                "rerere.enabled=false",
                "merge",
                "--no-commit",
                "--no-ff",
                &theirs,
            ],
            Duration::from_secs(30),
        );
        assert!(
            matches!(merge_run, DriverRun::Completed { ref status, .. } if status.code() == Some(1))
        );
        std::fs::write(path.join("data.txt"), "trained resolution\n").unwrap();
        git(&path, &["add", "data.txt"]);
        git(
            &path,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "resolution",
            ],
        );
        let merge = util::git_out(&path, &["rev-parse", "HEAD"]).unwrap();
        git(&repo.dir, &["update-ref", "refs/keep/resolution", &merge]);
        remove_scratch_worktree(&repo.dir, scratch);
        rerere::train_from_history(&cache, &repo.dir, &merge, &merge, &[]);
        assert!(
            std::fs::read_to_string(cache.gitdir.join("thegn-trained"))
                .unwrap()
                .contains(&merge)
        );

        let MergeTreeOutcome::Conflict { tree, paths } = CliGit
            .merge_tree(&GitLoc::Local(repo.dir.clone()), &ours, &theirs)
            .unwrap()
        else {
            panic!("fixture must conflict before cached resolution");
        };
        let resolved = driver_merge(
            &repo.dir,
            &ours,
            &theirs,
            &tree,
            &paths,
            DriverMergeOpts {
                rerere: Some(&cache),
                timeout: Duration::from_secs(30),
                overrides: None,
            },
        );
        let resolved = resolved.expect("trained private resolution should replay");
        assert_eq!(
            repo.out(&["show", &format!("{resolved}:data.txt")]),
            "trained resolution"
        );
        assert!(!repo.dir.join(".git/rr-cache").exists());
        let rr = cache.gitdir.join("rr-cache");
        assert_eq!(std::fs::read_dir(rr).unwrap().count(), 1);
        let entry = std::fs::read_dir(cache.gitdir.join("rr-cache"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert!(
            entry.join("postimage").is_file(),
            "training must record a postimage"
        );
    }

    #[test]
    fn regeneration_lands_when_incoming_branch_renames_a_tracked_file() {
        let repo = Repo::new("regen-rename");
        repo.commit("Cargo.lock", "base\n", "c0 lock");
        git(&repo.dir, &["checkout", "-q", "-b", "b1"]);
        git(&repo.dir, &["mv", "base.txt", "renamed.txt"]);
        repo.commit("a.txt", "a\n", "b1 add");
        repo.commit("Cargo.lock", "b1\n", "b1 lock");
        git(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit("Cargo.lock", "mainline\n", "main lock");
        if !repo.history_supported_or_refused() {
            return;
        }
        let mut c = cfg("true");
        c.regenerate_command = "printf 'regenerated\\n' > Cargo.lock".into();

        let report = run_fold(&c, &repo.dir, repo.branch_set()).unwrap();

        assert!(
            report.advanced,
            "rename must not block lockfile regeneration"
        );
        assert_eq!(report.landed.len(), 1);
        assert_eq!(report.landed[0].branch, "b1");
        let files = repo.out(&["ls-tree", "-r", "--name-only", "main"]);
        assert!(files.lines().any(|path| path == "renamed.txt"), "{files}");
        assert!(!files.lines().any(|path| path == "base.txt"), "{files}");
    }

    #[test]
    fn regeneration_rejects_changes_to_unrelated_tracked_files() {
        let repo = regen_repo("regen-outside-tracked");
        if !repo.history_supported_or_refused() {
            return;
        }
        let mut c = cfg("");
        c.regenerate_command = "printf 'regenerated\\n' > Cargo.lock; printf evil > a.txt".into();

        let report = run_fold(&c, &repo.dir, repo.branch_set()).unwrap();
        assert!(
            !report.advanced,
            "undeclared tracked output must be rejected"
        );
        assert_eq!(report.deferred.len(), 1);
        assert_eq!(report.deferred[0].branch, "b1");
        assert_eq!(report.deferred[0].kind, ConflictKind::Regenerable);
        assert!(
            !repo
                .out(&["ls-tree", "-r", "--name-only", "main"])
                .lines()
                .any(|path| path == "a.txt")
        );
    }

    #[test]
    fn regeneration_rejects_unrelated_changes_staged_by_the_command() {
        let repo = regen_repo("regen-staged-outside");
        if !repo.history_supported_or_refused() {
            return;
        }
        let mut c = cfg("");
        c.regenerate_command =
            "printf 'regenerated\\n' > Cargo.lock; printf evil > a.txt; git add -- a.txt".into();

        let report = run_fold(&c, &repo.dir, repo.branch_set()).unwrap();
        assert!(
            !report.advanced,
            "staged undeclared output must be rejected"
        );
        assert_eq!(report.deferred.len(), 1);
        assert_eq!(report.deferred[0].branch, "b1");
        assert_eq!(report.deferred[0].kind, ConflictKind::Regenerable);
        assert!(
            !repo
                .out(&["ls-tree", "-r", "--name-only", "main"])
                .lines()
                .any(|path| path == "a.txt")
        );
    }

    #[test]
    fn regeneration_rejects_untracked_outputs() {
        let repo = regen_repo("regen-outside-untracked");
        if !repo.history_supported_or_refused() {
            return;
        }
        let mut c = cfg("");
        c.regenerate_command = "printf 'regenerated\\n' > Cargo.lock; touch stray.txt".into();

        let report = run_fold(&c, &repo.dir, repo.branch_set()).unwrap();
        assert!(
            !report.advanced,
            "undeclared untracked output must be rejected"
        );
        assert_eq!(report.deferred.len(), 1);
        assert_eq!(report.deferred[0].branch, "b1");
        assert_eq!(report.deferred[0].kind, ConflictKind::Regenerable);
        assert!(
            !repo
                .out(&["ls-tree", "-r", "--name-only", "main"])
                .lines()
                .any(|path| path == "stray.txt")
        );
    }

    #[test]
    fn scratch_worktree_cleanup_does_not_follow_replaced_symlink() {
        if !crate::platform::gate_path::verified_workspace_supported() {
            return;
        }
        let repo = Repo::new("scratch-symlink-victim");
        let scratch = ScratchDirectory::create("tg-drivermerge-test-").unwrap();
        let path = scratch.path().to_path_buf();
        let moved = path.with_file_name(format!(
            "{}-owned",
            path.file_name().unwrap().to_string_lossy()
        ));
        git(
            &repo.dir,
            &[
                "worktree",
                "add",
                "--detach",
                path.to_str().unwrap(),
                "main",
            ],
        );
        std::fs::rename(&path, &moved).unwrap();
        let victim = tempfile::tempdir().unwrap();
        crate::platform::gate_path::history_test_symlink(victim.path(), &path).unwrap();

        remove_scratch_worktree(&repo.dir, scratch);

        assert!(gate_quarantines().iter().any(|(workspace, reason)| {
            workspace == &path && reason == "scratch worktree identity changed"
        }));
        assert!(victim.path().is_dir(), "victim directory must remain");
        assert!(std::fs::read_dir(victim.path()).unwrap().next().is_none());
        // Repair only this test's deliberately moved registration and owned dir.
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir_all(&moved).unwrap();
        git(&repo.dir, &["worktree", "prune"]);
    }

    #[test]
    fn scratch_worktree_cleanup_removes_tree_and_registration_without_following_links() {
        if !crate::platform::gate_path::verified_workspace_supported() {
            return;
        }
        let repo = Repo::new("scratch-descriptor-cleanup");
        let scratch = ScratchDirectory::create("tg-drivermerge-test-").unwrap();
        let path = scratch.path().to_path_buf();
        git(
            &repo.dir,
            &[
                "worktree",
                "add",
                "--detach",
                path.to_str().unwrap(),
                "main",
            ],
        );
        let victim = tempfile::Builder::new()
            .prefix("tg-scratch-victim-")
            .tempdir_in(std::fs::canonicalize(std::env::temp_dir()).unwrap())
            .unwrap();
        let victim_file = victim.path().join("sentinel");
        std::fs::write(&victim_file, b"keep").unwrap();
        crate::platform::gate_path::history_test_symlink(victim.path(), &path.join("victim-link"))
            .unwrap();
        let readonly = path.join("nested-readonly");
        std::fs::create_dir(&readonly).unwrap();
        std::fs::write(readonly.join("payload"), b"remove").unwrap();
        let original_permissions = std::fs::metadata(&readonly).unwrap().permissions();
        let mut readonly_permissions = original_permissions.clone();
        readonly_permissions.set_readonly(true);
        std::fs::set_permissions(&readonly, readonly_permissions).unwrap();
        let gitfile = std::fs::read_to_string(path.join(".git")).unwrap();
        let admin = PathBuf::from(gitfile.trim().strip_prefix("gitdir: ").unwrap());
        let admin_name = admin.file_name().unwrap().to_owned();

        remove_scratch_worktree(&repo.dir, scratch);

        if readonly.exists() {
            std::fs::set_permissions(&readonly, original_permissions).unwrap();
        }
        assert!(!path.exists(), "owned scratch tree should be removed");
        assert!(victim.path().is_dir());
        assert_eq!(std::fs::read(&victim_file).unwrap(), b"keep");
        assert!(
            !repo
                .out(&["worktree", "list", "--porcelain"])
                .contains(path.to_str().unwrap()),
            "removed worktree must not remain registered"
        );
        assert!(!repo.dir.join(".git/worktrees").join(admin_name).exists());
        assert!(
            !gate_quarantines()
                .iter()
                .any(|(workspace, _)| workspace == &path)
        );
    }

    #[test]
    fn scratch_worktree_cleanup_refuses_a_mismatched_registration() {
        if !crate::platform::gate_path::verified_workspace_supported() {
            return;
        }
        let repo = Repo::new("scratch-registration-mismatch");
        let scratch = ScratchDirectory::create("tg-drivermerge-test-").unwrap();
        let path = scratch.path().to_path_buf();
        git(
            &repo.dir,
            &[
                "worktree",
                "add",
                "--detach",
                path.to_str().unwrap(),
                "main",
            ],
        );
        let gitfile = std::fs::read_to_string(path.join(".git")).unwrap();
        let admin = PathBuf::from(gitfile.trim().strip_prefix("gitdir: ").unwrap());
        let backlink = admin.join("gitdir");
        let original_backlink = std::fs::read_to_string(&backlink).unwrap();
        std::fs::write(&backlink, "/unrelated/.git\n").unwrap();

        remove_scratch_worktree(&repo.dir, scratch);

        assert!(
            path.is_dir(),
            "unverifiable registration must preserve checkout"
        );
        assert!(gate_quarantines().iter().any(|(workspace, reason)| {
            workspace == &path && reason.contains("registration unverifiable")
        }));
        std::fs::write(&backlink, original_backlink).unwrap();
        git(
            &repo.dir,
            &["worktree", "remove", "--force", path.to_str().unwrap()],
        );
    }

    #[test]
    fn regenerable_conflict_defers_without_a_regenerate_command() {
        let repo = regen_repo("regen-defer");
        if !repo.history_supported_or_refused() {
            return;
        }
        // cfg("") has regenerate_command = "" → no regeneration, just classify+defer.
        let report = run_fold(&cfg(""), &repo.dir, repo.branch_set()).unwrap();
        assert!(!report.advanced);
        assert_eq!(report.deferred.len(), 1);
        assert_eq!(report.deferred[0].branch, "b1");
        assert_eq!(report.deferred[0].kind, ConflictKind::Regenerable);
        assert!(
            report.request_result().is_err(),
            "conflict-only requested fold fails"
        );
    }

    #[test]
    fn advancing_main_fast_forwards_the_main_checkout_working_tree() {
        let repo = Repo::new("resync-clean");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "a\n");
        repo.feature("b2", "b.txt", "b\n");
        // Before the fold the main checkout holds only base.txt on disk.
        assert!(!repo.dir.join("a.txt").exists());

        let report = run_fold(&cfg("true"), &repo.dir, repo.branch_set()).unwrap();
        assert!(report.advanced);
        // The resync fast-forwarded the working tree in place, so the folded
        // files now exist on disk and `git status` is clean (no pending diff).
        assert!(repo.dir.join("a.txt").exists(), "a.txt not materialized");
        assert!(repo.dir.join("b.txt").exists(), "b.txt not materialized");
        assert_eq!(repo.out(&["status", "--porcelain"]), "");
    }

    #[test]
    fn resync_never_clobbers_uncommitted_work_in_the_main_checkout() {
        let repo = Repo::new("resync-dirty");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "a\n");
        // Genuine uncommitted edit in the main checkout.
        std::fs::write(repo.dir.join("base.txt"), "MY LOCAL EDIT\n").unwrap();

        let report = run_fold(&cfg("true"), &repo.dir, repo.branch_set()).unwrap();
        assert!(report.advanced, "the ref still advances");
        // The dirty edit survived — resync detected real work and skipped rather
        // than reset --hard over it.
        assert_eq!(
            std::fs::read_to_string(repo.dir.join("base.txt")).unwrap(),
            "MY LOCAL EDIT\n"
        );
    }

    // ── attempt_land (the single-branch primitive the queue driver uses) ──────

    #[test]
    fn attempt_land_lands_a_clean_branch() {
        let repo = Repo::new("al-clean");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "a\n");
        let before = repo.out(&["rev-parse", "main"]);

        match attempt_land(
            &cfg("true"),
            &repo.dir,
            "b1",
            &GitLoc::Local(repo.dir.clone()),
        )
        .unwrap()
        {
            AttemptOutcome::Landed { commit, .. } => assert!(!commit.is_empty()),
            o => panic!("expected Landed, got {o:?}"),
        }
        assert_ne!(repo.out(&["rev-parse", "main"]), before, "main advanced");
        assert!(repo.dir.join("a.txt").exists());
    }

    #[test]
    fn attempt_land_refuses_disabled_gate_without_a_matching_attestation() {
        let repo = Repo::new("al-gate-disabled");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "a\n");
        let before = repo.out(&["rev-parse", "main"]);

        let outcome =
            attempt_land(&cfg(""), &repo.dir, "b1", &GitLoc::Local(repo.dir.clone())).unwrap();

        assert!(matches!(
            outcome,
            AttemptOutcome::GateError {
                class: GateErrorClass::SetupFailed,
                phase: GatePhase::Gate,
                ..
            }
        ));
        assert_eq!(repo.out(&["rev-parse", "main"]), before);
    }

    #[test]
    fn attempt_land_reports_a_textual_conflict_without_moving_main() {
        let repo = Repo::new("al-conflict");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("bad", "base.txt", "changed\n");
        repo.commit("base.txt", "mainline\n", "main edits base");
        let before = repo.out(&["rev-parse", "main"]);

        match attempt_land(&cfg(""), &repo.dir, "bad", &GitLoc::Local(repo.dir.clone())).unwrap() {
            AttemptOutcome::Conflict { paths, .. } => {
                assert!(paths.iter().any(|p| p == "base.txt"))
            }
            o => panic!("expected Conflict, got {o:?}"),
        }
        assert_eq!(
            repo.out(&["rev-parse", "main"]),
            before,
            "main must not move"
        );
    }

    #[test]
    fn attempt_land_reports_gate_failure_and_holds_main() {
        let repo = Repo::new("al-gate");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "a\n");
        let before = repo.out(&["rev-parse", "main"]);
        if !repo.gate_supported_or_refused(&cfg("false")) {
            return;
        }

        match attempt_land(
            &cfg("false"),
            &repo.dir,
            "b1",
            &GitLoc::Local(repo.dir.clone()),
        )
        .unwrap()
        {
            AttemptOutcome::GateFailed { .. } => {}
            o => panic!("expected GateFailed, got {o:?}"),
        }
        assert_eq!(
            repo.out(&["rev-parse", "main"]),
            before,
            "red gate holds main"
        );
    }

    #[test]
    fn attempt_land_holds_at_ready_when_auto_land_is_off() {
        let repo = Repo::new("al-ready");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "a\n");
        let before = repo.out(&["rev-parse", "main"]);
        let mut c = cfg("true"); // green gate
        c.auto_land = false;
        if !repo.gate_supported_or_refused(&c) {
            return;
        }

        match attempt_land(&c, &repo.dir, "b1", &GitLoc::Local(repo.dir.clone())).unwrap() {
            AttemptOutcome::Ready { tip } => assert!(!tip.is_empty()),
            o => panic!("expected Ready, got {o:?}"),
        }
        assert_eq!(
            repo.out(&["rev-parse", "main"]),
            before,
            "ready does not land"
        );
    }

    #[test]
    fn attempt_land_is_uptodate_for_an_already_merged_branch() {
        let repo = Repo::new("al-uptodate");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "a\n");
        attempt_land(
            &cfg("true"),
            &repo.dir,
            "b1",
            &GitLoc::Local(repo.dir.clone()),
        )
        .unwrap(); // land it
        // A second attempt sees b1's tip already an ancestor of main.
        assert!(matches!(
            attempt_land(
                &cfg("true"),
                &repo.dir,
                "b1",
                &GitLoc::Local(repo.dir.clone())
            )
            .unwrap(),
            AttemptOutcome::UpToDate { .. }
        ));
    }

    #[test]
    fn attempt_land_pinned_refuses_a_branch_that_moved_after_verification() {
        let repo = Repo::new("al-pinned-moved");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature_multi("b1", &[("a.txt", "a\n", "one"), ("b.txt", "b\n", "two")]);
        let verified = repo.out(&["rev-parse", "b1~1"]);
        let before = repo.out(&["rev-parse", "main"]);

        let outcome = attempt_land_pinned(
            &cfg("true"),
            &repo.dir,
            "b1",
            &GitLoc::Local(repo.dir.clone()),
            &verified,
        )
        .unwrap();
        assert!(matches!(
            &outcome,
            AttemptOutcome::GateError {
                class: GateErrorClass::SourceMoved,
                phase: GatePhase::Preparation,
                ..
            }
        ));
        if let AttemptOutcome::GateError { reason, .. } = &outcome {
            assert!(reason.contains("thegn merge add"));
            assert!(!reason.contains("thegn merge drain"));
        }
        assert_eq!(repo.out(&["rev-parse", "main"]), before);
    }

    #[test]
    fn attempt_land_pinned_lands_the_verified_tip() {
        let repo = Repo::new("al-pinned-current");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature_multi("b1", &[("a.txt", "a\n", "one"), ("b.txt", "b\n", "two")]);
        let verified = repo.out(&["rev-parse", "b1"]);
        let before = repo.out(&["rev-parse", "main"]);

        assert!(matches!(
            attempt_land_pinned(
                &cfg("true"),
                &repo.dir,
                "b1",
                &GitLoc::Local(repo.dir.clone()),
                &verified,
            )
            .unwrap(),
            AttemptOutcome::Landed { .. }
        ));
        assert_ne!(repo.out(&["rev-parse", "main"]), before);
    }

    #[test]
    fn attempt_land_trusted_skips_gate_when_disabled_and_attestation_matches() {
        let repo = Repo::new("al-trusted-current");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "a\n");
        let verified = repo.out(&["rev-parse", "b1"]);
        let trusted_base = repo.out(&["rev-parse", "main"]);
        let mut config = cfg("");
        config.gate_on = false;

        assert!(matches!(
            attempt_land_trusted(
                &config,
                &repo.dir,
                "b1",
                &GitLoc::Local(repo.dir.clone()),
                &verified,
                &trusted_base,
            )
            .unwrap(),
            AttemptOutcome::Landed { .. }
        ));
    }

    #[test]
    fn stale_trusted_target_falls_back_to_gate_and_refuses_when_gate_is_disabled() {
        let repo = Repo::new("al-trusted-moved-base");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("b1", "a.txt", "a\n");
        let verified = repo.out(&["rev-parse", "b1"]);
        let trusted_base = repo.out(&["rev-parse", "main"]);
        repo.commit("main.txt", "main\n", "main moved");
        let before = repo.out(&["rev-parse", "main"]);
        let config = cfg("");

        assert!(matches!(
            attempt_land_trusted(
                &config,
                &repo.dir,
                "b1",
                &GitLoc::Local(repo.dir.clone()),
                &verified,
                &trusted_base,
            )
            .unwrap(),
            AttemptOutcome::GateError {
                reason,
                class: GateErrorClass::SetupFailed,
                phase: GatePhase::Gate,
                ..
            } if reason.contains("`gate_on = false`")
        ));
        assert_eq!(repo.out(&["rev-parse", "main"]), before);
    }

    #[test]
    fn landed_identity_derivation_covers_merge_octopus_absorbed_and_unmerged_shapes() {
        let repo = Repo::new("landed-identity-shapes");
        if !repo.history_supported_or_refused() {
            return;
        }

        // Every case below passes the MOVED-ON target tip, never the integration
        // commit itself. With target == the expected answer, the newest and the
        // oldest commit in the range coincide and the assertion cannot tell the
        // approved definition apart from "return the target tip" — which is how a
        // `--reverse --max-count=1` implementation (git applies the bound first,
        // so it returns the newest) passed while being wrong on every real row.
        repo.feature("plain", "plain.txt", "plain\n");
        let plain_tip = repo.out(&["rev-parse", "refs/heads/plain"]);
        git(
            &repo.dir,
            &["merge", "--no-ff", "-q", "-m", "plain merge", "plain"],
        );
        let plain_merge = repo.out(&["rev-parse", "HEAD"]);
        repo.commit("after-plain.txt", "after\n", "after plain merge");
        let moved_on = repo.out(&["rev-parse", "HEAD"]);
        assert_ne!(moved_on, plain_merge, "the target must have moved on");
        assert_eq!(
            derive_landed_commit(&repo.dir, &plain_tip, &moved_on).unwrap(),
            plain_merge
        );

        repo.feature("oct-one", "oct-one.txt", "oct-one\n");
        repo.feature("oct-tip", "oct-tip.txt", "oct-tip\n");
        let oct_tip = repo.out(&["rev-parse", "refs/heads/oct-tip"]);
        git(
            &repo.dir,
            &[
                "merge",
                "--no-ff",
                "-q",
                "-m",
                "octopus merge",
                "oct-one",
                "oct-tip",
            ],
        );
        let octopus = repo.out(&["rev-parse", "HEAD"]);
        let octopus_parents = repo.out(&["rev-list", "--parents", "-n", "1", "HEAD"]);
        assert!(
            octopus_parents.split_whitespace().nth(2) != Some(oct_tip.as_str()),
            "the fixture must keep the tested tip out of parent slot 2"
        );
        repo.commit("after-oct.txt", "after\n", "after octopus merge");
        let moved_on = repo.out(&["rev-parse", "HEAD"]);
        assert_ne!(moved_on, octopus, "the target must have moved on");
        assert_eq!(
            derive_landed_commit(&repo.dir, &oct_tip, &moved_on).unwrap(),
            octopus
        );

        // Absorbed: the tip is carried in by another branch, so NO commit has it
        // as a parent. This is the shape of three of the four real rows.
        repo.feature("absorbed", "absorbed.txt", "absorbed\n");
        let absorbed_tip = repo.out(&["rev-parse", "refs/heads/absorbed"]);
        git(&repo.dir, &["checkout", "-q", "-b", "carrier", "absorbed"]);
        repo.commit("carrier.txt", "carrier\n", "carrier commit");
        let carrier_tip = repo.out(&["rev-parse", "HEAD"]);
        git(&repo.dir, &["checkout", "-q", "main"]);
        git(
            &repo.dir,
            &["merge", "--no-ff", "-q", "-m", "carry", "carrier"],
        );
        let carry_merge = repo.out(&["rev-parse", "HEAD"]);
        repo.commit("after-carry.txt", "after\n", "after carry merge");
        let moved_on = repo.out(&["rev-parse", "HEAD"]);
        assert_ne!(moved_on, carry_merge, "the target must have moved on");
        // No merge has the absorbed tip as a parent — the `carry` merge's parents
        // are main and `carrier_tip`, not the tip itself — so the identity is the
        // tip, which is already on the target. Naming `carrier_tip` or the oldest
        // commit on the ancestry path would attribute this branch's landing to an
        // unrelated commit that merely follows it.
        assert_eq!(
            derive_landed_commit(&repo.dir, &absorbed_tip, &moved_on).unwrap(),
            absorbed_tip
        );
        assert_ne!(absorbed_tip, carrier_tip);

        repo.feature("unmerged", "unmerged.txt", "unmerged\n");
        let unmerged_tip = repo.out(&["rev-parse", "refs/heads/unmerged"]);
        let target = repo.out(&["rev-parse", "refs/heads/main"]);
        assert!(derive_landed_commit(&repo.dir, &unmerged_tip, &target).is_err());
    }

    #[test]
    fn landed_identity_derivation_covers_fast_forward_after_target_moves_on() {
        let repo = Repo::new("landed-identity-fast-forward");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.feature("fast-forward", "fast-forward.txt", "fast-forward\n");
        let branch_tip = repo.out(&["rev-parse", "refs/heads/fast-forward"]);
        git(&repo.dir, &["merge", "--ff-only", "-q", "fast-forward"]);
        repo.commit("after-fast-forward.txt", "after\n", "after fast-forward");
        let target = repo.out(&["rev-parse", "HEAD"]);
        assert_eq!(
            derive_landed_commit(&repo.dir, &branch_tip, &target).unwrap(),
            branch_tip,
            "a fast-forward landing must retain the branch tip as its identity"
        );
    }

    fn install_failing_post_checkout(repo: &Repo) {
        let hooks = repo._worktree.path().join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hooks, std::fs::Permissions::from_mode(0o700)).unwrap();
            let hook = hooks.join("post-checkout");
            std::fs::write(
                &hook,
                "#!/bin/sh\nprintf hit > \"$(git rev-parse --git-common-dir)/post-checkout-marker\"\nexit 1\n",
            )
            .unwrap();
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        #[cfg(not(unix))]
        {
            std::fs::write(hooks.join("post-checkout"), "exit 1\n").unwrap();
        }
        let hooks = hooks.to_str().unwrap();
        git(&repo.dir, &["config", "core.hooksPath", hooks]);
    }

    fn scratch_registrations(repo: &Repo) -> Vec<String> {
        std::fs::read_dir(repo.dir.join(".git/worktrees"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "exercise real git worktree-add failure"
    )]
    fn failed_worktree_add_with_populated_scratch_is_removed_with_its_registration() {
        let repo = Repo::new("failed-add-cleanup");
        if !crate::platform::gate_path::verified_workspace_supported() {
            return;
        }
        install_failing_post_checkout(&repo);
        let scratch = ScratchDirectory::create("tg-drivermerge-").unwrap();
        let path = scratch.path().to_path_buf();
        let path_s = path.to_string_lossy().to_string();
        let output = util::git_cmd(&repo.dir)
            .args(["worktree", "add", "--detach", &path_s, "main"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "post-checkout hook must fail");
        assert!(repo.dir.join(".git/post-checkout-marker").is_file());
        assert!(
            path.join(".git").is_file(),
            "hook failure must leave a worktree"
        );
        assert!(!scratch_registrations(&repo).is_empty());

        cleanup_failed_scratch_add(&repo.dir, scratch);

        assert!(
            !path.exists(),
            "failed-add worktree directory must be removed"
        );
        assert!(
            !repo
                .out(&["worktree", "list", "--porcelain"])
                .contains("tg-drivermerge-")
        );
        assert!(scratch_registrations(&repo).is_empty());
        assert!(
            !gate_runner::poisoned_gate_workspaces()
                .iter()
                .any(|(workspace, _)| workspace == &path)
        );
    }

    #[test]
    fn driver_merge_failed_add_leaves_no_worktree_behind() {
        let repo = Repo::new("driver-failed-add-cleanup");
        if !crate::platform::gate_path::verified_workspace_supported() {
            return;
        }
        repo.feature("feature", "feature.txt", "feature\n");
        // Keep the add failure independent of hooks: the fence disables hooks,
        // but Git must still reject a nonexistent commit as the worktree target.
        let ours = "missing-driver-merge-target";
        let theirs = repo.out(&["rev-parse", "feature"]);
        let tree = repo.out(&["rev-parse", "main^{tree}"]);
        install_failing_post_checkout(&repo);

        assert!(
            driver_merge(
                &repo.dir,
                ours,
                &theirs,
                &tree,
                &[],
                DriverMergeOpts {
                    rerere: None,
                    timeout: Duration::from_secs(3),
                    overrides: None
                },
            )
            .is_none()
        );
        assert!(!repo.dir.join(".git/post-checkout-marker").exists());
        assert!(
            !repo
                .out(&["worktree", "list", "--porcelain"])
                .contains("tg-drivermerge-")
        );
        assert!(scratch_registrations(&repo).is_empty());
    }

    #[test]
    fn failed_add_cleanup_quarantines_a_swapped_scratch() {
        let repo = Repo::new("failed-add-swapped");
        if !crate::platform::gate_path::verified_workspace_supported() {
            return;
        }
        let scratch = ScratchDirectory::create("tg-drivermerge-").unwrap();
        let path = scratch.path().to_path_buf();
        let displaced = path.with_extension("displaced");
        std::fs::rename(&path, &displaced).unwrap();
        std::fs::create_dir(&path).unwrap();

        cleanup_failed_scratch_add(&repo.dir, scratch);

        assert!(path.is_dir(), "replacement path must be preserved");
        assert!(displaced.is_dir(), "original scratch must remain untouched");
        assert!(
            gate_runner::poisoned_gate_workspaces()
                .iter()
                .any(|(workspace, _)| workspace == &path)
        );
        std::fs::remove_dir(&path).unwrap();
        std::fs::remove_dir(&displaced).unwrap();
    }

    #[test]
    fn failed_add_cleanup_ignores_a_scratch_git_already_removed() {
        let repo = Repo::new("failed-add-already-removed");
        if !crate::platform::gate_path::verified_workspace_supported() {
            return;
        }
        let scratch = ScratchDirectory::create("tg-drivermerge-").unwrap();
        let path = scratch.path().to_path_buf();
        std::fs::remove_dir(&path).unwrap();

        cleanup_failed_scratch_add(&repo.dir, scratch);

        assert!(!path.exists());
        assert!(
            !gate_runner::poisoned_gate_workspaces()
                .iter()
                .any(|(workspace, _)| workspace == &path)
        );
    }

    #[test]
    fn failed_add_cleanup_removes_partial_directory_without_gitfile() {
        let repo = Repo::new("failed-add-partial");
        if !crate::platform::gate_path::verified_workspace_supported() {
            return;
        }
        let scratch = ScratchDirectory::create("tg-drivermerge-").unwrap();
        let path = scratch.path().to_path_buf();
        std::fs::write(path.join("partial"), "partial").unwrap();

        cleanup_failed_scratch_add(&repo.dir, scratch);

        assert!(!path.exists(), "partial scratch directory must be removed");
        assert!(scratch_registrations(&repo).is_empty());
    }

    #[test]
    fn gate_phase_and_error_class_wire_names_are_distinct_snake_case() {
        let phases =
            [GatePhase::Preparation, GatePhase::Setup, GatePhase::Gate].map(GatePhase::as_str);
        assert_eq!(phases, ["preparation", "setup", "gate"]);
        let classes = [
            GateErrorClass::Timeout,
            GateErrorClass::Spawn,
            GateErrorClass::Killed,
            GateErrorClass::SetupFailed,
            GateErrorClass::Capture,
            GateErrorClass::Poisoned,
            GateErrorClass::Preparation,
            GateErrorClass::Signing,
            GateErrorClass::SourceMoved,
            GateErrorClass::Cancelled,
        ]
        .map(GateErrorClass::as_str);
        assert_eq!(
            classes,
            [
                "timeout",
                "spawn",
                "killed",
                "setup_failed",
                "capture",
                "poisoned",
                "preparation",
                "signing",
                "source_moved",
                "cancelled",
            ]
        );
    }

    #[test]
    fn driver_refusal_survives_a_red_gate() {
        let repo = Repo::new("driver-refusal-red-gate");
        if !repo.history_supported_or_refused() {
            return;
        }
        let counter = repo.dir.join("driver-count");
        let driver = format!(
            "printf x >> {}; printf driver > %A",
            thegn_core::util::sh_quote(&counter.to_string_lossy())
        );
        repo.commit(".gitattributes", "data.txt merge=takeours\n", "attrs");
        repo.commit("data.txt", "one\ntwo\nthree\n", "seed");
        git(&repo.dir, &["checkout", "-q", "-b", "feat"]);
        repo.commit("data.txt", "ONE\ntwo\nthree\n", "feature edit");
        git(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit("data.txt", "one\ntwo\nTHREE\n", "main edit");
        git(&repo.dir, &["config", "merge.takeours.driver", &driver]);
        repo.feature("clean", "c.txt", "c\n");
        let original = repo.out(&["rev-parse", "main"]);
        let mut config = cfg("exit 1");
        config.bisect_on_red = false;
        if !repo.gate_supported_or_refused(&cfg("true")) {
            return;
        }

        let report = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();

        assert!(
            !report.advanced,
            "red gate must keep main unchanged: {report:?}"
        );
        assert!(
            matches!(&report.gate, GateOutcome::Failed { .. }),
            "{report:?}"
        );
        assert_eq!(repo.out(&["rev-parse", "main"]), original);
        let feat = report
            .deferred
            .iter()
            .find(|entry| entry.branch == "feat")
            .expect("refused feature branch must be deferred");
        assert!(
            feat.driver_refusal.as_deref().is_some_and(|reason| {
                reason.contains("data.txt") && reason.contains("takeours")
            })
        );
        assert!(!counter.exists(), "refused custom driver ran");
    }

    #[test]
    fn driver_refusal_survives_a_cas_error() {
        let repo = Repo::new("driver-refusal-cas-error");
        if !repo.history_supported_or_refused() {
            return;
        }
        let counter = repo.dir.join("driver-count");
        let driver = format!(
            "printf x >> {}; printf driver > %A",
            thegn_core::util::sh_quote(&counter.to_string_lossy())
        );
        repo.commit(".gitattributes", "data.txt merge=takeours\n", "attrs");
        repo.commit("data.txt", "one\ntwo\nthree\n", "seed");
        git(&repo.dir, &["checkout", "-q", "-b", "feat"]);
        repo.commit("data.txt", "ONE\ntwo\nthree\n", "feature edit");
        git(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit("data.txt", "one\ntwo\nTHREE\n", "main edit");
        git(&repo.dir, &["config", "merge.takeours.driver", &driver]);
        repo.feature("clean", "c.txt", "c\n");
        let original = repo.out(&["rev-parse", "main"]);
        let config = cfg("true");
        let report = run_fold_with_cas(&config, &repo.dir, repo.branch_set(), |_, _, _, _, _| {
            Err(anyhow::anyhow!("cas boom"))
        })
        .unwrap();

        assert!(matches!(
            &report.gate,
            GateOutcome::Errored {
                class: Some(GateErrorClass::Preparation),
                ..
            }
        ));
        assert!(
            !report.advanced,
            "CAS error must not advance main: {report:?}"
        );
        assert_eq!(repo.out(&["rev-parse", "main"]), original);
        let feat = report
            .deferred
            .iter()
            .find(|entry| entry.branch == "feat")
            .expect("refused feature branch must be deferred");
        assert!(
            feat.driver_refusal.as_deref().is_some_and(|reason| {
                reason.contains("data.txt") && reason.contains("takeours")
            })
        );
        assert!(!counter.exists(), "refused custom driver ran");
    }

    #[test]
    fn cancellation_during_driver_merge_leaves_no_merge_state() {
        if thegn_core::sandbox_backend::host_os() == thegn_core::sandbox_backend::HostOs::Windows {
            return;
        }
        let repo = Repo::new("driver-cancel-cleanup");
        repo.commit(".gitattributes", "data.txt merge=slow\n", "attrs");
        repo.commit("data.txt", "base\n", "seed");
        git(&repo.dir, &["checkout", "-q", "-b", "feat"]);
        repo.commit("data.txt", "feat\n", "feature edit");
        git(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit("data.txt", "main\n", "main edit");
        let ours = repo.out(&["rev-parse", "main"]);
        let theirs = repo.out(&["rev-parse", "feat"]);
        let MergeTreeOutcome::Conflict { tree, paths } = CliGit
            .merge_tree(&GitLoc::Local(repo.dir.clone()), &ours, &theirs)
            .unwrap()
        else {
            panic!("fixture must produce a merge-tree conflict");
        };
        let marker = repo.dir.join("driver-started");
        let driver = format!(
            "printf x >> {}; sleep 30; true %O %A %B %L %P",
            thegn_core::util::sh_quote(&marker.to_string_lossy())
        );
        git(&repo.dir, &["config", "merge.slow.driver", &driver]);
        let marker_path = marker.clone();
        let _scope = crate::fold_cancel::scope(move || {
            std::fs::metadata(&marker_path).is_ok_and(|metadata| metadata.len() > 0)
        });
        let started = Instant::now();

        let result = driver_merge(
            &repo.dir,
            &ours,
            &theirs,
            &tree,
            &paths,
            DriverMergeOpts {
                rerere: None,
                timeout: Duration::from_secs(600),
                overrides: None,
            },
        );

        assert!(result.is_none(), "cancelled driver merge must defer");
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(std::fs::metadata(&marker).unwrap().len(), 1);
        assert!(
            !repo
                .out(&["worktree", "list", "--porcelain"])
                .contains("tg-drivermerge-")
        );
        assert!(
            repo.out(&["rev-parse", "-q", "--verify", "MERGE_HEAD"])
                .is_empty()
        );
    }
    #[test]
    fn fold_imports_a_shared_resolution_read_only() {
        let repo = Repo::new("rerere-shared-read");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.commit("data.txt", "base\n", "seed");
        git(&repo.dir, &["checkout", "-q", "-b", "feat"]);
        repo.commit("data.txt", "feature\n", "feature edit");
        git(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit("data.txt", "main\n", "main edit");
        git(&repo.dir, &["config", "rerere.enabled", "true"]);
        let theirs = repo.out(&["rev-parse", "feat"]);
        let merge = run_driver_merge(
            &repo.dir,
            &["merge", "--no-commit", "--no-ff", &theirs],
            Duration::from_secs(30),
        );
        assert!(
            matches!(merge, DriverRun::Completed { ref status, .. } if status.code() == Some(1))
        );
        std::fs::write(repo.dir.join("data.txt"), "shared resolution\n").unwrap();
        git(&repo.dir, &["add", "data.txt"]);
        git(
            &repo.dir,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "resolution",
            ],
        );
        git(&repo.dir, &["reset", "-q", "--hard", "HEAD^"]);
        let shared = repo.dir.join(".git/rr-cache");
        fn snapshot(
            root: &Path,
        ) -> std::collections::BTreeMap<PathBuf, (u64, std::time::SystemTime)> {
            fn visit(
                root: &Path,
                dir: &Path,
                out: &mut std::collections::BTreeMap<PathBuf, (u64, std::time::SystemTime)>,
            ) {
                for entry in std::fs::read_dir(dir).unwrap() {
                    let path = entry.unwrap().path();
                    let metadata = std::fs::symlink_metadata(&path).unwrap();
                    out.insert(
                        path.strip_prefix(root).unwrap().to_path_buf(),
                        (metadata.len(), metadata.modified().unwrap()),
                    );
                    if metadata.is_dir() {
                        visit(root, &path, out);
                    }
                }
            }
            let mut out = std::collections::BTreeMap::new();
            visit(root, root, &mut out);
            out
        }
        assert!(
            std::fs::read_dir(&shared).unwrap().next().is_some(),
            "fixture must populate the shared rerere cache"
        );
        let before = snapshot(&shared);

        let mut config = cfg("true");
        config.rerere = true;
        let report = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();

        assert!(
            report.advanced,
            "shared resolution should be imported: {report:?}"
        );
        assert_eq!(repo.out(&["show", "main:data.txt"]), "shared resolution");
        assert_eq!(
            snapshot(&shared),
            before,
            "shared rr-cache paths, sizes, and mtimes must stay stable"
        );
    }

    #[test]
    fn fold_merge_never_writes_the_shared_rr_cache() {
        let repo = Repo::new("rerere-shared-write");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.commit("Cargo.lock", "base\n", "seed");
        repo.feature("feat", "Cargo.lock", "feature\n");
        repo.commit("Cargo.lock", "main\n", "main edit");
        git(&repo.dir, &["config", "rerere.enabled", "true"]);
        let mut config = cfg("");
        config.regenerate_command = "false".into();

        let report = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();

        assert!(
            !report.advanced,
            "unresolved conflict must defer: {report:?}"
        );
        assert!(!repo.dir.join(".git/rr-cache").exists());
    }

    #[test]
    fn shared_preimage_without_postimage_is_not_imported() {
        let repo = Repo::new("rerere-shared-preimage-only");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.commit("data.txt", "base\n", "seed");
        repo.feature("feat", "data.txt", "feature\n");
        repo.commit("data.txt", "main\n", "main edit");
        git(&repo.dir, &["config", "rerere.enabled", "true"]);
        let theirs = repo.out(&["rev-parse", "feat"]);
        let merge = run_driver_merge(
            &repo.dir,
            &["merge", "--no-commit", "--no-ff", &theirs],
            Duration::from_secs(30),
        );
        assert!(
            matches!(merge, DriverRun::Completed { ref status, .. } if status.code() == Some(1))
        );
        git(&repo.dir, &["rerere"]);
        git(&repo.dir, &["reset", "-q", "--hard", "HEAD"]);
        let shared = repo.dir.join(".git/rr-cache");
        let entry = std::fs::read_dir(&shared)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert!(entry.join("preimage").is_file());
        assert!(!entry.join("postimage").exists());

        let cache = rerere::Cache::open(&repo.dir).expect("private rerere cache should open");
        rerere::import_shared(&cache, &repo.dir);
        assert!(
            !cache
                .gitdir
                .join("rr-cache")
                .join(entry.file_name().unwrap())
                .exists(),
            "a shared preimage without a postimage must not create a private cache entry"
        );

        let config = MergeQueueConfig {
            rerere: true,
            ..cfg("")
        };
        let report = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();
        assert!(
            report.deferred.iter().any(|item| item.branch == "feat"),
            "{report:?}"
        );
    }

    #[test]
    fn shared_resolution_replaces_a_deferred_private_preimage() {
        let repo = Repo::new("rerere-deferred-shared-resolution");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.commit("data.txt", "base\n", "seed");
        repo.feature("feat", "data.txt", "feature\n");
        repo.commit("data.txt", "main\n", "main edit");
        git(&repo.dir, &["config", "rerere.enabled", "true"]);
        let mut config = cfg("true");
        config.rerere = true;

        let first = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();
        assert!(
            first.deferred.iter().any(|item| item.branch == "feat"),
            "the first fold should defer and record only a private preimage: {first:?}"
        );
        let cache = rerere::Cache::open(&repo.dir).expect("private rerere cache should open");
        let private_rr = cache.gitdir.join("rr-cache");
        assert!(
            std::fs::read_dir(&private_rr)
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| entry.path().join("preimage").is_file()
                    && !entry.path().join("postimage").exists()),
            "deferred conflict should leave a private preimage-only entry"
        );
        drop(cache);

        let theirs = repo.out(&["rev-parse", "feat"]);
        let merge = run_driver_merge(
            &repo.dir,
            &["merge", "--no-commit", "--no-ff", &theirs],
            Duration::from_secs(30),
        );
        assert!(
            matches!(merge, DriverRun::Completed { ref status, .. } if status.code() == Some(1))
        );
        std::fs::write(repo.dir.join("data.txt"), "shared resolution\n").unwrap();
        git(&repo.dir, &["add", "data.txt"]);
        git(
            &repo.dir,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "record shared resolution",
            ],
        );
        git(&repo.dir, &["reset", "-q", "--hard", "HEAD^"]);

        let second = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();
        assert!(second.advanced, "shared resolution should land: {second:?}");
        assert_eq!(repo.out(&["show", "main:data.txt"]), "shared resolution");
    }

    #[test]
    fn shared_symlink_postimage_is_not_imported() {
        let repo = Repo::new("rerere-shared-symlink");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.commit("data.txt", "base\n", "seed");
        repo.feature("feat", "data.txt", "feature\n");
        repo.commit("data.txt", "main\n", "main edit");
        git(&repo.dir, &["config", "rerere.enabled", "true"]);
        let theirs = repo.out(&["rev-parse", "feat"]);
        let merge = run_driver_merge(
            &repo.dir,
            &["merge", "--no-commit", "--no-ff", &theirs],
            Duration::from_secs(30),
        );
        assert!(
            matches!(merge, DriverRun::Completed { ref status, .. } if status.code() == Some(1))
        );
        std::fs::write(repo.dir.join("data.txt"), "shared resolution\n").unwrap();
        git(&repo.dir, &["add", "data.txt"]);
        git(
            &repo.dir,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "resolution",
            ],
        );
        git(&repo.dir, &["reset", "-q", "--hard", "HEAD^"]);
        let shared = repo.dir.join(".git/rr-cache");
        let entry = std::fs::read_dir(&shared)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let postimage = entry.join("postimage");
        std::fs::remove_file(&postimage).unwrap();
        let outside = repo._state.path().join("outside-rerere-postimage");
        std::fs::write(&outside, "shared resolution\n").unwrap();
        if crate::platform::gate_path::history_test_symlink(&outside, &postimage).is_err() {
            return;
        }

        let config = MergeQueueConfig {
            rerere: true,
            ..cfg("")
        };
        let report = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();
        assert!(
            report.deferred.iter().any(|item| item.branch == "feat"),
            "{report:?}"
        );
        assert_eq!(
            std::fs::read_to_string(outside).unwrap(),
            "shared resolution\n"
        );
    }

    #[test]
    fn landed_resolution_merge_trains_the_private_cache() {
        let repo = Repo::new("rerere-landed-training");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.commit("data.txt", "base\n", "seed");
        git(&repo.dir, &["checkout", "-q", "-b", "feat"]);
        repo.commit("data.txt", "feature\n", "feature edit");
        git(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit("data.txt", "main\n", "main edit");
        let main_edit = repo.out(&["rev-parse", "HEAD"]);
        git(&repo.dir, &["checkout", "-q", "feat"]);
        let conflict = run_driver_merge(
            &repo.dir,
            &["merge", "--no-commit", "--no-ff", &main_edit],
            Duration::from_secs(30),
        );
        assert!(
            matches!(conflict, DriverRun::Completed { ref status, .. } if status.code() == Some(1))
        );
        std::fs::write(repo.dir.join("data.txt"), "training resolution\n").unwrap();
        git(&repo.dir, &["add", "data.txt"]);
        git(
            &repo.dir,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "resolution merge",
            ],
        );
        let merge = repo.out(&["rev-parse", "HEAD"]);
        git(&repo.dir, &["update-ref", "refs/keep/training", &merge]);
        git(&repo.dir, &["checkout", "-q", "main"]);
        // A second conflict drives run_fold while keeping the resolution merge reachable
        // from the other side of the fold.
        git(&repo.dir, &["checkout", "-q", "-b", "trigger", &merge]);
        repo.commit("data.txt", "trigger\n", "trigger edit");
        git(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit("data.txt", "later main\n", "later main edit");
        let mut config = cfg("");
        config.rerere = true;
        let report = run_fold(
            &config,
            &repo.dir,
            vec![Branch {
                name: "trigger".into(),
                tip: repo.out(&["rev-parse", "trigger"]),
            }],
        )
        .unwrap();
        assert!(
            report.deferred.iter().any(|item| item.branch == "trigger"),
            "fold conflict should defer after training: {report:?}"
        );
        let cache = rerere::Cache::open(&repo.dir).expect("private cache should exist");
        assert!(
            std::fs::read_to_string(cache.gitdir.join("thegn-trained"))
                .unwrap()
                .contains(&merge)
        );
        let rr = std::fs::read_dir(cache.gitdir.join("rr-cache")).unwrap();
        assert!(
            rr.filter_map(Result::ok)
                .any(|entry| entry.path().join("postimage").is_file())
        );
    }

    #[test]
    fn held_private_rerere_lock_defers_the_conflict() {
        let repo = Repo::new("rerere-held-lock");
        if !repo.history_supported_or_refused() {
            return;
        }
        repo.commit("data.txt", "base\n", "seed");
        git(&repo.dir, &["checkout", "-q", "-b", "feat"]);
        repo.commit("data.txt", "feature\n", "feature edit");
        git(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit("data.txt", "main\n", "main edit");
        let cache = rerere::Cache::open(&repo.dir).expect("private rerere cache should open");
        // A held cache contains a usable resolution, so lock contention is the only reason
        // the fold below cannot land.
        let theirs = repo.out(&["rev-parse", "feat"]);
        git(&repo.dir, &["checkout", "-q", "main"]);
        let ours = repo.out(&["rev-parse", "HEAD"]);
        let scratch = ScratchDirectory::create("tg-rerere-lock-training-").unwrap();
        let scratch_path = scratch.path().to_path_buf();
        let scratch_s = scratch_path.to_string_lossy().to_string();
        assert!(util::git_ok(
            &repo.dir,
            &["worktree", "add", "--detach", &scratch_s, &ours]
        ));
        let merge = run_driver_merge(
            &scratch_path,
            &[
                "-c",
                "rerere.enabled=false",
                "merge",
                "--no-commit",
                "--no-ff",
                &theirs,
            ],
            Duration::from_secs(30),
        );
        assert!(
            matches!(merge, DriverRun::Completed { ref status, .. } if status.code() == Some(1))
        );
        std::fs::write(scratch_path.join("data.txt"), "shared resolution\n").unwrap();
        git(&scratch_path, &["add", "data.txt"]);
        git(
            &scratch_path,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "resolution",
            ],
        );
        let resolution = util::git_out(&scratch_path, &["rev-parse", "HEAD"]).unwrap();
        remove_scratch_worktree(&repo.dir, scratch);
        rerere::train_merge(&cache, &repo.dir, &ours, &theirs, &resolution, &[]).unwrap();
        let private_rr = std::fs::read_dir(cache.gitdir.join("rr-cache"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert!(private_rr.join("postimage").is_file());
        let mut config = cfg("");
        config.rerere = true;

        let report = run_fold(&config, &repo.dir, repo.branch_set()).unwrap();

        assert!(
            report.deferred.iter().any(|item| item.branch == "feat"),
            "{report:?}"
        );
        drop(cache);
    }

    #[test]
    fn private_rerere_cache_is_capped_and_clears_stale_merge_rr() {
        let repo = Repo::new("rerere-entry-cap");
        if !repo.history_supported_or_refused() {
            return;
        }
        if thegn_core::sandbox_backend::host_os() == thegn_core::sandbox_backend::HostOs::Windows {
            return;
        }
        let cache = rerere::Cache::open(&repo.dir).unwrap();
        let rr_cache = cache.gitdir.join("rr-cache");
        std::fs::create_dir_all(&rr_cache).unwrap();
        for index in 0..1030 {
            let entry = rr_cache.join(format!("entry-{index:04}"));
            std::fs::create_dir(&entry).unwrap();
            std::fs::File::open(entry)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(index))
                .unwrap();
        }
        let scratch = ScratchDirectory::create("tg-rerere-cap-").unwrap();
        let path = scratch.path().to_path_buf();
        let path_s = path.to_string_lossy().to_string();
        assert!(util::git_ok(
            &repo.dir,
            &[
                "worktree",
                "add",
                "--detach",
                &path_s,
                &repo.out(&["rev-parse", "main"])
            ]
        ));
        std::fs::write(cache.gitdir.join("MERGE_RR"), b"stale\n").unwrap();

        cache
            .session(|session| session.step(&path, &["rerere"]))
            .unwrap();

        assert!(!cache.gitdir.join("MERGE_RR").exists());
        assert_eq!(std::fs::read_dir(&rr_cache).unwrap().count(), 1024);
        for index in 0..6 {
            assert!(!rr_cache.join(format!("entry-{index:04}")).exists());
        }
        assert!(rr_cache.join("entry-0006").exists());
        remove_scratch_worktree(&repo.dir, scratch);
    }

    #[test]
    fn shared_rerere_variants_are_imported() {
        let repo = Repo::new("rerere-shared-variants");
        if !repo.history_supported_or_refused() {
            return;
        }
        let shared = repo.dir.join(".git/rr-cache");
        let id = "a".repeat(40);
        let entry = shared.join(&id);
        std::fs::create_dir_all(&entry).unwrap();
        for name in [
            "preimage",
            "postimage",
            "preimage.1",
            "postimage.1",
            "preimage1",
            "postimage1",
        ] {
            std::fs::write(entry.join(name), name.as_bytes()).unwrap();
        }

        let cache = rerere::Cache::open(&repo.dir).unwrap();
        rerere::import_shared(&cache, &repo.dir);

        let imported = cache.gitdir.join("rr-cache").join(id);
        for name in ["preimage", "postimage", "preimage.1", "postimage.1"] {
            assert!(imported.join(name).is_file(), "missing imported {name}");
        }
        assert!(!imported.join("preimage1").exists());
        assert!(!imported.join("postimage1").exists());
    }

    #[test]
    fn failed_shared_postimage_write_leaves_no_half_import() {
        let repo = Repo::new("rerere-shared-write-failure");
        if !repo.history_supported_or_refused() {
            return;
        }
        let id = "b".repeat(40);
        let shared_entry = repo.dir.join(".git/rr-cache").join(&id);
        std::fs::create_dir_all(&shared_entry).unwrap();
        std::fs::write(shared_entry.join("preimage"), b"shared preimage").unwrap();
        std::fs::write(shared_entry.join("postimage"), b"shared postimage").unwrap();

        let cache = rerere::Cache::open(&repo.dir).unwrap();
        let private_entry = cache.gitdir.join("rr-cache").join(&id);
        std::fs::create_dir_all(&private_entry).unwrap();
        std::fs::write(private_entry.join("preimage"), b"deferred preimage").unwrap();
        let missing_target = private_entry.join("missing-postimage-target");
        let postimage = private_entry.join("postimage");
        if crate::platform::gate_path::history_test_symlink(&missing_target, &postimage).is_err() {
            return;
        }

        rerere::import_shared(&cache, &repo.dir);

        assert!(!private_entry.join("preimage").exists());
        assert!(std::fs::symlink_metadata(&postimage).is_ok());
        assert!(!missing_target.exists());
    }

    #[test]
    fn rerere_cache_status_is_read_only_and_counts_resolutions() {
        let repo = Repo::new("rerere-cache-status");
        if !repo.history_supported_or_refused() {
            return;
        }
        let expected_path = gate_base_for_repo(&repo.dir).join("rerere/git/rr-cache");
        let before = rerere::cache_status(&repo.dir).unwrap();
        assert_eq!(before.path, expected_path);
        assert!(!before.present);
        assert_eq!(before.entries, 0);
        assert_eq!(before.resolved, 0);
        assert!(!gate_base_for_repo(&repo.dir).join("rerere").exists());

        let cache = rerere::Cache::open(&repo.dir).unwrap();
        let rr_cache = cache.gitdir.join("rr-cache");
        for (id, resolution) in [
            ("c", Some("postimage")),
            ("d", Some("postimage.1")),
            ("e", None),
        ] {
            let entry = rr_cache.join(id.repeat(40));
            std::fs::create_dir_all(&entry).unwrap();
            std::fs::write(entry.join("preimage"), b"preimage").unwrap();
            if let Some(name) = resolution {
                std::fs::write(entry.join(name), b"resolution").unwrap();
            }
        }
        std::fs::create_dir_all(rr_cache.join("not-a-rerere-id")).unwrap();

        let after = rerere::cache_status(&repo.dir).unwrap();
        assert!(after.present);
        assert_eq!(after.entries, 3);
        assert_eq!(after.resolved, 2);
    }
}
