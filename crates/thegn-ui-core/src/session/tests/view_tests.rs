//! Per-client views: following versus independent, zoom memory, and the
//! client-side resolution of ops that must not be relative on the wire.

use crate::center::{CenterTree, Dir, Grow, Move};
use crate::geom::Rect;

use super::*;

/// Two groups; group 1 (active) has two tabs, the second split in two.
fn model() -> SessionModel {
    let mut m = two_groups();
    let (_, p) = add_tab(&mut m, 1);
    split(&mut m, p, Dir::Row);
    m
}

#[test]
fn reconcile_repairs_an_independent_view_after_remote_changes() {
    let mut m = model();
    let mut v = ClientView {
        group: Some(1),
        tab: Some(2),
        pane: Some(3),
        ..ClientView::default()
    };
    reconcile(&m, &mut v);
    assert!(!reconcile(&m, &mut v), "already consistent");
    // The pane it was on closes: fall back to the tab's focused pane.
    ok(&mut m, SessionOp::ClosePane { pane: 3 });
    assert!(reconcile(&m, &mut v));
    assert_eq!((v.group, v.tab, v.pane), (Some(1), Some(2), Some(2)));
    // The tab closes: the group's active tab.
    ok(&mut m, close_tab(2));
    reconcile(&m, &mut v);
    assert_eq!((v.group, v.tab, v.pane), (Some(1), Some(1), Some(1)));
    assert!(
        v.focused.keys().all(|t| m.tab(*t).is_some()),
        "memory of gone tabs is dropped"
    );
    // The group closes: the active group.
    ok(
        &mut m,
        SessionOp::CloseGroup {
            group: 1,
            mode: ReleaseMode::Kill,
        },
    );
    reconcile(&m, &mut v);
    assert_eq!((v.group, v.tab, v.pane), (Some(0), Some(0), Some(0)));
    // An empty model clears the view.
    ok(
        &mut m,
        SessionOp::CloseGroup {
            group: 0,
            mode: ReleaseMode::Kill,
        },
    );
    reconcile(&m, &mut v);
    assert_eq!((v.group, v.tab, v.pane), (None, None, None));
    // An empty view on a live model lands on the active focus.
    let m = model();
    let mut v = ClientView::default();
    reconcile(&m, &mut v);
    assert_eq!(v.pane, Some(focus_of(&m).pane));
}

#[test]
fn a_following_view_tracks_shared_focus() {
    let mut m = model();
    let mut v = ClientView::following();
    reconcile(&m, &mut v);
    assert_eq!(v.pane, Some(focus_of(&m).pane));
    ok(&mut m, SessionOp::ActivateGroup { group: 0 });
    assert!(reconcile(&m, &mut v));
    assert_eq!((v.group, v.tab, v.pane), (Some(0), Some(0), Some(0)));
    assert!(!reconcile(&m, &mut v));
}

#[test]
fn an_independent_view_never_moves_the_shared_pointers() {
    // A phone switching worktrees must not move the desktop TUI.
    let m = model();
    let mut v = ClientView::default();
    reconcile(&m, &mut v);
    let before = m.clone();
    for nav in [
        Navigate::Group(0),
        Navigate::Tab { group: 1, tab: 1 },
        Navigate::CycleTab { forward: true },
        Navigate::KeyboardPane(1),
        Navigate::ClickPane(0),
    ] {
        assert_eq!(v.navigate(&m, nav), None, "{nav:?} sends nothing");
    }
    assert_eq!(m, before);
    assert_eq!((v.group, v.tab, v.pane), (Some(0), Some(0), Some(0)));
    // Unknown targets do nothing at all.
    let snapshot = v.clone();
    assert_eq!(v.navigate(&m, Navigate::Group(99)), None);
    assert_eq!(v.navigate(&m, Navigate::Tab { group: 1, tab: 99 }), None);
    assert_eq!(v.navigate(&m, Navigate::KeyboardPane(99)), None);
    assert_eq!(v, snapshot);
}

