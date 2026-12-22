//! `thegn dispatch commit <row> --msg-file F [--trailer "Key: value"]...` (THE-1972).
//!
//! After a worker exits its changes sit uncommitted in the lane worktree. This
//! verb stages everything, commits with the given message plus trailers, and —
//! when a formatter pre-commit hook rewrote files and so failed the first
//! attempt — re-stages and retries exactly once. It never passes `--no-verify`.

use anyhow::{Context, Result, bail};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use thegn_core::commit_msg::{validate_trailer, with_trailers};
use thegn_core::db::Db;
use thegn_core::git_run::{GitOutcome, GitPolicy, git_run};
use thegn_core::issue::AgentDispatchStatus;
use thegn_core::outln;
use thegn_core::store::NotificationStore;

/// Hooks (formatters) can be slow; bound the whole git call, not just reads.
const COMMIT_GIT_DEADLINE: Duration = Duration::from_secs(900);

static NO_CANCEL: AtomicBool = AtomicBool::new(false);

/// What one `dispatch commit` did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CommitOutcome {
    pub committed: bool,
    pub sha: Option<String>,
    pub retried: bool,
}

fn git(worktree: &Path, args: &[&str], deadline: Duration) -> GitOutcome {
    git_run(worktree, args, &GitPolicy::read(deadline), &NO_CANCEL)
}

fn git_checked(worktree: &Path, args: &[&str], deadline: Duration) -> Result<()> {
    let outcome = git(worktree, args, deadline);
    if outcome.is_success() {
        Ok(())
    } else {
        bail!("git {}: {outcome}", args.first().copied().unwrap_or(""))
    }
}

/// True when the index differs from `HEAD`.
fn anything_staged(worktree: &Path, deadline: Duration) -> Result<bool> {
    // `diff --cached --quiet` exits 1 when something is staged. A configured
    // diff helper must not decide that either.
    match git(
        worktree,
        &[
            "diff",
            "--cached",
            "--quiet",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=none",
        ],
        deadline,
    ) {
        GitOutcome::Exit { code: Some(1), .. } => Ok(true),
        o if o.is_success() => Ok(false),
        other => bail!("git diff --cached: {other}"),
    }
}

fn is_hook_rejection(outcome: &GitOutcome) -> bool {
    matches!(outcome, GitOutcome::Exit { code: Some(code), .. } if *code != 0)
}

fn merge_is_pending(worktree: &Path, deadline: Duration) -> Result<bool> {
    match git(
        worktree,
        &["rev-parse", "--verify", "-q", "MERGE_HEAD"],
        deadline,
    ) {
        outcome if outcome.is_success() => Ok(true),
        GitOutcome::Exit { code: Some(1), .. } => Ok(false),
        other => bail!("git rev-parse MERGE_HEAD: {other}"),
    }
}

fn verify_worktree_root(worktree: &Path, deadline: Duration) -> Result<()> {
    let top = git(worktree, &["rev-parse", "--show-toplevel"], deadline)
        .into_text()
        .map_err(|error| anyhow::anyhow!("git rev-parse --show-toplevel: {error}"))?;
    let top = std::fs::canonicalize(top.trim()).context("canonicalizing Git worktree root")?;
    let path = std::fs::canonicalize(worktree).context("canonicalizing dispatch worktree")?;
    if path != top {
        bail!("dispatch path is not the root of its Git worktree");
    }
    Ok(())
}

/// Pure row validation: the worktree must be set, the worker finished, and
/// the directory still present.
fn check_row(id: i64, worktree_path: &str, status: AgentDispatchStatus) -> Result<&Path> {
    if worktree_path.trim().is_empty() {
        bail!("dispatch {id} has no worktree");
    }
    if matches!(
        status,
        AgentDispatchStatus::Spawning | AgentDispatchStatus::Running
    ) {
        bail!(
            "dispatch {id} is still {}; wait for the worker to exit before committing",
            status.as_str()
        );
    }
    let worktree = Path::new(worktree_path);
    if !worktree.is_dir() {
        bail!("dispatch {id}: worktree {} is gone", worktree.display());
    }
    Ok(worktree)
}

