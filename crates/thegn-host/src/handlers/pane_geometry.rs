//! Keyboard pane-geometry ops — resize and swap — kept out of the run-loop
//! god-file. Both are thin routers over the pure `crate::center` tree
//! mutations: they resolve the focused pane's target from the session owner
//! (today the in-loop [`Session`]; via a `SessionHandle` once
//! `add-runtime-session-split` lands, they become `apply_layout` mutations with
//! no change here), apply the mutation, and persist the layout from the cached
//! pane hints (`persist_session_layout_cached`). A resize or swap changes only
//! the tree's weights or slots, never a pane's cwd, command or scrollback, so a
//! held resize key must not re-probe every pane in every worktree (`/proc`
//! reads plus a scrollback-tail copy each) on the event loop per repeat. The
//! caller sets `need_relayout` and surfaces the returned hint.

use crate::center::{Move, PaneId, RESIZE_STEP, ResizeOutcome};
use crate::compositor::Rect;
use crate::session::Session;

/// Grow the focused pane one step toward `mv`. On [`ResizeOutcome::Resized`] the
/// new layout is persisted; the caller sets `need_relayout` and (on
/// [`ResizeOutcome::NoTarget`]) shows a statusbar hint.
pub(crate) fn resize(session: &mut Session, focused: PaneId, mv: Move) -> ResizeOutcome {
    let outcome = session
        .active_tab_mut()
        .map(|t| t.center.resize(focused, mv, RESIZE_STEP))
        .unwrap_or(ResizeOutcome::NoTarget);
    if outcome == ResizeOutcome::Resized {
        crate::run::persist_session_layout_cached(session);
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
        crate::run::persist_session_layout_cached(session);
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
    use crate::session::{GroupKind, PaneCmd, WorktreeGroup};
    use tokio::sync::mpsc as tokio_mpsc;

    /// A two-pane tab (1 | 2) whose panes are live in `panes`, with a cached
    /// foreground-command hint on pane 1. A live probe of these test streams
    /// finds no foreground process and would drop that hint.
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

    /// Control: the live capture the old path ran (`persist_session_layout` →
    /// `snapshot::capture_pane_state`) drops the fixture's cached hint, so the
    /// assertions below detect a return to it.
    fn assert_live_probe_would_drop_the_hint(session: &Session, panes: &Panes) {
        let mut probed = session.clone();
        crate::snapshot::capture_pane_state(&mut probed, panes);
        assert!(cached_cmd(&probed).is_none(), "the live probe re-captures");
        assert!(cached_cmd(session).is_some());
    }

    /// HUNT2-perf-host-70: a keyboard resize (auto-repeated while the key is
    /// held) persisted through `persist_session_layout`, which re-probes every
    /// live pane in every worktree (`/proc` cwd + foreground command + a
    /// scrollback-tail copy) on the event loop per step. A resize changes only
    /// weights, so it persists the cached hints untouched.
    #[test]
    fn resize_persists_cached_pane_hints_without_probing_live_panes() {
        let _state = crate::testenv::IsolatedState::new();
        let (mut session, panes) = two_live_panes();
        assert_live_probe_would_drop_the_hint(&session, &panes);

        assert_eq!(resize(&mut session, 1, Move::Right), ResizeOutcome::Resized);

        assert_eq!(
            cached_cmd(&session).map(|cmd| cmd.argv.clone()),
            Some(vec!["vim".to_string()]),
            "a resize must not re-capture live pane state"
        );
    }

    /// Same contract for a keyboard swap: the panes trade slots, their state
    /// is unchanged, so no live capture runs.
    #[test]
    fn swap_persists_cached_pane_hints_without_probing_live_panes() {
        let _state = crate::testenv::IsolatedState::new();
        let (mut session, panes) = two_live_panes();
        assert_live_probe_would_drop_the_hint(&session, &panes);
        let center = Rect {
            x: 0,
            y: 0,
            cols: 100,
            rows: 40,
        };

        assert_eq!(
            swap(&mut session, 1, center, Move::Right),
            SwapOutcome::Swapped
        );

        assert_eq!(
            session.worktrees[0].tabs[0].center.pane_ids(),
            vec![2, 1],
            "the panes traded places"
        );
        assert_eq!(
            cached_cmd(&session).map(|cmd| cmd.argv.clone()),
            Some(vec!["vim".to_string()]),
            "a swap must not re-capture live pane state"
        );
    }
}
