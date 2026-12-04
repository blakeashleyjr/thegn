//! `thegn wt prune --merged [--apply]` — native replacement for the
//! `wt_cleanup.py` script: remove merged, clean, idle lane worktrees and their
//! branches. The decision is `thegn_core::wt_prune`; this module gathers the
//! facts (in the CLI process only) and applies the verdicts through the same
//! teardown `wt rm --delete-branch --force` uses.
//!
//! Limitations: the live-process check scans `/proc` (Linux only; elsewhere it
//! sees nothing), and a worktree open in a running instance is not detected.
//! Active dispatches and explicit `keep` dispositions are checked, but merge
//! queue rows are not. Facts are re-checked per worktree immediately before its
//! removal, and a branch whose tip moved since planning is left alone.

use anyhow::{Context, Result, anyhow};
use std::collections::HashMap;
use std::path::Path;
use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::git_run::{GitOutcome, GitTextError};
use thegn_core::remote::GitLoc;
use thegn_core::store::NotificationStore;
use thegn_core::wt_prune::{self, PruneDecision, PruneFacts};
use thegn_core::{outln, util};

/// Args for `wt prune`.
#[derive(clap::Args, Clone)]
pub struct PruneArgs {
    /// Prune worktrees whose branch is already merged into the target
    /// (required in this release; other modes are reserved).
    #[arg(long)]
    pub merged: bool,
    /// Also prune branches whose commits are all patch-equivalent to the
    /// target, plus branches with no commits beyond it.
    #[arg(long)]
    pub cherry: bool,
    /// Branch the worktrees must be merged into (default: the repo's merge
    /// target, `[merge_queue] target_branch`, else its default branch).
    #[arg(long)]
    pub target: Option<String>,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MergeClass {
    Ancestor,
    PatchEquivalent,
    Empty,
    Unique,
    Unknown,
}

impl MergeClass {
    const fn code(self) -> &'static str {
        match self {
            Self::Ancestor => "ancestor",
            Self::PatchEquivalent => "patch-equivalent",
            Self::Empty => "empty",
            Self::Unique => "unique",
            Self::Unknown => "unknown",
        }
    }
}

