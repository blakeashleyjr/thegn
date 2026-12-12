//! File the active worktree into a sidebar folder, optimistically.
//!
//! Extracted from `run.rs` (kept flat) and reshaped to
//! feel instant. The old inline version did blocking `Db::open` +
//! `ensure_folder` + `set_worktree_folder` on the loop and *then* fired
//! `RefreshKind::Model`, so the row didn't visibly move under its folder until a
//! full `build_model` hydration round-trip completed — which reads all
//! worktrees, folders, PR cache and git status. That's what made the move "take
//! a while."
//!
//! Now we follow the codebase's optimistic-update + deferred-persist pattern
//! (cf. `run::persist_active_focus`, `drawer_state::set_desired_occupant`): mutate the
//! in-memory model so the sidebar regroups on the *same* frame, then push the
//! durable DB write onto `spawn_blocking`. The DB is a cache; git is the source
//! of truth, so a best-effort deferred write is the sanctioned trade. The
//! deferred task fires `RefreshKind::Model` after it writes, which reconciles a
//! freshly-created folder's temporary id with the real DB id.

use thegn_core::models::FolderRow;
use thegn_core::store::WorkspaceStore;
use tokio::sync::mpsc::UnboundedSender;

use crate::chrome::FrameModel;
use crate::hydrate::RefreshKind;
use crate::run::{SidebarState, now_secs};
use crate::sidebar::DbWorktree;

/// File the active worktree into `folder` — the thin active-worktree wrapper
/// over [`file_worktree_path`].
pub(crate) fn file_active_worktree(
    session: &crate::session::Session,
    sb: &mut SidebarState,
    model: &mut FrameModel,
    folder: &str,
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &termwiz::terminal::TerminalWaker,
) -> Result<String, String> {
    let group = session
        .active_group()
        .filter(|group| group.kind == crate::session::GroupKind::Branch && !group.path.is_empty())
        .ok_or("No worktree to file into a folder")?;
    let wt_path = group.path.clone();
    if let Some(repo_path) = repo_for_worktree(&model.sidebar_db_worktrees, &wt_path) {
        return file_worktree_path(
            session, sb, model, &wt_path, &repo_path, folder, refresh_tx, waker,
        );
    }
    let folder = folder.trim();
    if folder.is_empty() {
        return Err("Folder name is empty".into());
    }
    let folder_owned = folder.to_string();
    let worktree = wt_path.clone();
    let refresh_tx = refresh_tx.clone();
    let waker = waker.clone();
    tokio::task::spawn_blocking(move || {
        let result = thegn_core::db::Db::open().and_then(|db| {
            let repo_path = db
                .repo_root_for(&worktree)?
                .filter(|repo| !repo.is_empty())
                .or_else(|| {
                    thegn_core::repo::main_worktree(std::path::Path::new(&worktree))
                        .map(|path| path.to_string_lossy().into_owned())
                });
            let Some(repo_path) = repo_path else {
                anyhow::bail!("No worktree to file into a folder");
            };
            let (workspace_name, workspace_kind) =
                crate::workspace_identity::workspace_identity(&repo_path, None);
            let folder_id =
                db.ensure_folder(&repo_path, &folder_owned, &workspace_name, workspace_kind)?;
            db.set_worktree_folder(&worktree, Some(folder_id))?;
            Ok(())
        });
        if let Err(error) = &result {
            tracing::warn!(target: "thegn::sidebar", %error, "worktree folder filing failed");
            let toast = RefreshKind::Toast {
                message: format!("Couldn't file worktree into \"{folder_owned}\": {error}"),
                priority: thegn_core::notification::Priority::Alert,
            };
            if let Err(send_error) = refresh_tx.send(toast) {
                tracing::debug!(target: "thegn::sidebar", %send_error, "folder filing status receiver is gone");
            }
        }
        if let Err(error) = refresh_tx.send(RefreshKind::Model) {
            tracing::debug!(target: "thegn::sidebar", %error, "folder filing refresh receiver is gone");
        }
        if let Err(error) = waker.wake() {
            tracing::debug!(target: "thegn::sidebar", %error, "folder filing refresh wake failed");
        }
    });
    Ok(format!("Filing worktree into \"{folder}\"…"))
}

fn repo_for_worktree(worktrees: &[DbWorktree], path: &str) -> Option<String> {
    worktrees
        .iter()
        .find(|worktree| worktree.path == path && !worktree.repo_path.is_empty())
        .map(|worktree| worktree.repo_path.clone())
}

