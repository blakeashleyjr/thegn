//! Keyboard pane-geometry ops — resize and swap — kept out of the run-loop
//! god-file. Both are thin routers over the pure `crate::center` tree
//! mutations: they resolve the focused pane's target from the session owner
//! (today the in-loop [`Session`]; via a `SessionHandle` once
//! `add-runtime-session-split` lands, they become `apply_layout` mutations with
//! no change here), apply the mutation, and persist the layout via
//! `crate::run::persist_session_layout`. A resize or swap changes only the
//! tree's weights or slots, but live panes change independently between saves
//! (cwd, foreground command, scrollback), so the persist captures fresh pane
//! state for resurrection before queueing the DB write. The caller sets
//! `need_relayout` and surfaces the returned hint.

use crate::center::{Move, PaneId, RESIZE_STEP, ResizeOutcome};
use crate::compositor::Rect;
use crate::panes::Panes;
use crate::session::Session;

/// Grow the focused pane one step toward `mv`. On [`ResizeOutcome::Resized`] the
/// new layout is persisted; the caller sets `need_relayout` and (on
/// [`ResizeOutcome::NoTarget`]) shows a statusbar hint.
pub(crate) fn resize(
    session: &mut Session,
    panes: &Panes,
    focused: PaneId,
    mv: Move,
) -> ResizeOutcome {
    let outcome = session
        .active_tab_mut()
        .map(|t| t.center.resize(focused, mv, RESIZE_STEP))
        .unwrap_or(ResizeOutcome::NoTarget);
    if outcome == ResizeOutcome::Resized {
        crate::run::persist_session_layout(session, panes);
    }
    outcome
}

/// Outcome of a keyboard [`swap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SwapOutcome {
    /// The focused pane exchanged places with its neighbour.
    Swapped,
    /// No neighbour in that direction — a harmless no-op.
    NoNeighbour,
}

/// Exchange the focused pane with its spatial neighbour toward `mv`, resolving
/// the neighbour with the *same* geometry walk `Focus*` uses (over `center_rect`
/// — the live center rect) so focus and swap always agree. Focus follows the
/// moved pane (its id is unchanged; it simply occupies the neighbour's old
/// slot). Persists on success.
pub(crate) fn swap(
    session: &mut Session,
    panes: &Panes,
    focused: PaneId,
    center_rect: Rect,
    mv: Move,
) -> SwapOutcome {
    let layout = session
        .active_tab()
        .map(|t| t.center.layout(center_rect))
        .unwrap_or_default();
    let Some(neighbour) = crate::center::neighbor(&layout, focused, mv) else {
        return SwapOutcome::NoNeighbour;
    };
    let swapped = session
        .active_tab_mut()
        .map(|t| t.center.swap(focused, neighbour))
        .unwrap_or(false);
    if swapped {
        crate::run::persist_session_layout(session, panes);
        SwapOutcome::Swapped
    } else {
        SwapOutcome::NoNeighbour
    }
}

/// Map a resize/swap `Action` direction to a [`Move`]. `None` for non-geometry
/// actions.
pub(crate) fn resize_move(action: &crate::keymap::Action) -> Option<Move> {
    use crate::keymap::Action;
    Some(match action {
        Action::ResizeLeft => Move::Left,
        Action::ResizeRight => Move::Right,
        Action::ResizeUp => Move::Up,
        Action::ResizeDown => Move::Down,
        _ => return None,
    })
}

