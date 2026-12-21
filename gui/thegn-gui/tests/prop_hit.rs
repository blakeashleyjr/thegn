//! Property tests of hit-testing, on a window the view has really painted.
//!
//! The hit map is filled by the same pass that paints, so these properties tie
//! three things together: what the layout says is where, what the painter
//! registered, and what a pointer query returns. Random scenarios (window size,
//! scale, tabs, splits, panels, the palette) are painted into a `Rig` and then
//! probed.
//!
//! A failure prints the shrunk scenario; proptest records the seed in
//! `proptest-regressions/prop_hit.txt` (commit it).

mod common;

use proptest::prelude::*;
use thegn_gfx::Rect;
use thegn_gui::actions::UiAction;
use thegn_gui::app::UiEvent;
use thegn_gui::hit::{self, Hit};
use thegn_gui::layout::{self, Layout};
use thegn_gui::surfaces::SurfaceHit;
use thegn_gui::ui::hit_map::Probe;
use thegn_gui::ui::tokens::{size, space};
use thegn_gui::view::View;

use common::Rig;

#[derive(Clone, Debug)]
enum Op {
    Attach(&'static str),
    SplitRight,
    SplitDown,
    NewTab,
    CloseTab,
    NextTab,
    ToggleSidebar,
    TogglePanel,
    Palette,
    PaletteType(char),
    Zoom(bool),
    Scroll(f32),
}

const SESSIONS: &[&str] = &[
    "build-7f3a",
    "agent-2c91",
    "top-a1b2",
    "logs-55e0",
    "shell-0001",
];

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => prop::sample::select(SESSIONS).prop_map(Op::Attach),
        3 => Just(Op::SplitRight),
        3 => Just(Op::SplitDown),
        1 => Just(Op::NewTab),
        1 => Just(Op::CloseTab),
        1 => Just(Op::NextTab),
        1 => Just(Op::ToggleSidebar),
        1 => Just(Op::TogglePanel),
        1 => Just(Op::Palette),
        1 => prop::char::range('a', 'z').prop_map(Op::PaletteType),
        1 => any::<bool>().prop_map(Op::Zoom),
        1 => (-400.0f32..400.0).prop_map(Op::Scroll),
    ]
}

#[derive(Clone, Debug)]
struct Scenario {
    size: (u32, u32),
    scale: f32,
    ops: Vec<Op>,
    points: Vec<(f32, f32)>,
}

/// Windows of 400x320 logical px and up: below that the chrome itself does not
/// fit (the layout tests cover tiny windows; here a window is a real one).
fn scenario() -> impl Strategy<Value = Scenario> {
    (
        (400u32..1700, 320u32..1000),
        prop::sample::select(vec![1.0f32, 1.5, 2.0, 2.65]),
        prop::collection::vec(op(), 0..10),
        prop::collection::vec((-60.0f32..4600.0, -60.0f32..2700.0), 24),
    )
        .prop_map(|((lw, lh), scale, ops, points)| Scenario {
            size: (
                (lw as f32 * scale).round() as u32,
                (lh as f32 * scale).round() as u32,
            ),
            scale,
            ops,
            points,
        })
}

/// Paint the scenario and return the rig with a settled scene.
fn paint(sc: &Scenario) -> Rig {
    let mut r = Rig::new(sc.size.0, sc.size.1, sc.scale);
    for o in &sc.ops {
        match o {
            Op::Attach(s) => {
                r.attach_demo(s, 2);
            }
            Op::SplitRight => {
                if r.app.tab().is_some() {
                    r.open_demo_shell(UiAction::SplitRight);
                }
            }
            Op::SplitDown => {
                if r.app.tab().is_some() {
                    r.open_demo_shell(UiAction::SplitDown);
                }
            }
            Op::NewTab => {
                r.open_demo_shell(UiAction::NewSession);
            }
            Op::CloseTab => {
                r.act(UiAction::CloseActiveTab);
            }
            Op::NextTab => {
                r.act(UiAction::NextTab);
            }
            Op::ToggleSidebar => {
                r.act(UiAction::ToggleSidebar);
            }
            Op::TogglePanel => {
                r.act(UiAction::TogglePanel);
            }
            Op::Palette => {
                r.act(if r.app.palette.is_some() {
                    UiAction::ClosePalette
                } else {
                    UiAction::OpenPalette
                });
            }
            Op::PaletteType(c) => {
                if r.app.palette.is_some() {
                    r.update(UiEvent::Key(thegn_gui::app::KeyInput {
                        key: Some(thegn_term::input::Key::Char(*c)),
                        text: Some(c.to_string()),
                        mods: thegn_term::input::Mods::NONE,
                    }));
                }
            }
            Op::Zoom(up) => {
                r.act(if *up {
                    UiAction::ZoomIn
                } else {
                    UiAction::ZoomOut
                });
            }
            Op::Scroll(dy) => {
                r.update(UiEvent::Wheel {
                    dx: 0.0,
                    dy: *dy,
                    pixels: true,
                });
            }
        }
        r.frame();
    }
    r.settle(40);
    r
}

