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

fn folder_id_is_pending(folder_id: i64) -> bool {
    folder_id < 0
}

fn warn_folder_delete_open_error(error: &anyhow::Error) {
    tracing::warn!(
        target: "thegn::sidebar",
        error = %error,
        "folder delete not persisted: DB unavailable"
    );
}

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
                if let Err(e) = db.rename_folder(folder_id, &name) {
                    tracing::warn!(target: "thegn::sidebar", error = %e, "folder rename not persisted");
                }
            }
            Err(e) => {
                tracing::warn!(target: "thegn::sidebar", error = %e, "folder rename not persisted: DB unavailable");
            }
        }
        if refresh_tx.send(RefreshKind::Model).is_ok() {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });
    "Folder renamed".into()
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
    let exists = model
        .sidebar_db_folders
        .iter()
        .any(|f| f.repo_path == repo_path && f.name.trim().eq_ignore_ascii_case(name));
    if !exists {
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
    }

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
                if let Err(e) =
                    db.ensure_folder(&repo_path, &name_owned, &workspace_name, workspace_kind)
                {
                    tracing::warn!(target: "thegn::sidebar", error = %e, "folder create not persisted");
                }
            }
            Err(e) => {
                tracing::warn!(target: "thegn::sidebar", error = %e, "folder create not persisted: DB unavailable");
            }
        }
        if refresh_tx.send(RefreshKind::Model).is_ok() {
            let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        }
    });
    format!("Created folder \"{name}\"")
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
    waker: Option<&termwiz::terminal::TerminalWaker>,
) -> String {
    let Ok(folder_id) = arg.parse::<i64>() else {
        return "Bad folder id".into();
    };
    if folder_id_is_pending(folder_id) {
        return "Folder is still being created; try deleting it again shortly".into();
    }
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
    let waker = waker.cloned();
    let dispatch = tracing::dispatcher::get_default(|dispatch| dispatch.clone());
    tokio::task::spawn_blocking(move || {
        tracing::dispatcher::with_default(&dispatch, || {
        // best-effort beyond the warn: a silent failure means the folder
        // visibly REAPPEARS on the deferred refresh after the toast said
        // it was deleted — log why. The view-key deletes stay silent
        // (cache-only cosmetics).
        match thegn_core::db::Db::open() {
            Ok(db) => {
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
            Err(e) => {
                warn_folder_delete_open_error(&e);
            }
        }
        if refresh_tx.send(RefreshKind::Model).is_ok() {
            if let Some(waker) = &waker {
                let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
            }
        }
        });
    });
    if name.is_empty() {
        "Folder deleted (worktrees kept)".into()
    } else {
        format!("Deleted folder \"{name}\" (worktrees kept)")
    }
}

#[cfg(test)]
mod tests {
    use super::{delete_folder, folder_id_is_pending};

    #[test]
    fn optimistic_folder_ids_are_not_deletable_yet() {
        assert!(folder_id_is_pending(-1));
        assert!(folder_id_is_pending(-2));
        assert!(!folder_id_is_pending(1));
        assert!(!folder_id_is_pending(0));
    }

    #[test]
    fn deleting_pending_folder_keeps_folder_and_memberships_in_model() {
        let session = crate::session::Session::default();
        let mut sidebar = crate::handlers::sidebar_persist::SidebarState::default();
        let mut model = crate::chrome::FrameModel::default();
        model.sidebar_db_folders.push(thegn_core::models::FolderRow {
            folder_id: -1,
            repo_path: "/repo".into(),
            name: "New folder".into(),
            position: 0,
            created_at: 1,
        });
        model.sidebar_db_worktrees.push(crate::sidebar::DbWorktree {
            slug: "repo".into(),
            branch: "feature".into(),
            folder_gone: false,
            repo_path: "/repo".into(),
            tab_name: "repo/feature".into(),
            path: "/repo/feature".into(),
            folder_id: Some(-1),
            sandbox_backend: None,
            env_name: None,
            sandbox_profile: None,
            env_degraded: false,
            external: false,
        });
        let (refresh_tx, mut refresh_rx) = tokio::sync::mpsc::unbounded_channel();

        let message = delete_folder(
            &session,
            &mut sidebar,
            &mut model,
            "-1",
            &refresh_tx,
            None,
        );

        assert!(message.contains("try deleting it again shortly"));
        assert_eq!(model.sidebar_db_folders.len(), 1);
        assert_eq!(model.sidebar_db_folders[0].folder_id, -1);
        assert_eq!(model.sidebar_db_worktrees[0].folder_id, Some(-1));
        assert!(refresh_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn deferred_folder_delete_db_open_failure_is_logged() {
        use std::io::{self, Write};
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct Capture(Arc<Mutex<Vec<u8>>>);

        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
            type Writer = Self;

            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let blocked_state = tempfile::tempdir().unwrap();
        let state_file = blocked_state.path().join("state-is-a-file");
        std::fs::write(&state_file, b"cannot create state directory beneath this file").unwrap();
        let _env = crate::testenv::EnvVarGuard::set(&[(
            "XDG_STATE_HOME",
            state_file.to_str().unwrap(),
        )]);
        let capture = Capture(Arc::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .without_time()
            .with_ansi(false)
            .with_writer(capture.clone())
            .finish();
        let session = crate::session::Session::default();
        let mut sidebar = crate::handlers::sidebar_persist::SidebarState::default();
        let mut model = crate::chrome::FrameModel::default();
        model.sidebar_db_folders.push(thegn_core::models::FolderRow {
            folder_id: 1,
            repo_path: "/repo".into(),
            name: "folder".into(),
            position: 0,
            created_at: 1,
        });
        let (refresh_tx, mut refresh_rx) = tokio::sync::mpsc::unbounded_channel();
        tracing::subscriber::with_default(subscriber, || {
            delete_folder(&session, &mut sidebar, &mut model, "1", &refresh_tx, None)
        });
        assert!(refresh_rx.recv().await.is_some());

        let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("folder delete not persisted: DB unavailable"));
        assert!(log.contains("state-is-a-file"));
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
