//! Off-loop worktree rename (audit run.rs:12131 / run.rs:12147).
//!
//! `worktree::BranchSet::load` runs `git for-each-ref` + `git worktree list`,
//! and `worktree::rename` runs `git branch -m` + `git worktree move` — several
//! subprocesses plus a directory move. Running them inline in the key-dispatch
//! match blocks the event loop (violating the no-blocking-I/O invariant), so
//! `request` moves the whole thing onto `spawn_blocking` and hands the result
//! back over a channel + waker pulse, exactly like the git-op pipeline.
//!
//! The completion (`apply`) re-keys the live session group by IDENTITY
//! (`old_path`), never by the index captured when the rename prompt opened:
//! background reaps/prunes shift indices while the modal is open, so re-keying
//! by a stale index would corrupt an unrelated worktree's name + path.

use crate::session::Session;
use std::path::{Path, PathBuf};
use termwiz::terminal::TerminalWaker;
use tokio::sync::mpsc as tokio_mpsc;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SweepNote {
    Info(String),
    Warn(String),
}

pub(crate) fn sweep_rename_journals(
    roots: &[PathBuf],
    pending: impl Fn(&Path) -> Result<bool, String>,
    reconcile: impl Fn(&Path) -> Result<Option<thegn_core::worktree::RenameRecovery>, String>,
) -> Vec<SweepNote> {
    let mut notes = Vec::new();
    for root in roots {
        let shown_root = crate::merge_sweep::safe_display(&root.display().to_string());
        match pending(root) {
            Ok(false) => {}
            Err(error) => notes.push(SweepNote::Warn(format!(
                "rename journal check failed for {shown_root}: {}",
                crate::merge_sweep::safe_display(&error)
            ))),
            Ok(true) => match reconcile(root) {
                Ok(Some(thegn_core::worktree::RenameRecovery::RolledBack)) => {
                    notes.push(SweepNote::Info(format!(
                        "rolled back an interrupted worktree rename in {shown_root}"
                    )));
                }
                Ok(Some(
                    thegn_core::worktree::RenameRecovery::Completed
                    | thegn_core::worktree::RenameRecovery::NotStarted,
                )) => notes.push(SweepNote::Info(format!(
                    "cleared a finished rename journal in {shown_root}"
                ))),
                Ok(None) => {}
                Err(error) => notes.push(SweepNote::Warn(format!(
                    "interrupted worktree rename in {shown_root}: {}",
                    crate::merge_sweep::safe_display(&error)
                ))),
            },
        }
    }
    notes
}

