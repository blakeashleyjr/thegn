//! Loop-side close handling: pane-close, tab-close, and the smart
//! `Action::Close` that folds them (the default `Alt x`). Extracted from
//! `run.rs` (kept flat).
//!
//! Runs ON the loop and stays I/O-free — session/pane bookkeeping only. Layout
//! persistence goes through `persist_session_layout` (the DB cache, best-effort;
//! git is the source of truth).

use crate::run::{SidebarState, persist_session_layout_cached, refresh_tab_model};

fn close_target(session: &crate::session::Session) -> Option<(String, String, usize, usize, bool)> {
    let gi = session
        .active
        .min(session.worktrees.len().saturating_sub(1));
    session.worktrees.get(gi).map(|group| {
        (
            group.name.clone(),
            group.path.clone(),
            gi,
            group.active_tab.min(group.tabs.len().saturating_sub(1)),
            group.kind == crate::session::GroupKind::Terminal,
        )
    })
}

/// The loop-scope state the close helpers touch, borrowed for the call.
pub(crate) struct CloseCtx<'a> {
    pub session: &'a mut crate::session::Session,
    pub panes: &'a mut crate::panes::Panes,
    pub model: &'a mut crate::chrome::FrameModel,
    pub sb: &'a mut SidebarState,
    pub focus: &'a mut crate::focus::FocusState,
    pub need_relayout: &'a mut bool,
    pub lifecycle_cfg: &'a thegn_core::config::Config,
    pub waker: &'a termwiz::terminal::TerminalWaker,
}

/// Close the currently focused split pane. If it's the only pane in the tab, do
/// nothing but hint toward tab-close — the last pane can't be closed without
/// closing the tab/worktree.
pub(crate) fn close_pane(cx: &mut CloseCtx<'_>) {
    let focused = cx.session.active_tab().map(|t| t.focused_pane).unwrap_or(0);
    let pane_count = cx
        .session
        .active_tab()
        .map(|t| t.center.pane_ids().len())
        .unwrap_or(0);
    // A Lead tab's token is per TAB (every pane of the tab was spawned from
    // the same launch spec, `lead:<group>/<tab>`), and this path never closes
    // a tab's last pane, so a pane close never revokes: the tab's other panes
    // still use the token. `close_tab` revokes.
    if pane_count <= 1 {
        cx.model.status = "Only one pane — use Close tab to close the tab".into();
    } else {
        let removed = cx
            .session
            .active_tab_mut()
            .map(|t| t.remove_pane_and_refocus(focused))
            .unwrap_or(false);
        if removed {
            cx.panes.table.remove(&focused);
            cx.panes.forget_pane_metadata(focused);
            *cx.need_relayout = true;
            persist_session_layout_cached(cx.session);
        }
    }
    refresh_tab_model(cx.model, cx.session, cx.sb);
}

/// Close the active tab only. The final tab is the durable surface for its
/// worktree, so closing a worktree is a separate explicit action
/// (`CloseWorktree`) — `close_tab` never erases a home checkout or branch
/// worktree by accident. Returns `true` when the close was **blocked** (last
/// tab; a status was set), so the caller can re-render and skip the rest of the
/// loop iteration; `false` when a tab was actually closed.
pub(crate) fn close_tab(
    cx: &mut CloseCtx<'_>,
    tab_state: &mut crate::handlers::tab_keys::TabScopedState<'_>,
) -> bool {
    if cx
        .session
        .active_group()
        .map(|g| g.tabs.len() <= 1)
        .unwrap_or(false)
    {
        cx.model.status = cx
            .session
            .active_group()
            .map(|g| {
                if g.kind == crate::session::GroupKind::Home {
                    "Cannot close the last tab in the home worktree".to_string()
                } else {
                    format!(
                        "Cannot close the last tab in '{}'; use Close worktree to remove it",
                        g.name
                    )
                }
            })
            .unwrap_or_else(|| "No tab to close".into());
        return true;
    }
    // Capture the close TARGET before the removal shifts every index: the loop
    // keeps a dozen `(group, tab index)`-keyed maps, and they must be re-keyed
    // with the same rule `Vec::remove` applies or the surviving neighbour
    // inherits this tab's bookkeeping (see `handlers::tab_keys`).
    // `close_active_tab` resolves the group through `active_group_mut`, which
    // clamps a stale `active` to the last group — resolve the same index here so
    // the re-key names the group that actually loses a tab.
    let target = close_target(cx.session);
    let mut session_end_error = None;
    match cx.session.close_active_tab() {
        crate::session::CloseResult::Tab(tab) => {
            for id in tab.center.pane_ids() {
                cx.panes.table.remove(&id);
                cx.panes.forget_pane_metadata(id);
            }
            if let Some((name, path, gi, ti, is_terminal)) = target {
                cx.panes.on_tab_closed(&name, ti);
                tab_state.on_tab_closed(&name, gi, ti);
                if is_terminal {
                    crate::lead::mcp::revoke_closed_tab_off_loop(cx.lifecycle_cfg, &name, ti);
                }
                if !path.is_empty()
                    && cx
                        .session
                        .worktrees
                        .get(gi)
                        .is_some_and(|group| group.tabs.is_empty())
                    && let Err(error) = crate::worktree_lifecycle::session_end_once(
                        cx.lifecycle_cfg,
                        std::path::Path::new(&path),
                        Some(cx.waker.clone()),
                    )
                {
                    session_end_error = Some(error);
                }
            }
        }
        crate::session::CloseResult::Nothing => {}
    }
    persist_session_layout_cached(cx.session);
    // Close always lands the user on the center terminal of whichever tab is
    // now active.
    cx.focus.zone = crate::focus::Zone::Center;
    refresh_tab_model(cx.model, cx.session, cx.sb);
    if let Some(error) = session_end_error {
        cx.model.status = format!("Tab closed; session_end failed to start: {error}");
    }
    *cx.need_relayout = true;
    false
}

