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
    // A synthetic (negative) id has no DB row yet: the deferred rename would
    // match nothing, misreport the name as taken, and revert. Same guard as
    // `delete_folder`.
    if folder_id_is_pending(folder_id) {
        return "Folder is still being created; try renaming it again shortly".into();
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
            Ok(db) => match db.rename_folder_if_available(folder_id, &name) {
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
            },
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
                }
                Err(e) => {
                    warn_folder_delete_open_error(&e);
                }
            }
            if let Some(key) = &key {
                // Exact-key deletes — NOT a prefix delete. The key is
                // `{slug}/folder:{id}` with no trailing delimiter, so
                // `folder:1` is a strict prefix of `folder:10`/`:12`/…; a
                // prefix delete would wipe those sibling folders' persisted
                // collapse/pin state. toggle_collapse/toggle_pin unpersist
                // these same keys exactly, so match that. These are client
                // preferences: they go whether or not the workspace state opened.
                crate::client_prefs::update(|prefs| {
                    prefs.sidebar.clear_key(&format!("collapse:{key}"));
                    prefs.sidebar.clear_key(&format!("pin:{key}"));
                });
            }
            if refresh_tx.send(RefreshKind::Model).is_ok()
                && let Some(waker) = &waker
            {
                let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
            }
        });
    });
    if name.is_empty() {
        "Folder deleted (worktrees kept)".into()
    } else {
        format!("Deleted folder \"{name}\" (worktrees kept)")
    }
}

