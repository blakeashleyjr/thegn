//! Sidebar row activation: focus a live tab or switch workspace. Extracted
//! from `run.rs` (kept flat); shared by Enter/click on a
//! sidebar row, the Alt+↑/↓ ring, and the jump-to-attention action.

use crate::chrome::FrameModel;
use crate::compositor::Rect;
use crate::panes::Panes;
use crate::run::{
    DrawerRuntime, SidebarState, SwitchStart, WorkspacePool, persist_active_focus,
    persist_session_layout_cached, refresh_tab_model, switch_workspace,
};

// A pending switch carries its whole request; activations are made one at a time and consumed at once.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Activation {
    Landed { workspace_switched: bool },
    Pending(crate::workspace_switch_prep::SwitchRequestSpec),
    Refused,
    Failed,
}

fn resident_terminal_index(session: &crate::session::Session, name: &str) -> Option<usize> {
    session
        .worktrees
        .iter()
        .position(|w| w.name == name && w.kind == crate::session::GroupKind::Terminal)
}

/// The switch histogram a row activation lands in. A Workspace row that targets
/// the already-active workspace (or the resident-terminal sentinel) still lands
/// as a worktree hop, so it is stamped `Worktree`.
///
/// Every activation site must stamp `switch_at` with this: the stamp doubles as
/// the render plan's `switch` damage bit, and an in-workspace hop is a pure
/// focus move that dirties nothing else — without it the sidebar highlight
/// moves while the center keeps painting the previous worktree's panes.
pub(crate) fn switch_kind(
    target: &crate::sidebar::RowTarget,
    active_session: &str,
) -> crate::perf::SwitchKind {
    match target {
        crate::sidebar::RowTarget::Workspace { repo_path, .. }
            if repo_path.as_str() != "terminal" && repo_path != active_session =>
        {
            crate::perf::SwitchKind::Workspace
        }
        _ => crate::perf::SwitchKind::Worktree,
    }
}

