//! Custom-patch operations (lazygit's "rebase magic"): a patch built
//! interactively from an old commit's diff (the host holds the selection;
//! thegn-core's `patch::transform_all` renders it) is removed from the
//! commit, split into a new commit, or moved to the index — each a composite
//! sequence around an `edit` rebase stop. The host records the pre-op HEAD
//! in `undo_marks` so one `z` undoes the whole composite.

use super::rebase::{RebaseOps, RebaseOpts, RebaseOutcome};
use super::{GitBackend, gpg_args, run_status, run_stdin, run_w};
use anyhow::{Context, Result, bail};
use std::sync::atomic::{AtomicU64, Ordering};
use thegn_core::rebase_todo::TodoAction;
use thegn_core::remote::GitLoc;

static RECOVERY_PATCH_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(super) fn with_mutation_txn<T>(
    loc: &GitLoc,
    args: &[&str],
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let _txn = if !loc.is_remote() && crate::bridge::for_loc(loc).is_none() {
        super::begin_mutation_txn(loc, args, super::MUTATION_LOCK_WAIT)?
    } else {
        None
    };
    f()
}

enum EditStopAction {
    Continue,
    Completed(RebaseOutcome),
}

/// Stop a rebase at `sha` with `edit`, run `at_stop`, then continue unless the
/// stop action already advanced the sequencer.
fn with_edit_stop(
    loc: &GitLoc,
    backend: &(impl GitBackend + ?Sized),
    sha: &str,
    opts: &RebaseOpts,
    at_stop: impl FnOnce(&GitLoc) -> Result<EditStopAction>,
) -> Result<RebaseOutcome> {
    with_mutation_txn(loc, &["rebase", "-i"], || {
        match backend.rebase_retag(loc, sha, &[sha], TodoAction::Edit, opts)? {
            RebaseOutcome::Paused => {}
            RebaseOutcome::Conflict => bail!("rebase hit a conflict before reaching the commit"),
            RebaseOutcome::Done => bail!("rebase did not stop at the commit"),
        }
        let action = match at_stop(loc) {
            Ok(action) => action,
            Err(e) => {
                // Leave nothing half-applied: a failed stop action aborts the rebase.
                return match backend.rebase_abort(loc) {
                    Ok(()) => Err(e),
                    Err(abort) => Err(e.context(format!(
                        "rebase --abort also failed ({abort}); the repository is still mid-rebase at the edit stop: run `git rebase --abort` in {}",
                        loc.path()
                    ))),
                };
            }
        };
        if let EditStopAction::Completed(outcome) = action {
            return Ok(outcome);
        }
        backend.rebase_continue(loc)
    })
}

/// Where [`PatchOps::move_patch_to_index`] parks its patch when the rewrite
/// stops on a later commit. It sits inside git's `rebase-merge/` state
/// directory, so git deletes it with the rest of the sequencer state when the
/// rebase finishes, aborts or quits: an aborted rebase restores the original
/// commit, which still holds the lines. `rebase_continue` / `rebase_skip`
/// read it first and re-apply it once the rebase completes.
pub(super) const PENDING_PATCH: &str = "rebase-merge/thegn-pending-patch";

/// The patch a stopped `move_patch_to_index` left for the end of the rebase.
pub(super) fn read_pending_patch(loc: &GitLoc) -> Result<Option<Vec<u8>>> {
    if let GitLoc::Local(worktree) = loc {
        let resolved = loc
            .git_text(&["rev-parse", "--git-path", PENDING_PATCH])
            .map_err(|error| anyhow::anyhow!("cannot resolve pending moved patch path: {error}"))?;
        if resolved.is_empty() {
            bail!("cannot resolve pending moved patch path: git returned an empty path");
        }
        let path = std::path::PathBuf::from(&resolved);
        let path = if path.is_absolute() {
            path
        } else {
            worktree.join(path)
        };
        return super::rebase::read_local_pending_todo_for_path(&path)
            .context("read the pending moved patch without following links");
    }
    loc.read_git_path_checked(PENDING_PATCH)
        .with_context(|| format!("read the pending moved patch ({PENDING_PATCH})"))
}