pub(crate) fn run(
    cfg: &thegn_core::config::Config,
    id: i64,
    msg_file: &Path,
    trailers: &[String],
    json: bool,
) -> Result<()> {
    let db = Db::open()?;
    let row = db
        .get_dispatch(id)?
        .ok_or_else(|| anyhow::anyhow!("no dispatch with id {id}"))?;
    let worktree = check_row(id, &row.worktree_path, row.status)?;
    let outcome = commit_in_with_policy(cfg, worktree, msg_file, trailers)?;
    if json {
        outln!(
            "{}",
            serde_json::json!({
                "committed": outcome.committed,
                "sha": outcome.sha,
                "retried": outcome.retried,
            })
        );
    } else if let Some(sha) = &outcome.sha {
        outln!("{sha}");
    } else {
        outln!("nothing to commit");
    }
    Ok(())
}

fn commit_in_with_policy(
    cfg: &thegn_core::config::Config,
    worktree: &Path,
    msg_file: &Path,
    trailers: &[String],
) -> Result<CommitOutcome> {
    let raw = std::fs::read_to_string(msg_file)
        .with_context(|| format!("reading message file {}", msg_file.display()))?;
    // Refuse here so the error names the caller's file, not the scrubbed
    // temporary copy that `commit_in` reads.
    if raw.trim().is_empty() {
        bail!("message file {} is empty", msg_file.display());
    }
    let scrubbed = super::scrub::scrub_outgoing(cfg, worktree, "pre-commit-lane", &raw)?;
    // The scrubbed text goes straight to the commit: writing it to a scratch
    // file only to read it back would add a file round trip per commit and
    // name that scratch file, not the operator's, in an empty-message error.
    commit_message_within(worktree, msg_file, &scrubbed, trailers, COMMIT_GIT_DEADLINE)
}

/// Stage everything in `worktree` and commit it; see the module docs.
#[cfg(test)]
pub(crate) fn commit_in(
    worktree: &Path,
    msg_file: &Path,
    trailers: &[String],
) -> Result<CommitOutcome> {
    commit_in_within(worktree, msg_file, trailers, COMMIT_GIT_DEADLINE)
}

#[cfg(test)]
fn commit_in_within(
    worktree: &Path,
    msg_file: &Path,
    trailers: &[String],
    deadline: Duration,
) -> Result<CommitOutcome> {
    let raw = std::fs::read_to_string(msg_file)
        .with_context(|| format!("reading message file {}", msg_file.display()))?;
    commit_message_within(worktree, msg_file, &raw, trailers, deadline)
}