/// Activate a sidebar row target: focus a live `(group, tab)` in the session,
/// or switch to another workspace (landing on its named worktree group when
/// that group exists in the target's persisted layout).
#[allow(clippy::too_many_arguments)]
pub(crate) fn activate_row_target(
    target: crate::sidebar::RowTarget,
    session: &mut crate::session::Session,
    model: &mut FrameModel,
    sb: &mut SidebarState,
    panes: &mut Panes,
    drawer_runtime: &mut DrawerRuntime,
    workspace_pool: &mut WorkspacePool,
    cfg: &thegn_core::config::Config,
    center: Rect,
    need_relayout: &mut bool,
    clear_on_next_frame: &mut bool,
    terminal_restore: Option<(
        &tokio::sync::mpsc::UnboundedSender<crate::handlers::terminal::RestoreDone>,
        &termwiz::terminal::TerminalWaker,
    )>,
) -> Activation {
    if let Some(reason) = crate::handlers::worktree_delete::pending_target_refusal(
        &target,
        session,
        &model.sidebar_db_worktrees,
        &sb.deleting,
    ) {
        model.status = reason;
        return Activation::Refused;
    }
    // Set when this activation switched to a different workspace, so the caller
    // can kick an immediate model hydration (the new workspace's worktree paths
    // aren't in `model.sidebar_status` yet — without this the git glyphs blank
    // out until the ~1s refresh ticker fires).
    let mut workspace_switched = false;
    // Set when this activation adds a *new* group to the session (the lazy
    // terminal-materialize arm below). Only then does the layout structurally
    // change and warrant the heavyweight `persist_session_layout`; a plain
    // tab/worktree activation is a pure focus move and persists cheaply.
    let mut structural = false;
    let mut pane_request_id = None;
    // Set on the pure-focus arms (only the active pointer moved): the model
    // refresh below can then take the light patch path instead of a full
    // sidebar rebuild — see `handlers::switch` for the contract.
    let mut pure_focus = false;
    match target {
        crate::sidebar::RowTarget::Tab(gi, ti) => {
            if gi >= session.worktrees.len() {
                return Activation::Failed;
            }
            session.switch_to_tab(gi, ti);
            let request_id = crate::perf_timing::PaneRequestId::next();
            crate::perf_timing::pane_request_phase(request_id, "gesture_sidebar_activate", None);
            pane_request_id = Some(request_id);
            pure_focus = true;
        }
        // A terminal row uses the sentinel repo_path "terminal" when its group
        // isn't resident in the ACTIVE session (a terminal declared in the
        // global `terminals` table that this session has never opened — or, far
        // more often, one this session parked when the user switched projects).
        //
        // Terminals are workspace-independent: the registry is global, so the
        // row renders in every project. Residency has to follow, or the same
        // terminal ends up with one group per project. This arm therefore
        // REUNITES the row with its shell before it will ever fork a new one:
        //
        //   1. resident here          → focus it (its remembered tab, not 0);
        //   2. parked in another      → migrate the live group across; its
        //      project's pool           `PtyPane`s are already in the global
        //                               table under these very ids, so the move
        //                               alone restores the running shell — no
        //                               missing leaf, no materialize, no respawn;
        //   3. persisted somewhere    → rebuild from that layout so the
        //                               materialize path warm-reattaches its
        //                               daemon session (or at least repaints the
        //                               scrollback tail) instead of forking;
        //   4. never opened           → a fresh placeholder leaf, spawned lazily
        //                               by the materialize path, which resolves
        //                               the connection by name.
        //
        // Only (4) is a new shell. Before this ladder existed, (2) and (3) both
        // fell through to it — which is why working in a terminal, switching
        // project and coming back handed you a brand-new shell while the
        // original kept running, invisible, in the pane daemon.
        crate::sidebar::RowTarget::Workspace { repo_path, group } if repo_path == "terminal" => {
            let Some(name) = group else {
                return Activation::Failed;
            };
            // NOT `pure_focus`: this row carried a Workspace fallback target
            // (the group wasn't resident at the last rebuild), so the light
            // patch — which only retargets `RowTarget::Tab` rows — couldn't
            // move the active highlight onto it. Rebuild.
            if let Some(gi) = resident_terminal_index(session, &name) {
                let ti = session.worktrees[gi].active_tab;
                session.switch_to_tab(gi, ti);
            } else {
                let migrated = workspace_pool.take_terminal_group(&name);
                let group = match migrated {
                    Some((donor, group)) => {
                        // The donor session's rows still name this terminal;
                        // leave them and a cold resurrect of that project forks
                        // a phantom copy. The structural persist below rewrites
                        // them under the session it just moved to.
                        crate::handlers::terminal::forget_layout(donor, name.clone());
                        group
                    }
                    None => {
                        let Some((tx, waker)) = terminal_restore else {
                            return Activation::Failed;
                        };
                        // The Lead may not be registered yet ("Enter to start"):
                        // record its launch choice so the materialize worker
                        // spawns it, and queue the registry row off-thread.
                        if crate::lead::group::is_lead_group(&name) {
                            let choice = crate::lead::group::lead_choice();
                            crate::handlers::terminal::remember_choice(
                                &choice.name,
                                &choice.connection,
                                &choice.sandbox,
                            );
                            tokio::task::spawn_blocking(move || {
                                // best-effort: the live choice already drives the spawn.
                                if let Err(e) = thegn_core::db::Db::open()
                                    .map_err(|e| e.to_string())
                                    .and_then(|db| {
                                        crate::handlers::terminal::write_terminal_row(&db, &choice)
                                    })
                                {
                                    tracing::warn!(target: "thegn::lead", error = %e, "lead registry row not saved");
                                }
                            });
                        }
                        let request_id = crate::perf_timing::PaneRequestId::next();
                        crate::perf_timing::pane_request_phase(
                            request_id,
                            "gesture_sidebar_activate",
                            None,
                        );
                        crate::handlers::terminal::request_restore(
                            session.id.clone(),
                            name.clone(),
                            request_id,
                            tx.clone(),
                            waker.clone(),
                        );
                        model.status = format!("Restoring terminal '{name}'…");
                        return Activation::Failed;
                    }
                };
                session.worktrees.push(group);
                session.active = session.worktrees.len() - 1;
                *need_relayout = true;
                structural = true;
            }
        }
        crate::sidebar::RowTarget::Workspace { repo_path, group } => {
            // Park the outgoing workspace's panes (kept alive) and restore the
            // target's — no reaping, so an editor/server keeps running across
            // the switch. Cold results remap restored ids before their layout
            // is persisted, so they cannot alias a parked workspace.
            let groups_before = session.worktrees.len();
            match switch_workspace(
                &repo_path,
                group.as_deref(),
                session,
                panes,
                workspace_pool,
                need_relayout,
                clear_on_next_frame,
            ) {
                SwitchStart::NeedsCold => {
                    let request_id = crate::perf_timing::PaneRequestId::next();
                    crate::perf_timing::pane_request_phase(
                        request_id,
                        "gesture_sidebar_activate",
                        None,
                    );
                    return Activation::Pending(crate::workspace_switch_prep::SwitchRequestSpec {
                        target: repo_path,
                        group,
                        after: crate::workspace_switch_prep::AfterSwitch {
                            pane_request_id: Some(request_id),
                            ..Default::default()
                        },
                    });
                }
                SwitchStart::Switched => {}
            }
            // Landing recreated a lost home group: persist the layout, not
            // only the active pointer, so it survives a restart.
            structural = session.id == repo_path && session.worktrees.len() != groups_before;
            workspace_switched = true;
            let request_id = crate::perf_timing::PaneRequestId::next();
            crate::perf_timing::pane_request_phase(request_id, "gesture_sidebar_activate", None);
            pane_request_id = Some(request_id);
        }
    }
    if let Some(request_id) = pane_request_id
        && let Some(tab) = session.active_tab()
    {
        for leaf in panes.missing_leaves(tab) {
            panes.leaf_request_ids.insert(leaf, request_id);
        }
    }
    // The tab keeps the pane you left focused — and, when it is zoomed, the
    // pane you left zoomed. Only a focus id that no longer names a pane in the
    // tab is repaired, to the leftmost visible one. (This used to reset focus
    // to the leftmost pane on EVERY activation, so a zoomed worktree came back
    // zoomed on its first pane.)
    if let Some(tab) = session.active_tab_mut() {
        repair_stale_focus(tab, center);
    }
    if pure_focus {
        crate::handlers::switch::refresh_tab_model_switch(model, session, sb);
    } else {
        refresh_tab_model(model, session, sb);
    }
    if let Some(dir) = crate::run::active_cwd(session) {
        let identity = session
            .active_group()
            .and_then(|group| group.git_identity.as_ref());
        drawer_runtime.reconcile_with_identity(cfg, &dir, identity, panes, center);
    }
    // Persist the new active worktree/tab so it survives a non-graceful exit.
    // Only a structural change (the terminal-materialize arm, which pushes a
    // new group) needs the full layout rewrite. Workspace persistence is queued
    // by the switch path; an in-workspace Tab arm only needs the cheap,
    // off-loop active-pointer write.
    if structural {
        // The cached hints, never a live `/proc` probe of every pane: this runs
        // on the loop (and is the Lead jump's activation path), and the new or
        // migrated group's panes are not running anything worth a fresh read.
        persist_session_layout_cached(session);
    } else {
        persist_active_focus(session);
    }
    Activation::Landed { workspace_switched }
}

