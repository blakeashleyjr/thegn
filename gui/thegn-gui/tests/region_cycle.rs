//! The region cycle with no pane open: sidebar, panel, sidebar. The panel must
//! show where the keyboard is even when it has no rows to put a ring on, and
//! the accessibility tree must name exactly one focused node.

mod common;

use common::Rig;
use common::surface_scenes::{calm, press, press_with};
use thegn_gui::a11y::Tree;
use thegn_gui::actions::UiAction;
use thegn_gui::app::Focus;
use thegn_term::input::{Key, Mods};

fn fresh() -> Rig {
    let mut r = Rig::new(1280, 800, 1.0);
    r.view.set_a11y_names(true);
    calm(&mut r);
    r.settle(80);
    assert!(r.app.tabs.is_empty(), "a fresh page has no pane");
    r.act(UiAction::FocusSidebar);
    r.settle(80);
    r
}

fn focused_names(r: &mut Rig) -> Vec<String> {
    r.settle(80);
    r.frame();
    let map = r.view.hit_map().lock().clone();
    let tree = Tree::from_app(&r.app, &map);
    tree.nodes()
        .filter(|n| n.states.focused)
        .map(|n| n.name.clone())
        .collect()
}

/// The ring around the whole panel, drawn while it holds the keyboard and has
/// no row to put it on.
fn panel_edge_accent(r: &Rig) -> bool {
    let panel = r.app.layout().panel.expect("panel shown");
    let ring = r.view.tokens().roles.focus_ring;
    r.scene.lists().any(|(_, l)| {
        l.quads()
            .iter()
            .any(|q| q.border == ring && q.rect[2] > panel.w * 0.9 && q.rect[3] > panel.h * 0.9)
    })
}

fn assert_panel_focused(r: &mut Rig, how: &str) {
    assert_eq!(
        r.app.focus,
        Focus::Panel,
        "{how}: the panel has the keyboard"
    );
    let names = focused_names(r);
    assert_eq!(
        names.len(),
        1,
        "{how}: exactly one focused node, got {names:?}"
    );
    assert!(
        r.app.panel_focus_hit().is_some() || panel_edge_accent(r),
        "{how}: a visible focus indicator on the panel (a ring on its row, or its accent edge)"
    );
}

fn assert_sidebar_focused(r: &mut Rig, how: &str) {
    assert_eq!(r.app.focus, Focus::Sidebar, "{how}: back on the sidebar");
    let names = focused_names(r);
    assert_eq!(
        names.len(),
        1,
        "{how}: exactly one focused node, got {names:?}"
    );
    assert!(
        !panel_edge_accent(r),
        "{how}: the panel no longer shows focus"
    );
}

#[test]
fn the_cycle_action_goes_sidebar_panel_sidebar() {
    let mut r = fresh();
    r.act(UiAction::FocusNextRegion);
    assert_panel_focused(&mut r, "gui-focus-next-region");
    r.act(UiAction::FocusNextRegion);
    assert_sidebar_focused(&mut r, "gui-focus-next-region again");
    r.act(UiAction::FocusPrevRegion);
    assert_panel_focused(&mut r, "gui-focus-prev-region");
}

#[test]
fn f6_cycles_the_same_way() {
    let mut r = fresh();
    press(&mut r, Key::F(6));
    assert_panel_focused(&mut r, "F6");
    press(&mut r, Key::F(6));
    assert_sidebar_focused(&mut r, "F6 twice");
    press_with(&mut r, Key::F(6), Mods::SHIFT);
    assert_panel_focused(&mut r, "Shift+F6");
}

#[test]
fn tab_from_the_sidebar_reaches_the_panel_and_tab_again_returns() {
    let mut r = fresh();
    press(&mut r, Key::Tab);
    assert_panel_focused(&mut r, "Tab from the sidebar");
    press(&mut r, Key::Tab);
    assert_sidebar_focused(&mut r, "Tab from the panel");
}

#[test]
fn an_empty_panel_still_shows_the_keyboard() {
    let mut r = fresh();
    r.act(UiAction::FocusNextRegion);
    r.settle(80);
    assert!(
        r.app.panel_focus_hit().is_none(),
        "the demo panel has no rows before its data arrives"
    );
    assert!(
        panel_edge_accent(&r),
        "the whole panel wears the focus ring"
    );
}
