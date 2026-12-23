//! Reflog undo/redo: read the HEAD reflog, let thegn-core's planner pick
//! the inverse action, and apply it. The caller (host) records every reset
//! WE make in the DB (`undo_marks`) and shows the plan in a confirm dialog
//! before applying.

use super::{GitBackend, run_w};
use anyhow::{Context, Result, bail};
use thegn_core::git_operand as op;
use thegn_core::reflog::{OurMarks, UndoPlan, checkout_reflog_action, plan_redo, plan_undo};
use thegn_core::remote::GitLoc;

pub trait UndoOps: GitBackend {
    /// What `z` (undo) would do right now.
    fn undo_plan(&self, loc: &GitLoc, marks: &OurMarks) -> Result<UndoPlan> {
        Ok(plan_undo(&self.reflog(loc, 100)?, marks))
    }

    /// What `Z` (redo) would do right now.
    fn redo_plan(&self, loc: &GitLoc, marks: &OurMarks) -> Result<UndoPlan> {
        Ok(plan_redo(&self.reflog(loc, 100)?, marks))
    }

    /// Apply a plan. `autostash` wraps a hard reset of a dirty worktree in
    /// `stash push -u` / `stash pop` (lazygit's guard); the caller asks the
    /// user first. Returns the reset target sha (for `undo_marks`) when the
    /// plan was a reset. A checkout records its provenance in the reflog
    /// subject instead (`GIT_REFLOG_ACTION`), so it returns `None`.
    fn undo_apply(&self, loc: &GitLoc, plan: &UndoPlan, autostash: bool) -> Result<Option<String>> {
        undo_apply_within(self, loc, plan, autostash, super::MUTATION_LOCK_WAIT)
    }
}

impl<T: GitBackend + ?Sized> UndoOps for T {}

/// The hard reset landed but popping the autostash failed (the changes stay in
/// the stash). Carried as the error's context so callers can still record the
/// reset target as an undo mark: the reset happened even though the op failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetAppliedStashKept {
    /// The sha the worktree was reset to.
    pub sha: String,
}

impl std::fmt::Display for ResetAppliedStashKept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("reset succeeded but stash pop failed; your changes remain in the stash")
    }
}

fn undo_apply_within<B: GitBackend + ?Sized>(
    backend: &B,
    loc: &GitLoc,
    plan: &UndoPlan,
    autostash: bool,
    wait: std::time::Duration,
) -> Result<Option<String>> {
    match plan {
        UndoPlan::Nothing => bail!("nothing to undo"),
        UndoPlan::Checkout { branch, redo, .. } => {
            let _txn = if !loc.is_remote() && crate::bridge::for_loc(loc).is_none() {
                super::begin_mutation_txn(loc, &["checkout", branch], wait)?
            } else {
                None
            };
            let branch = op::branch_name(branch)?;
            // Tag the reflog entry so the planners see this checkout as ours
            // (an undo/redo mark) rather than a fresh user action.
            let action = checkout_reflog_action(branch, *redo);
            // The trailing `--` pins `branch` as a revision. Without it git
            // falls back to treating a name that is no longer a ref as a
            // pathspec and silently restores that file from the index,
            // discarding the user's uncommitted edits to it.
            run_w(
                loc,
                &[("GIT_REFLOG_ACTION", action.as_str())],
                &["checkout", branch, "--"],
            )?;
            Ok(None)
        }
        UndoPlan::HardResetTo { sha, .. } => {
            let _txn = if !loc.is_remote() && crate::bridge::for_loc(loc).is_none() {
                super::begin_mutation_txn(loc, &["reset", "--hard", sha], wait)?
            } else {
                None
            };
            // Validate before the autostash so a refusal changes nothing.
            let target = op::revision(sha)?;
            let unknown = || {
                format!(
                    "worktree state unknown \u{2014} nothing was changed; run `git status` in {} to diagnose",
                    loc.path()
                )
            };
            // With autostash the dirty probe is racy (edits can land after
            // it), so always attempt the push; `stash push` is a no-op
            // when there is nothing to save, and the ref comparison below
            // is what tells us whether it saved anything. Without
            // autostash, unknown dirtiness must never read as clean.
            let pushed = if autostash {
                let before = stash_top(loc).with_context(unknown)?;
                run_w(
                    loc,
                    &[],
                    &["stash", "push", "-u", "-m", "[thegn] undo autostash"],
                )
                .with_context(unknown)?;
                let after = stash_top(loc).with_context(unknown)?;
                // exit 0 with "No local changes to save" leaves the ref
                // alone; popping then would apply an unrelated older stash.
                if after != before { after } else { None }
            } else {
                backend.is_dirty(loc).with_context(unknown)?;
                None
            };
            let reset = run_w(loc, &[], &["reset", "--hard", target]);
            if let Some(entry) = pushed {
                // Pop even when the reset failed; a pop conflict surfaces
                // through the normal conflict UX. Pop exactly our entry.
                let pop = pop_entry(loc, &entry);
                if let Err(pop) = pop {
                    // The stash is kept; say so rather than losing track of it.
                    return match reset {
                        Err(e) => Err(e.context(format!(
                            "stash pop also failed ({pop}); your changes remain in the stash"
                        ))),
                        Ok(_) => Err(pop.context(ResetAppliedStashKept { sha: sha.clone() })),
                    };
                }
            }
            reset?;
            Ok(Some(sha.clone()))
        }
    }
}