/// Point a tab whose `focused_pane` no longer names one of its panes at the
/// leftmost visible pane; a valid focus is left exactly as the user left it.
pub(crate) fn repair_stale_focus(tab: &mut crate::session::Tab, center: Rect) {
    if tab.center.pane_ids().contains(&tab.focused_pane) {
        return;
    }
    if let Some((id, _)) = tab.center.layout(center).iter().min_by_key(|(_, r)| r.x) {
        tab.focus_pane(*id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{GroupKind, Session, WorktreeGroup};

    fn activate_for_test(
        target: crate::sidebar::RowTarget,
        session: &mut Session,
        model: &mut FrameModel,
        sb: &mut SidebarState,
    ) -> Activation {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut need_relayout = false;
        let mut clear_on_next_frame = false;
        activate_row_target(
            target,
            session,
            model,
            sb,
            &mut Panes::new(tx),
            &mut DrawerRuntime::default(),
            &mut WorkspacePool::default(),
            &thegn_core::config::Config::default(),
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
            &mut need_relayout,
            &mut clear_on_next_frame,
            None,
        )
    }

    #[test]
    fn resident_terminal_lookup_does_not_match_same_named_worktree() {
        let session = Session {
            id: "repo".into(),
            worktrees: vec![
                WorktreeGroup::new("prod", GroupKind::Branch, "/repo/prod"),
                WorktreeGroup::terminal("prod"),
            ],
            active: 0,
        };
        assert_eq!(resident_terminal_index(&session, "prod"), Some(1));
    }

    #[test]
    fn switch_kind_only_counts_a_different_project_as_a_workspace_switch() {
        use crate::perf::SwitchKind;
        use crate::sidebar::RowTarget;
        let ws = |repo: &str| RowTarget::Workspace {
            repo_path: repo.into(),
            group: Some("feat".into()),
        };
        assert_eq!(
            switch_kind(&RowTarget::Tab(1, 0), "/repo"),
            SwitchKind::Worktree
        );
        assert_eq!(switch_kind(&ws("/repo"), "/repo"), SwitchKind::Worktree);
        assert_eq!(switch_kind(&ws("terminal"), "/repo"), SwitchKind::Worktree);
        assert_eq!(switch_kind(&ws("/other"), "/repo"), SwitchKind::Workspace);
    }

    #[test]
    fn nonresident_workspace_activation_returns_pending_without_database_open() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut panes = Panes::new(tx);
        let mut session = crate::session::Session::default();
        let before = session.id.clone();
        let mut model = FrameModel::default();
        let mut sidebar = SidebarState::default();
        let mut drawer = DrawerRuntime::default();
        let mut pool = WorkspacePool::default();
        let mut need_relayout = false;
        let mut clear_on_next_frame = false;
        let activation = activate_row_target(
            crate::sidebar::RowTarget::Workspace {
                repo_path: "/tmp/nonresident-switch-target".into(),
                group: None,
            },
            &mut session,
            &mut model,
            &mut sidebar,
            &mut panes,
            &mut drawer,
            &mut pool,
            &thegn_core::config::Config::default(),
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
            &mut need_relayout,
            &mut clear_on_next_frame,
            None,
        );
        assert!(matches!(activation, Activation::Pending(_)));
        assert_eq!(session.id, before);
    }

    #[test]
    fn notification_jump_to_a_pending_worktree_is_refused() {
        let mut session = Session {
            id: "/repo".into(),
            worktrees: vec![
                WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/home"),
                WorktreeGroup::new("app/branch", GroupKind::Branch, "/tmp/branch"),
            ],
            active: 0,
        };
        let notification = thegn_core::notification::Notification {
            id: 1,
            kind: thegn_core::notification::NotificationKind::Mentioned,
            source_ref: "issue:THE-1".into(),
            message: "attention".into(),
            created_at_ms: 0,
            read: false,
            worktree_path: "/tmp/branch".into(),
        };
        let groups: Vec<(String, usize)> = session
            .worktrees
            .iter()
            .enumerate()
            .map(|(index, group)| (group.path.clone(), index))
            .collect();
        let crate::handlers::take_me_there::NotificationTarget::Jump(target) =
            crate::handlers::take_me_there::notification_target(&notification, &groups, &[])
        else {
            panic!("notification should resolve to a worktree target");
        };
        assert!(matches!(target, crate::sidebar::RowTarget::Tab(1, _)));

        let mut model = FrameModel::default();
        let mut sb = SidebarState::default();
        sb.deleting.insert("/tmp/branch".into());
        let activation = activate_for_test(target, &mut session, &mut model, &mut sb);

        assert!(matches!(activation, Activation::Refused));
        assert_eq!(session.active, 0);
        assert_eq!(model.status, "'app/branch' is being deleted");
    }

    #[test]
    fn named_switch_to_a_pending_group_in_this_workspace_is_refused() {
        let mut session = Session {
            id: "/repo".into(),
            worktrees: vec![
                WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/home"),
                WorktreeGroup::new("app/branch", GroupKind::Branch, "/tmp/branch"),
            ],
            active: 0,
        };
        let mut model = FrameModel::default();
        let mut sb = SidebarState::default();
        sb.deleting.insert("/tmp/branch".into());
        let activation = activate_for_test(
            crate::sidebar::RowTarget::Workspace {
                repo_path: session.id.clone(),
                group: Some("app/branch".into()),
            },
            &mut session,
            &mut model,
            &mut sb,
        );

        assert!(matches!(activation, Activation::Refused));
        assert_eq!(session.active, 0);
        assert_eq!(model.status, "'app/branch' is being deleted");
    }

    #[test]
    fn non_pending_targets_are_not_refused() {
        let session = Session {
            id: "/repo".into(),
            worktrees: vec![
                WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/home"),
                WorktreeGroup::new("app/branch", GroupKind::Branch, "/tmp/branch"),
            ],
            active: 0,
        };
        let deleting = std::collections::HashSet::from(["/tmp/not-this-branch".to_string()]);
        assert_eq!(
            crate::handlers::worktree_delete::pending_target_refusal(
                &crate::sidebar::RowTarget::Workspace {
                    repo_path: session.id.clone(),
                    group: Some("app/branch".into()),
                },
                &session,
                &[],
                &deleting,
            ),
            None
        );
        assert_eq!(
            crate::handlers::worktree_delete::pending_target_refusal(
                &crate::sidebar::RowTarget::Tab(1, 0),
                &session,
                &[],
                &deleting,
            ),
            None
        );
    }
}