/// File the worktree at `wt_path` (in `repo_path`'s workspace) into `folder`
/// (created if absent), updating the sidebar model in place so the move shows
/// immediately. The durable DB write is deferred off-loop. Returns a status
/// line on success or a human-readable reason on failure. Shared by the
/// active-worktree action, the sidebar's cursor-row `f`, and drag-drop filing.
#[allow(clippy::too_many_arguments)]
pub(crate) fn file_worktree_path(
    session: &crate::session::Session,
    sb: &mut SidebarState,
    model: &mut FrameModel,
    wt_path: &str,
    repo_path: &str,
    folder: &str,
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &termwiz::terminal::TerminalWaker,
) -> Result<String, String> {
    let folder = folder.trim();
    if folder.is_empty() {
        return Err("Folder name is empty".into());
    }

    // Optimistic regroup: resolve/synthesize the folder id and move the worktree
    // under it in the model, then rebuild the sidebar so it shows this frame.
    apply_optimistic_move(
        &mut model.sidebar_db_folders,
        &mut model.sidebar_db_worktrees,
        repo_path,
        wt_path,
        folder,
        now_secs(),
    );
    // Stamp the optimistic edit so the model swap keeps these lists while the
    // deferred write is in flight (see `optimistic_db_edit_at`).
    sb.optimistic_db_edit_at = Some(std::time::Instant::now());
    sb.rebuild(model, session);

    // Defer the durable write. Best-effort per the DB-is-a-cache rule; the
    // refresh (sent *after* the write) reconciles a synthetic new-folder id.
    let folder_owned = folder.to_string();
    let wt_path = wt_path.to_string();
    let repo_path = repo_path.to_string();
    let known_kind = model
        .sidebar_workspaces
        .iter()
        .find(|(_, _, _, path)| path == &repo_path)
        .map(|(_, _, kind, _)| kind.clone());
    let refresh_tx = refresh_tx.clone();
    let waker = waker.clone();
    tokio::task::spawn_blocking(move || {
        // best-effort beyond the warns (DB is a cache), but each failure is
        // logged: a silently failed `ensure_folder` skipped the filing write
        // entirely AFTER the toast said "Filed…", and the next hydration
        // visibly un-filed the row with no explanation.
        match thegn_core::db::Db::open() {
            Ok(db) => {
                let (workspace_name, workspace_kind) =
                    crate::workspace_identity::workspace_identity(
                        &repo_path,
                        known_kind.as_deref(),
                    );
                match db.ensure_folder(&repo_path, &folder_owned, &workspace_name, workspace_kind) {
                    Ok(real_fid) => {
                        if let Err(e) = db.set_worktree_folder(&wt_path, Some(real_fid)) {
                            tracing::warn!(target: "thegn::sidebar", error = %e, "filing not persisted");
                        }
                    }
                    Err(e) => {
                        tracing::warn!(target: "thegn::sidebar", error = %e, "folder not created; filing not persisted");
                    }
                }
            }
            Err(e) => {
                tracing::warn!(target: "thegn::sidebar", error = %e, "filing not persisted: DB unavailable");
            }
        }
        if refresh_tx.send(RefreshKind::Model).is_ok() {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });

    Ok(format!("Filed worktree into \"{folder}\""))
}

/// File a worktree created from a captured sidebar folder identity. Unlike the
/// ordinary name-based action above, this path never creates a folder and
/// carries the stable folder id into the deferred write. The database update
/// also requires the registered worktree and folder to share `repo_path`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn file_created_worktree_path(
    session: &crate::session::Session,
    sb: &mut SidebarState,
    model: &mut FrameModel,
    wt_path: &str,
    repo_path: &str,
    folder_id: i64,
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &termwiz::terminal::TerminalWaker,
) -> Result<String, String> {
    let folder = model
        .sidebar_db_folders
        .iter()
        .find(|f| f.folder_id == folder_id && f.repo_path == repo_path)
        .ok_or_else(|| "The destination folder no longer exists".to_string())?;
    let folder_name = folder.name.clone();
    if folder_name.trim().is_empty() {
        return Err("The destination folder has no name".into());
    }
    if model
        .sidebar_db_worktrees
        .iter()
        .find(|w| w.path == wt_path)
        .is_some_and(|w| w.repo_path != repo_path)
    {
        return Err("The created worktree belongs to another workspace".into());
    }

    if let Some(w) = model
        .sidebar_db_worktrees
        .iter_mut()
        .find(|w| w.path == wt_path && w.repo_path == repo_path)
    {
        w.folder_id = Some(folder_id);
    }
    sb.optimistic_db_edit_at = Some(std::time::Instant::now());
    sb.rebuild(model, session);

    let wt_path = wt_path.to_string();
    let repo_path = repo_path.to_string();
    let refresh_tx = refresh_tx.clone();
    let waker = waker.clone();
    let expected_name = folder_name.clone();
    tokio::task::spawn_blocking(move || {
        match thegn_core::db::Db::open() {
            Ok(db) => match db.set_worktree_folder_if_identity(
                &wt_path,
                &repo_path,
                folder_id,
                &expected_name,
            ) {
                Ok(true) => {}
                Ok(false) => tracing::warn!(
                    target: "thegn::sidebar",
                    "created worktree folder identity changed; filing not persisted"
                ),
                Err(e) => tracing::warn!(
                    target: "thegn::sidebar",
                    error = %e,
                    "created worktree filing not persisted"
                ),
            },
            Err(e) => tracing::warn!(
                target: "thegn::sidebar",
                error = %e,
                "created worktree filing not persisted: DB unavailable"
            ),
        }
        if refresh_tx.send(RefreshKind::Model).is_ok() {
            let _ = waker.wake();
        }
    });

    Ok(format!("Filed worktree into \"{folder_name}\""))
}

