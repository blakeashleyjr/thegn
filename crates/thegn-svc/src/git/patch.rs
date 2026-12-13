//! Custom-patch operations (lazygit's "rebase magic"): a patch built
//! interactively from an old commit's diff (the host holds the selection;
//! thegn-core's `patch::transform_all` renders it) is removed from the
//! commit, split into a new commit, or moved to the index — each a composite
//! sequence around an `edit` rebase stop. The host records the pre-op HEAD
//! in `undo_marks` so one `z` undoes the whole composite.

use super::rebase::{RebaseOps, RebaseOpts, RebaseOutcome};
use super::{GitBackend, gpg_args, run_stdin, run_w};
use anyhow::{Context, Result, bail};
use thegn_core::rebase_todo::TodoAction;
use thegn_core::remote::GitLoc;

fn with_mutation_txn<T>(loc: &GitLoc, args: &[&str], f: impl FnOnce() -> Result<T>) -> Result<T> {
    let _txn = if !loc.is_remote() && crate::bridge::for_loc(loc).is_none() {
        super::begin_mutation_txn(loc, args, super::MUTATION_LOCK_WAIT)?
    } else {
        None
    };
    f()
}

/// Stop a rebase at `sha` with `edit`, run `at_stop`, then continue.
fn with_edit_stop(
    loc: &GitLoc,
    backend: &(impl GitBackend + ?Sized),
    sha: &str,
    opts: &RebaseOpts,
    at_stop: impl FnOnce(&GitLoc) -> Result<()>,
) -> Result<RebaseOutcome> {
    with_mutation_txn(loc, &["rebase", "-i"], || {
        match backend.rebase_retag(loc, sha, &[sha], TodoAction::Edit, opts)? {
            RebaseOutcome::Paused => {}
            RebaseOutcome::Conflict => bail!("rebase hit a conflict before reaching the commit"),
            RebaseOutcome::Done => bail!("rebase did not stop at the commit"),
        }
        if let Err(e) = at_stop(loc) {
            // Leave nothing half-applied: a failed stop action aborts the rebase.
            return match backend.rebase_abort(loc) {
                Ok(()) => Err(e),
                Err(abort) => Err(e.context(format!(
                    "rebase --abort also failed ({abort}); the repository is still mid-rebase at the edit stop: run `git rebase --abort` in {}",
                    loc.path()
                ))),
            };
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

/// Where a pending patch is kept when it could not be re-applied after the
/// rebase finished (git has removed `rebase-merge/` by then).
const UNAPPLIED_PATCH: &str = "thegn-unapplied-patch";

/// The patch a stopped `move_patch_to_index` left for the end of the rebase.
pub(super) fn read_pending_patch(loc: &GitLoc) -> Result<Option<Vec<u8>>> {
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
        return Err(match loc.write_git_path(UNAPPLIED_PATCH, &patch) {
            Ok(()) => error.context(format!(
                "the rebase finished, but the patch moved to the index could not be re-applied; it is saved in the git directory as {UNAPPLIED_PATCH} (apply it with `git apply --index --3way`), or undo with `z`"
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

/// At an edit stop, after reverse-applying a patch: true when the index now
/// matches the stopped commit's parent, i.e. the patch was the commit's whole
/// diff and an amend would leave it empty. A root commit has no parent to
/// compare with and reports false.
fn index_matches_parent(loc: &GitLoc) -> Result<bool> {
    let has_parent = loc
        .git_command(&["rev-parse", "--verify", "--quiet", "HEAD^"])
        .output()
        .context("git rev-parse HEAD^")?
        .status
        .success();
    if !has_parent {
        return Ok(false);
    }
    let out = loc
        .git_command(&["diff", "--cached", "--quiet", "HEAD^", "--"])
        .output()
        .context("git diff --cached --quiet HEAD^")?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!(
            "git diff --cached --quiet HEAD^ failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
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
            if index_matches_parent(loc)? {
                return run_w(loc, &[], &["reset", "--soft", "HEAD^"]).map(|_| ());
            }
            let mut args = gpg_args(opts.override_gpg).to_vec();
            args.extend(["commit", "--amend", "--no-edit", "--no-verify"]);
            run_w(loc, &[], &args).map(|_| ())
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
            let whole_commit = index_matches_parent(loc)?;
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
                return Ok(());
            }
            let mut commit = gpg_args(opts.override_gpg).to_vec();
            commit.extend(["commit", "--no-verify", "-m", message]);
            run_w(loc, &[], &commit).map(|_| ())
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
                return Ok(outcome);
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

    /// THE-3432: when the rewrite stops on a conflict, the patch survives it
    /// and lands in the index once the rebase is continued to completion.
    #[test]
    fn move_patch_to_index_reapplies_the_patch_after_a_conflict_continue() {
        let r = conflict_fixture("toindex-conflict");
        let c2 = r.sha_of("c2");
        let patch = line_patch(&r, &c2, "# redundant");
        let out = CliGit
            .move_patch_to_index(&r.loc(), &c2, &patch, &opts())
            .unwrap();
        assert_eq!(out, RebaseOutcome::Conflict);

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
        let out = CliGit
            .move_patch_to_index(&r.loc(), &c2, &patch, &opts())
            .unwrap();
        assert_eq!(out, RebaseOutcome::Conflict);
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