/// Classify without allowing Git to walk an unbounded branch history. The
/// bounded rev-list count is checked before `git cherry` is run.
fn classify_branch(dir: &Path, branch: &str, target: &str) -> MergeClass {
    if branch.is_empty() {
        return MergeClass::Unknown;
    }
    let git = GitLoc::Local(dir.to_path_buf());
    let branch_tip = match git.git_text(&["rev-parse", "--verify", "-q", branch]) {
        Ok(tip) => tip,
        Err(_) => return MergeClass::Unknown,
    };
    let target_tip = match git.git_text(&["rev-parse", "--verify", "-q", target]) {
        Ok(tip) => tip,
        Err(_) => return MergeClass::Unknown,
    };
    if branch_tip == target_tip {
        return MergeClass::Empty;
    }
    if util::git_is_ancestor(dir, branch, target) == Some(true) {
        return MergeClass::Ancestor;
    }
    match git.git_text(&["merge-base", target, branch]) {
        Ok(base) if !base.is_empty() => {}
        _ => return MergeClass::Unknown,
    }
    let count = match git.git_text(&[
        "rev-list",
        "--count",
        &format!("--max-count={}", MAX_CHERRY_COMMITS + 1),
        &format!("{target}..{branch}"),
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
    match git.git_text(&["cherry", target, branch]) {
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

/// Gather the facts for one worktree. Git read failures (status, target ref,
/// branch tip) are returned as errors; only an absent branch ref reads as no
/// tip. `git merge-base --is-ancestor` failures still count against removal.
fn facts_for(
    path: &str,
    branch: &str,
    target: &str,
    root: &Path,
    provider_sandbox: bool,
    cherry_enabled: bool,
) -> Result<PruneFacts> {
    let class = classify_branch(Path::new(path), branch, target);
    facts_for_classified(
        path,
        branch,
        target,
        root,
        provider_sandbox,
        cherry_enabled,
        class,
    )
}

fn facts_for_classified(
    path: &str,
    branch: &str,
    target: &str,
    root: &Path,
    provider_sandbox: bool,
    cherry_enabled: bool,
    merge_class: MergeClass,
) -> Result<PruneFacts> {
    let dir = Path::new(path);
    let branch_opt = (!branch.is_empty()).then(|| branch.to_string());
    let ancestor_of_target = branch_opt
        .as_deref()
        .is_some_and(|b| util::git_is_ancestor(dir, b, target) == Some(true));
    let status = GitLoc::Local(dir.to_path_buf())
        .git_text(&["status", "--porcelain=v1", "--untracked-files=all"])
        .map_err(|error| anyhow!("git status --porcelain: {error}"))?;
    let dirty_path = wt_prune::status_dirty_path(&status);
    let tree_clean = dirty_path.is_none();
    let target_tip = GitLoc::Local(dir.to_path_buf())
        .git_text(&["rev-parse", "--verify", "-q", target])
        .map_err(|error| anyhow!("git rev-parse --verify -q {target}: {error}"))
        .with_context(|| format!("reading target ref {target}"))?;
    let tip_equals_target = match branch_opt.as_deref() {
        Some(branch) => branch_tip(dir, branch)?.is_some_and(|tip| tip == target_tip),
        None => false,
    };
    Ok(PruneFacts {
        path: path.to_string(),
        is_primary: Path::new(path) == root,
        is_target_branch: branch == target,
        branch: branch_opt,
        ancestor_of_target,
        patch_equivalent: merge_class == MergeClass::PatchEquivalent,
        empty: merge_class == MergeClass::Empty,
        cherry_enabled,
        tip_equals_target,
        tree_clean,
        dirty_path,
        live_cwd_pids: crate::platform::proc::pids_with_cwd_under(dir),
        held_by_session: false,
        provider_sandbox,
    })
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

pub fn run(cfg: &Config, args: PruneArgs) -> Result<()> {
    if !args.merged {
        anyhow::bail!(
            "wt prune needs a mode: pass --merged (remove worktrees already merged into the target)"
        );
    }
    let start = super::resolve_worktree(None);
    let Some(root) = thegn_core::repo::main_worktree(&start) else {
        anyhow::bail!("not a git repo: {}", start.display());
    };
    let target = match args.target.clone() {
        Some(t) => t,
        None => crate::integrate::resolve_target(&cfg.repo_merge_queue(&root), &root),
    };
    let root_s = root.to_string_lossy().into_owned();
    let db = Db::open()?;
    let mut branches: Vec<(String, String, Option<String>)> = Vec::new();
    let mut classes: HashMap<String, MergeClass> = HashMap::new();
    let mut skipped: Vec<(String, String)> = Vec::new();
    let mut facts: Vec<PruneFacts> = Vec::new();
    for worktree in super::list::collect(cfg)? {
        if worktree.repo != root_s {
            continue;
        }
        if !worktree.exists {
            skipped.push((worktree.path, "missing".to_string()));
            continue;
        }
        let gathered = gather_candidate(Path::new(&worktree.path), || {
            let tip = branch_tip(Path::new(&worktree.path), &worktree.branch)?;
            let provider_sandbox = !matches!(
                crate::provider_git::bound_offline(cfg, &worktree.path),
                Ok(crate::provider_git::OfflineBinding::Unbound)
            );
            let class = classify_branch(Path::new(&worktree.path), &worktree.branch, &target);
            let held_by_session = db.has_cleanup_dispatch(&worktree.path)?;
            let mut facts = facts_for_classified(
                &worktree.path,
                &worktree.branch,
                &target,
                &root,
                provider_sandbox,
                args.cherry,
                class,
            )?;
            facts.held_by_session = held_by_session;
            Ok::<_, anyhow::Error>((tip, facts, class))
        });
        match gathered {
            Ok((tip, worktree_facts, class)) => {
                classes.insert(worktree.path.clone(), class);
                branches.push((worktree.path, worktree.branch, tip));
                facts.push(worktree_facts);
            }
            Err(reason) => skipped.push((worktree.path, reason)),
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
    let (removable, kept) = wt_prune::counts(&plan);

    let mut failed: Vec<(String, String)> = Vec::new();
    let mut removed = 0usize;
    if args.apply {
        let tips: HashMap<String, Option<String>> = branches
            .iter()
            .map(|(p, _, t)| (p.clone(), t.clone()))
            .collect();
        let branch_of: HashMap<&str, &str> = branches
            .iter()
            .map(|(p, b, _)| (p.as_str(), b.as_str()))
            .collect();
        let out = apply_plan(
            &plan,
            &tips,
            &branch_of,
            cfg,
            &target,
            &root,
            &db,
            args.cherry,
            &mut |path, del| super::wt::rm_with(cfg, path, del, true, true, true, !args.json),
        );
        removed = out.removed;
        skipped.extend(out.skipped);
        failed = out.failed;
    }
    let kept = kept + skipped.len();

    if args.json {
        let items: Vec<serde_json::Value> = plan
            .iter()
            .map(|(path, d)| match d {
                PruneDecision::Remove { delete_branch } => serde_json::json!({
                    "path": path, "action": "remove", "delete_branch": delete_branch,
                    "class": classes.get(path).copied().unwrap_or(MergeClass::Unknown).code(),
                }),
                PruneDecision::Keep(r) => serde_json::json!({
                    "path": path, "action": "keep", "reason": r.code(),
                    "dirty_path": dirty_paths.get(path),
                    "class": classes.get(path).copied().unwrap_or(MergeClass::Unknown).code(),
                }),
            })
            .collect();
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
            let dirty_path = dirty_paths
                .get(path)
                .map(|dirty| format!(" ({dirty})"))
                .unwrap_or_default();
            outln!(
                "{}{} [{}]",
                wt_prune::render(path, d),
                dirty_path,
                class.code()
            );
        }
        for (path, why) in &skipped {
            thegn_core::msg::warn(&format!("kept {path}: {why}"));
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

/// Outcome of applying a plan.
#[derive(Default)]
struct Applied {
    removed: usize,
    /// Planned for removal but no longer safe at apply time.
    skipped: Vec<(String, String)>,
    failed: Vec<(String, String)>,
}

/// Remove every `Remove` entry. Each worktree's facts are recomputed right
/// before its removal and the removal is skipped unless the decision still
/// holds and the branch tip is unchanged since planning, so work written in
/// between is never destroyed. A failing removal does not stop the rest.
#[allow(clippy::too_many_arguments)] // test seam: every effect is injected
fn apply_plan(
    plan: &[(String, PruneDecision)],
    tips: &HashMap<String, Option<String>>,
    branch_of: &HashMap<&str, &str>,
    cfg: &Config,
    target: &str,
    root: &Path,
    db: &Db,
    cherry_enabled: bool,
    remove: &mut dyn FnMut(&str, bool) -> Result<()>,
) -> Applied {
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
        let fresh = match facts_for(path, branch, target, root, provider_sandbox, cherry_enabled) {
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
        let PruneDecision::Remove { delete_branch } = wt_prune::decide(&fresh) else {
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
        let planned_tip = tips.get(path).cloned().flatten();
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
        if planned_tip.is_none() || current_tip != planned_tip {
            out.skipped
                .push((path.clone(), "branch moved since planning".to_string()));
            continue;
        }
        match remove(path, delete_branch) {
            Ok(()) => out.removed += 1,
            Err(_) if !Path::new(path).is_dir() => {
                out.skipped.push((path.clone(), "missing".to_string()));
            }
            Err(why) => out.failed.push((path.clone(), format!("{why:#}"))),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::issue::{AgentDispatchStatus, NewDispatch};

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
                delete_branch: true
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
            &mut |p, d| {
                seen.push((p.to_string(), d));
                Ok(())
            },
        );
        assert_eq!(out.removed, 1);
        assert_eq!(seen, vec![(wt.to_str().unwrap().to_string(), true)]);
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
            &mut |_, _| {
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
            &mut |_, _| {
                called = true;
                Ok(())
            },
        );
        assert!(!called && out.removed == 0 && out.skipped.len() == 1);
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
            &mut |_, _| {
                called = true;
                Ok(())
            },
        );
        assert!(!called && out.skipped.len() == 1);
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
            &mut |_, _| {
                called = true;
                Ok(())
            },
        );
        assert!(!called);
        assert_eq!(out.skipped, vec![(path, "missing".to_string())]);
        assert!(out.failed.is_empty());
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
            &mut |path, _| {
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
            &mut |p, _| {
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
            target: None,
            apply: false,
            json: false,
        };
        let err = run(&Config::default(), args).unwrap_err().to_string();
        assert!(err.contains("--merged"), "{err}");
    }
}