/// Un-file the worktree at `wt_path` back to its workspace root, optimistically
/// (same pattern as [`file_worktree_path`]): the model regroups this frame, the
/// DB write is deferred. Used by drag-to-workspace-header filing.
#[allow(dead_code)] // wired by the sidebar mouse (drag-drop) handler
pub(crate) fn unfile_worktree_path(
    session: &crate::session::Session,
    sb: &mut SidebarState,
    model: &mut FrameModel,
    wt_path: &str,
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &termwiz::terminal::TerminalWaker,
) -> String {
    if let Some(w) = model
        .sidebar_db_worktrees
        .iter_mut()
        .find(|w| w.path == wt_path)
    {
        w.folder_id = None;
    }
    // Stamp the optimistic edit so the model swap keeps these lists while the
    // deferred write is in flight (see `optimistic_db_edit_at`).
    sb.optimistic_db_edit_at = Some(std::time::Instant::now());
    sb.rebuild(model, session);

    let wt_path = wt_path.to_string();
    let refresh_tx = refresh_tx.clone();
    let waker = waker.clone();
    tokio::task::spawn_blocking(move || {
        // best-effort beyond the warn: the DB is a cache; the optimistic model
        // move above is the user-visible change.
        match thegn_core::db::Db::open() {
            Ok(db) => {
                if let Err(e) = db.set_worktree_folder(&wt_path, None) {
                    tracing::warn!(target: "thegn::sidebar", error = %e, "un-filing not persisted");
                }
            }
            Err(e) => {
                tracing::warn!(target: "thegn::sidebar", error = %e, "un-filing not persisted: DB unavailable");
            }
        }
        if refresh_tx.send(RefreshKind::Model).is_ok() {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });

    "Moved worktree out of its folder".into()
}

/// Pure in-memory regroup shared by the loop path and its tests: resolve the
/// target folder id (matching `db::ensure_folder`'s case-insensitive/trimmed
/// rule), synthesizing a temporary negative-id `FolderRow` when the folder is
/// new, then point the worktree at `wt_path` to it. Returns the resolved id.
///
/// The synthetic id is negative so it can never collide with a real DB
/// `folder_id` (SQLite rowids are positive); the deferred write's
/// `RefreshKind::Model` swaps it for the real id on the next hydration.
fn apply_optimistic_move(
    folders: &mut Vec<FolderRow>,
    worktrees: &mut [DbWorktree],
    repo_path: &str,
    wt_path: &str,
    folder: &str,
    now: i64,
) -> i64 {
    let want = folder.trim();
    let existing = folders
        .iter()
        .find(|f| f.repo_path == repo_path && f.name.trim().eq_ignore_ascii_case(want))
        .map(|f| f.folder_id);
    let fid = match existing {
        Some(id) => id,
        None => {
            // Next unused negative id (min of existing, capped at 0, minus 1).
            let sentinel = folders
                .iter()
                .map(|f| f.folder_id)
                .min()
                .unwrap_or(0)
                .min(0)
                - 1;
            let position = folders
                .iter()
                .filter(|f| f.repo_path == repo_path)
                .map(|f| f.position)
                .max()
                .unwrap_or(-1)
                + 1;
            folders.push(FolderRow {
                folder_id: sentinel,
                repo_path: repo_path.to_string(),
                name: want.to_string(),
                position,
                created_at: now,
            });
            sentinel
        }
    };

    // Move the worktree. If it isn't in the model yet (rare: freshly created,
    // unhydrated), the deferred write + refresh still corrects it.
    if let Some(w) = worktrees.iter_mut().find(|w| w.path == wt_path) {
        w.folder_id = Some(fid);
    }
    fid
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wt(path: &str, folder_id: Option<i64>) -> DbWorktree {
        DbWorktree {
            slug: "repo".into(),
            branch: "b".into(),
            repo_path: "/repo".into(),
            tab_name: "repo/b".into(),
            path: path.into(),
            folder_id,
            sandbox_backend: None,
            env_name: None,
            env_degraded: false,
            sandbox_profile: None,
            external: false,
            folder_gone: false,
        }
    }

    fn folder(id: i64, name: &str, position: i64) -> FolderRow {
        FolderRow {
            folder_id: id,
            repo_path: "/repo".into(),
            name: name.into(),
            position,
            created_at: 0,
        }
    }

    #[test]
    fn repo_for_worktree_reads_the_sidebar_model() {
        let worktrees = vec![
            DbWorktree {
                path: "/wt/a".into(),
                repo_path: "/repo/a".into(),
                ..wt("/wt/a", None)
            },
            DbWorktree {
                path: "/wt/a2".into(),
                repo_path: "/repo/a2".into(),
                ..wt("/wt/a2", None)
            },
            DbWorktree {
                path: "/wt/empty".into(),
                repo_path: String::new(),
                ..wt("/wt/empty", None)
            },
        ];
        assert_eq!(
            repo_for_worktree(&worktrees, "/wt/a"),
            Some("/repo/a".into())
        );
        assert_eq!(
            repo_for_worktree(&worktrees, "/wt/a2"),
            Some("/repo/a2".into())
        );
        assert_eq!(repo_for_worktree(&worktrees, "/wt/a/child"), None);
        assert_eq!(repo_for_worktree(&worktrees, "/wt/empty"), None);
    }

    #[test]
    fn file_active_worktree_hit_moves_optimistically_without_db() {
        let worktrees = vec![DbWorktree {
            path: "/repo/wt".into(),
            repo_path: "/repo".into(),
            ..wt("/repo/wt", None)
        }];
        let repo = repo_for_worktree(&worktrees, "/repo/wt").expect("model hit");
        let mut folders = vec![folder(7, "Ready", 0)];
        let mut rows = worktrees;
        let id = apply_optimistic_move(&mut folders, &mut rows, &repo, "/repo/wt", "Ready", 0);
        assert_eq!(id, 7);
        assert_eq!(rows[0].folder_id, Some(7));
    }

    #[test]
    fn existing_folder_moves_worktree_without_creating() {
        let mut folders = vec![folder(1, "Merging", 0), folder(2, "Done", 1)];
        let mut worktrees = vec![wt("/repo/wt", None)];
        // Case-insensitive + trimmed match, as db::ensure_folder does.
        let fid = apply_optimistic_move(
            &mut folders,
            &mut worktrees,
            "/repo",
            "/repo/wt",
            "  done ",
            99,
        );
        assert_eq!(fid, 2, "matched existing folder id");
        assert_eq!(folders.len(), 2, "no new folder created");
        assert_eq!(worktrees[0].folder_id, Some(2));
    }

    #[test]
    fn new_folder_gets_negative_sentinel_and_next_position() {
        let mut folders = vec![folder(1, "Merging", 0), folder(2, "Done", 3)];
        let mut worktrees = vec![wt("/repo/wt", Some(1))];
        let fid = apply_optimistic_move(
            &mut folders,
            &mut worktrees,
            "/repo",
            "/repo/wt",
            "Fresh",
            99,
        );
        assert!(
            fid < 0,
            "synthetic id is negative to never collide with a DB rowid"
        );
        assert_eq!(fid, -1);
        assert_eq!(folders.len(), 3, "one new folder appended");
        let new = folders.last().unwrap();
        assert_eq!(new.name, "Fresh");
        assert_eq!(new.position, 4, "position is max+1 for the workspace");
        assert_eq!(new.created_at, 99);
        assert_eq!(
            worktrees[0].folder_id,
            Some(-1),
            "worktree re-filed off its old folder"
        );
    }

    #[test]
    fn sentinel_ids_never_collide_across_repeated_new_folders() {
        let mut folders = vec![folder(1, "A", 0)];
        let mut worktrees = vec![wt("/repo/wt", None)];
        let a = apply_optimistic_move(&mut folders, &mut worktrees, "/repo", "/repo/wt", "X", 0);
        let b = apply_optimistic_move(&mut folders, &mut worktrees, "/repo", "/repo/wt", "Y", 0);
        assert_eq!(a, -1);
        assert_eq!(b, -2, "each new folder takes a fresh, lower sentinel");
        assert_eq!(worktrees[0].folder_id, Some(-2));
    }

    #[test]
    fn missing_worktree_in_model_is_a_no_op_move_but_still_resolves_folder() {
        let mut folders = vec![folder(1, "A", 0)];
        let mut worktrees = vec![wt("/repo/other", None)];
        let fid = apply_optimistic_move(
            &mut folders,
            &mut worktrees,
            "/repo",
            "/repo/absent",
            "A",
            0,
        );
        assert_eq!(fid, 1);
        assert_eq!(worktrees[0].folder_id, None, "unrelated worktree untouched");
    }
}
