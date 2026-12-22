//! The sidebar's parity surfaces, painted: badges, the filter line, the row
//! menu, the dialogs and a drag in progress, as pixel goldens at three sizes,
//! plus the properties that tie them to the hit map.
//!
//! Re-record with `THEGN_GUI_UPDATE_GOLDEN=1 cargo test -p thegn-gui --features
//! thegn-gfx/cpu --test sidebar_parity`, then LOOK at the images
//! (`<repo>/target/gui-shots/`).

mod common;

use common::{Rig, check_png, type_text};
use proptest::prelude::*;
use thegn_gfx::ListId;
use thegn_gui::actions::UiAction;
use thegn_gui::app::{PointerButton, UiEvent};
use thegn_gui::demo;
use thegn_gui::hit::{self, Hit};
use thegn_gui::layout;
use thegn_gui::net::{DaemonFeatures, NetEvent};
use thegn_gui::view::{View, ids};

const SIZES: [(u32, u32, f32); 3] = [(1280, 800, 1.0), (1600, 1000, 2.0), (955, 654, 2.65)];

fn golden(state: &str, build: impl Fn(&mut Rig)) {
    golden_at(state, &SIZES, build);
}

/// [`golden`] at some of the sizes (a drag needs the rows on screen).
fn golden_at(state: &str, sizes: &[(u32, u32, f32)], build: impl Fn(&mut Rig)) {
    for &(w, h, s) in sizes {
        let mut r = Rig::new(w, h, s);
        // Land the dialog's fade-in at once: the harness paints no frames of
        // motion, and an opacity-0 layer is not drawn at all.
        r.app.set_reduced_motion(true);
        build(&mut r);
        r.settle(80);
        let frame = r.cpu();
        check_png("golden", &format!("{state}_{w}x{h}@{s:.2}"), &frame);
    }
}

/// A daemon with the sidebar topic and verbs, and its detail.
fn v1(r: &mut Rig) {
    r.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        views_v1: true,
        observer_readonly: true,
        sidebar_v1: true,
        ..Default::default()
    })));
    r.update(UiEvent::Net(NetEvent::sidebar(demo::sidebar_detail())));
}

/// A daemon with only `worktrees.create` and `folders.assign`.
fn old(r: &mut Rig) {
    r.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        views_v1: true,
        observer_readonly: true,
        sidebar_v1: false,
        ..Default::default()
    })));
}

/// Select the worktree whose path ends in `dir` by stepping to it, as the
/// next-worktree key does (no pointer: the row may be scrolled out at small sizes).
fn go_to(r: &mut Rig, dir: &str) {
    r.act(UiAction::FocusSidebar);
    for _ in 0..12 {
        if r.app.panel_worktree().is_some_and(|p| p.ends_with(dir)) {
            return;
        }
        r.act(UiAction::NextWorktree);
    }
    panic!("no worktree {dir}");
}

fn row(r: &Rig, dir: &str) -> usize {
    let path = demo::worktrees()
        .into_iter()
        .find(|w| w.path.ends_with(dir))
        .expect("demo worktree")
        .path;
    r.app
        .rows
        .iter()
        .position(|x| x.key == thegn_gui::model::RowKey::Worktree(path.clone()))
        .expect("a row")
}

fn center(r: &Rig, dir: &str) -> (f32, f32) {
    let side = r.app.layout().sidebar.expect("sidebar shown");
    let (rects, _) = layout::sidebar_rows(&r.app.rows, side, r.app.scale);
    let g = rects[row(r, dir)];
    (g.x + g.w * 0.4, g.y + g.h / 2.0)
}

fn point(r: &mut Rig, (x, y): (f32, f32)) {
    r.update(UiEvent::PointerMoved { x, y });
}

fn press(r: &mut Rig, button: PointerButton) {
    r.update(UiEvent::Button {
        button,
        pressed: true,
    });
}

macro_rules! state {
    ($test:ident, $name:literal, $build:expr) => {
        #[test]
        fn $test() {
            golden($name, $build);
        }
    };
}

state!(
    rows_with_activity_dots_and_git_review_badges,
    "sidebar_badges",
    |r| {
        v1(r);
        r.act(UiAction::FocusSidebar);
    }
);

state!(
    rows_of_a_daemon_without_the_sidebar_topic_say_so,
    "sidebar_no_detail",
    |r| {
        old(r);
        r.update(UiEvent::Net(NetEvent::Conn(
            thegn_gui::net::ConnState::Connected,
        )));
    }
);

state!(the_filter_line_narrows_the_tree, "sidebar_filter", |r| {
    v1(r);
    r.act(UiAction::FocusSidebar);
    type_text(r, "/");
    type_text(r, "river");
});

state!(the_row_menu_of_a_worktree, "sidebar_menu", |r| {
    v1(r);
    go_to(r, "merry-stream");
    r.act(UiAction::SidebarMenu);
});