/// Map a swap `Action` direction to a [`Move`]. `None` for non-swap actions.
pub(crate) fn swap_move(action: &crate::keymap::Action) -> Option<Move> {
    use crate::keymap::Action;
    Some(match action {
        Action::SwapPaneLeft => Move::Left,
        Action::SwapPaneRight => Move::Right,
        Action::SwapPaneUp => Move::Up,
        Action::SwapPaneDown => Move::Down,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::center::{CenterTree, Dir};
    use crate::pane::PaneEvent;
    use crate::panes::Panes;
    use crate::session::{GroupKind, PaneCmd, Tab, WorktreeGroup};
    use thegn_core::store::WorkspaceStore as _;
    use tokio::sync::mpsc as tokio_mpsc;

    /// A two-pane tab (1 | 2) whose panes are live in `panes`, with a cached
    /// foreground-command hint on pane 1 that the live probe will clear (test
    /// streams have no OS process to inspect).
    fn two_live_panes() -> (Session, Panes) {
        let mut session = Session {
            id: "workspace".into(),
            worktrees: vec![WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app")],
            active: 0,
        };
        let tab = &mut session.worktrees[0].tabs[0];
        let mut center = CenterTree::single(1);
        assert!(center.split(1, Dir::Row, 2));
        tab.center = center;
        tab.focused_pane = 1;
        tab.pane_cmds.insert(
            1,
            PaneCmd {
                argv: vec!["vim".into()],
                cwd: None,
            },
        );
        let (tx, _rx) = tokio_mpsc::channel::<PaneEvent>(16);
        let mut panes = Panes::new(tx);
        for id in [1, 2] {
            let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel(8);
            panes
                .table
                .insert(id, crate::pane::PtyPane::test_stream(ctrl_tx, 24, 80));
        }
        (session, panes)
    }

    fn cached_cmd(session: &Session) -> Option<&PaneCmd> {
        session.worktrees[0].tabs[0].pane_cmds.get(&1)
    }

    /// Produce new scrollback in pane 1 after the fixture's cached hint was
    /// recorded, so the persisted snapshot must come from a fresh live capture.
    fn feed_fresh_scrollback(panes: &mut Panes) {
        let pane = panes.table.get_mut(&1).expect("pane 1 is live");
        pane.feed(b"fresh scrollback line\r\n");
        assert!(
            pane.history_tail(10).contains("fresh scrollback line"),
            "fixture must expose the new output to the live capture"
        );
    }

    fn assert_stale_fixture_state(session: &Session) {
        assert_eq!(
            cached_cmd(session).map(|cmd| cmd.argv.clone()),
            Some(vec!["vim".to_string()]),
            "fixture starts with an obsolete foreground-command hint"
        );
        assert!(
            session.worktrees[0].tabs[0].pane_scrollback.is_empty(),
            "fixture starts without a saved scrollback tail"
        );
    }

    /// Drain the writer and read the persisted tab while the isolated state
    /// root and environment lock are still held.
    fn persisted_tab(state: &crate::testenv::IsolatedState) -> Tab {
        assert!(
            crate::db_task::reset_for_test(std::time::Duration::from_secs(10)),
            "geometry persist must drain before the isolated state root is released"
        );
        let db = thegn_core::db::Db::open_at(&state.state_home().join("thegn/thegn.db"))
            .expect("open isolated state db");
        let rows = db
            .group_tabs_for_session("workspace")
            .expect("read persisted tabs");
        assert_eq!(rows.len(), 1, "geometry op persisted the active tab");
        Tab::from_row(&rows[0])
    }

    fn assert_fresh_resurrection_state(tab: &Tab) {
        assert!(
            !tab.pane_cmds.contains_key(&1),
            "an ended foreground command must be cleared in the persisted snapshot: {:?}",
            tab.pane_cmds
        );
        let tail = tab
            .pane_scrollback
            .get(&1)
            .map(String::as_str)
            .unwrap_or("");
        assert!(
            tail.contains("fresh scrollback line"),
            "persisted scrollback must capture the latest live tail: {tail:?}"
        );
    }

    /// HUNT2-perf-host-70: resize persists the new split geometry together with
    /// fresh resurrection data captured from the live panes.
    #[test]
    fn resize_persists_fresh_geometry_and_pane_state() {
        let state = crate::testenv::IsolatedState::new();
        let (mut session, mut panes) = two_live_panes();
        assert_stale_fixture_state(&session);
        feed_fresh_scrollback(&mut panes);
        let before = session.worktrees[0].tabs[0].center.clone();

        assert_eq!(
            resize(&mut session, &panes, 1, Move::Right),
            ResizeOutcome::Resized
        );

        let expected = session.worktrees[0].tabs[0].center.clone();
        assert_ne!(before, expected, "resize changed the split geometry");
        let persisted = persisted_tab(&state);
        assert_eq!(
            persisted.center, expected,
            "persisted geometry must match the live resize"
        );
        assert_fresh_resurrection_state(&persisted);
    }

    /// Swap persists the exchanged slots together with fresh resurrection data
    /// captured from the live panes.
    #[test]
    fn swap_persists_fresh_geometry_and_pane_state() {
        let state = crate::testenv::IsolatedState::new();
        let (mut session, mut panes) = two_live_panes();
        assert_stale_fixture_state(&session);
        feed_fresh_scrollback(&mut panes);
        let center = Rect {
            x: 0,
            y: 0,
            cols: 100,
            rows: 40,
        };

        assert_eq!(
            swap(&mut session, &panes, 1, center, Move::Right),
            SwapOutcome::Swapped
        );

        let expected = session.worktrees[0].tabs[0].center.clone();
        assert_eq!(expected.pane_ids(), vec![2, 1], "the panes traded places");
        let persisted = persisted_tab(&state);
        assert_eq!(
            persisted.center, expected,
            "persisted geometry must match the live swap"
        );
        assert_eq!(persisted.center.pane_ids(), vec![2, 1]);
        assert_fresh_resurrection_state(&persisted);
    }
}
