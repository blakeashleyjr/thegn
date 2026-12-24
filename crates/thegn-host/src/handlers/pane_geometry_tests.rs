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