/// Smart "close this" (`Alt x`): close the focused pane when the active tab is
/// split, otherwise close the tab. Returns `true` when the (tab) close was
/// blocked (see [`close_tab`]).
pub(crate) fn close_smart(
    cx: &mut CloseCtx<'_>,
    tab_state: &mut crate::handlers::tab_keys::TabScopedState<'_>,
) -> bool {
    let pane_count = cx
        .session
        .active_tab()
        .map(|t| t.center.pane_ids().len())
        .unwrap_or(0);
    if pane_count > 1 {
        close_pane(cx);
        false
    } else {
        close_tab(cx, tab_state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_target_uses_the_removed_tab_index_for_state_cleanup() {
        let mut group = crate::session::WorktreeGroup::new(
            "app/home",
            crate::session::GroupKind::Home,
            "/tmp/app",
        );
        group.tabs.push(crate::session::Tab::new("2"));
        group.tabs.push(crate::session::Tab::new("3"));
        group.active_tab = 7;
        let mut session = crate::session::Session {
            id: "/tmp/app".into(),
            worktrees: vec![group],
            active: 0,
        };
        let (_, _, gi, closed, _) = close_target(&session).unwrap();
        assert_eq!(closed, 2);
        assert!(matches!(
            session.close_active_tab(),
            crate::session::CloseResult::Tab(_)
        ));

        let mut loading_remote = std::collections::HashMap::from([
            (("app/home".to_string(), 0), false),
            (("app/home".to_string(), 1), true),
            (("app/home".to_string(), 2), true),
        ]);
        let mut loading_retired = std::collections::HashSet::new();
        let mut materialize_inflight = std::collections::HashSet::new();
        let mut materialize_failed = std::collections::HashSet::new();
        let mut prewarm_inflight = std::collections::HashSet::new();
        let mut prewarm_failed = std::collections::HashSet::new();
        let mut halt_dismissed = std::collections::HashSet::new();
        let mut creating_tabs = std::collections::HashSet::new();
        let mut respawn_crash_count = std::collections::HashMap::new();
        let mut shell_watchdog_fired = std::collections::HashSet::new();
        let mut shell_watchdog_extended = std::collections::HashSet::new();
        let mut loading_state = crate::loading::track::LoadingTracker::default();
        crate::handlers::tab_keys::TabScopedState {
            loading_state: &mut loading_state,
            loading_remote: &mut loading_remote,
            loading_retired: &mut loading_retired,
            materialize_inflight: &mut materialize_inflight,
            materialize_failed: &mut materialize_failed,
            prewarm_inflight: &mut prewarm_inflight,
            prewarm_failed: &mut prewarm_failed,
            halt_dismissed: &mut halt_dismissed,
            creating_tabs: &mut creating_tabs,
            respawn_crash_count: &mut respawn_crash_count,
            shell_watchdog_fired: &mut shell_watchdog_fired,
            shell_watchdog_extended: &mut shell_watchdog_extended,
        }
        .on_tab_closed("app/home", gi, closed);

        assert_eq!(
            loading_remote.get(&("app/home".to_string(), 0)),
            Some(&false)
        );
        assert_eq!(
            loading_remote.get(&("app/home".to_string(), 1)),
            Some(&true)
        );
        assert_eq!(loading_remote.len(), 2, "closed tab state is removed");
    }
}
