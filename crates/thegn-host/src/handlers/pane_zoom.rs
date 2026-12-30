//! Pane zoom controls: the two "grow the focused pane" levels driven by
//! `Ctrl+Alt+z`, extracted from the pinned `run.rs` god-file.
//!
//! One key cycles three center states ([`Grow`]):
//!   1. **Tiled** — the normal split layout.
//!   2. **Maximized** — the focused pane fills the whole center region while all
//!      chrome (sidebar, panel, strip, bars) stays. Follows focus (tmux
//!      `prefix z`).
//!   3. **Fullscreen** — the focused pane takes the whole window; the
//!      sidebar/panel/strip are suppressed and only the (configurable) top/bottom
//!      bars remain.
//!
//! In both grown levels the tab renders as a zellij-style stack: the focused
//! pane expanded, every sibling collapsed to a one-row title bar (PTYs live on).
//!
//! The level is **per tab** (`Tab::grow`), so leaving a zoomed worktree and
//! coming back restores the zoom and the pane you left. The loop keeps only the
//! older sidebar/panel zone-zoom in its `zoom: Option<Zone>` local;
//! `effective_zoom` folds the two into the zone `compute_chrome` grows.

use crate::center::{CenterTree, Grow, PaneId};
use crate::compositor::Rect;
use crate::focus::{FocusState, Zone};
use crate::layout;

/// Compute the chrome cross for the current window + zoom state. A `Center`
/// zoom (level-3 fullscreen) suppresses the sidebar/panel/strip and keeps the
/// top/bottom bars per `want_masthead`/`want_statusbar`; a `Sidebar`/`Panel`
/// zoom widens that one zone; otherwise the normal layout is computed. Level-2
/// maximize needs no branch here — its chrome is the normal tiled grid; only the
/// center tree changes (see `grown_tree`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_chrome(
    cols: usize,
    rows: usize,
    want_sidebar: bool,
    want_panel: bool,
    panel_forced: bool,
    // The narrow-screen sidebar overlay is open (`SidebarState::overlay`).
    sidebar_forced: bool,
    panel_width: layout::PanelWidth,
    sidebar_cols: usize,
    zoom: Option<Zone>,
    supervisor: &crate::pins::PinSupervisor,
    // Bottom drawer reservation: `drawer_rows` (> 0) carves a slice off the band
    // bottom; `drawer_full_width` spans the whole width vs. the center column.
    // Zoom suppresses the drawer along with the rest of the chrome.
    drawer_rows: usize,
    drawer_full_width: bool,
    // Which bars survive a full-window (`Center`) zoom — the `[ui]`
    // `fullscreen_keep_masthead` / `fullscreen_keep_statusbar` flags.
    want_masthead: bool,
    want_statusbar: bool,
) -> layout::ChromeLayout {
    let strip = supervisor.strip_visible() && supervisor.has_strip_panes();
    match zoom {
        // Center zoom: full-width center (chrome columns suppressed); the
        // focused pane alone renders into it (see the render block). The
        // top/bottom bars stay per config, letting the center reclaim their
        // row(s) when dropped.
        Some(Zone::Center) => layout::compute_full_bars(
            cols,
            rows,
            false,
            false,
            false,
            false,
            layout::PanelWidth::Normal,
            sidebar_cols,
            false,
            0.0,
            0,
            false,
            want_masthead,
            want_statusbar,
        ),
        // Sidebar / panel zoom: the zone takes (nearly) the whole width; a
        // 1-col center keeps the pane math alive.
        Some(Zone::Sidebar) => {
            let mut l = layout::compute_full_bars(
                cols,
                rows,
                true,
                false,
                false,
                sidebar_forced,
                layout::PanelWidth::Normal,
                sidebar_cols,
                false,
                0.0,
                0,
                false,
                true,
                true,
            );
            let w = cols.saturating_sub(2).max(1);
            if let Some(sb) = l.sidebar.as_mut() {
                sb.cols = w;
            }
            l.sep_left = Some(w);
            for r in [&mut l.center_tabs, &mut l.center] {
                r.x = (w + 1).min(cols.saturating_sub(1));
                r.cols = 1;
            }
            l.strip = None;
            l
        }
        Some(Zone::Panel) => {
            let mut l = layout::compute_full(
                cols,
                rows,
                false,
                true,
                true,
                layout::PanelWidth::Full,
                sidebar_cols,
                false,
                0.0,
                0,
                false,
            );
            // `w` is floored at 1, so on a zero-width window `cols - w` would
            // underflow; saturate like the sidebar arm does.
            let w = cols.saturating_sub(2).max(1);
            let x = cols.saturating_sub(w);
            if let Some(pn) = l.panel.as_mut() {
                pn.x = x;
                pn.cols = w;
            }
            l.sep_right = Some(x.saturating_sub(1));
            for r in [&mut l.center_tabs, &mut l.center] {
                r.x = 0;
                r.cols = 1;
            }
            l.strip = None;
            l
        }
        // The bars are single rows, and the drawer / corner overlay are never
        // zoom targets — zooming them makes no sense; fall back to the normal
        // layout (zoom is never set to these zones; this arm is for exhaustiveness).
        Some(Zone::Masthead)
        | Some(Zone::Statusbar)
        | Some(Zone::Drawer)
        | Some(Zone::Corner)
        | None => layout::compute_full_bars(
            cols,
            rows,
            want_sidebar,
            want_panel,
            panel_forced,
            sidebar_forced,
            panel_width,
            sidebar_cols,
            strip,
            supervisor.strip_ratio(),
            drawer_rows,
            drawer_full_width,
            true,
            true,
        ),
    }
}