/// Commit `raw` (the text of `msg_file`, which is named only in errors).
fn commit_message_within(
    worktree: &Path,
    msg_file: &Path,
    raw: &str,
    trailers: &[String],
    deadline: Duration,
) -> Result<CommitOutcome> {
    if raw.trim().is_empty() {
        bail!("message file {} is empty", msg_file.display());
    }
    let trailers = trailers
        .iter()
        .map(|t| validate_trailer(t).map_err(anyhow::Error::msg))
        .collect::<Result<Vec<_>>>()?;
    let message = with_trailers(raw, &trailers);
    let mut tmp = tempfile::NamedTempFile::new().context("creating temp message file")?;
    tmp.write_all(message.as_bytes())
        .context("writing temp message file")?;
    tmp.flush().context("writing temp message file")?;
    let tmp_path = tmp.path().to_string_lossy().into_owned();

    let _scope = thegn_core::util::GitWriteScope::begin();
    let nothing = |retried| CommitOutcome {
        committed: false,
        sha: None,
        retried,
    };
    verify_worktree_root(worktree, deadline)?;
    git_checked(worktree, &["add", "-A"], deadline)?;
    // A pending merge whose result equals `HEAD` stages nothing, but it still
    // has to be concluded with a merge commit.
    let staged_before = anything_staged(worktree, deadline)?;
    if !staged_before && !merge_is_pending(worktree, deadline)? {
        return Ok(nothing(false));
    }

    let commit_args = ["commit", "-q", "-F", tmp_path.as_str()];
    let mut retried = false;
    let first = git(worktree, &commit_args, deadline);
    if !first.is_success() {
        // Only a commit that Git itself rejected (a hook exiting non-zero) can
        // be a formatter rewrite. A timed-out or unsupervisable attempt is
        // reported as is: retrying would run the hung hook a second time.
        if !is_hook_rejection(&first) {
            bail!("git commit failed: {first}");
        }
        // `add -A` just staged everything, so unstaged tracked changes now
        // mean a hook rewrote files. `--quiet` exits 1 on a difference and
        // captures no output, so a huge rewrite cannot hit the stdout cap.
        // Dirty submodule contents are ignored: `add -A` cannot stage them,
        // so they are never a hook rewrite.
        // Configured diff helpers and text converters must not decide whether
        // Git's worktree comparison found a rewrite.
        let rewritten = match git(
            worktree,
            &[
                "diff",
                "--quiet",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=dirty",
            ],
            deadline,
        ) {
            GitOutcome::Exit { code: Some(1), .. } => true,
            o if o.is_success() => false,
            outcome => bail!("git diff --quiet: {outcome}"),
        };
        let staged_after_hook = anything_staged(worktree, deadline)?;
        // With nothing staged before (a merge with no changes of its own)
        // and nothing staged or rewritten since, the hook changed nothing.
        if !rewritten && (staged_after_hook || !staged_before) {
            bail!("git commit failed: {first}");
        }
        retried = true;
        git_checked(worktree, &["add", "-A"], deadline)?;
        // The formatter may have reverted the only change back to `HEAD`.
        if !anything_staged(worktree, deadline)? && !merge_is_pending(worktree, deadline)? {
            return Ok(nothing(true));
        }
        let second = git(worktree, &commit_args, deadline);
        if !second.is_success() {
            bail!("git commit failed after re-staging hook changes: {second}");
        }
    }
    let sha = git(worktree, &["rev-parse", "--short", "HEAD"], deadline)
        .into_text()
        .map(|s| s.trim().to_string())
        .map_err(|e| anyhow::anyhow!("git rev-parse: {e}"))?;
    Ok(CommitOutcome {
        committed: true,
        sha: Some(sha),
        retried,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture: waited git subprocess"
    )]
    fn sh_git(dir: &Path, args: &[&str]) -> String {
        let out = thegn_core::util::git_cmd(dir)
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn repo() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("wt");
        std::fs::create_dir_all(&root).unwrap();
        sh_git(&root, &["init", "-q"]);
        sh_git(&root, &["config", "user.email", "t@t"]);
        sh_git(&root, &["config", "user.name", "t"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        sh_git(&root, &["add", "-A"]);
        sh_git(&root, &["commit", "-q", "-m", "init"]);
        (dir, root)
    }

    fn msg(dir: &Path, text: &str) -> std::path::PathBuf {
        let p = dir.join("msg.txt");
        std::fs::write(&p, text).unwrap();
        p
    }

    #[test]
    fn dispatch_commit_check_row_refusals() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().to_string_lossy().into_owned();
        let e = check_row(1, "  ", AgentDispatchStatus::Spawning).unwrap_err();
        assert!(e.to_string().contains("no worktree"), "{e}");
        for st in [AgentDispatchStatus::Spawning, AgentDispatchStatus::Running] {
            let e = check_row(2, &p, st).unwrap_err();
            assert!(e.to_string().contains("still"), "{e}");
        }
        let gone = dir.path().join("missing").to_string_lossy().into_owned();
        let e = check_row(3, &gone, AgentDispatchStatus::Spawning).unwrap_err();
        assert!(e.to_string().contains("still"), "{e}");
        let st = AgentDispatchStatus::Done;
        let e = check_row(4, &gone, st).unwrap_err();
        assert!(e.to_string().contains("gone"), "{e}");
        assert_eq!(check_row(5, &p, st).unwrap(), dir.path());
    }

    #[test]
    fn dispatch_commit_nothing_to_commit() {
        let _state = crate::testenv::IsolatedState::new();
        let (dir, root) = repo();
        let m = msg(dir.path(), "feat: x\n");
        let out = commit_in(&root, &m, &[]).unwrap();
        assert_eq!(
            out,
            CommitOutcome {
                committed: false,
                sha: None,
                retried: false
            }
        );
    }

    #[test]
    fn dispatch_commit_plain_with_trailer() {
        let _state = crate::testenv::IsolatedState::new();
        let (dir, root) = repo();
        std::fs::write(root.join("b.txt"), "new\n").unwrap();
        let m = msg(dir.path(), "feat: x\n");
        let out = commit_in(&root, &m, &["Claude-Session: s1".into()]).unwrap();
        assert!(out.committed && !out.retried && out.sha.is_some());
        let body = sh_git(&root, &["log", "-1", "--format=%B"]);
        assert!(body.contains("feat: x") && body.contains("Claude-Session: s1"));
    }

    #[test]
    fn dispatch_commit_retries_once_after_hook_rewrite() {
        let _state = crate::testenv::IsolatedState::new();
        let (dir, root) = repo();
        let hook = root.join(".git/hooks/pre-commit");
        std::fs::write(
            &hook,
            "#!/bin/sh\nif [ ! -f .git/hook-ran ]; then\n  touch .git/hook-ran\n  echo formatted >> a.txt\n  exit 1\nfi\nexit 0\n",
        )
        .unwrap();
        crate::managed_tool::make_executable(&hook).unwrap();
        std::fs::write(root.join("a.txt"), "changed\n").unwrap();
        let m = msg(dir.path(), "feat: y\n");
        let out = commit_in(&root, &m, &["Claude-Session: s2".into()]).unwrap();
        assert!(out.committed && out.retried);
        let body = sh_git(&root, &["log", "-1", "--format=%B"]);
        assert!(body.contains("Claude-Session: s2"));
        assert!(sh_git(&root, &["status", "--porcelain"]).trim().is_empty());
    }

    #[test]
    fn dispatch_commit_retries_when_configured_external_diff_hides_rewrite() {
        let _state = crate::testenv::IsolatedState::new();
        let (dir, root) = repo();
        let helper = dir.path().join("diff-helper");
        std::fs::write(&helper, "#!/bin/sh\nexit 0\n").unwrap();
        crate::managed_tool::make_executable(&helper).unwrap();
        sh_git(
            &root,
            &["config", "diff.external", helper.to_str().unwrap()],
        );
        sh_git(&root, &["config", "diff.trustExitCode", "true"]);
        let hook = root.join(".git/hooks/pre-commit");
        std::fs::write(
            &hook,
            "#!/bin/sh\nif [ ! -f .git/hook-ran ]; then\n  touch .git/hook-ran\n  echo formatted >> a.txt\n  exit 1\nfi\nexit 0\n",
        )
        .unwrap();
        crate::managed_tool::make_executable(&hook).unwrap();
        std::fs::write(root.join("a.txt"), "changed\n").unwrap();
        let m = msg(dir.path(), "feat: external diff rewrite\n");

        let out = commit_in(&root, &m, &[]).unwrap();

        assert!(out.committed && out.retried, "{out:?}");
        assert!(sh_git(&root, &["status", "--porcelain"]).trim().is_empty());
    }

    #[test]
    fn dispatch_commit_second_failure_surfaces() {
        let _state = crate::testenv::IsolatedState::new();
        let (dir, root) = repo();
        let hook = root.join(".git/hooks/pre-commit");
        std::fs::write(&hook, "#!/bin/sh\necho x >> a.txt\nexit 1\n").unwrap();
        crate::managed_tool::make_executable(&hook).unwrap();
        std::fs::write(root.join("a.txt"), "changed\n").unwrap();
        let m = msg(dir.path(), "feat: z\n");
        assert!(commit_in(&root, &m, &[]).is_err());
    }

    #[test]
    fn dispatch_commit_unreadable_repo_surfaces_git_error() {
        let _state = crate::testenv::IsolatedState::new();
        let (dir, root) = repo();
        std::fs::remove_dir_all(root.join(".git")).unwrap();
        let m = msg(dir.path(), "feat: unavailable\n");
        let error = commit_in(&root, &m, &[]).unwrap_err().to_string();
        assert!(
            error.contains("git rev-parse --show-toplevel") || error.contains("git add"),
            "{error}"
        );
    }

    #[test]
    fn dispatch_commit_surfaces_a_diff_read_failure_after_commit_failure() {
        let _state = crate::testenv::IsolatedState::new();
        let (dir, root) = repo();
        let hook = root.join(".git/hooks/pre-commit");
        std::fs::write(&hook, "#!/bin/sh\nrm -rf .git\nexit 1\n").unwrap();
        crate::managed_tool::make_executable(&hook).unwrap();
        std::fs::write(root.join("a.txt"), "changed\n").unwrap();
        let m = msg(dir.path(), "feat: diff failure\n");
        let error = commit_in(&root, &m, &[]).unwrap_err();
        assert!(error.to_string().contains("git diff --quiet"), "{error}");
    }

    #[test]
    fn dispatch_commit_rewrite_detection_survives_a_huge_path_list() {
        let _state = crate::testenv::IsolatedState::new();
        let (dir, root) = repo();
        // Deep, long-named paths so roughly ten thousand files list past the
        // 8 MiB stdout cap of `GitPolicy::read`.
        let component = "d".repeat(180);
        let mut deep = std::path::PathBuf::new();
        for _ in 0..4 {
            deep.push(&component);
        }
        std::fs::create_dir_all(root.join(&deep)).unwrap();
        let rel_len = deep.as_os_str().len() + 202;
        let count = (8 * 1024 * 1024) / rel_len + 200;
        for i in 0..count {
            let name = format!("{i:0>200}");
            std::fs::write(root.join(&deep).join(name), "x\n").unwrap();
        }
        sh_git(&root, &["add", "-A"]);
        sh_git(&root, &["commit", "-q", "-m", "many"]);
        let hook = root.join(".git/hooks/pre-commit");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\nif [ ! -f .git/hook-ran ]; then\n  touch .git/hook-ran\n  for f in {}/*; do echo y >> \"$f\"; done\n  exit 1\nfi\nexit 0\n",
                deep.display()
            ),
        )
        .unwrap();
        crate::managed_tool::make_executable(&hook).unwrap();
        std::fs::write(root.join("a.txt"), "changed\n").unwrap();
        let m = msg(dir.path(), "feat: huge rewrite\n");
        let out = commit_in(&root, &m, &[]).unwrap();
        assert!(out.committed && out.retried, "{out:?}");
        assert!(sh_git(&root, &["status", "--porcelain"]).trim().is_empty());
    }

    #[test]
    fn dispatch_commit_dirty_submodule_is_not_a_hook_rewrite() {
        let _state = crate::testenv::IsolatedState::new();
        let (dir, root) = repo();
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        sh_git(&sub, &["init", "-q"]);
        sh_git(&sub, &["config", "user.email", "t@t"]);
        sh_git(&sub, &["config", "user.name", "t"]);
        std::fs::write(sub.join("s.txt"), "one\n").unwrap();
        sh_git(&sub, &["add", "-A"]);
        sh_git(&sub, &["commit", "-q", "-m", "sub"]);
        sh_git(&root, &["add", "sub"]);
        sh_git(&root, &["commit", "-q", "-m", "add submodule"]);
        // Uncommitted change inside the submodule: `add -A` cannot stage it.
        std::fs::write(sub.join("s.txt"), "dirty\n").unwrap();
        let hook = root.join(".git/hooks/pre-commit");
        std::fs::write(&hook, "#!/bin/sh\necho lint failed >&2\nexit 1\n").unwrap();
        crate::managed_tool::make_executable(&hook).unwrap();
        std::fs::write(root.join("a.txt"), "changed\n").unwrap();
        let m = msg(dir.path(), "feat: submodule\n");
        let error = commit_in(&root, &m, &[]).unwrap_err().to_string();
        assert!(error.starts_with("git commit failed:"), "{error}");
        assert!(!error.contains("after re-staging"), "{error}");
        assert!(error.contains("lint failed"), "{error}");
    }

    #[test]
    fn dispatch_commit_reports_nothing_when_the_hook_reverts_the_only_change() {
        let _state = crate::testenv::IsolatedState::new();
        let (dir, root) = repo();
        let hook = root.join(".git/hooks/pre-commit");
        std::fs::write(
            &hook,
            "#!/bin/sh\nif [ ! -f .git/hook-ran ]; then\n  touch .git/hook-ran\n  printf 'one\\n' > a.txt\n  exit 1\nfi\nexit 0\n",
        )
        .unwrap();
        crate::managed_tool::make_executable(&hook).unwrap();
        std::fs::write(root.join("a.txt"), "one   \n").unwrap();
        let m = msg(dir.path(), "style: whitespace\n");
        let out = commit_in(&root, &m, &[]).unwrap();
        assert_eq!(
            out,
            CommitOutcome {
                committed: false,
                sha: None,
                retried: true
            }
        );
        assert!(sh_git(&root, &["status", "--porcelain"]).trim().is_empty());
    }

    #[test]
    fn dispatch_commit_finishes_a_merge_when_the_hook_reverts_its_only_change() {
        let _state = crate::testenv::IsolatedState::new();
        let (dir, root) = repo();
        let original = sh_git(&root, &["branch", "--show-current"])
            .trim()
            .to_string();
        sh_git(&root, &["checkout", "-q", "-b", "side"]);
        std::fs::write(root.join("merge.txt"), "from side\n").unwrap();
        sh_git(&root, &["add", "-A"]);
        sh_git(&root, &["commit", "-q", "-m", "side"]);
        let side = sh_git(&root, &["rev-parse", "HEAD"]).trim().to_string();
        sh_git(&root, &["checkout", "-q", &original]);
        std::fs::write(root.join("main.txt"), "from main\n").unwrap();
        sh_git(&root, &["add", "-A"]);
        sh_git(&root, &["commit", "-q", "-m", "main"]);
        sh_git(&root, &["merge", "--no-commit", "side"]);
        let hook = root.join(".git/hooks/pre-commit");
        std::fs::write(&hook, "#!/bin/sh\nif [ ! -f .git/hook-ran ]; then\n  touch .git/hook-ran\n  rm -f merge.txt\n  exit 1\nfi\nexit 0\n").unwrap();
        crate::managed_tool::make_executable(&hook).unwrap();
        let m = msg(dir.path(), "merge: finish\n");

        let out = commit_in(&root, &m, &[]).unwrap();

        assert!(out.committed && out.retried);
        let parents = sh_git(&root, &["show", "-s", "--format=%P", "HEAD"]);
        let parents = parents.split_whitespace().collect::<Vec<_>>();
        assert_eq!(parents.len(), 2);
        assert!(parents.contains(&side.as_str()));
    }

    fn pending_merge_with_head_tree(root: &Path) -> String {
        let original = sh_git(root, &["branch", "--show-current"])
            .trim()
            .to_string();
        sh_git(root, &["checkout", "-q", "-b", "side"]);
        std::fs::write(root.join("merge.txt"), "from side\n").unwrap();
        sh_git(root, &["add", "-A"]);
        sh_git(root, &["commit", "-q", "-m", "side"]);
        let side = sh_git(root, &["rev-parse", "HEAD"]).trim().to_string();
        sh_git(root, &["checkout", "-q", &original]);
        std::fs::write(root.join("main.txt"), "from main\n").unwrap();
        sh_git(root, &["add", "-A"]);
        sh_git(root, &["commit", "-q", "-m", "main"]);
        // `-s ours` keeps this branch's tree, so the merge stages nothing.
        sh_git(root, &["merge", "-s", "ours", "--no-commit", "side"]);
        side
    }

    #[test]
    fn dispatch_commit_concludes_a_pending_merge_that_stages_nothing() {
        let _state = crate::testenv::IsolatedState::new();
        let (dir, root) = repo();
        let side = pending_merge_with_head_tree(&root);
        assert!(!anything_staged(&root, COMMIT_GIT_DEADLINE).unwrap());
        let m = msg(dir.path(), "merge: ours\n");

        let out = commit_in(&root, &m, &[]).unwrap();

        assert!(out.committed && !out.retried, "{out:?}");
        let parents = sh_git(&root, &["show", "-s", "--format=%P", "HEAD"]);
        let parents = parents.split_whitespace().collect::<Vec<_>>();
        assert_eq!(parents.len(), 2);
        assert!(parents.contains(&side.as_str()));
        assert!(!merge_is_pending(&root, COMMIT_GIT_DEADLINE).unwrap());
    }

    #[test]
    fn dispatch_commit_does_not_retry_a_plain_rejection_of_an_empty_merge() {
        let _state = crate::testenv::IsolatedState::new();
        let (dir, root) = repo();
        pending_merge_with_head_tree(&root);
        let hook = root.join(".git/hooks/pre-commit");
        std::fs::write(
            &hook,
            "#!/bin/sh\necho run >> .git/hook-runs\necho lint failed >&2\nexit 1\n",
        )
        .unwrap();
        crate::managed_tool::make_executable(&hook).unwrap();
        let m = msg(dir.path(), "merge: ours\n");

        let error = commit_in(&root, &m, &[]).unwrap_err().to_string();

        assert!(error.starts_with("git commit failed:"), "{error}");
        assert!(!error.contains("after re-staging"), "{error}");
        assert_eq!(
            std::fs::read_to_string(root.join(".git/hook-runs"))
                .unwrap()
                .lines()
                .count(),
            1
        );
    }

    #[test]
    fn dispatch_commit_names_the_callers_file_when_the_message_is_empty() {
        let _state = crate::testenv::IsolatedState::new();
        let (dir, root) = repo();
        std::fs::write(root.join("a.txt"), "changed\n").unwrap();
        let empty = msg(dir.path(), " \n\n");
        let cfg = thegn_core::config::Config::default();

        let error = commit_in_with_policy(&cfg, &root, &empty, &[])
            .unwrap_err()
            .to_string();

        assert!(error.contains(&empty.display().to_string()), "{error}");
        assert!(!anything_staged(&root, COMMIT_GIT_DEADLINE).unwrap());
    }

    #[test]
    fn dispatch_commit_keeps_a_staged_submodule_update_with_ignore_submodules_all() {
        let _state = crate::testenv::IsolatedState::new();
        let (dir, root) = repo();
        let source = dir.path().join("source");
        std::fs::create_dir_all(&source).unwrap();
        sh_git(&source, &["init", "-q"]);
        sh_git(&source, &["config", "user.email", "t@t"]);
        sh_git(&source, &["config", "user.name", "t"]);
        std::fs::write(source.join("module.txt"), "one\n").unwrap();
        sh_git(&source, &["add", "-A"]);
        sh_git(&source, &["commit", "-q", "-m", "initial submodule"]);
        sh_git(
            &root,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                source.to_str().unwrap(),
                "modules/example",
            ],
        );
        sh_git(&root, &["commit", "-q", "-m", "add submodule"]);
        let module = root.join("modules/example");
        sh_git(&module, &["config", "user.email", "t@t"]);
        sh_git(&module, &["config", "user.name", "t"]);
        std::fs::write(module.join("module.txt"), "two\n").unwrap();
        sh_git(&module, &["add", "-A"]);
        sh_git(&module, &["commit", "-q", "-m", "update submodule"]);
        let updated = sh_git(&module, &["rev-parse", "HEAD"]);
        sh_git(&root, &["add", "modules/example"]);
        sh_git(&root, &["config", "diff.ignoreSubmodules", "all"]);
        let hook = root.join(".git/hooks/pre-commit");
        std::fs::write(&hook, "#!/bin/sh\nif [ ! -f .git/hook-ran ]; then\n  touch .git/hook-ran\n  printf 'one\\n' > a.txt\n  exit 1\nfi\nexit 0\n").unwrap();
        crate::managed_tool::make_executable(&hook).unwrap();
        std::fs::write(root.join("a.txt"), "ordinary edit\n").unwrap();
        let m = msg(dir.path(), "chore: update module\n");

        let out = commit_in(&root, &m, &[]).unwrap();

        assert!(out.committed && out.retried);
        assert_eq!(
            sh_git(&root, &["rev-parse", "HEAD:modules/example"]),
            updated
        );
    }

    #[test]
    fn dispatch_commit_noops_when_hook_stages_its_revert() {
        let _state = crate::testenv::IsolatedState::new();
        let (dir, root) = repo();
        let hook = root.join(".git/hooks/pre-commit");
        std::fs::write(
            &hook,
            "#!/bin/sh\nprintf 'one\\n' > a.txt\ngit add a.txt\nexit 1\n",
        )
        .unwrap();
        crate::managed_tool::make_executable(&hook).unwrap();
        std::fs::write(root.join("a.txt"), "temporary edit\n").unwrap();
        let m = msg(dir.path(), "style: reverted\n");

        let out = commit_in(&root, &m, &[]).unwrap();

        assert_eq!(
            out,
            CommitOutcome {
                committed: false,
                sha: None,
                retried: true
            }
        );
        assert!(sh_git(&root, &["status", "--porcelain"]).trim().is_empty());
    }

    #[test]
    fn dispatch_commit_does_not_retry_a_signalled_git_failure() {
        let signalled = GitOutcome::Exit {
            code: None,
            stderr_tail: String::new(),
        };
        let rejected = GitOutcome::Exit {
            code: Some(1),
            stderr_tail: String::new(),
        };
        assert!(!is_hook_rejection(&signalled));
        assert!(is_hook_rejection(&rejected));
    }

    #[test]
    fn dispatch_commit_refuses_a_repository_subdirectory_before_staging() {
        let _state = crate::testenv::IsolatedState::new();
        let (dir, root) = repo();
        let nested = root.join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(root.join("a.txt"), "changed\n").unwrap();
        let m = msg(dir.path(), "feat: wrong root\n");

        let error = commit_in(&nested, &m, &[]).unwrap_err();

        assert!(error.to_string().contains("not the root"), "{error}");
        assert!(!anything_staged(&root, COMMIT_GIT_DEADLINE).unwrap());
    }

    #[test]
    fn dispatch_commit_does_not_retry_a_timed_out_commit() {
        let _state = crate::testenv::IsolatedState::new();
        let (dir, root) = repo();
        let hook = root.join(".git/hooks/pre-commit");
        std::fs::write(
            &hook,
            "#!/bin/sh\necho run >> .git/hook-runs\necho formatted >> a.txt\nexec sleep 30\n",
        )
        .unwrap();
        crate::managed_tool::make_executable(&hook).unwrap();
        std::fs::write(root.join("a.txt"), "changed\n").unwrap();
        let m = msg(dir.path(), "feat: hang\n");
        let error = commit_in_within(&root, &m, &[], Duration::from_secs(2)).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("timed out"), "{text}");
        assert!(!text.contains("re-staging"), "{text}");
        assert_eq!(
            std::fs::read_to_string(root.join(".git/hook-runs"))
                .unwrap()
                .lines()
                .count(),
            1
        );
    }

    #[test]
    fn dispatch_commit_scrubbed_message_is_committed_without_a_scratch_copy() {
        let _state = crate::testenv::IsolatedState::new();
        let (dir, root) = repo();
        let mut cfg = thegn_core::config::Config::default();
        cfg.privacy
            .replacements
            .push(thegn_core::privacy_scrub::Replacement {
                from: "SECRET-LANE-TOKEN-42".into(),
                to: "<redacted>".into(),
            });
        // An empty message is refused naming the operator's file: the scrubbed
        // text is no longer copied to a scratch file and read back.
        let empty = msg(dir.path(), "  \n");
        let error = commit_in_with_policy(&cfg, &root, &empty, &[])
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            format!("message file {} is empty", empty.display()),
            "{error}"
        );
        std::fs::write(root.join("b.txt"), "new\n").unwrap();
        let m = msg(dir.path(), "feat: direct SECRET-LANE-TOKEN-42\n");
        let out = commit_in_with_policy(&cfg, &root, &m, &["Claude-Session: s3".into()]).unwrap();
        assert!(out.committed && !out.retried, "{out:?}");
        let body = sh_git(&root, &["log", "-1", "--format=%B"]);
        assert!(
            body.contains("feat: direct <redacted>") && body.contains("Claude-Session: s3"),
            "{body}"
        );
        assert!(!body.contains("SECRET-LANE-TOKEN-42"), "{body}");
    }

    #[test]
    fn dispatch_commit_refuses_empty_message_and_bad_trailer() {
        let _state = crate::testenv::IsolatedState::new();
        let (dir, root) = repo();
        let empty = msg(dir.path(), "  \n");
        assert!(commit_in(&root, &empty, &[]).is_err());
        let m = msg(dir.path(), "feat: x\n");
        assert!(commit_in(&root, &m, &["bad trailer".into()]).is_err());
    }
}