#[test]
fn a_following_view_resolves_navigation_to_ops() {
    let m = model();
    let mut v = ClientView::following();
    reconcile(&m, &mut v);
    assert_eq!(
        v.navigate(&m, Navigate::KeyboardPane(1)),
        Some(SessionOp::ActivateStackMember { pane: 1 })
    );
    assert_eq!(
        v.navigate(&m, Navigate::ClickPane(1)),
        Some(SessionOp::FocusPane { pane: 1 })
    );
    assert_eq!(
        v.navigate(&m, Navigate::Group(0)),
        Some(SessionOp::ActivateGroup { group: 0 })
    );
    assert_eq!(
        v.navigate(&m, Navigate::Tab { group: 1, tab: 1 }),
        Some(SessionOp::SelectTab { group: 1, tab: 1 })
    );
    // Cycling is resolved here, into an explicit target: the wire never
    // carries "the next tab of whatever is active".
    assert_eq!(
        v.navigate(&m, Navigate::CycleTab { forward: true }),
        Some(SessionOp::SelectTab { group: 1, tab: 1 }),
        "from the last tab, forward wraps to the first"
    );
    assert_eq!(
        v.navigate(&m, Navigate::CycleTab { forward: false }),
        Some(SessionOp::SelectTab { group: 1, tab: 1 }),
        "two tabs: back is the same other tab"
    );
    // A single-tab group has nothing to cycle to.
    let mut one = ClientView {
        group: Some(0),
        tab: Some(0),
        follow: true,
        ..ClientView::default()
    };
    assert_eq!(one.navigate(&m, Navigate::CycleTab { forward: true }), None);
}

#[test]
fn cycling_tabs_survives_a_hostile_active_tab() {
    // P3: `g.active_tab + 1` / `+ n - 1` overflowed on a snapshot whose
    // `active_tab` was near `usize::MAX`, a debug-build panic.
    let mut m = model();
    m.groups[1].active_tab = usize::MAX;
    for follow in [true, false] {
        let mut v = ClientView {
            group: Some(1),
            follow,
            ..ClientView::default()
        };
        for forward in [true, false] {
            let op = v.navigate(&m, Navigate::CycleTab { forward });
            assert!(op.is_some() || !follow);
        }
    }
    reconcile(&m, &mut ClientView::default());
}

#[test]
fn per_tab_focus_and_zoom_are_remembered_by_the_view() {
    let m = model();
    let mut v = ClientView::default();
    reconcile(&m, &mut v);
    // Group 1, tab 2 (split): look at pane 3, zoom it.
    v.navigate(&m, Navigate::Tab { group: 1, tab: 2 });
    v.navigate(&m, Navigate::ClickPane(2));
    v.set_grow(2, Grow::Maximized);
    // Leave for tab 1 and come back: the pane and the zoom are restored.
    v.navigate(&m, Navigate::Tab { group: 1, tab: 1 });
    assert_eq!(
        (v.tab, v.pane, v.grow_of(1)),
        (Some(1), Some(1), Grow::Tiled)
    );
    v.navigate(&m, Navigate::Tab { group: 1, tab: 2 });
    assert_eq!(
        (v.tab, v.pane, v.grow_of(2)),
        (Some(2), Some(2), Grow::Maximized)
    );
    // Zoom cycles tiled -> maximized -> fullscreen -> tiled, and tiled is not stored.
    v.cycle_grow_of(2);
    assert_eq!(v.grow_of(2), Grow::Fullscreen);
    v.cycle_grow_of(2);
    assert_eq!(v.grow_of(2), Grow::Tiled);
    assert!(v.grow.is_empty());
    assert_eq!(
        (
            cycle_grow(Grow::Tiled),
            cycle_grow(Grow::Maximized),
            cycle_grow(Grow::Fullscreen)
        ),
        (Grow::Maximized, Grow::Fullscreen, Grow::Tiled)
    );
}

#[test]
fn zoom_is_per_client_and_not_in_the_model() {
    // A phone wants one pane fullscreen while a desktop stays tiled.
    let m = model();
    let tab = m.tab(2).unwrap().1;
    let mut phone = ClientView::default();
    phone.set_grow(2, Grow::Fullscreen);
    let desktop = ClientView::following();
    let focused = tab.focused;
    assert!(matches!(
        displayed_tree(tab, phone.grow_of(2), focused),
        CenterTree::Stack { .. }
    ));
    assert_eq!(displayed_tree(tab, desktop.grow_of(2), focused), tab.tree);
    assert!(!serde_json::to_string(&m).unwrap().contains("grow"));
}