state!(
    the_row_menu_shows_missing_verbs_disabled_with_their_reason,
    "sidebar_menu_old",
    |r| {
        old(r);
        go_to(r, "merry-stream");
        r.act(UiAction::SidebarMenu);
    }
);

state!(the_new_worktree_form, "dialog_new_worktree", |r| {
    v1(r);
    r.act(UiAction::NewWorktree);
    type_text(r, "tg/feature-x");
});

state!(
    the_close_confirmation_defaults_to_cancel,
    "dialog_close",
    |r| {
        v1(r);
        go_to(r, "merry-stream");
        r.act(UiAction::CloseWorktree);
    }
);

state!(
    deleting_a_worktrees_files_asks_a_second_time_and_defaults_to_cancel,
    "worktree_delete_confirmation",
    |r| {
        v1(r);
        go_to(r, "merry-stream");
        r.act(UiAction::CloseWorktree);
        // Tab to "Delete files…" (Cancel, Close, Delete files…), then press it.
        for k in [
            thegn_term::input::Key::Tab,
            thegn_term::input::Key::Tab,
            thegn_term::input::Key::Enter,
        ] {
            r.update(UiEvent::Key(thegn_gui::app::KeyInput {
                key: Some(k),
                text: None,
                mods: thegn_term::input::Mods::NONE,
            }));
        }
        assert!(
            r.app
                .dialog
                .as_ref()
                .is_some_and(|d| d.title.contains("Delete")),
            "the second confirmation is up"
        );
    }
);

state!(
    clicking_a_worktree_row_selects_it_and_the_panel_follows,
    "sidebar_worktree_selected",
    |r| {
        v1(r);
        r.act(UiAction::FocusSidebar);
        // The first worktree row that is on screen and is not already shown.
        let side = r.app.layout().sidebar.expect("sidebar shown");
        let list = layout::sidebar_list(side, r.app.scale);
        let (rects, _) = layout::sidebar_rows(&r.app.rows, side, r.app.scale);
        let shown = r.app.panel_worktree();
        let (at, path) = r
            .app
            .rows
            .iter()
            .zip(&rects)
            .find_map(|(row, g)| match &row.kind {
                thegn_gui::model::RowKind::Worktree { path, .. }
                    if Some(path) != shown.as_ref() && g.y + g.h <= list.y + list.h =>
                {
                    Some(((g.x + g.w * 0.4, g.y + g.h / 2.0), path.clone()))
                }
                _ => None,
            })
            .expect("a worktree row on screen that is not already shown");
        point(r, at);
        press(r, PointerButton::Left);
        r.update(UiEvent::Button {
            button: PointerButton::Left,
            pressed: false,
        });
        assert_eq!(
            r.app.panel_worktree().as_deref(),
            Some(path.as_str()),
            "the panel follows the click"
        );
    }
);

state!(the_folder_picker_offers_to_create, "dialog_folder", |r| {
    v1(r);
    go_to(r, "quiet-river");
    r.act(UiAction::MoveWorktreeToFolder);
    type_text(r, "do");
});

state!(a_refused_create_shows_its_reason, "dialog_error", |r| {
    v1(r);
    r.act(UiAction::NewWorktree);
    type_text(r, "main");
    r.update(UiEvent::Key(thegn_gui::app::KeyInput {
        key: Some(thegn_term::input::Key::Enter),
        text: None,
        mods: thegn_term::input::Mods::NONE,
    }));
    r.update(UiEvent::Net(NetEvent::SidebarResult {
        id: 1,
        what: String::new(),
        result: Err("branch main already has a worktree".into()),
    }));
});

/// A drag needs both rows on screen: the two larger sizes.
#[test]
fn a_worktree_dragged_over_another() {
    golden_at("sidebar_drag", &SIZES[..2], |r| {
        v1(r);
        let (from, to) = (center(r, "quiet-river"), center(r, "merry-stream"));
        point(r, from);
        press(r, PointerButton::Left);
        point(r, to);
    });
}