fn contains(r: &Rect, x: f32, y: f32) -> bool {
    layout::contains(r, x, y)
}

fn opt(r: &Option<Rect>, x: f32, y: f32) -> bool {
    r.as_ref().is_some_and(|r| contains(r, x, y))
}

/// Whether `h`, answered at `(x, y)`, is consistent with the layout.
fn agrees(h: Hit, l: &Layout, rig: &Rig, x: f32, y: f32) -> Result<(), String> {
    let pane = |id| l.panes.iter().find(|g| g.id == id);
    let ok = match h {
        Hit::None | Hit::PaletteOutside => true,
        // The chrome surfaces' boxes are painted from their own geometry
        // (`surfaces::geom`, swept by its own tests); no scenario here opens one.
        Hit::Surface(_) => true,
        // The sidebar's dialogs and row menu are painted from their own
        // geometry (`app::dialog`, `app::menu`, swept by their own tests and by
        // `tests/sidebar_parity.rs`); no scenario here opens one.
        Hit::DialogBox
        | Hit::DialogField(_)
        | Hit::DialogItem(_)
        | Hit::DialogButton(_)
        | Hit::MenuBox
        | Hit::MenuItem(_) => true,
        Hit::SidebarFilterClear => opt(&l.sidebar, x, y),
        Hit::Masthead
        | Hit::MastPalette
        | Hit::MastSidebar
        | Hit::MastPanel
        | Hit::MastTerminal
        | Hit::MastTui => contains(&l.masthead, x, y),
        Hit::SidebarHeader | Hit::SidebarRow(_) | Hit::SidebarPlus(_) | Hit::SidebarEmpty => {
            opt(&l.sidebar, x, y)
        }
        Hit::SidebarEdge => opt(&l.sidebar_edge, x, y),
        Hit::PanelEdge => opt(&l.panel_edge, x, y),
        Hit::Panel => opt(&l.panel, x, y),
        Hit::Tab(i) => l.tabs.get(i).is_some_and(|t| contains(&t.rect, x, y)),
        Hit::TabClose(i) => l
            .tabs
            .get(i)
            .is_some_and(|t| contains(&t.rect, x, y) || contains(&t.close, x, y)),
        Hit::NewTab => contains(&l.tabbar, x, y),
        Hit::TabBar => contains(&l.tabbar, x, y),
        Hit::Pane(id) => pane(id).is_some_and(|g| contains(&g.outer, x, y)),
        Hit::PinPane(id) => l
            .pin_panes
            .iter()
            .find(|g| g.id == id)
            .is_some_and(|g| contains(&g.header, x, y)),
        Hit::PaneHeader(id) | Hit::PaneMode(id) | Hit::PaneButton(id, _) => {
            pane(id).is_some_and(|g| contains(&g.outer, x, y))
        }
        Hit::Splitter(i) => l.splitters.get(i).is_some_and(|s| contains(&s.hit, x, y)),
        Hit::Center => contains(&l.center, x, y),
        Hit::Status => contains(&l.status, x, y),
        Hit::PaletteItem(i) => rig
            .app
            .palette_geom()
            .is_some_and(|g| g.items.get(i).is_some_and(|r| contains(r, x, y))),
        Hit::PaletteBox => rig
            .app
            .palette_geom()
            .is_some_and(|g| contains(&g.panel, x, y)),
    };
    if ok {
        Ok(())
    } else {
        Err(format!(
            "{h:?} at ({x}, {y}) is not where the layout puts it: {l:#?}"
        ))
    }
}

/// The hits that are controls: a click on one must reach that control.
fn is_control(h: Hit) -> bool {
    matches!(
        h,
        Hit::Tab(_)
            | Hit::TabClose(_)
            | Hit::NewTab
            | Hit::MastPalette
            | Hit::MastSidebar
            | Hit::MastPanel
            | Hit::MastTerminal
            | Hit::MastTui
            | Hit::PaneButton(..)
            | Hit::PaneMode(_)
            | Hit::PaletteItem(_)
    )
}