/// Re-apply a pending patch to the index once the rebase it waited on has
/// completed. Any other outcome leaves it parked in `rebase-merge/`.
pub(super) fn finish_pending_patch(
    loc: &GitLoc,
    pending: Option<Vec<u8>>,
    outcome: RebaseOutcome,
) -> Result<RebaseOutcome> {
    let Some(patch) = pending else {
        return Ok(outcome);
    };
    if outcome != RebaseOutcome::Done {
        return Ok(outcome);
    }
    if let Err(error) = apply_to_index(loc, &patch) {
        let recovery_path = recovery_patch_path();
        return Err(match loc.write_git_path(&recovery_path, &patch) {
            Ok(()) => error.context(format!(
                "the rebase finished, but the patch moved to the index could not be re-applied; it is saved in the git directory as {recovery_path} (apply it with `git apply --index --3way`), or undo with `z`"
            )),
            Err(save) => error.context(format!(
                "the rebase finished, but the patch moved to the index could not be re-applied or saved ({save}); undo with `z` (reflog) to restore the commit"
            )),
        });
    }
    Ok(outcome)
}

fn apply_to_index(loc: &GitLoc, patch: &[u8]) -> Result<()> {
    run_stdin(
        loc,
        &[],
        &["apply", "--index", "--3way", "--whitespace=nowarn", "-"],
        patch,
    )
    .map(|_| ())
}

/// Resolve the parent tree of the stopped commit, if it has one.
fn parent_tree(loc: &GitLoc) -> Result<Option<String>> {
    let (status, parent) = run_status(loc, &["rev-parse", "--verify", "--quiet", "HEAD^"])?;
    if status != 0 {
        return Ok(None);
    }
    let (status, tree) = run_status(
        loc,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{}^{{tree}}", parent.trim()),
        ],
    )?;
    if status != 0 {
        bail!("git could not resolve the stopped commit's parent tree");
    }
    Ok(Some(tree.trim().to_owned()))
}

fn index_matches_tree(loc: &GitLoc, parent: Option<&str>) -> Result<bool> {
    let base = match parent {
        Some(parent) => parent.to_owned(),
        None => run_stdin(
            loc,
            &[],
            &["hash-object", "-t", "tree", "-w", "--stdin"],
            b"",
        )?
        .trim()
        .to_owned(),
    };
    let (status, output) = run_status(
        loc,
        &[
            "diff",
            "--cached",
            "--quiet",
            "--ignore-submodules=none",
            &base,
            "--",
        ],
    )?;
    match status {
        0 => Ok(true),
        1 => Ok(false),
        _ => bail!("git diff --cached --quiet against the parent tree failed: {output}"),
    }
}

fn recovery_patch_path() -> String {
    let sequence = RECOVERY_PATCH_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    format!(
        "thegn-unapplied-patch-{}-{nanos}-{sequence}",
        std::process::id()
    )
}

pub trait PatchOps: GitBackend {
    /// Apply a rendered patch to the working tree (`reverse` undoes it).
    /// `three_way` falls back to 3-way merge when context drifted.
    fn apply_patch(&self, loc: &GitLoc, patch: &str, reverse: bool, three_way: bool) -> Result<()> {
        let mut args = vec!["apply", "--whitespace=nowarn"];
        if reverse {
            args.push("--reverse");
        }
        if three_way {
            args.push("--3way");
        }
        args.push("-");
        run_stdin(loc, &[], &args, patch.as_bytes()).map(|_| ())
    }