/// The index of the live **terminal** group named `name`. Terminal names are
/// only unique among terminals (`ops/shell` is a legal terminal name), so a
/// worktree group can share the name and must never be the one closed.
fn live_terminal_group(session: &crate::session::Session, name: &str) -> Option<usize> {
    session
        .worktrees
        .iter()
        .position(|g| g.name == name && g.kind == crate::session::GroupKind::Terminal)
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
    let live = live_terminal_group(cx.session, name);
    let had_live = live.is_some();
    if let Some(gi) = live {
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
        if !had_live {
            crate::run::forget_terminal_group(name);
        }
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
        model
            .sidebar_db_folders
            .push(thegn_core::models::FolderRow {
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

        let message = delete_folder(&session, &mut sidebar, &mut model, "-1", &refresh_tx, None);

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
        std::fs::write(
            &state_file,
            b"cannot create state directory beneath this file",
        )
        .unwrap();
        let _env =
            crate::testenv::EnvVarGuard::set(&[("XDG_STATE_HOME", state_file.to_str().unwrap())]);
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
        model
            .sidebar_db_folders
            .push(thegn_core::models::FolderRow {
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

#[cfg(test)]
mod folder_name_tests {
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
    fn renaming_a_pending_folder_is_refused_without_an_optimistic_edit() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut model = FrameModel {
            sidebar_db_folders: vec![folder(-1, "/repo", "New folder")],
            ..FrameModel::default()
        };
        let mut sb = SidebarState::default();
        let session = crate::session::Session::default();

        let status = rename_folder(&session, &mut sb, &mut model, -1, "Renamed", &tx, &waker);

        assert!(status.contains("still being created"), "{status}");
        assert_eq!(model.sidebar_db_folders[0].name, "New folder");
        assert!(sb.optimistic_db_edit_at.is_none(), "no optimistic edit");
        assert!(rx.try_recv().is_err(), "no deferred DB write was started");
    }

    #[test]
    fn closing_a_terminal_never_closes_a_same_named_worktree_group() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let _state = crate::testenv::IsolatedState::new();
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let (refresh_tx, _refresh_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut session = crate::session::Session {
            id: "/repo".into(),
            worktrees: vec![
                crate::session::WorktreeGroup::new(
                    "app/home",
                    crate::session::GroupKind::Home,
                    "/repo",
                ),
                crate::session::WorktreeGroup::new(
                    "ops/shell",
                    crate::session::GroupKind::Branch,
                    "/repo/ops-shell",
                ),
            ],
            active: 1,
        };
        let (pane_tx, _pane_rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(pane_tx);
        let mut model = FrameModel::default();
        let mut sb = SidebarState::default();
        let mut drawer_runtime = crate::drawer_state::DrawerRuntime::default();
        let mut active_menu = None;
        let mut pending = None;
        let mut need_relayout = false;
        let cfg = thegn_core::config::Config::default();

        close_terminal(
            &mut DeleteCtx {
                session: &mut session,
                panes: &mut panes,
                model: &mut model,
                sb: &mut sb,
                drawer_runtime: &mut drawer_runtime,
                active_menu: &mut active_menu,
                pending: &mut pending,
                need_relayout: &mut need_relayout,
                waker: &waker,
                cfg: &cfg,
                center: crate::compositor::Rect::full(80, 24),
                confirm_delete: true,
                group_indexed_state: crate::handlers::tab_keys::GroupIndexedState {
                    respawn_crash_count: &mut Default::default(),
                    shell_watchdog_fired: &mut Default::default(),
                    shell_watchdog_extended: &mut Default::default(),
                },
            },
            "ops/shell",
            &refresh_tx,
        );

        assert_eq!(session.worktrees.len(), 2, "the worktree group survives");
        assert_eq!(session.worktrees[1].name, "ops/shell");
        assert_eq!(model.status, "No terminal named \"ops/shell\"");
    }

    #[tokio::test]
    async fn closing_a_terminal_preserves_a_same_named_worktree_durably() {
        use thegn_core::store::WorkspaceStore;

        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let _state = crate::testenv::IsolatedState::new();
        let writer = crate::handlers::sidebar_persist::SidebarWriterTestGuard::new();
        crate::client_prefs::reset_for_test();
        let session_id = "/repos/ops";
        let worktree_path = "/repos/ops-shell";
        let terminal_rows = {
            let db = thegn_core::db::Db::open().unwrap();
            db.put_worktree("ops/shell", session_id, worktree_path, "shell", None, None)
                .unwrap();
            db.put_terminal("ops/shell", "local", "", None).unwrap();
            crate::client_prefs::update(|prefs| {
                prefs.sidebar.set_key("pin:ops/shell", "1");
                prefs.sidebar.set_key("pin:terminals/ops/shell", "1");
            });
            db.terminals().unwrap()
        };
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let (refresh_tx, mut refresh_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut session = crate::session::Session {
            id: session_id.into(),
            worktrees: vec![
                crate::session::WorktreeGroup::new(
                    "ops/home",
                    crate::session::GroupKind::Home,
                    session_id,
                ),
                crate::session::WorktreeGroup::new(
                    "ops/shell",
                    crate::session::GroupKind::Branch,
                    worktree_path,
                ),
                crate::session::WorktreeGroup::terminal("ops/shell"),
            ],
            active: 1,
        };
        let (pane_tx, _pane_rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(pane_tx);
        let mut model = FrameModel {
            sidebar_db_terminals: terminal_rows,
            ..FrameModel::default()
        };
        let mut sb = SidebarState::default();
        let mut drawer_runtime = crate::drawer_state::DrawerRuntime::default();
        let mut active_menu = None;
        let mut pending = None;
        let mut need_relayout = false;
        let cfg = thegn_core::config::Config::default();

        close_terminal(
            &mut DeleteCtx {
                session: &mut session,
                panes: &mut panes,
                model: &mut model,
                sb: &mut sb,
                drawer_runtime: &mut drawer_runtime,
                active_menu: &mut active_menu,
                pending: &mut pending,
                need_relayout: &mut need_relayout,
                waker: &waker,
                cfg: &cfg,
                center: crate::compositor::Rect::full(80, 24),
                confirm_delete: true,
                group_indexed_state: crate::handlers::tab_keys::GroupIndexedState {
                    respawn_crash_count: &mut Default::default(),
                    shell_watchdog_fired: &mut Default::default(),
                    shell_watchdog_extended: &mut Default::default(),
                },
            },
            "ops/shell",
            &refresh_tx,
        );

        assert_eq!(session.worktrees.len(), 2, "the worktree group survives");
        assert_eq!(session.worktrees[1].name, "ops/shell");
        assert_eq!(model.status, "Closed terminal \"ops/shell\"");
        assert!(model.sidebar_db_terminals.is_empty());
        writer.flush();
        drop(writer);
        assert!(refresh_rx.recv().await.is_some());

        let db = thegn_core::db::Db::open().unwrap();
        assert!(
            db.worktree_record(worktree_path).unwrap().is_some(),
            "closing the terminal must not delete the worktree registry row"
        );
        assert!(
            db.terminals().unwrap().is_empty(),
            "the closed terminal's registry row is removed"
        );
        let pins = crate::client_prefs::snapshot().sidebar.pins;
        assert!(
            pins.iter().any(|pin| pin == "ops/shell"),
            "the worktree pin survives"
        );
        assert!(
            !pins.iter().any(|pin| pin == "terminals/ops/shell"),
            "the terminal's own pin key is cleared"
        );
        crate::client_prefs::reset_for_test();
    }

    #[test]
    fn live_terminal_group_matches_only_terminal_groups() {
        let session = crate::session::Session {
            id: "/repo".into(),
            worktrees: vec![
                crate::session::WorktreeGroup::new(
                    "ops/shell",
                    crate::session::GroupKind::Branch,
                    "/repo/ops-shell",
                ),
                crate::session::WorktreeGroup::terminal("ops/shell"),
            ],
            active: 0,
        };
        assert_eq!(live_terminal_group(&session, "ops/shell"), Some(1));
        assert_eq!(live_terminal_group(&session, "absent"), None);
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