/// What the pointer finds is what the view painted, for the dialog and menu
/// layers too: the live hit map and the throwaway one agree, and the page under
/// an open layer is unreachable.
#[test]
fn the_live_and_throwaway_hit_maps_agree_for_dialogs_and_menus() {
    for (w, h, scale) in [
        (1600, 1000, 1.0),
        (1280, 800, 1.0),
        (955, 654, 2.65),
        (700, 500, 1.0),
    ] {
        for state in 0..4 {
            let mut r = Rig::new(w, h, scale);
            v1(&mut r);
            match state {
                0 => {
                    r.act(UiAction::NewWorktree);
                }
                1 => {
                    go_to(&mut r, "merry-stream");
                    r.act(UiAction::SidebarMenu);
                }
                2 => {
                    go_to(&mut r, "quiet-river");
                    r.act(UiAction::MoveWorktreeToFolder);
                }
                _ => {
                    go_to(&mut r, "merry-stream");
                    r.act(UiAction::CloseWorktree);
                }
            }
            r.frame();
            let live = r.view.hit_map().lock().clone();
            let dry = View::dry_hit_map(&r.app);
            for id in ids::SIDEBAR_OVERLAYS.into_iter().chain(ids::ALL) {
                let ListId::Zone(n) = id else { continue };
                assert_eq!(
                    live.zone(n).map(|z| &z.regions),
                    dry.zone(n).map(|z| &z.regions),
                    "{w}x{h}@{scale} state {state}: zone {id:?}"
                );
            }
            assert_eq!(live.modal(), dry.modal());
            let layer = if state == 1 {
                ids::MENU_ZONE
            } else {
                ids::DIALOG_ZONE
            };
            assert_eq!(live.modal(), Some(layer), "state {state}");
            // The panes, the tab bar and the status bar are unreachable.
            for (x, y) in [
                (w as f32 / 2.0, h as f32 / 2.0),
                (w as f32 * 0.9, 10.0),
                (w as f32 * 0.9, h as f32 - 6.0),
            ] {
                let hit = hit::probe(&r.app, x, y).0;
                assert!(
                    !matches!(
                        hit,
                        Hit::Pane(_) | Hit::Tab(_) | Hit::Status | Hit::SidebarRow(_)
                    ),
                    "state {state}: ({x},{y}) reaches {hit:?}"
                );
            }
        }
    }
}

#[test]
fn a_dialog_and_a_menu_leave_no_zone_behind_when_closed() {
    let mut r = Rig::new(1280, 800, 1.0);
    v1(&mut r);
    r.act(UiAction::NewWorktree);
    r.frame();
    assert!(r.view.hit_map().lock().zone(41).is_some());
    r.update(UiEvent::Key(thegn_gui::app::KeyInput {
        key: Some(thegn_term::input::Key::Escape),
        text: None,
        mods: thegn_term::input::Mods::NONE,
    }));
    r.frame();
    assert!(
        r.view.hit_map().lock().zone(41).is_none() && r.view.hit_map().lock().modal().is_none()
    );
    go_to(&mut r, "merry-stream");
    r.act(UiAction::SidebarMenu);
    r.frame();
    assert!(r.view.hit_map().lock().zone(42).is_some());
    r.update(UiEvent::Key(thegn_gui::app::KeyInput {
        key: Some(thegn_term::input::Key::Escape),
        text: None,
        mods: thegn_term::input::Mods::NONE,
    }));
    r.frame();
    assert!(
        r.view.hit_map().lock().zone(42).is_none() && r.view.hit_map().lock().modal().is_none()
    );
}

#[test]
fn an_unchanged_frame_with_a_dialog_open_builds_nothing() {
    let mut r = Rig::new(1280, 800, 1.0);
    v1(&mut r);
    r.act(UiAction::NewWorktree);
    type_text(&mut r, "tg/x");
    r.settle(20);
    let built = r.view.stats.zones_built;
    r.view
        .full(&r.app, &r.facts, &mut r.text, &mut r.atlas, &mut r.scene);
    assert_eq!(
        r.view.stats.zones_built, built,
        "every zone is memoised on its inputs"
    );
}

proptest! {
    #![proptest_config(common::cfg(24))]

    /// Any window and scale: the sidebar with its detail, a filter, then a
    /// dialog and a menu, never panics and keeps the rows inside the sidebar.
    #[test]
    fn the_sidebar_and_its_overlays_survive_any_window(
        w in 400u32..1700, h in 320u32..1000,
        scale in prop::sample::select(vec![1.0f32, 1.5, 2.0, 2.65]),
        filter in "[a-z]{0,6}",
    ) {
        let mut r = Rig::new(w, h, scale);
        v1(&mut r);
        r.act(UiAction::FocusSidebar);
        r.frame();
        if !filter.is_empty() {
            type_text(&mut r, "/");
            type_text(&mut r, &filter);
            r.frame();
        }
        if let Some(side) = r.app.layout().sidebar {
            let (rects, _) = layout::sidebar_rows(&r.app.rows, side, r.app.scale);
            for g in &rects {
                prop_assert!(g.x >= side.x - 0.5 && g.x + g.w <= side.x + side.w + 0.5);
            }
        }
        r.act(UiAction::NewWorktree);
        r.frame();
        let g = r.app.dialog.as_ref().map(|d| d.geom(r.app.layout().window, r.app.scale));
        if let Some(g) = g {
            let win = r.app.layout().window;
            prop_assert!(g.panel.x >= win.x - 0.5 && g.panel.x + g.panel.w <= win.x + win.w + 0.5);
            prop_assert!(g.panel.y >= win.y - 0.5 && g.panel.y + g.panel.h <= win.y + win.h + 0.5);
        }
        r.update(UiEvent::Key(thegn_gui::app::KeyInput { key: Some(thegn_term::input::Key::Escape), text: None, mods: thegn_term::input::Mods::NONE }));
        r.act(UiAction::SidebarMenu);
        r.frame();
    }
}