    /// Remove the patch's lines from `sha` (later commits replay on top; a
    /// conflict there pauses as a normal rebase conflict). The reverse apply
    /// uses `--index` (index AND worktree): a `--cached`-only apply would
    /// leave the removed lines dangling in the worktree at the edit stop,
    /// and `git rebase --continue` refuses to proceed over unstaged changes.
    /// A patch covering the commit's whole diff drops the commit instead of
    /// amending it to empty.
    fn remove_patch_from_commit(
        &self,
        loc: &GitLoc,
        sha: &str,
        patch: &str,
        opts: &RebaseOpts,
    ) -> Result<RebaseOutcome> {
        with_edit_stop(loc, self, sha, opts, |loc| {
            run_stdin(
                loc,
                &[],
                &["apply", "--index", "--reverse", "--whitespace=nowarn", "-"],
                patch.as_bytes(),
            )?;
            let parent = parent_tree(loc)?;
            if index_matches_tree(loc, parent.as_deref())? {
                if parent.is_none() {
                    let rev = |spec: &str| {
                        loc.git_text(&["rev-parse", "--verify", spec])
                            .map(|out| out.trim().to_string())
                            .map_err(|error| anyhow::anyhow!("rev-parse {spec}: {error}"))
                    };
                    let root = rev(&format!("{sha}^{{commit}}"))?;
                    let outcome = self.rebase_skip(loc)?;
                    // Skipping the only commit leaves Git on the original root;
                    // drop it so the branch is unborn, as the removal asked.
                    if outcome == RebaseOutcome::Done && rev("HEAD")? == root {
                        run_w(loc, &[], &["rm", "-r", "-q", "-f", "--", "."])?;
                        run_w(loc, &[], &["update-ref", "-d", "HEAD", &root])?;
                    }
                    return Ok(EditStopAction::Completed(outcome));
                }
                return run_w(loc, &[], &["reset", "--soft", "HEAD^"])
                    .map(|_| EditStopAction::Continue);
            }
            let mut args = gpg_args(opts.override_gpg).to_vec();
            args.extend(["commit", "--amend", "--no-edit", "--no-verify"]);
            run_w(loc, &[], &args).map(|_| EditStopAction::Continue)
        })
    }

    /// Split the patch out of `sha` into a NEW commit directly after it.
    /// Both applies use `--index` so the worktree tracks the index through
    /// the stop — `git rebase --continue` refuses over unstaged changes.
    /// A patch covering the commit's whole diff leaves nothing to split off:
    /// the commit's content is restored and it is kept unchanged.
    fn split_patch_into_commit(
        &self,
        loc: &GitLoc,
        sha: &str,
        patch: &str,
        message: &str,
        opts: &RebaseOpts,
    ) -> Result<RebaseOutcome> {
        with_edit_stop(loc, self, sha, opts, |loc| {
            run_stdin(
                loc,
                &[],
                &["apply", "--index", "--reverse", "--whitespace=nowarn", "-"],
                patch.as_bytes(),
            )?;
            let parent = parent_tree(loc)?;
            let whole_commit = index_matches_tree(loc, parent.as_deref())?;
            if !whole_commit {
                let mut amend = gpg_args(opts.override_gpg).to_vec();
                amend.extend(["commit", "--amend", "--no-edit", "--no-verify"]);
                run_w(loc, &[], &amend)?;
            }
            run_stdin(
                loc,
                &[],
                &["apply", "--index", "--whitespace=nowarn", "-"],
                patch.as_bytes(),
            )?;
            if whole_commit {
                return Ok(EditStopAction::Continue);
            }
            let mut commit = gpg_args(opts.override_gpg).to_vec();
            commit.extend(["commit", "--no-verify", "-m", message]);
            run_w(loc, &[], &commit).map(|_| EditStopAction::Continue)
        })
    }

    /// Remove the patch from `sha` and land it in the index instead — the
    /// staged change re-applies to both index and worktree (`--index`), so
    /// the file's on-disk content ends up exactly where it started. Context
    /// may have shifted after the rewrite, so the final apply uses `--3way`;
    /// if even that fails the rewrite stands and the caller offers reflog
    /// undo. When the rewrite stops (a later commit conflicts), the patch is
    /// parked in `PENDING_PATCH` and re-applied to the index when
    /// `rebase_continue` / `rebase_skip` complete the rebase; aborting
    /// restores the original commit with the lines still in it.
    fn move_patch_to_index(
        &self,
        loc: &GitLoc,
        sha: &str,
        patch: &str,
        opts: &RebaseOpts,
    ) -> Result<RebaseOutcome> {
        with_mutation_txn(loc, &["rebase", "-i", "apply", "--index"], || {
            let outcome = self.remove_patch_from_commit(loc, sha, patch, opts)?;
            if outcome != RebaseOutcome::Done {
                loc.write_git_path(PENDING_PATCH, patch.as_bytes())
                    .context(
                        "the rebase stopped after the patch was removed from the commit, and the patch could not be saved for re-applying: it was NOT moved to the index; abort the rebase, or undo with `z` (reflog) to restore the commit",
                    )?;
                bail!(
                    "the rebase stopped before the patch was moved to the index; continue or skip in thegn to re-apply it automatically, or if you continue Git outside thegn, recover the patch with `z` (reflog)"
                );
            }
            apply_to_index(loc, patch.as_bytes())
            .context(
                "the patch was removed from the commit but could not be re-applied to the index; undo with `z` (reflog) to restore the commit",
            )?;
            Ok(RebaseOutcome::Done)
        })
    }
}