#[test]
fn close_focused_is_resolved_against_this_clients_view() {
    // The TUI has pane 3 focused; a GUI looking at pane 2 asks to close "the
    // focused pane". It must close *its* pane, not the TUI's.
    let m = model();
    assert_eq!(focus_of(&m).pane, 3);
    let mut gui = ClientView::default();
    reconcile(&m, &mut gui);
    gui.navigate(&m, Navigate::ClickPane(2));
    assert_eq!(
        gui.close_focused(&m),
        Some(SessionOp::ClosePane { pane: 2 })
    );
    let mut tui = ClientView::following();
    reconcile(&m, &mut tui);
    assert_eq!(
        tui.close_focused(&m),
        Some(SessionOp::ClosePane { pane: 3 })
    );
    // A single-pane tab closes the tab (the host's `close_smart`).
    let mut v = ClientView::default();
    reconcile(&m, &mut v);
    v.navigate(&m, Navigate::Tab { group: 1, tab: 1 });
    assert_eq!(v.close_focused(&m), Some(close_tab(1)));
    assert_eq!(
        ClientView::default().close_focused(&SessionModel::new()),
        None
    );
}

#[test]
fn directional_focus_resolves_over_the_clients_geometry_and_zoom() {
    let mut m = SessionModel::new();
    let (_, tab) = add_tree_group(
        &mut m,
        "g",
        row(vec![leaf(0), split_of(Dir::Col, vec![leaf(1), leaf(2)])]),
        0,
    );
    let t = m.tab(tab).unwrap().1;
    // Tiled: real geometry.
    assert_eq!(
        resolve_neighbor(t, Grow::Tiled, 0, Move::Right, big()),
        Some(1)
    );
    assert_eq!(
        resolve_neighbor(t, Grow::Tiled, 1, Move::Down, big()),
        Some(2)
    );
    assert_eq!(resolve_neighbor(t, Grow::Tiled, 0, Move::Left, big()), None);
    // Grown: a vertical move walks the panes in tree order, off either end.
    assert_eq!(
        resolve_neighbor(t, Grow::Maximized, 0, Move::Down, big()),
        Some(1)
    );
    assert_eq!(
        resolve_neighbor(t, Grow::Maximized, 1, Move::Down, big()),
        Some(2)
    );
    assert_eq!(
        resolve_neighbor(t, Grow::Fullscreen, 2, Move::Up, big()),
        Some(1)
    );
    assert_eq!(
        resolve_neighbor(t, Grow::Maximized, 0, Move::Up, big()),
        None
    );
    // A horizontal move still uses the real layout.
    assert_eq!(
        resolve_neighbor(t, Grow::Maximized, 0, Move::Right, big()),
        Some(1)
    );
    // Swap always uses the real layout, even when grown (pane_geometry.rs:54-58).
    assert_eq!(resolve_swap_neighbor(t, 0, Move::Right, big()), Some(1));
    assert_eq!(resolve_swap_neighbor(t, 0, Move::Left, big()), None);
    // The view resolves it through its own zoom.
    let mut v = ClientView::following();
    reconcile(&m, &mut v);
    assert_eq!(
        v.focus_move(&m, Move::Right, big()),
        Some(SessionOp::ActivateStackMember { pane: 1 })
    );
    assert_eq!(v.focus_move(&m, Move::Left, big()), None);
    assert_eq!(
        ClientView::default().focus_move(&SessionModel::new(), Move::Up, big()),
        None
    );
}

#[test]
fn smart_split_zoom_and_displayed_tree() {
    // A cell is ~2.4x taller than wide: wide panes split right, tall ones down.
    for (cols, rows, want) in [
        (100, 40, Dir::Row),
        (96, 40, Dir::Row),
        (95, 40, Dir::Col),
        (20, 40, Dir::Col),
        (0, 0, Dir::Row),
    ] {
        assert_eq!(smart_split_dir(cols, rows), want, "{cols}x{rows}");
    }
    assert_eq!(
        smart_split_dir(usize::MAX, usize::MAX),
        Dir::Row,
        "saturates rather than overflowing"
    );
    let mut m = SessionModel::new();
    let (_, tab) = add_tree_group(&mut m, "g", row(vec![leaf(0), leaf(1)]), 1);
    let t = m.tab(tab).unwrap().1;
    assert_eq!(
        resolve_smart_split(t, 0, Rect::full(100, 40)),
        Dir::Col,
        "a 50x40 pane is tall"
    );
    assert_eq!(
        resolve_smart_split(t, 99, Rect::full(100, 40)),
        Dir::Row,
        "off screen: Row"
    );
    // Grown, the displayed tree is a stack of every pane with the view's pane open.
    assert_eq!(displayed_tree(t, Grow::Maximized, 1), stack(&[0, 1], 1));
    assert_eq!(displayed_tree(t, Grow::Fullscreen, 77), stack(&[0, 1], 0));
    assert_eq!(displayed_tree(t, Grow::Tiled, 1), t.tree);
}