/// `Ctrl+Alt+z`. On the center zone, cycle the active tab's `grow` through
/// tiled → maximize → fullscreen → tiled. On the sidebar/panel, the older
/// two-state zone-zoom toggle (the tab's level is left alone — it is remembered
/// for when focus returns). On a single-row bar there is nothing to grow — leave
/// the state untouched. Returns the status line to show (empty clears it). The
/// caller recomputes the chrome and relayouts.
pub(crate) fn cycle_or_zoom(
    zoom: &mut Option<Zone>,
    grow: &mut Grow,
    focus: &FocusState,
) -> String {
    if focus.bar() {
        return String::new();
    }
    if focus.zone == Zone::Center {
        // A grown center and a zone zoom are mutually exclusive.
        *zoom = None;
        match *grow {
            Grow::Tiled => {
                *grow = Grow::Maximized;
                "Maximized — Ctrl+Alt+z for fullscreen, again to restore".into()
            }
            Grow::Maximized => {
                *grow = Grow::Fullscreen;
                "Fullscreen — Ctrl+Alt+z to restore".into()
            }
            Grow::Fullscreen => {
                *grow = Grow::Tiled;
                String::new()
            }
        }
    } else if zoom.is_none() {
        *zoom = Some(focus.zone);
        "Zoomed — Ctrl+Alt+z to restore".into()
    } else {
        *zoom = None;
        String::new()
    }
}

/// The zone `compute_chrome` should grow: `Center` while the active tab is
/// fullscreen **and** the center owns focus, otherwise the sidebar/panel zone
/// zoom (if any). Non-destructive by design — a fullscreen tab whose focus has
/// moved to chrome simply shows that chrome (still stacked, i.e. maximized)
/// and goes fullscreen again when focus comes back. The loop recomputes the
/// chrome whenever this value changes, which covers every tab/worktree/workspace
/// switch path at once.
pub(crate) fn effective_zoom(
    zone_zoom: Option<Zone>,
    grow: Grow,
    focus_zone: Zone,
) -> Option<Zone> {
    if grow == Grow::Fullscreen && focus_zone == Zone::Center {
        Some(Zone::Center)
    } else {
        zone_zoom
    }
}

/// The active tab's zoom level (tiled when there is no tab).
pub(crate) fn active_grow(session: &crate::session::Session) -> Grow {
    session.active_tab().map(|t| t.grow).unwrap_or_default()
}