impl<T: GitBackend + ?Sized> PatchOps for T {}

#[cfg(test)]
mod tests {
    use super::super::CliGit;
    use super::super::rebase::RebaseState;
    use super::super::testutil::{TestRepo, git_in};
    use super::*;
    use thegn_core::patch::{LineKind, Selection, parse_patch, transform};

    /// a.txt content after c2 — the worktree end-state every op must
    /// preserve (the line moves between commits/index, never off disk).
    const AFTER_C2: &str = "one\ntwo\n# redundant\nreal\nthree\nfour\nfive\n";

    /// c1 creates a.txt; c2 adds a redundant comment AMONG another change
    /// (so a partial selection is meaningful); c3 adds an unrelated file
    /// that must replay cleanly after the rewrite.
    fn fixture(tag: &str) -> TestRepo {
        let r = TestRepo::new(tag);
        for (k, v) in [
            ("user.name", "t"),
            ("user.email", "t@e"),
            ("commit.gpgsign", "false"),
        ] {
            git_in(&r.dir, &["config", k, v]);
        }
        r.commit_file("a.txt", "one\ntwo\nthree\nfour\nfive\n", "c1");
        r.commit_file("a.txt", AFTER_C2, "c2");
        r.commit_file("b.txt", "other\n", "c3");
        r
    }

    /// Render the one added line `needle` of `sha`'s diff as a custom patch.
    /// Built with `reverse=true` — the removal flows feed
    /// `git apply --reverse`, whose rendering keeps UNSELECTED added lines
    /// as context (they exist in the commit being reverse-applied to).
    fn line_patch(r: &TestRepo, sha: &str, needle: &str) -> String {
        let diff = CliGit.commit_diff(&r.loc(), sha, None).unwrap();
        for f in &parse_patch(&diff) {
            for (hi, h) in f.hunks.iter().enumerate() {
                for (li, l) in h.lines.iter().enumerate() {
                    if l.kind == LineKind::Add && l.text == needle {
                        let mut sel = Selection::default();
                        sel.insert(hi, li);
                        return transform(f, &sel, true).expect("non-empty patch");
                    }
                }
            }
        }
        panic!("no added line {needle:?} in {sha}'s diff");
    }

    fn opts() -> RebaseOpts {
        RebaseOpts::default()
    }

    /// Render every changed line of `sha`'s diff as one custom patch (the
    /// whole commit selected), with the same `reverse=true` rendering.
    fn whole_commit_patch(r: &TestRepo, sha: &str) -> String {
        let diff = CliGit.commit_diff(&r.loc(), sha, None).unwrap();
        let files = parse_patch(&diff);
        assert_eq!(files.len(), 1, "{diff}");
        let f = &files[0];
        let mut sel = Selection::default();
        for (hi, h) in f.hunks.iter().enumerate() {
            for (li, l) in h.lines.iter().enumerate() {
                if l.kind != LineKind::Context {
                    sel.insert(hi, li);
                }
            }
        }
        transform(f, &sel, true).expect("non-empty patch")
    }