/// Object id at `refs/stash`, `None` when there is no stash. A read failure is
/// an error (not "no stash").
fn stash_top(loc: &GitLoc) -> Result<Option<String>> {
    let out = run_w(
        loc,
        &[],
        &["for-each-ref", "--format=%(objectname)", "refs/stash"],
    )?;
    Ok(out
        .lines()
        .next()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty()))
}

/// Pop the stash entry whose commit is `entry`, wherever it sits in the list.
fn pop_entry(loc: &GitLoc, entry: &str) -> Result<()> {
    let list = run_w(loc, &[], &["stash", "list", "--format=%H"])?;
    let idx = list
        .lines()
        .position(|l| l.trim() == entry)
        .ok_or_else(|| anyhow::anyhow!("autostash entry {entry} not found in the stash list"))?;
    run_w(loc, &[], &["stash", "pop", &format!("stash@{{{idx}}}")]).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::super::testutil::{TestRepo, git_in};
    use super::super::{BranchOps, CliGit, GitBackend};
    use super::{ResetAppliedStashKept, UndoOps, undo_apply_within};
    use std::path::Path;
    use thegn_core::reflog::{OurMarks, UndoPlan};

    /// Ops run through `GitLoc` (the user's real git env, not the testutil
    /// env), so the repo itself needs an identity (autostash commits objects)
    /// and gpg pinned off.
    fn ident(dir: &Path) {
        git_in(dir, &["config", "user.name", "t"]);
        git_in(dir, &["config", "user.email", "t@e"]);
        git_in(dir, &["config", "commit.gpgsign", "false"]);
    }

    #[test]
    fn undo_apply_refuses_option_shaped_targets() {
        let repo = TestRepo::new("undo-dash");
        let loc = repo.loc();
        let reset = UndoPlan::HardResetTo {
            sha: "--hard".into(),
            undoing: String::new(),
        };
        assert!(CliGit.undo_apply(&loc, &reset, true).is_err());
        let co = UndoPlan::Checkout {
            branch: "--orphan".into(),
            undoing: String::new(),
            redo: false,
        };
        assert!(CliGit.undo_apply(&loc, &co, false).is_err());
    }

    /// The reflog can name a branch that has since been deleted. A tracked
    /// file with that name must not be restored (its edits discarded) in
    /// place of the checkout.
    #[test]
    fn checkout_undo_of_a_missing_branch_never_restores_a_same_named_file() {
        let repo = TestRepo::new("un-checkout-pathspec");
        ident(&repo.dir);
        repo.commit_file("gone", "committed\n", "c0");
        std::fs::write(repo.dir.join("gone"), "uncommitted edit\n").unwrap();
        let plan = UndoPlan::Checkout {
            branch: "gone".into(),
            undoing: "checkout: moving from gone to main".into(),
            redo: false,
        };
        assert!(CliGit.undo_apply(&repo.loc(), &plan, false).is_err());
        assert_eq!(
            std::fs::read_to_string(repo.dir.join("gone")).unwrap(),
            "uncommitted edit\n"
        );
    }

    #[test]
    fn undo_a_commit_then_redo_it_via_the_recorded_mark() {
        let repo = TestRepo::new("un-commit");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c1");
        repo.commit_file("f.txt", "two\n", "c2");
        let c1 = repo.sha_of("c1");
        let c2 = repo.sha_of("c2");
        let loc = repo.loc();

        // Undo: the plan targets the pre-c2 state (HEAD before the commit).
        let plan = CliGit.undo_plan(&loc, &OurMarks::default()).unwrap();
        match &plan {
            UndoPlan::HardResetTo { sha, undoing } => {
                assert_eq!(sha, &c1);
                assert!(undoing.contains("c2"), "{undoing:?}");
            }
            other => panic!("expected a hard reset, got {other:?}"),
        }
        let mark = CliGit
            .undo_apply(&loc, &plan, false)
            .unwrap()
            .expect("a reset reports its target for the marks DB");
        assert_eq!(mark, c1);
        assert_eq!(repo.head(), c1);
        assert_eq!(repo.subjects(), vec!["c1"]);

        // Feed the mark back: redo now offers the redone (c2) state.
        let marks = OurMarks::new([mark]);
        let redo = CliGit.redo_plan(&loc, &marks).unwrap();
        match &redo {
            UndoPlan::HardResetTo { sha, .. } => assert_eq!(sha, &c2),
            other => panic!("expected a hard reset, got {other:?}"),
        }
        CliGit.undo_apply(&loc, &redo, false).unwrap();
        assert_eq!(repo.head(), c2);
        assert_eq!(
            std::fs::read_to_string(repo.dir.join("f.txt")).unwrap(),
            "two\n"
        );
    }

    #[test]
    fn undo_a_checkout_returns_to_the_previous_branch() {
        let repo = TestRepo::new("un-checkout");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c0");
        git_in(&repo.dir, &["checkout", "-q", "-b", "feat"]);
        let loc = repo.loc();

        let plan = CliGit.undo_plan(&loc, &OurMarks::default()).unwrap();
        assert_eq!(
            plan,
            UndoPlan::Checkout {
                branch: "main".into(),
                undoing: "checkout: moving from main to feat".into(),
                redo: false,
            }
        );
        let mark = CliGit.undo_apply(&loc, &plan, false).unwrap();
        assert!(mark.is_none(), "checkout undos record no DB mark");
        assert_eq!(CliGit.current_branch(&loc).unwrap(), "main");
    }

    /// THE-3529: commit, `checkout -b feat`, undo, undo. The checkout undo is
    /// tagged in the reflog, so the second undo walks back to the commit
    /// instead of toggling to `feat`, and redo after the first undo replays
    /// the checkout.
    #[test]
    fn undoing_a_checkout_walks_back_instead_of_toggling() {
        let repo = TestRepo::new("un-checkout-walk");
        ident(&repo.dir);
        repo.commit_file("f.txt", "zero\n", "c0");
        repo.commit_file("f.txt", "one\n", "c1");
        let c0 = repo.sha_of("c0");
        git_in(&repo.dir, &["checkout", "-q", "-b", "feat"]);
        let loc = repo.loc();
        let none = OurMarks::default();

        let first = CliGit.undo_plan(&loc, &none).unwrap();
        assert_eq!(CliGit.undo_apply(&loc, &first, false).unwrap(), None);
        assert_eq!(CliGit.current_branch(&loc).unwrap(), "main");

        let redo = CliGit.redo_plan(&loc, &none).unwrap();
        assert_eq!(
            redo,
            UndoPlan::Checkout {
                branch: "feat".into(),
                undoing: "checkout: moving from main to feat".into(),
                redo: true,
            }
        );

        match CliGit.undo_plan(&loc, &none).unwrap() {
            UndoPlan::HardResetTo { sha, undoing } => {
                assert_eq!(sha, c0);
                assert!(undoing.contains("c1"), "{undoing:?}");
            }
            other => panic!("expected the commit to be undone, got {other:?}"),
        }
    }

    #[test]
    fn checkout_undo_refuses_a_held_transaction() {
        let repo = TestRepo::new("un-checkout-txn");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c0");
        git_in(&repo.dir, &["checkout", "-q", "-b", "feat"]);
        let loc = repo.loc();
        let plan = UndoPlan::Checkout {
            branch: "main".into(),
            undoing: "checkout: moving from main to feat".into(),
            redo: false,
        };
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worktree = repo.dir.clone();
        let holder = std::thread::spawn(move || {
            let txn =
                thegn_core::util::begin_git_mutation(&worktree, std::time::Duration::from_secs(5))
                    .unwrap();
            ready_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            drop(txn);
        });
        ready_rx.recv().unwrap();

        let error = undo_apply_within(
            &CliGit,
            &loc,
            &plan,
            false,
            std::time::Duration::from_millis(100),
        )
        .unwrap_err();
        assert!(error.to_string().contains("mutation lock"), "{error:#}");
        assert_eq!(CliGit.current_branch(&loc).unwrap(), "feat");

        release_tx.send(()).unwrap();
        holder.join().unwrap();
    }

    #[test]
    fn undo_apply_autostash_preserves_dirty_changes() {
        let repo = TestRepo::new("un-autostash");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c1");
        repo.commit_file("g.txt", "g\n", "c2");
        let c1 = repo.sha_of("c1");
        // Dirty a file whose content is identical in both commits, so the
        // post-reset stash pop applies cleanly.
        std::fs::write(repo.dir.join("f.txt"), "dirty\n").unwrap();
        let loc = repo.loc();

        let plan = CliGit.undo_plan(&loc, &OurMarks::default()).unwrap();
        let mark = CliGit.undo_apply(&loc, &plan, true).unwrap();
        assert_eq!(mark.as_deref(), Some(c1.as_str()));
        assert_eq!(repo.head(), c1, "the reset happened");
        assert!(!repo.dir.join("g.txt").exists(), "c2's file is gone");
        assert_eq!(
            std::fs::read_to_string(repo.dir.join("f.txt")).unwrap(),
            "dirty\n",
            "the dirty change survived the round trip"
        );
        assert!(
            CliGit.stash_list(&loc).unwrap().is_empty(),
            "the autostash was popped, not left behind"
        );
    }

    #[test]
    fn undo_apply_holds_one_transaction_across_autostash_and_reset() {
        let repo = TestRepo::new("un-autostash-txn");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c1");
        repo.commit_file("g.txt", "g\n", "c2");
        let c1 = repo.sha_of("c1");
        std::fs::write(repo.dir.join("f.txt"), "dirty\n").unwrap();
        let loc = repo.loc();
        let head = repo.head();
        let plan = UndoPlan::HardResetTo {
            sha: c1,
            undoing: "reset: HEAD@{1}".into(),
        };
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worktree = repo.dir.clone();
        let holder = std::thread::spawn(move || {
            let txn =
                thegn_core::util::begin_git_mutation(&worktree, std::time::Duration::from_secs(5))
                    .unwrap();
            ready_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            drop(txn);
        });
        ready_rx.recv().unwrap();

        let error = undo_apply_within(
            &CliGit,
            &loc,
            &plan,
            true,
            std::time::Duration::from_millis(100),
        )
        .unwrap_err();
        assert!(error.to_string().contains("mutation lock"), "{error:#}");
        assert_eq!(repo.head(), head);
        assert!(!repo.dir.join(".git/refs/stash").exists());
        assert_eq!(
            std::fs::read_to_string(repo.dir.join("f.txt")).unwrap(),
            "dirty\n"
        );

        release_tx.send(()).unwrap();
        holder.join().unwrap();
    }

    #[test]
    fn nested_steps_reuse_the_grant() {
        let repo = TestRepo::new("un-nested-txn");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c1");
        repo.commit_file("g.txt", "g\n", "c2");
        let c1 = repo.sha_of("c1");
        std::fs::write(repo.dir.join("f.txt"), "dirty\n").unwrap();
        let loc = repo.loc();
        let plan = UndoPlan::HardResetTo {
            sha: c1.clone(),
            undoing: "reset: HEAD@{1}".into(),
        };

        let result = undo_apply_within(
            &CliGit,
            &loc,
            &plan,
            true,
            std::time::Duration::from_millis(100),
        );

        assert_eq!(result.unwrap().as_deref(), Some(c1.as_str()));
        assert_eq!(repo.head(), c1);
        assert_eq!(
            std::fs::read_to_string(repo.dir.join("f.txt")).unwrap(),
            "dirty\n"
        );
        assert!(CliGit.stash_list(&loc).unwrap().is_empty());
    }

    #[test]
    fn undo_apply_refuses_when_dirtiness_is_unknown() {
        let repo = TestRepo::new("un-unknown-dirty");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c1");
        repo.commit_file("f.txt", "two\n", "c2");
        std::fs::write(repo.dir.join("f.txt"), "precious\n").unwrap();
        let loc = repo.loc();
        let plan = CliGit.undo_plan(&loc, &OurMarks::default()).unwrap();
        let head = repo.head();
        // A corrupt index makes the status read fail; that must not read as
        // clean. Without autostash `reset --hard` would succeed here (it
        // rewrites the index), so only the refusal protects the file.
        std::fs::write(repo.dir.join(".git/index"), b"garbage").unwrap();
        assert!(CliGit.status(&loc).is_err(), "precondition: status fails");
        let err = CliGit.undo_apply(&loc, &plan, false).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("worktree state unknown"), "{msg}");
        assert!(msg.contains("nothing was changed"), "{msg}");
        assert!(msg.contains("git status"), "{msg}");
        assert_eq!(repo.head(), head, "no reset ran");
        assert_eq!(
            std::fs::read_to_string(repo.dir.join("f.txt")).unwrap(),
            "precious\n"
        );
    }

    #[test]
    fn undo_apply_autostash_refuses_when_the_stash_cannot_be_made() {
        let repo = TestRepo::new("un-unknown-autostash");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c1");
        repo.commit_file("f.txt", "two\n", "c2");
        std::fs::write(repo.dir.join("f.txt"), "precious\n").unwrap();
        let loc = repo.loc();
        let plan = CliGit.undo_plan(&loc, &OurMarks::default()).unwrap();
        let head = repo.head();
        std::fs::write(repo.dir.join(".git/index"), b"garbage").unwrap();
        let err = CliGit.undo_apply(&loc, &plan, true).unwrap_err();
        assert!(
            format!("{err:#}").contains("worktree state unknown"),
            "{err:#}"
        );
        assert_eq!(repo.head(), head, "no reset ran");
        assert_eq!(
            std::fs::read_to_string(repo.dir.join("f.txt")).unwrap(),
            "precious\n"
        );
    }

    #[test]
    fn a_landed_reset_with_a_failed_pop_still_reports_its_target() {
        let repo = TestRepo::new("un-pop-conflict");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c1");
        repo.commit_file("f.txt", "two\n", "c2");
        let c1 = repo.sha_of("c1");
        // Dirty the file c2 changed: the pop onto c1 conflicts.
        std::fs::write(repo.dir.join("f.txt"), "dirty\n").unwrap();
        let loc = repo.loc();
        let plan = CliGit.undo_plan(&loc, &OurMarks::default()).unwrap();
        let err = CliGit.undo_apply(&loc, &plan, true).unwrap_err();
        assert_eq!(repo.head(), c1, "the reset landed");
        let applied = err
            .downcast_ref::<ResetAppliedStashKept>()
            .expect("the error names the landed reset so the host can mark it");
        assert_eq!(applied.sha, c1);
        assert!(
            format!("{err}").contains("your changes remain in the stash"),
            "{err:#}"
        );
        assert_eq!(CliGit.stash_list(&loc).unwrap().len(), 1, "stash kept");
    }

    #[test]
    fn autostash_with_nothing_to_save_leaves_a_preexisting_stash_alone() {
        let repo = TestRepo::new("un-stash-survives");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c1");
        repo.commit_file("g.txt", "g\n", "c2");
        let loc = repo.loc();
        let plan = CliGit.undo_plan(&loc, &OurMarks::default()).unwrap();
        // A user stash from before the undo (planned first: stash writes the reflog).
        std::fs::write(repo.dir.join("f.txt"), "user stash\n").unwrap();
        repo.out(&["stash", "push", "-m", "mine"]);
        let before = repo.out(&["rev-parse", "refs/stash"]);
        // Clean tree: push saves nothing and exits 0.
        CliGit.undo_apply(&loc, &plan, true).unwrap();
        assert_eq!(repo.subjects(), vec!["c1"], "the reset happened");
        assert_eq!(repo.out(&["rev-parse", "refs/stash"]), before);
        assert_eq!(
            std::fs::read_to_string(repo.dir.join("f.txt")).unwrap(),
            "one\n",
            "the unrelated stash was not applied"
        );
    }

    #[test]
    fn autostash_pops_only_its_own_entry_above_an_older_stash() {
        let repo = TestRepo::new("un-stash-own");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c1");
        repo.commit_file("g.txt", "g\n", "c2");
        std::fs::write(repo.dir.join("f.txt"), "user stash\n").unwrap();
        let loc = repo.loc();
        let plan = CliGit.undo_plan(&loc, &OurMarks::default()).unwrap();
        repo.out(&["stash", "push", "-m", "mine"]);
        std::fs::write(repo.dir.join("f.txt"), "dirty\n").unwrap();
        let older = repo.out(&["rev-parse", "refs/stash"]);
        CliGit.undo_apply(&loc, &plan, true).unwrap();
        assert_eq!(
            std::fs::read_to_string(repo.dir.join("f.txt")).unwrap(),
            "dirty\n"
        );
        assert_eq!(repo.out(&["rev-parse", "refs/stash"]), older);
    }

    #[test]
    fn undo_plan_computes_during_a_merge_conflict() {
        let repo = TestRepo::new("un-midmerge");
        ident(&repo.dir);
        repo.commit_file("f.txt", "base\n", "c0");
        git_in(&repo.dir, &["checkout", "-q", "-b", "feat"]);
        repo.commit_file("f.txt", "feat\n", "fx");
        git_in(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit_file("f.txt", "main\n", "mx");
        let loc = repo.loc();

        let _ = CliGit.merge(&loc, "feat"); // best-effort: conflicts by design (conflicts → Err, MERGE_HEAD set)
        assert!(CliGit.merge_state(&loc).unwrap().is_some());
        // Whether to allow applying mid-merge is the host's call; planning
        // alone must stay total.
        let plan = CliGit.undo_plan(&loc, &OurMarks::default());
        assert!(plan.is_ok(), "{plan:?}");
    }
}
