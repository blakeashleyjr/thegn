//! Loop-side bodies for the sidebar's folder/terminal actions (rename folder,
//! new empty folder, delete folder, close terminal). All follow the
//! optimistic-update + deferred-persist pattern of `sidebar_folder.rs`: the
//! model mutates so the sidebar regroups this frame, the durable DB write
//! rides `spawn_blocking` (best-effort, DB-is-a-cache), and the refresh sent
//! *after* the write reconciles synthetic state with real rows.

use thegn_core::store::WorkspaceStore;
use tokio::sync::mpsc::UnboundedSender;

use crate::chrome::FrameModel;
use crate::handlers::worktree_delete::DeleteCtx;
use crate::hydrate::RefreshKind;
use crate::run::{SidebarState, now_secs};

/// Rename folder `folder_id` to `name`, optimistically.
pub(crate) fn rename_folder(
    session: &crate::session::Session,
    sb: &mut SidebarState,
    model: &mut FrameModel,
    folder_id: i64,
    name: &str,
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &termwiz::terminal::TerminalWaker,
) -> String {
    let name = name.trim();
    if name.is_empty() {
        return "Folder name is empty".into();
    }
    // Folder names are unique per workspace (case-insensitive, trimmed —
    // `ensure_folder`'s rule). A rename onto a sibling's name would make
    // filing-by-name land in whichever twin the DB lists first.
    if let Some(repo_path) = model
        .sidebar_db_folders
        .iter()
        .find(|f| f.folder_id == folder_id)
        .map(|f| f.repo_path.as_str())
        && folder_name_taken(&model.sidebar_db_folders, repo_path, name, Some(folder_id))
    {
        return format!("A folder named \"{name}\" already exists");
    }
    if let Some(f) = model
        .sidebar_db_folders
        .iter_mut()
        .find(|f| f.folder_id == folder_id)
    {
        f.name = name.to_string();
    }
    sb.optimistic_db_edit_at = Some(std::time::Instant::now());
    sb.rebuild(model, session);

    let name = name.to_string();
    let refresh_tx = refresh_tx.clone();
    let waker = waker.clone();
    tokio::task::spawn_blocking(move || {
        // best-effort beyond the warn: the DB is a cache, but a silent failure
        // means the deferred refresh visibly REVERTS the rename with no
        // explanation — log why.
        match thegn_core::db::Db::open() {
            Ok(db) => {
                match db.rename_folder_if_available(folder_id, &name) {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::warn!(target: "thegn::sidebar", "folder rename no longer available; another folder claimed the name");
                        report_folder_persisted(
                            &refresh_tx,
                            format!("Folder name \"{name}\" is no longer available"),
                        );
                    }
                    Err(e) => {
                        tracing::warn!(target: "thegn::sidebar", error = %e, "folder rename not persisted");
                        report_folder_persisted(
                            &refresh_tx,
                            format!("Could not rename folder to \"{name}\""),
                        );
                    }
                }
            }
            Err(e) => {
                tracing::warn!(target: "thegn::sidebar", error = %e, "folder rename not persisted: DB unavailable");
                report_folder_persisted(
                    &refresh_tx,
                    format!("Could not rename folder to \"{name}\""),
                );
            }
        }
        if refresh_tx.send(RefreshKind::Model).is_ok() {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });
    "Folder renamed".into()
}

/// Whether a folder in `repo_path` other than `except` already uses `name`
/// under `ensure_folder`'s case-insensitive, trimmed matching rule.
fn folder_name_taken(
    folders: &[thegn_core::models::FolderRow],
    repo_path: &str,
    name: &str,
    except: Option<i64>,
) -> bool {
    let name = name.trim();
    folders.iter().any(|f| {
        Some(f.folder_id) != except
            && f.repo_path == repo_path
            && f.name.trim().eq_ignore_ascii_case(name)
    })
}