    /// Like `fixture`, but c3 rewrites the `# redundant` line (and adds
    /// b.txt), so removing that line from c2 makes c3's replay conflict.
    fn conflict_fixture(tag: &str) -> TestRepo {
        let r = TestRepo::new(tag);
        for (k, v) in [
            ("user.name", "t"),
            ("user.email", "t@e"),
            ("commit.gpgsign", "false"),
        ] {
            git_in(&r.dir, &["config", k, v]);
        }
        r.commit_file("a.txt", "one\ntwo\nthree\nfour\nfive\n", "c1");
        r.commit_file("a.txt", AFTER_C2, "c2");
        std::fs::write(r.dir.join("b.txt"), "other\n").unwrap();
        git_in(&r.dir, &["add", "b.txt"]);
        r.commit_file(
            "a.txt",
            "one\ntwo\n# redundant v2\nreal\nthree\nfour\nfive\n",
            "c3",
        );
        r
    }

    fn root_fixture(tag: &str) -> TestRepo {
        let r = TestRepo::new(tag);
        for (key, value) in [
            ("user.name", "t"),
            ("user.email", "t@e"),
            ("commit.gpgsign", "false"),
        ] {
            git_in(&r.dir, &["config", key, value]);
        }
        r.commit_file("root.txt", "root\n", "root");
        r
    }

    #[test]
    fn remove_patch_from_commit_deletes_the_line_everywhere() {
        let r = fixture("rmpatch");
        let c2 = r.sha_of("c2");
        let patch = line_patch(&r, &c2, "# redundant");
        let out = CliGit
            .remove_patch_from_commit(&r.loc(), &c2, &patch, &opts())
            .unwrap();
        assert_eq!(out, RebaseOutcome::Done);
        assert_eq!(r.subjects(), ["c3", "c2", "c1"]);
        // c2 lost exactly the selected line; the rest of its change stands.
        let c2_diff = CliGit.commit_diff(&r.loc(), &r.sha_of("c2"), None).unwrap();
        assert!(!c2_diff.contains("# redundant"), "{c2_diff}");
        assert!(c2_diff.contains("+real"), "{c2_diff}");
        // The line is gone from the tree; c3 replayed; worktree clean.
        let a = std::fs::read_to_string(r.dir.join("a.txt")).unwrap();
        assert!(!a.contains("# redundant"), "{a}");
        assert!(a.contains("real\n"), "{a}");
        assert!(r.out(&["ls-tree", "--name-only", "HEAD"]).contains("b.txt"));
        assert_eq!(r.out(&["status", "--porcelain"]), "");
    }

    #[test]
    fn split_patch_into_commit_moves_the_line_to_a_new_commit() {
        let r = fixture("split");
        let old_head = r.head();
        let c2 = r.sha_of("c2");
        let patch = line_patch(&r, &c2, "# redundant");
        let out = CliGit
            .split_patch_into_commit(&r.loc(), &c2, &patch, "split out", &opts())
            .unwrap();
        assert_eq!(out, RebaseOutcome::Done);
        assert_eq!(r.subjects(), ["c3", "split out", "c2", "c1"]);
        // The new commit carries exactly the selected line, nothing else.
        let split = CliGit
            .commit_diff(&r.loc(), &r.sha_of("split out"), None)
            .unwrap();
        assert!(split.contains("+# redundant"), "{split}");
        assert!(!split.contains("+real"), "{split}");
        let c2_diff = CliGit.commit_diff(&r.loc(), &r.sha_of("c2"), None).unwrap();
        assert!(!c2_diff.contains("# redundant"), "{c2_diff}");
        // End-state tree identical to before the op; worktree clean.
        assert_eq!(r.out(&["diff", "--stat", &old_head, "HEAD"]), "");
        assert_eq!(r.out(&["status", "--porcelain"]), "");
    }