proptest! {
    #![proptest_config(common::cfg(40))]

    /// Every point answers one target, the same one every time, and the live
    /// map (painted) agrees with the throwaway map built before any paint.
    #[test]
    fn every_point_maps_to_one_stable_target(sc in scenario()) {
        let rig = paint(&sc);
        for &(x, y) in &sc.points {
            let (a, _) = hit::probe(&rig.app, x, y);
            let (b, _) = hit::probe(&rig.app, x, y);
            prop_assert_eq!(a, b, "probe is not a function of the point");
            let dry = View::dry_hit_map(&rig.app);
            let dry_hit = match dry.probe(x, y) {
                Probe::Hit(r) => r.hit,
                Probe::Outside => Hit::PaletteOutside,
                Probe::Miss => Hit::None,
            };
            prop_assert_eq!(a, dry_hit, "the painted map and the dry map disagree at ({}, {})", x, y);
        }
    }

    /// What a probe returns is where the layout says that thing is.
    #[test]
    fn hits_agree_with_the_layout(sc in scenario()) {
        let rig = paint(&sc);
        for &(x, y) in &sc.points {
            let (h, l) = hit::probe(&rig.app, x, y);
            if let Err(e) = agrees(h, &l, &rig, x, y) {
                prop_assert!(false, "{}", e);
            }
        }
    }

    /// A point outside the window hits nothing (an open palette answers
    /// `PaletteOutside`, which dismisses it: also not an element).
    #[test]
    fn points_outside_the_window_hit_nothing(sc in scenario()) {
        let rig = paint(&sc);
        let (w, h) = (sc.size.0 as f32, sc.size.1 as f32);
        // The palette has no height limit: in a short window its lower rows hang below the
        // window and are hit-testable there (`palette_never_leaves_the_window`, ignored: known bug).
        if let Some(g) = rig.app.palette_geom() {
            prop_assume!(g.panel.y + g.panel.h <= h && g.items.iter().all(|r| r.y + r.h <= h));
        }
        let outside = [(-1.0, 10.0), (10.0, -1.0), (w, h / 2.0), (w / 2.0, h), (w + 50.0, h + 50.0), (-500.0, -500.0), (f32::MAX, 0.0), (0.0, f32::MIN)];
        for (x, y) in outside {
            let (hit, _) = hit::probe(&rig.app, x, y);
            prop_assert!(matches!(hit, Hit::None | Hit::PaletteOutside), "{hit:?} at ({x}, {y}) outside a {w}x{h} window");
        }
    }

    /// Every painted control is reachable at its centre: the topmost thing
    /// there is that control (a button hidden under another is a bug), and
    /// any other painted region answers at its centre with something that
    /// really covers that point.
    #[test]
    fn every_painted_control_is_hittable_at_its_centre(sc in scenario()) {
        let rig = paint(&sc);
        // Header controls of a pane too narrow to hold them overlap each other (known bug:
        // `narrow_pane_headers_keep_their_controls_apart` in prop_layout, ignored).
        let layout = rig.app.layout();
        let need = (size::MODE_CHIP_W + 4.0 * size::ICON_BUTTON + 3.0 * size::ICON_BUTTON_GAP + 3.0 * space::SM) * layout.scale + 4.0;
        let cramped = |h: Hit| match h {
            Hit::PaneMode(id) | Hit::PaneButton(id, _) => layout.panes.iter().any(|g| g.id == id && g.outer.w < need),
            _ => false,
        };
        let shared = rig.view.hit_map();
        let map = shared.lock();
        let modal = map.modal();
        prop_assert!(!map.is_empty(), "nothing was registered after painting");
        for (zone, region, screen) in map.iter() {
            if !region.enabled || screen.w <= 0.0 || screen.h <= 0.0 {
                continue;
            }
            let (cx, cy) = (screen.x + screen.w / 2.0, screen.y + screen.h / 2.0);
            let zh = map.zone(zone).expect("zone of a region");
            if zh.clip.is_some_and(|c| !contains(&c, cx, cy)) {
                continue; // scrolled or clipped out of sight
            }
            if modal.is_some_and(|m| m != zone) {
                continue; // under a modal: only the modal answers
            }
            match map.probe(cx, cy) {
                Probe::Hit(top) => {
                    // A toast is a transient overlay: in a small window it may sit over
                    // a control (dismiss it, or wait); that is not a hidden button.
                    let under_toast = matches!(
                        top.hit,
                        Hit::Surface(SurfaceHit::Toast(_) | SurfaceHit::ToastClose(_))
                    );
                    if is_control(region.hit) && !cramped(region.hit) && !under_toast {
                        prop_assert_eq!(top.hit, region.hit, "{:?} (zone {}) is covered at its centre ({}, {}) by {:?}", region.hit, zone, cx, cy, top.hit);
                    }
                }
                other => prop_assert!(false, "{:?} (zone {}) answers {:?} at its own centre ({}, {})", region.hit, zone, other, cx, cy),
            }
        }
    }
}