/// Create an empty folder named `name` in `repo_path`'s workspace,
/// optimistically (synthetic negative id until the deferred `ensure_folder`
/// write lands — same sentinel scheme as `sidebar_folder::apply_optimistic_move`).
pub(crate) fn create_empty_folder(
    session: &crate::session::Session,
    sb: &mut SidebarState,
    model: &mut FrameModel,
    repo_path: &str,
    name: &str,
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &termwiz::terminal::TerminalWaker,
) -> String {
    let name = name.trim();
    if name.is_empty() {
        return "Folder name is empty".into();
    }
    if folder_name_taken(&model.sidebar_db_folders, repo_path, name, None) {
        return format!("A folder named \"{name}\" already exists");
    }
    let sentinel = model
        .sidebar_db_folders
        .iter()
        .map(|f| f.folder_id)
        .min()
        .unwrap_or(0)
        .min(0)
        - 1;
    let position = model
        .sidebar_db_folders
        .iter()
        .filter(|f| f.repo_path == repo_path)
        .map(|f| f.position)
        .max()
        .unwrap_or(-1)
        + 1;
    model
        .sidebar_db_folders
        .push(thegn_core::models::FolderRow {
            folder_id: sentinel,
            repo_path: repo_path.to_string(),
            name: name.to_string(),
            position,
            created_at: now_secs(),
        });
    sb.optimistic_db_edit_at = Some(std::time::Instant::now());
    sb.rebuild(model, session);

    let repo_path = repo_path.to_string();
    let name_owned = name.to_string();
    let known_kind = model
        .sidebar_workspaces
        .iter()
        .find(|(_, _, _, path)| path == &repo_path)
        .map(|(_, _, kind, _)| kind.clone());
    let refresh_tx = refresh_tx.clone();
    let waker = waker.clone();
    tokio::task::spawn_blocking(move || {
        // best-effort beyond the warn: a silent failure means the sentinel
        // row visibly VANISHES on the deferred refresh — log why.
        match thegn_core::db::Db::open() {
            Ok(db) => {
                let (workspace_name, workspace_kind) =
                    crate::workspace_identity::workspace_identity(
                        &repo_path,
                        known_kind.as_deref(),
                    );
                match db.ensure_folder_with_outcome(
                    &repo_path,
                    &name_owned,
                    &workspace_name,
                    workspace_kind,
                ) {
                    Ok((_, true)) => {
                        report_folder_persisted(
                            &refresh_tx,
                            format!("Created folder \"{name_owned}\""),
                        );
                    }
                    Ok((_, false)) => {
                        report_folder_persisted(
                            &refresh_tx,
                            format!("Folder \"{name_owned}\" already exists"),
                        );
                    }
                    Err(e) => {
                        tracing::warn!(
                            target: "thegn::sidebar",
                            error = %e,
                            "folder create not persisted"
                        );
                        report_folder_persisted(
                            &refresh_tx,
                            format!("Could not create folder \"{name_owned}\""),
                        );
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    target: "thegn::sidebar",
                    error = %e,
                    "folder create not persisted: DB unavailable"
                );
                report_folder_persisted(
                    &refresh_tx,
                    format!("Could not create folder \"{name_owned}\""),
                );
            }
        }
        if refresh_tx.send(RefreshKind::Model).is_ok() {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });
    format!("Creating folder \"{name}\"…")
}

fn report_folder_persisted(refresh_tx: &UnboundedSender<RefreshKind>, message: String) {
    if let Err(error) = refresh_tx.send(RefreshKind::Toast {
        message,
        priority: thegn_core::notification::Priority::Info,
    }) {
        tracing::debug!(target: "thegn::sidebar", error = %error, "folder outcome toast receiver is gone");
    }
}

/// Delete the folder in `arg` (a stringified folder id): its filed worktrees
/// move back to the workspace root (files never touched). Optimistic model
/// update; the deferred write also prunes the folder's persisted view keys.
pub(crate) fn delete_folder(
    session: &crate::session::Session,
    sb: &mut SidebarState,
    model: &mut FrameModel,
    arg: &str,
    refresh_tx: &UnboundedSender<RefreshKind>,
    waker: &termwiz::terminal::TerminalWaker,
) -> String {
    let Ok(folder_id) = arg.parse::<i64>() else {
        return "Bad folder id".into();
    };
    // Optimistic: unfile members, drop the folder row, forget its view keys.
    for w in model
        .sidebar_db_worktrees
        .iter_mut()
        .filter(|w| w.folder_id == Some(folder_id))
    {
        w.folder_id = None;
    }
    let removed = model
        .sidebar_db_folders
        .iter()
        .position(|f| f.folder_id == folder_id)
        .map(|i| model.sidebar_db_folders.remove(i));
    // The collapse/pin key is `{slug}/folder:{id}` — resolve the slug from the
    // removed row's repo path via the model's workspace list.
    let key = removed.as_ref().and_then(|f| {
        model
            .sidebar_workspaces
            .iter()
            .find(|(_, _, _, p)| *p == f.repo_path)
            .map(|(slug, ..)| format!("{slug}/folder:{folder_id}"))
    });
    if let Some(key) = &key {
        sb.view.collapsed.remove(key);
        sb.view.pins.retain(|k| k != key);
    }
    let name = removed.map(|f| f.name).unwrap_or_default();
    sb.optimistic_db_edit_at = Some(std::time::Instant::now());
    sb.rebuild(model, session);

    let refresh_tx = refresh_tx.clone();
    let waker = waker.clone();
    tokio::task::spawn_blocking(move || {
        if let Ok(db) = thegn_core::db::Db::open() {
            // best-effort beyond the warn: a silent failure means the folder
            // visibly REAPPEARS on the deferred refresh after the toast said
            // it was deleted — log why. The view-key deletes stay silent
            // (cache-only cosmetics).
            if let Err(e) = db.del_folder(folder_id) {
                tracing::warn!(target: "thegn::sidebar", error = %e, "folder delete not persisted");
            }
            if let Some(key) = &key {
                // Exact-key deletes — NOT a LIKE prefix. The key is
                // `{slug}/folder:{id}` with no trailing delimiter, so
                // `folder:1` is a strict prefix of `folder:10`/`:12`/…; a
                // prefix delete would wipe those sibling folders' persisted
                // collapse/pin state. toggle_collapse/toggle_pin unpersist
                // these same keys exactly, so match that.
                // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                let _ = db.del_ui_state(
                    crate::handlers::sidebar_persist::SIDEBAR_SCOPE,
                    &format!("collapse:{key}"),
                );
                let _ = db.del_ui_state(
                    crate::handlers::sidebar_persist::SIDEBAR_SCOPE,
                    &format!("pin:{key}"),
                ); // best-effort: cache write: pin state unpersist; toggle_pin does the same
            }
        }
        if refresh_tx.send(RefreshKind::Model).is_ok() {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });
    if name.is_empty() {
        "Folder deleted (worktrees kept)".into()
    } else {
        format!("Deleted folder \"{name}\" (worktrees kept)")
    }
}

/// Close the terminal named `name`: end its live session group (if loaded) and
/// delete its DB row so it doesn't resurrect on restart.
pub(crate) fn close_terminal(
    cx: &mut DeleteCtx<'_>,
    name: &str,
    refresh_tx: &UnboundedSender<RefreshKind>,
) {
    // Live group: the same close path worktrees use (panes torn down, layout
    // persisted, focus restored).
    let had_live = cx.session.worktrees.iter().any(|g| g.name == name);
    if let Some(gi) = cx.session.worktrees.iter().position(|g| g.name == name) {
        crate::handlers::worktree_delete::perform_close(cx, vec![gi]);
    }
    // DB row: optimistic removal + deferred delete.
    let id = cx
        .model
        .sidebar_db_terminals
        .iter()
        .position(|t| t.name == name)
        .map(|i| cx.model.sidebar_db_terminals.remove(i).id);
    let had_row = id.is_some();
    cx.sb.optimistic_db_edit_at = Some(std::time::Instant::now());
    cx.sb.rebuild(cx.model, cx.session);
    if let Some(id) = id {
        let refresh_tx = refresh_tx.clone();
        let waker = cx.waker.clone();
        tokio::task::spawn_blocking(move || {
            // best-effort beyond the warn: a silent failure means the
            // terminal RESURRECTS on restart after the toast said it closed.
            match thegn_core::db::Db::open() {
                Ok(db) => {
                    if let Err(e) = db.del_terminal(id) {
                        tracing::warn!(target: "thegn::sidebar", error = %e, "terminal close not persisted");
                    }
                }
                Err(e) => {
                    tracing::warn!(target: "thegn::sidebar", error = %e, "terminal close not persisted: DB unavailable");
                }
            }
            if refresh_tx.send(RefreshKind::Model).is_ok() {
                let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
            }
        });
    }
    // Honest status: only claim a close when something actually closed —
    // reporting success for an already-gone name hides real bugs.
    cx.model.status = if had_live || had_row {
        format!("Closed terminal \"{name}\"")
    } else {
        format!("No terminal named \"{name}\"")
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::models::FolderRow;

    fn folder(id: i64, repo: &str, name: &str) -> FolderRow {
        FolderRow {
            folder_id: id,
            repo_path: repo.into(),
            name: name.into(),
            position: id,
            created_at: 0,
        }
    }

    #[test]
    fn rename_onto_a_sibling_folder_name_is_refused() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut model = FrameModel {
            sidebar_db_folders: vec![folder(1, "/repo", "Ready"), folder(2, "/repo", "Done")],
            ..FrameModel::default()
        };
        let mut sb = SidebarState::default();
        let session = crate::session::Session::default();

        let status = rename_folder(&session, &mut sb, &mut model, 2, " ready ", &tx, &waker);

        assert_eq!(status, "A folder named \"ready\" already exists");
        assert_eq!(model.sidebar_db_folders[1].name, "Done");
        assert!(sb.optimistic_db_edit_at.is_none(), "no optimistic edit");
    }

    #[test]
    fn creating_an_existing_folder_does_not_claim_it_was_created() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut model = FrameModel {
            sidebar_db_folders: vec![folder(1, "/repo", "Ready")],
            ..FrameModel::default()
        };
        let mut sb = SidebarState::default();
        let session = crate::session::Session::default();

        let status =
            create_empty_folder(&session, &mut sb, &mut model, "/repo", "READY", &tx, &waker);

        assert_eq!(status, "A folder named \"READY\" already exists");
        assert_eq!(model.sidebar_db_folders.len(), 1);
    }

    #[test]
    fn folder_name_taken_ignores_self_and_other_workspaces() {
        let folders = vec![folder(1, "/repo", "Ready"), folder(2, "/other", "Done")];
        // Re-casing a folder's own name is not a collision.
        assert!(!folder_name_taken(&folders, "/repo", "READY", Some(1)));
        assert!(folder_name_taken(&folders, "/repo", " ready", Some(2)));
        assert!(folder_name_taken(&folders, "/repo", "Ready", None));
        // Same name in a different workspace is fine.
        assert!(!folder_name_taken(&folders, "/repo", "Done", None));
    }
}