    #[test]
    fn move_patch_to_index_stages_the_line_without_touching_the_file() {
        let r = fixture("toindex");
        let c2 = r.sha_of("c2");
        let patch = line_patch(&r, &c2, "# redundant");
        let out = CliGit
            .move_patch_to_index(&r.loc(), &c2, &patch, &opts())
            .unwrap();
        assert_eq!(out, RebaseOutcome::Done);
        // The line now lives in the index …
        let staged = r.out(&["diff", "--cached"]);
        assert!(staged.contains("+# redundant"), "{staged}");
        // … not in the rewritten commit …
        let c2_diff = CliGit.commit_diff(&r.loc(), &r.sha_of("c2"), None).unwrap();
        assert!(!c2_diff.contains("# redundant"), "{c2_diff}");
        // … and the on-disk file content is unchanged overall (index and
        // worktree agree: nothing unstaged).
        assert_eq!(
            std::fs::read_to_string(r.dir.join("a.txt")).unwrap(),
            AFTER_C2
        );
        assert_eq!(r.out(&["diff"]), "");
    }

    /// THE-3432: removing a patch that is a commit's whole diff drops the
    /// commit instead of failing the empty `commit --amend`.
    #[test]
    fn remove_whole_commit_patch_drops_the_commit() {
        let r = fixture("rmwhole");
        let c2 = r.sha_of("c2");
        let patch = whole_commit_patch(&r, &c2);
        let out = CliGit
            .remove_patch_from_commit(&r.loc(), &c2, &patch, &opts())
            .unwrap();
        assert_eq!(out, RebaseOutcome::Done);
        assert_eq!(r.subjects(), ["c3", "c1"]);
        assert_eq!(
            std::fs::read_to_string(r.dir.join("a.txt")).unwrap(),
            "one\ntwo\nthree\nfour\nfive\n"
        );
        assert!(r.out(&["ls-tree", "--name-only", "HEAD"]).contains("b.txt"));
        assert_eq!(r.out(&["status", "--porcelain"]), "");
    }

    /// THE-3432: splitting a commit's whole diff out leaves the commit as it
    /// was (nothing remains to split from) instead of failing the amend.
    #[test]
    fn split_whole_commit_patch_keeps_the_commit() {
        let r = fixture("splitwhole");
        let old_head = r.head();
        let c2 = r.sha_of("c2");
        let patch = whole_commit_patch(&r, &c2);
        let out = CliGit
            .split_patch_into_commit(&r.loc(), &c2, &patch, "split out", &opts())
            .unwrap();
        assert_eq!(out, RebaseOutcome::Done);
        assert_eq!(r.subjects(), ["c3", "c2", "c1"]);
        assert_eq!(r.head(), old_head, "nothing to rewrite");
        assert_eq!(r.out(&["status", "--porcelain"]), "");
        assert!(matches!(
            CliGit.rebase_status(&r.loc()).unwrap(),
            RebaseState::NotRunning
        ));
    }

    /// A whole root commit is dropped by skipping its edit stop, including
    /// when it is the repository's only commit.
    #[test]
    fn remove_whole_root_commit_leaves_an_unborn_repository() {
        let r = root_fixture("rm-root-only");
        let root = r.head();
        let patch = whole_commit_patch(&r, &root);
        let out = CliGit
            .remove_patch_from_commit(&r.loc(), &root, &patch, &opts())
            .unwrap();
        assert_eq!(out, RebaseOutcome::Done);
        // `git log` errors on an unborn branch, so check no commit is reachable.
        assert_eq!(r.out(&["rev-list", "--all"]), "");
        assert_eq!(r.out(&["status", "--porcelain"]), "");
    }

    /// A whole root split keeps the original root commit rather than trying
    /// to amend it to an empty tree.
    #[test]
    fn split_whole_root_commit_keeps_the_commit() {
        let r = root_fixture("split-root-only");
        let root = r.head();
        let patch = whole_commit_patch(&r, &root);
        let out = CliGit
            .split_patch_into_commit(&r.loc(), &root, &patch, "split out", &opts())
            .unwrap();
        assert_eq!(out, RebaseOutcome::Done);
        assert_eq!(r.head(), root);
        assert_eq!(r.out(&["status", "--porcelain"]), "");
    }