/// Apply the center/zone zoom action to the active tab, including the no-tab
/// fallback used before a session has materialized its first tab.
pub(crate) fn toggle_active_tab(
    zoom: &mut Option<Zone>,
    session: &mut crate::session::Session,
    focus: &FocusState,
) -> String {
    let mut no_tab = Grow::Tiled;
    let grow = match session.active_tab_mut() {
        Some(tab) => &mut tab.grow,
        None => &mut no_tab,
    };
    cycle_or_zoom(zoom, grow, focus)
}

/// The center tree to lay out and render. A grown tab (maximized or
/// fullscreen) becomes a stack of all its panes with the focused one expanded
/// and the rest collapsed to title bars; a tiled tab is its real split tree.
/// Recomputed on every relayout, so a focus move while grown re-expands the
/// newly focused pane (tmux-style follow-focus).
pub(crate) fn grown_tree(grow: Grow, focused: PaneId, tab_tree: &CenterTree) -> CenterTree {
    if grow == Grow::Tiled {
        return tab_tree.clone();
    }
    let panes = tab_tree.pane_ids();
    let active = panes.iter().position(|p| *p == focused).unwrap_or(0);
    CenterTree::Stack { panes, active }
}

/// `grown_tree` for the session's active tab — the one tree the relayout,
/// the renderer and mouse hit-testing all share, so what you click is what is
/// drawn.
pub(crate) fn displayed_tree(session: &crate::session::Session) -> CenterTree {
    session
        .active_tab()
        .map(|t| grown_tree(t.grow, t.focused_pane, &t.center))
        .unwrap_or(CenterTree::Leaf(0))
}

/// The pane geometry directional focus routes over. It is the tab's real split
/// layout at every zoom level, so a move from a maximized or fullscreen pane
/// lands on exactly the pane a tiled move would (right is the pane to the right,
/// down the pane below), and the grown view then follows focus to it. Collapsed
/// stack members join at their title-bar rects so a move can reach them.
pub(crate) fn nav_layout(tab: Option<&crate::session::Tab>, center: Rect) -> Vec<(PaneId, Rect)> {
    let Some(t) = tab else {
        return Vec::new();
    };
    let mut layout = t.center.layout(center);
    layout.extend(t.center.stack_bars(center));
    layout
}