pub(crate) fn spawn_launch_sweep(
    refresh_tx: tokio_mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: TerminalWaker,
) {
    if crate::remote_mode::active() {
        return;
    }
    tokio::task::spawn_blocking(move || {
        use thegn_core::store::WorkspaceStore;

        let db = match thegn_core::db::Db::open() {
            Ok(db) => db,
            Err(error) => {
                tracing::debug!(target: "thegn::worktree", %error, "rename journal sweep skipped: state DB unavailable");
                return;
            }
        };
        let workspaces = match db.workspaces() {
            Ok(workspaces) => workspaces,
            Err(error) => {
                tracing::debug!(target: "thegn::worktree", %error, "rename journal sweep skipped: state DB unavailable");
                return;
            }
        };
        let roots: Vec<PathBuf> = workspaces
            .into_iter()
            .filter(|workspace| workspace.kind == "repo")
            .map(|workspace| PathBuf::from(workspace.repo_path))
            .collect();
        let notes = sweep_rename_journals(
            &roots,
            thegn_core::worktree::rename_intent_pending,
            thegn_core::worktree::reconcile_rename_intent,
        );
        if notes.is_empty() {
            return;
        }
        let priority = if notes.iter().any(|note| matches!(note, SweepNote::Warn(_))) {
            thegn_core::notification::Priority::Alert
        } else {
            thegn_core::notification::Priority::Info
        };
        let message = notes
            .into_iter()
            .map(|note| match note {
                SweepNote::Info(text) | SweepNote::Warn(text) => text,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if let Err(error) =
            refresh_tx.send(crate::hydrate::RefreshKind::Toast { message, priority })
        {
            tracing::debug!(target: "thegn::worktree", %error, "rename journal sweep toast receiver is gone");
            return;
        }
        if let Err(error) = waker.wake() {
            tracing::debug!(target: "thegn::worktree", %error, "rename journal sweep toast wake failed");
        }
    });
}

pub(crate) struct RegistryRename {
    pub(crate) old_path: String,
    pub(crate) new_path: String,
    pub(crate) tab: String,
    pub(crate) want: String,
}

/// One finished (or failed) worktree rename, tagged with the pre-rename
/// identity so the loop can re-locate the group even if indices shifted.
pub(crate) struct RenameDone {
    /// The worktree's path BEFORE the rename — the stable key for re-location.
    pub old_path: String,
    /// The group's `{slug}/{branch}` name when the prompt opened. Only used to
    /// derive the registry tab when the group has left the session.
    pub old_tab: String,
    /// The deduped branch the user actually got (may differ from what was typed).
    pub want: String,
    pub result: Result<std::path::PathBuf, String>,
    pub git_identity: Option<thegn_core::worktree::GitWorktreeIdentity>,
}

/// The worktree a rename prompt was opened on, captured when it opened.
pub(crate) struct RenameTarget {
    pub(crate) repo_root: String,
    /// Path and branch identify the worktree.
    pub(crate) old_path: String,
    pub(crate) old_branch: String,
    /// The group's `{slug}/{branch}` name, so a completion can still re-key
    /// the registry if the group left the session meanwhile.
    pub(crate) old_tab: String,
}

/// Run the branch/worktree rename off the loop. `target` identifies the
/// worktree; `text` is the raw typed name. The result lands on `tx` with a
/// waker pulse.
pub(crate) fn request(
    target: RenameTarget,
    text: String,
    cfg: thegn_core::config::Config,
    tx: &tokio_mpsc::UnboundedSender<RenameDone>,
    waker: &TerminalWaker,
) {
    let tx = tx.clone();
    let waker = waker.clone();
    tokio::task::spawn_blocking(move || {
        use thegn_core::store::WorktreeAuxStore;

        let RenameTarget {
            repo_root,
            old_path,
            old_branch,
            old_tab,
        } = target;
        let root = std::path::Path::new(&repo_root);
        let observed = thegn_core::db::Db::open().and_then(|db| db.observe_merge_claim(&old_path));
        let (want, result) = rename_checked(
            root,
            &old_path,
            &old_branch,
            &text,
            &cfg,
            observed,
        );
        let git_identity = result.as_ref().ok().and_then(|path| {
            let db = thegn_core::db::Db::open().ok()?;
            crate::drawer_state::capture_renamed_identity(&db, &cfg, &old_path, root, path)
        });
        // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
        let _ = tx.send(RenameDone {
            old_path,
            old_tab,
            want,
            result,
            git_identity,
        });
        let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
    });
}

/// The blocking body of a worktree rename, shared by the loop's off-thread
/// [`request`] and the control API's `worktrees.rename`: refuse a worktree with
/// a merge-queue row, reconcile any pending rename journal, dedupe `text`
/// against the repository's branches (excluding `old_branch`), then move the
/// branch and directory. Returns the name the user actually got (the typed one
/// on a refusal) and the new path. `observed` is the merge-queue read of
/// `old_path`, so the caller chooses which database answers it.
pub(crate) fn rename_checked(
    root: &Path,
    old_path: &str,
    old_branch: &str,
    text: &str,
    cfg: &thegn_core::config::Config,
    observed: anyhow::Result<Option<thegn_core::store::MergeClaimView>>,
) -> (String, Result<PathBuf, String>) {
    if let Some(reason) = merge_claim_refusal(observed, old_branch) {
        return (text.trim().to_string(), Err(reason));
    }
    // Recover an interrupted rename before reading the branch inventory: a
    // split rename leaves its temporary branch in Git, which would otherwise
    // look like an ancestor collision against the name the user wants.
    if let Err(reason) = recover_pending_rename(root) {
        return (
            text.trim().to_string(),
            Err(format!("refusing to rename {old_branch}: {reason}")),
        );
    }
    // Dedupe the typed name against existing branches (excluding the one being
    // renamed) — this is a git read, hence off-loop.
    let want = match deduped_name(root, old_branch, text.trim()) {
        Ok(want) => want,
        Err(reason) => return (text.trim().to_string(), Err(reason)),
    };
    let result = thegn_core::worktree::rename(root, Path::new(old_path), old_branch, &want, cfg);
    (want, result)
}

/// Reconcile an interrupted rename journal before choosing the destination
/// branch. Returns `Ok(())` when no journal is pending.
fn recover_pending_rename(root: &Path) -> Result<(), String> {
    if thegn_core::worktree::rename_intent_pending(root)? {
        thegn_core::worktree::reconcile_rename_intent(root)?;
    }
    Ok(())
}

/// Apply a finished rename optimistically to the live session. The registry
/// write is queued on the FIFO DB writer; failures return asynchronously.
pub(crate) fn apply(
    session: &mut Session,
    region_last_w: &mut Option<String>,
    done: RenameDone,
    tx: &tokio_mpsc::UnboundedSender<crate::run::run_pending_db::PendingDbResult>,
    waker: &TerminalWaker,
) -> String {
    apply_with(session, region_last_w, done, |request| {
        let status_want = request.want.clone();
        let want = request.want;
        let old_path = request.old_path;
        let new_path = request.new_path;
        let tab = request.tab;
        use thegn_core::store::WorkspaceStore;
        crate::run::run_pending_db::queue_reported_write(
            tx,
            waker,
            move |db| {
                db.rename_worktree(&old_path, &new_path, &tab, &want)
                    .map_err(|error| error.to_string())
            },
            move |error: String| registry_failure_status(&status_want, &error),
        );
    })
}

pub(crate) fn registry_failure_status(want: &str, error: &str) -> String {
    format!("Renamed to {want} (registry update failed: {error})")
}

/// Dedupe `typed` against the repo's branches (excluding `old_branch`),
/// refusing when Git cannot provide the inventory that proves the name free.
fn deduped_name(root: &std::path::Path, old_branch: &str, typed: &str) -> Result<String, String> {
    let taken = thegn_core::worktree::BranchSet::load_checked(root).map_err(|error| {
        format!(
            "refusing to rename {old_branch}: could not list existing branches ({error}); nothing was changed"
        )
    })?;
    dedupe_against(taken, old_branch, typed)
}

/// Dedupe `typed` against `taken` minus `old_branch`. An existing branch that
/// is a path ancestor of `typed` (`tg` for `tg/x`) is refused here: Git cannot
/// store both refs and no suffix clears the clash, so `dedupe` hands the name
/// back unchanged and the rename would only fail later inside `git branch -m`.
fn dedupe_against(
    mut taken: thegn_core::worktree::BranchSet,
    old_branch: &str,
    typed: &str,
) -> Result<String, String> {
    taken.remove(old_branch);
    if let Some(ancestor) = taken.ancestor_taken(typed) {
        return Err(format!(
            "refusing to rename {old_branch}: branch '{typed}' cannot exist because branch '{ancestor}' already exists; nothing was changed"
        ));
    }
    Ok(thegn_core::worktree::dedupe(typed, &taken))
}

/// Why a rename must not start: the worktree has a merge-queue row (held by a
/// drain or not), or the queue could not be read. `None` lets the rename proceed.
fn merge_claim_refusal(
    observed: anyhow::Result<Option<thegn_core::store::MergeClaimView>>,
    old_branch: &str,
) -> Option<String> {
    match observed {
        Err(error) => Some(format!(
            "refusing to rename {old_branch}: could not read its merge-queue row ({error:#}); nothing was changed"
        )),
        Ok(Some(view)) if view.phase != "unclaimed" => Some(format!(
            "refusing to rename {old_branch}: {} ({}, phase {}); retry once the drain finishes",
            thegn_core::store::MERGE_CLAIM_ACTIVE,
            view.owner_hint.as_deref().unwrap_or("owner unknown"),
            view.phase
        )),
        Ok(Some(view)) => Some(format!(
            "refusing to rename {old_branch}: it has a merge-queue row ({}); run `thegn merge rm` on it first; nothing was changed",
            view.phase
        )),
        Ok(None) => None,
    }
}

/// `apply` with the registry queue injected as a seam.
///
/// The session re-keying is pure; only the cache write touches the world. A
/// unit test must never open the CANONICAL `$XDG_STATE_HOME/thegn/thegn.db`.
fn apply_with(
    session: &mut Session,
    region_last_w: &mut Option<String>,
    done: RenameDone,
    queue_rename: impl FnOnce(RegistryRename),
) -> String {
    let RenameDone {
        old_path,
        old_tab,
        want,
        result,
        git_identity,
    } = done;
    let new_path = match result {
        Ok(p) => p,
        Err(why) => return format!("rename failed: {why}"),
    };
    let new_path_s = new_path.to_string_lossy().into_owned();
    // Resolve the group by IDENTITY (old_path), never by a captured index —
    // background reaps/prunes may have shifted indices while the modal was open.
    let Some(g) = session.worktrees.iter_mut().find(|g| g.path == old_path) else {
        // Git already moved the branch and checkout; leaving the registry row
        // keyed at the old path would orphan its position and folder when the
        // workspace is loaded again.
        // A same-name rename succeeds with the old path, so there is no move
        // to persist. In particular, rename_worktree's cleanup would retire
        // historical merge-queue events when this worktree has no queue row.
        if old_path != new_path_s
            && let Some((slug, _)) = crate::sidebar::split_tab(&old_tab)
        {
            queue_rename(RegistryRename {
                old_path,
                new_path: new_path_s,
                tab: thegn_core::repo::branch_tab(&slug, &want),
                want: want.clone(),
            });
        }
        return format!("Renamed to {want} (worktree no longer in session)");
    };
    let slug = crate::sidebar::split_tab(&g.name)
        .map(|(s, _)| s)
        .unwrap_or_default();
    let old_name = g.name.clone();
    g.name = thegn_core::repo::branch_tab(&slug, &want);
    g.path = new_path_s.clone();
    g.git_identity = git_identity;
    let tab = g.name.clone();
    if region_last_w.as_deref() == Some(old_name.as_str()) {
        *region_last_w = Some(tab.clone());
    }
    if old_path != new_path_s {
        queue_rename(RegistryRename {
            old_path,
            new_path: new_path_s,
            tab,
            want: want.clone(),
        });
    }
    format!("Renamed to {want}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{GroupKind, Session, WorktreeGroup};
    use std::cell::RefCell;
    use thegn_core::store::{MergeClaimRequest, MergeClaimView, WorkspaceStore, WorktreeAuxStore};

    fn group(name: &str, path: &str) -> WorktreeGroup {
        WorktreeGroup::new(name, GroupKind::Branch, path)
    }

    #[test]
    fn launch_sweep_reconciles_only_roots_with_a_journal() {
        let roots = [
            PathBuf::from("/repo/a"),
            PathBuf::from("/repo/b"),
            PathBuf::from("/repo/c"),
        ];
        let reconciled = RefCell::new(Vec::new());
        let notes = sweep_rename_journals(
            &roots,
            |root| Ok(root.file_name().is_some_and(|name| name == "b")),
            |root| {
                reconciled.borrow_mut().push(root.to_path_buf());
                Ok(Some(thegn_core::worktree::RenameRecovery::RolledBack))
            },
        );
        assert_eq!(*reconciled.borrow(), vec![PathBuf::from("/repo/b")]);
        assert_eq!(
            notes,
            vec![SweepNote::Info(
                "rolled back an interrupted worktree rename in /repo/b".into()
            )]
        );
    }

    #[test]
    fn launch_sweep_keeps_going_after_an_ambiguous_journal() {
        let roots = [PathBuf::from("/repo/b"), PathBuf::from("/repo/c")];
        let notes = sweep_rename_journals(
            &roots,
            |_| Ok(true),
            |root| {
                if root.file_name().is_some_and(|name| name == "b") {
                    Err("ambiguous state; journal kept at /x".into())
                } else {
                    Ok(Some(thegn_core::worktree::RenameRecovery::Completed))
                }
            },
        );
        assert!(matches!(
            notes.as_slice(),
            [SweepNote::Warn(warning), SweepNote::Info(info)]
                if warning.contains("journal kept") && info.contains("/repo/c")
        ));

        let pending_error = sweep_rename_journals(
            &[PathBuf::from("/repo/unreadable")],
            |_| Err("permission denied".into()),
            |_| Ok(None),
        );
        assert!(matches!(
            pending_error.as_slice(),
            [SweepNote::Warn(text)] if text.contains("check failed")
        ));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "real git fixture exercises journal rollback"
    )]
    fn launch_sweep_rolls_back_a_real_split_rename() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let run = |args: &[&str]| {
            thegn_core::util::git_cmd(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .status()
                .unwrap()
        };
        assert!(run(&["init", "-q", "-b", "main"]).success());
        assert!(run(&["config", "user.email", "t@t.t"]).success());
        assert!(run(&["config", "user.name", "t"]).success());
        assert!(
            run(&[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-q",
                "-m",
                "init"
            ])
            .success()
        );

        let wt_old = dir.path().join("wt-old");
        assert!(
            run(&[
                "worktree",
                "add",
                "-q",
                "-b",
                "old",
                wt_old.to_str().unwrap(),
                "main"
            ])
            .success()
        );
        let repo = std::fs::canonicalize(repo).unwrap();
        let wt_old = std::fs::canonicalize(wt_old).unwrap();
        let wt_new = dir.path().join("wt-new");
        let journal = repo.join(".git/thegn-rename-intent.json");
        std::fs::write(
            journal.as_path(),
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "old_branch": "old",
                "new_branch": "new",
                "old_path": wt_old.to_string_lossy(),
                "new_path": wt_new.to_string_lossy(),
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(
            thegn_core::util::git_cmd(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["branch", "-m", "old", "new"])
                .status()
                .unwrap()
                .success()
        );

        let notes = sweep_rename_journals(
            std::slice::from_ref(&repo),
            thegn_core::worktree::rename_intent_pending,
            thegn_core::worktree::reconcile_rename_intent,
        );
        assert!(matches!(&notes[..], [SweepNote::Info(text)] if text.contains("rolled back")));
        assert!(
            thegn_core::util::git_cmd(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["show-ref", "--verify", "--quiet", "refs/heads/old"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            !thegn_core::util::git_cmd(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["show-ref", "--verify", "--quiet", "refs/heads/new"])
                .status()
                .unwrap()
                .success()
        );
        assert!(!journal.exists());
    }

    #[test]
    fn apply_rekeys_by_identity_not_index() {
        let mut session = Session {
            worktrees: vec![
                group("repo/main", "/wt/main"),
                group("repo/feature", "/wt/feature"),
                group("repo/other", "/wt/other"),
            ],
            ..Default::default()
        };
        // The rename was armed against index 2 (/wt/other), but by the time it
        // completes a background reap removed index 0 → indices shifted.
        session.worktrees.remove(0);
        let done = RenameDone {
            old_path: "/wt/other".into(),
            old_tab: "repo/old".into(),
            want: "renamed".into(),
            result: Ok(std::path::PathBuf::from("/wt/renamed")),
            git_identity: None,
        };
        let mut bookmark = None;
        let status = apply_with(&mut session, &mut bookmark, done, |_| {});
        assert_eq!(status, "Renamed to renamed");
        // The correct group (found by old_path) was re-keyed, not whatever now
        // sits at the stale index.
        let g = session
            .worktrees
            .iter()
            .find(|g| g.path == "/wt/renamed")
            .expect("renamed group present by new path");
        assert_eq!(g.name, "repo/renamed");
        // The unrelated group at the (formerly) captured index is untouched.
        assert!(
            session
                .worktrees
                .iter()
                .any(|g| g.name == "repo/feature" && g.path == "/wt/feature")
        );
    }

    #[test]
    fn apply_reports_when_group_gone() {
        let mut session = Session {
            worktrees: vec![group("repo/main", "/wt/main")],
            ..Default::default()
        };
        let done = RenameDone {
            old_path: "/wt/vanished".into(),
            old_tab: "repo/old".into(),
            want: "x".into(),
            result: Ok(std::path::PathBuf::from("/wt/x")),
            git_identity: None,
        };
        let mut bookmark = None;
        let status = apply_with(&mut session, &mut bookmark, done, |_| {});
        assert!(status.contains("no longer in session"), "got: {status}");
        assert_eq!(session.worktrees.len(), 1);
    }

    /// Git already moved the branch and checkout when the completion lands,
    /// so the registry row must follow even when the group has left the
    /// session (workspace switch, reap) — otherwise it stays keyed at a path
    /// that no longer exists.
    #[test]
    fn apply_rekeys_the_registry_when_group_gone() {
        let mut session = Session {
            worktrees: vec![group("repo/main", "/wt/main")],
            ..Default::default()
        };
        let done = RenameDone {
            old_path: "/wt/vanished".into(),
            old_tab: "repo/vanished".into(),
            want: "x".into(),
            result: Ok(std::path::PathBuf::from("/wt/x")),
            git_identity: None,
        };
        let mut bookmark = None;
        let mut queued = None;
        let status = apply_with(&mut session, &mut bookmark, done, |request| {
            queued = Some(request);
        });
        assert!(status.contains("no longer in session"), "got: {status}");
        let request = queued.expect("registry write queued for the moved worktree");
        assert_eq!(request.old_path, "/wt/vanished");
        assert_eq!(request.new_path, "/wt/x");
        assert_eq!(request.tab, "repo/x");
        assert_eq!(request.want, "x");
        assert_eq!(session.worktrees[0].name, "repo/main", "session untouched");
    }

    #[test]
    fn apply_skips_registry_write_for_same_path_when_group_gone() {
        let mut session = Session {
            worktrees: vec![group("repo/main", "/wt/main")],
            ..Default::default()
        };
        let done = RenameDone {
            old_path: "/wt/vanished".into(),
            old_tab: "repo/vanished".into(),
            want: "vanished".into(),
            result: Ok(std::path::PathBuf::from("/wt/vanished")),
            git_identity: None,
        };
        let mut bookmark = None;
        let mut queued = false;
        let status = apply_with(&mut session, &mut bookmark, done, |_| queued = true);
        assert!(status.contains("no longer in session"), "got: {status}");
        assert!(
            !queued,
            "same-path completion must not queue a registry write"
        );
    }

    #[test]
    fn apply_surfaces_error() {
        let mut session = Session::default();
        let done = RenameDone {
            old_path: "/wt/x".into(),
            old_tab: "repo/old".into(),
            want: "x".into(),
            result: Err("boom".into()),
            git_identity: None,
        };
        let mut bookmark = None;
        let status = apply_with(&mut session, &mut bookmark, done, |_| {});
        assert_eq!(status, "rename failed: boom");
    }

    #[test]
    fn apply_rekeys_terminal_region_worktree_bookmark() {
        let mut session = Session {
            worktrees: vec![group("repo/feature", "/wt/feature")],
            ..Default::default()
        };
        let mut bookmark = Some("repo/feature".into());
        let done = RenameDone {
            old_path: "/wt/feature".into(),
            old_tab: "repo/old".into(),
            want: "renamed".into(),
            result: Ok(std::path::PathBuf::from("/wt/renamed")),
            git_identity: None,
        };
        assert_eq!(
            apply_with(&mut session, &mut bookmark, done, |_| {}),
            "Renamed to renamed"
        );
        assert_eq!(bookmark.as_deref(), Some("repo/renamed"));
    }

    /// The failure status remains THE-516's exact user-facing wording.
    #[test]
    fn registry_failure_status_preserves_the_the_516_text() {
        assert_eq!(
            registry_failure_status("renamed", "schema v68 → v69 refused"),
            "Renamed to renamed (registry update failed: schema v68 → v69 refused)"
        );
    }

    #[test]
    fn apply_returns_optimistic_status_and_queues_the_registry_write() {
        let mut session = Session {
            worktrees: vec![group("repo/feature", "/wt/feature")],
            ..Default::default()
        };
        let done = RenameDone {
            old_path: "/wt/feature".into(),
            old_tab: "repo/old".into(),
            want: "renamed".into(),
            result: Ok(std::path::PathBuf::from("/wt/renamed")),
            git_identity: None,
        };
        let mut bookmark = None;
        let mut queued = None;
        let status = apply_with(&mut session, &mut bookmark, done, |request| {
            queued = Some(request);
        });
        assert_eq!(status, "Renamed to renamed");
        let request = queued.expect("registry write queued");
        assert_eq!(request.old_path, "/wt/feature");
        assert_eq!(request.new_path, "/wt/renamed");
        assert_eq!(request.tab, "repo/renamed");
        assert_eq!(request.want, "renamed");
        // The in-session re-key still happened: git is the source of truth and
        // the cache is only a cache.
        let g = &session.worktrees[0];
        assert_eq!(g.name, "repo/renamed");
        assert_eq!(g.path, "/wt/renamed");
    }

    /// The seam is handed the POST-rename identity, not the stale one — a
    /// registry keyed on the old path is what lets the next reconcile find the
    /// row at all.
    #[test]
    fn apply_hands_the_registry_both_identities() {
        let mut session = Session {
            worktrees: vec![group("repo/feature", "/wt/feature")],
            ..Default::default()
        };
        let done = RenameDone {
            old_path: "/wt/feature".into(),
            old_tab: "repo/old".into(),
            want: "renamed".into(),
            result: Ok(std::path::PathBuf::from("/wt/renamed")),
            git_identity: None,
        };
        let mut seen = None;
        let mut bookmark = None;
        apply_with(&mut session, &mut bookmark, done, |request| {
            seen = Some((
                request.old_path,
                request.new_path,
                request.tab,
                request.want,
            ));
        });
        assert_eq!(
            seen,
            Some((
                "/wt/feature".into(),
                "/wt/renamed".into(),
                "repo/renamed".into(),
                "renamed".into()
            ))
        );
    }

    #[test]
    fn rename_refuses_a_worktree_whose_merge_row_a_drain_holds() {
        let claimed = MergeClaimView {
            worktree: "/wt/a".into(),
            generation: 3,
            phase: "claimed_no_child".into(),
            lease_until_ms: Some(1),
            owner_hint: Some("drain-7".into()),
        };
        let refusal = merge_claim_refusal(Ok(Some(claimed.clone())), "feature")
            .expect("claimed row refuses rename");
        assert!(refusal.contains(thegn_core::store::MERGE_CLAIM_ACTIVE));
        assert!(refusal.contains("drain-7"));
        assert!(refusal.contains("claimed_no_child"));

        let settled = MergeClaimView {
            phase: "settled".into(),
            ..claimed
        };
        assert!(merge_claim_refusal(Ok(Some(settled)), "feature").is_some());
    }

    #[test]
    fn rename_refuses_when_the_merge_queue_cannot_be_read() {
        let refusal = merge_claim_refusal(Err(anyhow::anyhow!("disk I/O error")), "feature")
            .expect("unreadable queue refuses rename");
        assert!(refusal.contains("could not read"));
        assert!(refusal.contains("disk I/O error"));
    }

    #[test]
    fn rename_proceeds_for_an_unqueued_worktree() {
        assert!(merge_claim_refusal(Ok(None), "feature").is_none());
    }

    #[test]
    fn rename_refuses_an_unclaimed_queued_worktree() {
        let unclaimed = MergeClaimView {
            worktree: "/wt/a".into(),
            generation: 3,
            phase: "unclaimed".into(),
            lease_until_ms: None,
            owner_hint: None,
        };
        let refusal = merge_claim_refusal(Ok(Some(unclaimed)), "feature")
            .expect("unclaimed queued row refuses rename");
        assert!(refusal.contains("thegn merge rm"));
        assert!(refusal.contains("nothing was changed"));
    }

    #[test]
    fn rename_claim_check_reads_real_claimed_and_unclaimed_rows() {
        let db = thegn_core::db::Db::open_memory().unwrap();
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
            lease_until_ms: thegn_core::util::now_ms() + 60_000,
            owner_hint: Some("worker-a".into()),
        })
        .unwrap()
        .expect("claim admitted");

        let refusal =
            merge_claim_refusal(db.observe_merge_claim("/private/repo/feature"), "feature")
                .expect("real claimed row refuses rename");
        assert!(refusal.contains("worker-a"));

        db.enqueue_merge("/private/repo/other", "other", "main")
            .unwrap();
        let unclaimed_refusal =
            merge_claim_refusal(db.observe_merge_claim("/private/repo/other"), "other")
                .expect("real unclaimed row refuses rename");
        assert!(unclaimed_refusal.contains("thegn merge rm"));

        assert!(
            merge_claim_refusal(
                db.observe_merge_claim("/private/repo/never-enqueued"),
                "never-enqueued"
            )
            .is_none()
        );
    }

    #[test]
    fn dedupe_refuses_a_name_under_an_existing_branch() {
        let taken = thegn_core::worktree::BranchSet::from_names([
            "tg".to_string(),
            "feature".to_string(),
        ]);
        let error = dedupe_against(taken, "feature", "tg/new").unwrap_err();
        assert!(error.contains("branch 'tg' already exists"), "{error}");
        assert!(error.contains("nothing was changed"), "{error}");

        // The branch being renamed never blocks its own descendants, and an
        // ordinary collision is still suffixed.
        let taken = || {
            thegn_core::worktree::BranchSet::from_names([
                "feature".to_string(),
                "other".to_string(),
            ])
        };
        assert_eq!(
            dedupe_against(taken(), "feature", "feature/x").unwrap(),
            "feature/x"
        );
        assert_eq!(
            dedupe_against(taken(), "feature", "other").unwrap(),
            "other-1"
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "real git fixture exercises rename recovery ordering"
    )]
    fn rename_checked_recovers_split_rename_before_ancestor_refusal() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let run = |args: &[&str]| {
            thegn_core::util::git_cmd(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .status()
                .unwrap()
        };
        assert!(run(&["init", "-q", "-b", "main"]).success());
        assert!(run(&["config", "user.email", "t@t.t"]).success());
        assert!(run(&["config", "user.name", "t"]).success());
        assert!(
            run(&[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-q",
                "-m",
                "init"
            ])
            .success()
        );

        let wt_alpha = dir.path().join("wt-alpha");
        assert!(
            run(&[
                "worktree",
                "add",
                "-q",
                "-b",
                "alpha",
                wt_alpha.to_str().unwrap(),
                "main"
            ])
            .success()
        );
        let wt_feature = dir.path().join("wt-feature");
        assert!(
            run(&[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                wt_feature.to_str().unwrap(),
                "main"
            ])
            .success()
        );
        let repo = std::fs::canonicalize(repo).unwrap();
        let wt_alpha = std::fs::canonicalize(wt_alpha).unwrap();
        let wt_feature = std::fs::canonicalize(wt_feature).unwrap();
        let journal = repo.join(".git/thegn-rename-intent.json");
        std::fs::write(
            journal.as_path(),
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "old_branch": "alpha",
                "new_branch": "tg",
                "old_path": wt_alpha.to_string_lossy(),
                "new_path": dir.path().join("wt-tg").to_string_lossy(),
            }))
            .unwrap(),
        )
        .unwrap();
        // Split state: the branch rename landed, the checkout move did not.
        assert!(
            thegn_core::util::git_cmd(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["branch", "-m", "alpha", "tg"])
                .status()
                .unwrap()
                .success()
        );

        let cfg = thegn_core::config::Config {
            worktrees_dir: dir.path().join("checkouts").to_string_lossy().into_owned(),
            ..thegn_core::config::Config::default()
        };
        let (want, result) = rename_checked(
            &repo,
            wt_feature.to_str().unwrap(),
            "feature",
            "tg/new",
            &cfg,
            Ok(None),
        );
        assert_eq!(want, "tg/new");
        let new_path = result.expect("rename after recovery succeeds");
        assert!(new_path.is_dir(), "renamed checkout at {}", new_path.display());
        for (branch, expected) in [("alpha", true), ("tg", false), ("tg/new", true)] {
            let ref_name = format!("refs/heads/{branch}");
            let status = thegn_core::util::git_cmd(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["show-ref", "--verify", "--quiet", ref_name.as_str()])
                .status()
                .unwrap();
            assert_eq!(status.success(), expected, "branch {branch}");
        }
        assert!(!journal.exists());
    }

    #[test]
    fn deduped_name_refuses_when_branch_inventory_unreadable() {
        let scratch = tempfile::tempdir().unwrap();
        let error = deduped_name(scratch.path(), "tg/old", "tg/new").unwrap_err();
        assert!(error.contains("refusing to rename tg/old"), "{error}");
        assert!(error.contains("nothing was changed"), "{error}");
    }
}