    /// `diff.ignoreSubmodules=all` must not make a text-only patch look like
    /// the whole commit when a gitlink update remains staged.
    #[test]
    fn removing_text_from_a_mixed_gitlink_commit_preserves_the_gitlink() {
        let r = fixture("patch-mixed-gitlink");
        let nested = TestRepo::new("patch-gitlink-target");
        nested.commit_file("nested.txt", "nested\n", "nested");
        let gitlink = nested.head();
        std::fs::write(
            r.dir.join("a.txt"),
            "one\ntwo\n# redundant\nreal\nthree\nfour\nfive\nextra\n",
        )
        .unwrap();
        git_in(&r.dir, &["add", "a.txt"]);
        git_in(
            &r.dir,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{gitlink},nested"),
            ],
        );
        git_in(
            &r.dir,
            &[
                "-c",
                "diff.ignoreSubmodules=all",
                "commit",
                "-q",
                "-m",
                "mixed",
            ],
        );
        git_in(&r.dir, &["config", "diff.ignoreSubmodules", "all"]);
        let mixed = r.sha_of("mixed");
        let patch = line_patch(&r, &mixed, "extra");

        assert_eq!(
            CliGit
                .remove_patch_from_commit(&r.loc(), &mixed, &patch, &opts())
                .unwrap(),
            RebaseOutcome::Done
        );
        assert!(r.out(&["ls-tree", "HEAD", "nested"]).contains(&gitlink));
        assert_eq!(r.out(&["status", "--porcelain"]), "");
        let text = CliGit
            .commit_diff(&r.loc(), &r.sha_of("mixed"), None)
            .unwrap();
        assert!(!text.contains("extra"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn continue_refuses_a_symlinked_pending_patch_before_running_git() {
        let r = fixture("pending-patch-symlink");
        let rebase_dir = r.dir.join(".git/rebase-merge");
        std::fs::create_dir_all(&rebase_dir).unwrap();
        let target = r.dir.join("patch-target");
        std::fs::write(&target, b"not a patch").unwrap();
        std::os::unix::fs::symlink(target, rebase_dir.join("thegn-pending-patch")).unwrap();
        let head = r.head();

        let error = CliGit.rebase_continue(&r.loc()).unwrap_err();
        assert!(error.to_string().contains("without following links"));
        assert_eq!(r.head(), head);
        assert!(
            rebase_dir
                .join("thegn-pending-patch")
                .symlink_metadata()
                .is_ok()
        );
    }

    #[test]
    fn continue_refuses_an_oversized_pending_patch_before_running_git() {
        let r = fixture("pending-patch-oversized");
        let rebase_dir = r.dir.join(".git/rebase-merge");
        std::fs::create_dir_all(&rebase_dir).unwrap();
        let pending = rebase_dir.join("thegn-pending-patch");
        std::fs::File::create(&pending)
            .unwrap()
            .set_len(16 * 1024 * 1024 + 1)
            .unwrap();
        let head = r.head();

        let error = CliGit.rebase_continue(&r.loc()).unwrap_err();
        assert!(format!("{error:#}").contains("read limit"), "{error:#}");
        assert_eq!(r.head(), head);
        assert_eq!(
            std::fs::metadata(pending).unwrap().len(),
            16 * 1024 * 1024 + 1
        );
    }

    #[test]
    fn patch_mutation_transaction_serializes_two_writers() {
        let r = fixture("patch-two-writers");
        let loc = r.loc();
        let (first_ready_tx, first_ready_rx) = std::sync::mpsc::channel();
        let (release_first_tx, release_first_rx) = std::sync::mpsc::channel();
        let first_loc = loc.clone();
        let first = std::thread::spawn(move || {
            with_mutation_txn(&first_loc, &["rebase", "--continue"], || {
                first_ready_tx.send(()).unwrap();
                release_first_rx.recv().unwrap();
                Ok(())
            })
            .unwrap();
        });
        first_ready_rx.recv().unwrap();

        let (second_entered_tx, second_entered_rx) = std::sync::mpsc::channel();
        let second = std::thread::spawn(move || {
            with_mutation_txn(&loc, &["checkout", "other"], || {
                second_entered_tx.send(()).unwrap();
                Ok(())
            })
            .unwrap();
        });
        assert!(
            second_entered_rx
                .recv_timeout(std::time::Duration::from_millis(50))
                .is_err()
        );
        release_first_tx.send(()).unwrap();
        second_entered_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        first.join().unwrap();
        second.join().unwrap();
    }

    /// THE-3432: when the rewrite stops on a conflict, the patch survives it
    /// and lands in the index once the rebase is continued to completion.
    #[test]
    fn move_patch_to_index_reapplies_the_patch_after_a_conflict_continue() {
        let r = conflict_fixture("toindex-conflict");
        let c2 = r.sha_of("c2");
        let patch = line_patch(&r, &c2, "# redundant");
        let error = CliGit
            .move_patch_to_index(&r.loc(), &c2, &patch, &opts())
            .unwrap_err();
        assert!(error.to_string().contains("recover the patch with `z`"));
        assert!(matches!(
            CliGit.rebase_status(&r.loc()).unwrap(),
            crate::git::RebaseState::Running(_)
        ));

        // Resolve c3's replay by keeping the line removed, then continue.
        std::fs::write(r.dir.join("a.txt"), "one\ntwo\nreal\nthree\nfour\nfive\n").unwrap();
        git_in(&r.dir, &["add", "a.txt"]);
        assert_eq!(
            CliGit.rebase_continue(&r.loc()).unwrap(),
            RebaseOutcome::Done
        );
        assert_eq!(r.subjects(), ["c3", "c2", "c1"]);

        // The selected line is staged, not lost.
        let staged = r.out(&["diff", "--cached"]);
        assert!(staged.contains("+# redundant"), "{staged}");
        assert_eq!(r.out(&["diff"]), "");
        let c2_diff = CliGit.commit_diff(&r.loc(), &r.sha_of("c2"), None).unwrap();
        assert!(!c2_diff.contains("# redundant"), "{c2_diff}");
    }

    /// An aborted stop restores the original commit, which still holds the
    /// lines, so the parked patch must not outlive the rebase.
    #[test]
    fn move_patch_to_index_abort_after_conflict_restores_the_commit() {
        let r = conflict_fixture("toindex-abort");
        let old_head = r.head();
        let c2 = r.sha_of("c2");
        let patch = line_patch(&r, &c2, "# redundant");
        let error = CliGit
            .move_patch_to_index(&r.loc(), &c2, &patch, &opts())
            .unwrap_err();
        assert!(error.to_string().contains("recover the patch with `z`"));
        CliGit.rebase_abort(&r.loc()).unwrap();
        assert_eq!(r.head(), old_head);
        assert!(!r.dir.join(".git/rebase-merge").exists());
        assert_eq!(r.out(&["status", "--porcelain"]), "");
    }

    #[test]
    fn failed_stop_action_aborts_the_rebase_cleanly() {
        let r = fixture("badpatch");
        let old_head = r.head();
        let c2 = r.sha_of("c2");
        let err = CliGit
            .remove_patch_from_commit(&r.loc(), &c2, "this is not a patch\n", &opts())
            .unwrap_err();
        assert!(err.to_string().contains("apply"), "{err}");
        // Nothing half-applied: no rebase in progress, HEAD untouched.
        assert!(matches!(
            CliGit.rebase_status(&r.loc()).unwrap(),
            RebaseState::NotRunning
        ));
        assert_eq!(r.head(), old_head);
        assert_eq!(r.out(&["status", "--porcelain"]), "");
    }

    #[test]
    fn failed_abort_after_failed_stop_action_is_reported() {
        let r = fixture("abort-fails");
        let loc = r.loc();
        let c2 = r.sha_of("c2");
        let lock = r.dir.join(".git/index.lock");
        let err = with_edit_stop(&loc, &CliGit, &c2, &opts(), |_| {
            std::fs::write(&lock, b"locked").unwrap();
            anyhow::bail!("stop action failed")
        })
        .unwrap_err();

        let detail = format!("{err:#}");
        assert!(detail.contains("stop action failed"), "{detail}");
        assert!(detail.contains("rebase --abort also failed"), "{detail}");
        assert!(
            detail.contains("still mid-rebase at the edit stop"),
            "{detail}"
        );

        std::fs::remove_file(lock).unwrap();
        CliGit.rebase_abort(&loc).unwrap();
    }
}