/// Focus a pane selected by a stack-bar click or directional keyboard routing.
/// A zoom-derived stack follows focus by itself; a stack in the tab's real tree
/// also needs its `active` index moved, or restoring tiled would display a
/// different pane from the one receiving keyboard input.
pub(crate) fn activate_stack_member(
    session: &mut crate::session_handle::LocalSession,
    focus: &mut FocusState,
    pane: PaneId,
) {
    if !crate::session_handle::SessionHandle::activate_stack_member(session, pane) {
        tracing::debug!(pane, "session model rejected focus for a missing pane");
    }
    focus.zone = Zone::Center;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::center::{Branch, Dir};
    use termwiz::input::{KeyCode, Modifiers};

    fn focus(zone: Zone) -> FocusState {
        FocusState {
            zone,
            locked: false,
        }
    }

    /// 1 | (2 / 3): a row split whose right column is split vertically.
    fn three_panes() -> CenterTree {
        let mut t = CenterTree::single(1);
        t.split(1, Dir::Row, 2);
        t.split(2, Dir::Col, 3);
        t
    }

    fn center_rect() -> Rect {
        Rect {
            x: 0,
            y: 0,
            cols: 100,
            rows: 40,
        }
    }

    /// A zero-width window (a pty whose winsize was never set reports 0x0) must
    /// not panic any zoom arm. The panel arm subtracted the 1-column floor from
    /// `cols` unchecked and overflowed.
    #[test]
    fn zone_zoom_chrome_survives_a_zero_width_window() {
        let supervisor = crate::pins::PinSupervisor::new(true, 0.2);
        for zoom in [
            None,
            Some(Zone::Center),
            Some(Zone::Sidebar),
            Some(Zone::Panel),
        ] {
            for cols in [0, 1, 2] {
                let l = compute_chrome(
                    cols,
                    0,
                    true,
                    true,
                    false,
                    false,
                    layout::PanelWidth::Normal,
                    20,
                    zoom,
                    &supervisor,
                    0,
                    false,
                    true,
                    true,
                );
                if let Some(pn) = l.panel {
                    assert!(pn.x + pn.cols <= cols.max(1), "{zoom:?} at {cols} cols");
                }
            }
        }
    }

    #[test]
    fn center_cycles_tiled_maximize_fullscreen_tiled() {
        let mut zoom = None;
        let mut grow = Grow::Tiled;
        let f = focus(Zone::Center);

        // tiled → maximize
        let s = cycle_or_zoom(&mut zoom, &mut grow, &f);
        assert!(grow == Grow::Maximized && zoom.is_none());
        assert!(s.contains("Maximized"));

        // maximize → fullscreen
        let s = cycle_or_zoom(&mut zoom, &mut grow, &f);
        assert!(grow == Grow::Fullscreen && zoom.is_none());
        assert!(s.contains("Fullscreen"));

        // fullscreen → tiled
        let s = cycle_or_zoom(&mut zoom, &mut grow, &f);
        assert!(grow == Grow::Tiled && zoom.is_none());
        assert!(s.is_empty());
    }

    #[test]
    fn sidebar_panel_do_a_two_state_zone_zoom_and_keep_the_tab_level() {
        // The tab's remembered level survives a side-zone zoom.
        let mut zoom = None;
        let mut grow = Grow::Maximized;
        let f = focus(Zone::Sidebar);
        let s = cycle_or_zoom(&mut zoom, &mut grow, &f);
        assert!(grow == Grow::Maximized && zoom == Some(Zone::Sidebar));
        assert!(s.contains("Zoomed"));
        // Toggle off.
        let s = cycle_or_zoom(&mut zoom, &mut grow, &f);
        assert!(zoom.is_none() && s.is_empty());

        // Panel behaves the same.
        let f = focus(Zone::Panel);
        cycle_or_zoom(&mut zoom, &mut grow, &f);
        assert_eq!(zoom, Some(Zone::Panel));
        // Growing the center clears a lingering zone zoom.
        cycle_or_zoom(&mut zoom, &mut grow, &focus(Zone::Center));
        assert_eq!(zoom, None);
    }

    #[test]
    fn bars_are_not_growable_and_leave_state_untouched() {
        let mut zoom = Some(Zone::Sidebar);
        let mut grow = Grow::Fullscreen;
        for z in [Zone::Masthead, Zone::Statusbar] {
            let s = cycle_or_zoom(&mut zoom, &mut grow, &focus(z));
            assert_eq!(zoom, Some(Zone::Sidebar), "bar zoom is a no-op");
            assert_eq!(grow, Grow::Fullscreen);
            assert!(s.is_empty());
        }
    }

    #[test]
    fn effective_zoom_is_fullscreen_only_while_the_center_owns_focus() {
        use Zone::{Center, Panel, Sidebar};
        // A fullscreen tab with a focused center suppresses the chrome.
        assert_eq!(effective_zoom(None, Grow::Fullscreen, Center), Some(Center));
        // Focus elsewhere → the chrome comes back (non-destructively).
        assert_eq!(effective_zoom(None, Grow::Fullscreen, Sidebar), None);
        // Maximize never grows the chrome; tiled neither.
        assert_eq!(effective_zoom(None, Grow::Maximized, Center), None);
        assert_eq!(effective_zoom(None, Grow::Tiled, Center), None);
        // A side-zone zoom passes through.
        assert_eq!(effective_zoom(Some(Panel), Grow::Tiled, Panel), Some(Panel));
        assert_eq!(
            effective_zoom(Some(Sidebar), Grow::Fullscreen, Sidebar),
            Some(Sidebar)
        );
    }

    #[test]
    fn grown_tree_stacks_every_pane_with_the_focused_one_expanded() {
        let split = three_panes();
        for grow in [Grow::Maximized, Grow::Fullscreen] {
            assert_eq!(
                grown_tree(grow, 2, &split),
                CenterTree::Stack {
                    panes: vec![1, 2, 3],
                    active: 1
                }
            );
        }
        // The focused pane is the one laid out; the others are bars.
        let t = grown_tree(Grow::Maximized, 3, &split);
        assert_eq!(t.layout(center_rect())[0].0, 3);
        assert_eq!(t.stack_bars(center_rect()).len(), 2);
        // A stale focus id expands the first pane rather than nothing.
        assert_eq!(
            grown_tree(Grow::Maximized, 99, &split),
            CenterTree::Stack {
                panes: vec![1, 2, 3],
                active: 0
            }
        );
        // Tiled → the tab's real tree.
        assert_eq!(grown_tree(Grow::Tiled, 2, &split), split);
    }

    #[test]
    fn pane_zoom_toggle_frame() {
        let split = three_panes();
        let mut tab = crate::session::Tab::new("zoom-test");
        tab.center = split.clone();
        tab.focused_pane = 2;
        let mut session = crate::session::Session {
            id: "/tmp/app".into(),
            worktrees: vec![crate::session::WorktreeGroup::new(
                "app/home",
                crate::session::GroupKind::Home,
                "/tmp/app",
            )],
            active: 0,
        };
        session.active_group_mut().unwrap().tabs[0] = tab;
        let mut keymap = crate::keymap::default_keymap();
        keymap
            .insert(
                crate::keymap::Mode::Normal,
                "Ctrl Alt z",
                crate::keymap::Action::ToggleZoom,
            )
            .unwrap();
        let dispatch = keymap.dispatch(
            crate::keymap::Mode::Normal,
            crate::sequence::Key::modified(KeyCode::Char('z'), Modifiers::CTRL | Modifiers::ALT),
        );
        assert_eq!(
            dispatch,
            crate::sequence::MatchResult::Matched(crate::keymap::Action::ToggleZoom)
        );
        let mut zoom = None;
        let status = toggle_active_tab(&mut zoom, &mut session, &focus(Zone::Center));
        assert!(status.contains("Maximized"));
        let rendered_tree = displayed_tree(&session);
        assert!(matches!(
            &rendered_tree,
            CenterTree::Stack { active: 1, .. }
        ));
        let expanded = rendered_tree.layout(center_rect());
        assert_eq!(expanded.len(), 1, "the focused pane fills the grown frame");
        assert_eq!(expanded[0].0, 2);
        assert_ne!(expanded[0].1, split.layout(center_rect())[1].1);

        toggle_active_tab(&mut zoom, &mut session, &focus(Zone::Center));
        toggle_active_tab(&mut zoom, &mut session, &focus(Zone::Center));
        let restored = displayed_tree(&session).layout(center_rect());
        assert_eq!(
            restored,
            split.layout(center_rect()),
            "cycling back restores the tiled split"
        );
    }

    #[test]
    fn grown_hit_geometry_is_the_drawn_geometry() {
        // The mouse regression: while grown, the focused pane's framed rect is
        // the whole center minus the bars — NOT its tiled split rect.
        let split = three_panes();
        let tiled = split.layout_framed(center_rect());
        let grown = grown_tree(Grow::Maximized, 1, &split).layout_framed(center_rect());
        assert_eq!(grown.len(), 1, "hidden panes are not hit targets");
        let (id, frame, _) = grown[0];
        assert_eq!(id, 1);
        assert_eq!(frame.cols, 100, "expanded across the whole center");
        assert_eq!(frame.rows, 40 - 2, "two collapsed bars below it");
        let tiled_1 = tiled.iter().find(|(p, _, _)| *p == 1).unwrap().1;
        assert_ne!(frame, tiled_1);
    }

    #[test]
    fn grown_navigation_matches_tiled_navigation() {
        // Regression: while maximized/fullscreen, ↑/↓ walked the stack order
        // (1 → 2 → 3) instead of the tiled geometry, so a move from a grown
        // pane landed somewhere a tiled move never would.
        use crate::center::{Move, neighbor};
        let mut tab = crate::session::Tab::new("1");
        tab.center = three_panes(); // 1 | (2 / 3)
        let tiled = nav_layout(Some(&tab), center_rect());
        for grow in [Grow::Maximized, Grow::Fullscreen] {
            tab.grow = grow;
            let grown = nav_layout(Some(&tab), center_rect());
            assert_eq!(grown, tiled, "{grow:?} routes over the tiled layout");
            for from in [1, 2, 3] {
                for dir in [Move::Left, Move::Right, Move::Up, Move::Down] {
                    assert_eq!(
                        neighbor(&grown, from, dir),
                        neighbor(&tiled, from, dir),
                        "{grow:?}: {dir:?} from {from}"
                    );
                }
            }
            // Concretely: right from 1 is the top-right pane, down from 2 is
            // the pane below it, and nothing sits above 2.
            assert_eq!(neighbor(&grown, 1, Move::Right), Some(2));
            assert_eq!(neighbor(&grown, 2, Move::Down), Some(3));
            assert_eq!(neighbor(&grown, 3, Move::Left), Some(1));
            assert_eq!(neighbor(&grown, 2, Move::Up), None);
        }
        assert!(nav_layout(None, center_rect()).is_empty());
    }

    #[test]
    fn keyboard_navigation_uses_tiled_chrome_geometry() {
        use crate::center::{Branch, Move};
        use crate::focus::{FocusMove, NavMove, RouteCtx, resolve_nav, route};

        // At 80×60, the tiled center is 47×56 beside a 32-column sidebar,
        // while fullscreen uses an 80×56 center. The one-cell width difference
        // changes the nearest pane below pane 1 in this equal-weight layout.
        let tiled_chrome = crate::layout::compute_full(
            80,
            60,
            true,
            false,
            false,
            crate::layout::PanelWidth::Normal,
            32,
            false,
            0.0,
            0,
            false,
        );
        let fullscreen_chrome = crate::layout::compute_full_bars(
            80,
            60,
            false,
            false,
            false,
            false,
            crate::layout::PanelWidth::Normal,
            32,
            false,
            0.0,
            0,
            false,
            true,
            true,
        );
        assert_eq!(
            (tiled_chrome.center.cols, tiled_chrome.center.rows),
            (47, 56)
        );
        assert_eq!(
            (fullscreen_chrome.center.cols, fullscreen_chrome.center.rows),
            (80, 56)
        );

        let mut tab = crate::session::Tab::new("1");
        tab.center = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Split {
                        dir: Dir::Col,
                        children: vec![
                            Branch {
                                weight: 1.0,
                                child: CenterTree::Leaf(1),
                            },
                            Branch {
                                weight: 1.0,
                                child: CenterTree::Leaf(2),
                            },
                        ],
                    },
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(3),
                },
            ],
        };

        let tiled_layout = nav_layout(Some(&tab), tiled_chrome.center);
        let fullscreen_layout = nav_layout(Some(&tab), fullscreen_chrome.center);
        assert_eq!(
            crate::center::neighbor(&tiled_layout, 1, Move::Down),
            Some(3)
        );
        assert_eq!(
            crate::center::neighbor(&fullscreen_layout, 1, Move::Down),
            Some(2)
        );

        // Alt+Down resolves through `resolve_nav`; Ctrl+Down enters `route`
        // directly. Both must receive the tiled geometry while fullscreen.
        tab.grow = Grow::Fullscreen;
        let geometry = nav_layout(Some(&tab), tiled_chrome.center);
        assert_eq!(
            resolve_nav(true, Move::Down, &geometry, 1),
            NavMove::Focus(Move::Down)
        );
        let routed = route(
            Zone::Center,
            Move::Down,
            &RouteCtx {
                sidebar_visible: true,
                panel_visible: false,
                drawer_visible: false,
                layout: &geometry,
                focused_pane: 1,
            },
        );
        assert_eq!(routed, FocusMove::CenterPane(3));
    }

    #[test]
    fn nav_layout_reaches_collapsed_members_of_a_real_stack() {
        use crate::center::{Move, neighbor};
        let mut tab = crate::session::Tab::new("1");
        tab.center = CenterTree::Stack {
            panes: vec![1, 2, 3],
            active: 1,
        };
        for grow in [Grow::Tiled, Grow::Maximized, Grow::Fullscreen] {
            tab.grow = grow;
            let l = nav_layout(Some(&tab), center_rect());
            assert_eq!(neighbor(&l, 2, Move::Up), Some(1), "{grow:?}");
            assert_eq!(neighbor(&l, 2, Move::Down), Some(3), "{grow:?}");
        }
    }

    #[test]
    fn activating_a_stack_bar_focuses_that_pane() {
        let mut session =
            crate::session_handle::LocalSession::new(crate::session::Session::default());
        let mut g =
            crate::session::WorktreeGroup::new("main", crate::session::GroupKind::Home, "/tmp/x");
        let tab = &mut g.tabs[0];
        tab.center = three_panes();
        tab.focused_pane = 1;
        tab.grow = Grow::Fullscreen;
        session.worktrees.push(g);
        let mut f = focus(Zone::Sidebar);
        activate_stack_member(&mut session, &mut f, 3);
        assert_eq!(f.zone, Zone::Center);
        let t = session.active_tab().unwrap();
        assert_eq!(t.focused_pane, 3);
        assert_eq!(t.focus_history.last().copied(), Some(3), "recorded");
        assert_eq!(t.grow, Grow::Fullscreen, "the zoom level is kept");
        assert_eq!(displayed_tree(&session).layout(center_rect())[0].0, 3);
    }

    #[test]
    fn keyboard_stack_focus_remains_visible_when_restoring_tiled() {
        use crate::center::Move;
        use crate::focus::{FocusMove, NavMove, RouteCtx, resolve_nav, route};
        for initial in [Grow::Maximized, Grow::Fullscreen] {
            for alt_navigation in [false, true] {
                for arrangement in 0..3 {
                    let mut group = crate::session::WorktreeGroup::terminal("stack");
                    let original = CenterTree::Stack {
                        panes: vec![1, 2],
                        active: 0,
                    };
                    group.tabs[0].center = match arrangement {
                        0 => original,
                        1 => CenterTree::Split {
                            dir: Dir::Row,
                            children: vec![
                                Branch {
                                    weight: 1.0,
                                    child: original,
                                },
                                Branch {
                                    weight: 1.0,
                                    child: CenterTree::Leaf(3),
                                },
                            ],
                        },
                        _ => three_panes(),
                    };
                    group.tabs[0].focused_pane = 1;
                    group.tabs[0].grow = initial;
                    let mut session =
                        crate::session_handle::LocalSession::new(crate::session::Session {
                            worktrees: vec![group],
                            ..Default::default()
                        });
                    let mut f = focus(Zone::Center);
                    let geometry = nav_layout(session.active_tab(), center_rect());
                    // Alt first resolves to the directional focus action; Ctrl
                    // enters that action directly. Both then share route and
                    // the same mutation seam used by run.rs.
                    if alt_navigation {
                        assert_eq!(
                            resolve_nav(true, Move::Down, &geometry, 1),
                            NavMove::Focus(Move::Down),
                        );
                    }
                    let resolved = route(
                        f.zone,
                        Move::Down,
                        &RouteCtx {
                            sidebar_visible: true,
                            panel_visible: true,
                            drawer_visible: false,
                            layout: &geometry,
                            focused_pane: 1,
                        },
                    );
                    // A stack's member below is 2; in 1 | (2 / 3) the tiled
                    // geometry puts 3 below the full-height pane 1.
                    let below = if arrangement == 2 { 3 } else { 2 };
                    assert_eq!(resolved, FocusMove::CenterPane(below));
                    let FocusMove::CenterPane(id) = resolved else {
                        unreachable!()
                    };
                    activate_stack_member(&mut session, &mut f, id);
                    assert_eq!(displayed_tree(&session).layout(center_rect())[0].0, below);
                    let mut zone_zoom = None;
                    while active_grow(&session) != Grow::Tiled {
                        cycle_or_zoom(
                            &mut zone_zoom,
                            &mut session.active_tab_mut().unwrap().grow,
                            &f,
                        );
                    }
                    let tab = session.active_tab().unwrap();
                    assert_eq!(tab.focused_pane, below);
                    assert!(
                        tab.center
                            .layout(center_rect())
                            .iter()
                            .any(|(id, _)| *id == tab.focused_pane)
                    );
                    if arrangement != 2 {
                        assert!(
                            !tab.center
                                .layout(center_rect())
                                .iter()
                                .any(|(id, _)| *id == 1)
                        );
                    }
                    assert_eq!(f.zone, Zone::Center);
                }
            }
        }
    }
}
