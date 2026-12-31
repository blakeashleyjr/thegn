use super::*;
use crate::actions::UiAction;
use crate::app::{App, UiEvent};
use crate::demo;
use crate::net::NetEvent;
use crate::theme::Theme;
use thegn_gfx::Rect;

fn app(w: u32, h: u32) -> App {
    let mut a = App::new(Theme::default(), true);
    a.update(UiEvent::Resized {
        width: w,
        height: h,
    });
    a.update(UiEvent::Net(NetEvent::worktrees(demo::worktrees())));
    a.update(UiEvent::Net(NetEvent::sessions(demo::sessions())));
    a
}

fn at(a: &App, r: Rect, dx: f32, dy: f32) -> Hit {
    probe(a, r.x + dx, r.y + dy).0
}

#[test]
fn zones_and_edges() {
    let a = app(1600, 1000);
    let l = a.layout();
    assert_eq!(probe(&a, 5.0, 5.0).0, Hit::Masthead);
    let side = l.sidebar.unwrap();
    assert_eq!(at(&a, l.status, 5.0, 5.0), Hit::Status);
    assert_eq!(
        at(&a, l.sidebar_edge.unwrap(), 2.0, 300.0),
        Hit::SidebarEdge
    );
    assert_eq!(at(&a, l.panel_edge.unwrap(), 2.0, 300.0), Hit::PanelEdge);
    assert_eq!(at(&a, l.panel.unwrap(), 100.0, 300.0), Hit::Panel);
    // Sidebar: header, then the rows (repo, worktree with its "+").
    assert_eq!(at(&a, side, 40.0, 10.0), Hit::SidebarHeader);
    let (rects, _) = crate::layout::sidebar_rows(&a.rows, side, 1.0);
    assert_eq!(at(&a, rects[0], 40.0, 5.0), Hit::SidebarRow(0));
    let wt = a
        .rows
        .iter()
        .position(|r| matches!(r.kind, crate::model::RowKind::Worktree { .. }))
        .unwrap();
    assert_eq!(at(&a, rects[wt], 40.0, 5.0), Hit::SidebarRow(wt));
    let plus = crate::layout::row_plus(rects[wt], 1.0);
    assert_eq!(at(&a, plus, 3.0, 3.0), Hit::SidebarPlus(wt));
    assert_eq!(probe(&a, 50.0, side.y + side.h - 4.0).0, Hit::SidebarEmpty);
}

#[test]
fn phone_width_selects_full_width_zones_and_preserves_the_focused_pane() {
    let mut a = app(390, 844);
    a.update(UiEvent::Action(UiAction::AttachSession(
        "shell-0001".into(),
    )));
    let pane = a.tab().unwrap().focus;

    a.update(UiEvent::Action(UiAction::FocusSidebar));
    assert!(a.layout().sidebar.is_some());
    assert!(a.layout().panes.is_empty());
    a.update(UiEvent::Action(UiAction::FocusCenter));
    assert!(a.layout().panes.iter().any(|p| p.id == pane));

    let l = a.layout();
    assert!(l.sidebar.is_none() && l.panel.is_none());
    assert_eq!(l.panes.len(), 1);
    assert_eq!(l.panes[0].id, pane);
    assert_eq!(
        probe(&a, l.mast_terminal.x + 3.0, l.mast_terminal.y + 3.0).0,
        Hit::MastTerminal
    );

    a.update(UiEvent::PointerMoved {
        x: l.mast_sidebar.x + 3.0,
        y: l.mast_sidebar.y + 3.0,
    });
    a.update(UiEvent::Button {
        button: crate::app::PointerButton::Left,
        pressed: true,
    });
    let l = a.layout();
    let sidebar = l.sidebar.expect("selected sidebar fills the phone width");
    assert_eq!(sidebar.x, 0.0);
    assert_eq!(sidebar.w, 390.0);
    assert!(l.panes.is_empty());
    assert_eq!(
        probe(&a, sidebar.x + 12.0, sidebar.y + 8.0).0,
        Hit::SidebarHeader
    );

    a.update(UiEvent::PointerMoved {
        x: l.mast_panel.x + 3.0,
        y: l.mast_panel.y + 3.0,
    });
    a.update(UiEvent::Button {
        button: crate::app::PointerButton::Left,
        pressed: true,
    });
    let l = a.layout();
    let panel = l.panel.expect("selected panel fills the phone width");
    assert_eq!(panel.x, 0.0);
    assert_eq!(panel.w, 390.0);
    assert!(l.sidebar.is_none());
    assert_eq!(
        probe(&a, panel.x + 12.0, panel.y + panel.h - 8.0).0,
        Hit::Panel
    );

    // The visible way back, from the details zone.
    a.update(UiEvent::PointerMoved {
        x: l.mast_terminal.x + 3.0,
        y: l.mast_terminal.y + 3.0,
    });
    a.update(UiEvent::Button {
        button: crate::app::PointerButton::Left,
        pressed: true,
    });
    assert_eq!(a.layout().panes[0].id, pane);
    a.update(UiEvent::Resized {
        width: 1280,
        height: 844,
    });
    let wide = a.layout();
    assert!(wide.sidebar.is_some() && wide.panel.is_some());
    assert!(wide.panes.iter().any(|p| p.id == pane));
    assert_eq!(
        wide.mast_terminal.w, 0.0,
        "no terminal button when every zone fits"
    );
}

#[test]
fn a_scrolled_sidebar_moves_its_rows_with_the_pixels() {
    let mut a = app(1600, 260);
    let side = a.layout().sidebar.unwrap();
    let (rects, _) = crate::layout::sidebar_rows(&a.rows, side, 1.0);
    a.update(UiEvent::PointerMoved {
        x: side.x + 40.0,
        y: side.y + side.h - 10.0,
    });
    a.update(UiEvent::Wheel {
        dx: 0.0,
        dy: -30.0,
        pixels: true,
    });
    assert!(a.scroll > 0.0);
    let y = rects[1].y + 4.0 - a.scroll;
    assert_eq!(probe(&a, 50.0, y).0, Hit::SidebarRow(1));
}

#[test]
fn tabs_panes_and_splitters() {
    let mut a = app(1600, 1000);
    a.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    a.update(UiEvent::Action(UiAction::SplitRight));
    let l = a.layout();
    let t0 = l.tabs[0];
    assert_eq!(at(&a, t0.rect, 10.0, 10.0), Hit::Tab(0));
    assert_eq!(at(&a, t0.close, 2.0, 2.0), Hit::TabClose(0));
    assert_eq!(at(&a, l.new_tab, 2.0, 2.0), Hit::NewTab);
    let p1 = l.panes[0];
    assert_eq!(at(&a, p1.mode, 3.0, 3.0), Hit::PaneMode(p1.id));
    assert_eq!(
        at(
            &a,
            Rect::new(p1.mode.x + p1.mode.w + 20.0, p1.outer.y, 1.0, 1.0),
            0.0,
            5.0
        ),
        Hit::PaneHeader(p1.id)
    );
    for (i, b) in p1.buttons.iter().enumerate() {
        assert_eq!(
            at(&a, *b, 4.0, 4.0),
            Hit::PaneButton(p1.id, PaneButton::ALL[i])
        );
    }
    assert_eq!(at(&a, l.mast_palette, 2.0, 2.0), Hit::MastPalette);
    assert_eq!(at(&a, l.mast_sidebar, 2.0, 2.0), Hit::MastSidebar);
    assert_eq!(at(&a, l.mast_panel, 2.0, 2.0), Hit::MastPanel);
    assert_eq!(at(&a, p1.outer, 20.0, 200.0), Hit::Pane(p1.id));
    let sp = &l.splitters[0];
    assert_eq!(probe(&a, sp.line.x, 500.0).0, Hit::Splitter(0));
}

#[test]
fn an_empty_center_is_the_center() {
    let a = app(1600, 1000);
    let l = a.layout();
    assert_eq!(at(&a, l.center, 50.0, 50.0), Hit::Center);
}

#[test]
fn the_palette_captures_everything() {
    let mut a = app(1600, 1000);
    a.update(UiEvent::Action(UiAction::OpenPalette));
    let g = a.palette_geom().unwrap();
    assert_eq!(at(&a, g.items[1], 5.0, 5.0), Hit::PaletteItem(1));
    assert_eq!(at(&a, g.input, 5.0, 5.0), Hit::PaletteBox);
    assert_eq!(probe(&a, 5.0, 5.0).0, Hit::PaletteOutside);
    assert_eq!(probe(&a, 1590.0, 990.0).0, Hit::PaletteOutside);
}

/// Android draws the app under the system bars and the soft keyboard: nothing
/// clickable may be there, in any zone or layer.
#[test]
fn every_hit_region_stays_clear_of_the_insets() {
    let insets = crate::layout::Insets {
        left: 0.0,
        top: 63.0,
        right: 0.0,
        bottom: 700.0,
    };
    for (w, h) in [(420, 1600), (1600, 1700)] {
        let safe = crate::layout::safe_area((w as f32, h as f32), insets);
        let layers = [
            vec![UiAction::FocusCenter],
            vec![UiAction::FocusSidebar],
            vec![UiAction::OpenPalette],
            vec![UiAction::OpenHelp],
            vec![UiAction::OpenSettings],
        ];
        for actions in layers {
            let mut a = app(w, h);
            a.update(UiEvent::TouchDevice(true));
            a.update(UiEvent::Action(UiAction::NewSession));
            a.update(UiEvent::Notice("a toast".into()));
            a.update(UiEvent::Insets(insets));
            for action in &actions {
                a.update(UiEvent::Action(action.clone()));
            }
            if actions == [UiAction::FocusCenter] {
                assert!(a.touch_accessory_visible());
            }
            let map = View::dry_hit_map(&a);
            let mut seen = 0;
            for (zone, region, rect) in map.iter() {
                let clip = map.zone(zone).and_then(|z| z.clip).unwrap_or(rect);
                let shown = crate::layout::intersect(rect, clip);
                if shown.is_empty() {
                    continue;
                }
                seen += 1;
                assert_eq!(
                    crate::layout::intersect(shown, safe),
                    shown,
                    "{:?} of zone {zone} leaves {safe:?} after {actions:?}",
                    region.hit
                );
            }
            assert!(seen > 0, "{actions:?} drew something to click");
        }
    }
}

/// The keyboard opening shrinks the interactive pane's grid, with the caret
/// above it; closing it gives the rows back.
#[test]
fn a_keyboard_inset_lays_the_pane_out_again() {
    let mut a = app(1080, 2400);
    a.update(UiEvent::ScaleFactor(2.625));
    a.update(UiEvent::TouchDevice(true));
    a.update(UiEvent::Action(UiAction::NewSession));
    let before = a.layout();
    let _ = a.take_damage();
    let keyboard = crate::layout::Insets {
        top: 63.0,
        bottom: 840.0,
        ..Default::default()
    };
    a.update(UiEvent::Insets(keyboard));
    assert!(a.take_damage().0.full, "a change repaints everything");
    let caret = a.ime_cursor_area().expect("a text caret");
    assert!(caret.1 >= 63.0 && caret.1 + caret.3 <= 1560.0, "{caret:?}");
    let pane = a.layout().panes[0].content;
    assert!(pane.y + pane.h <= 1560.0 && pane.h < before.panes[0].content.h);

    a.update(UiEvent::Insets(keyboard));
    assert!(!a.take_damage().0.full, "the same insets change nothing");
    a.update(UiEvent::Insets(crate::layout::Insets::default()));
    assert_eq!(a.layout(), before);
}

/// A phone in landscape with the keyboard open: the chrome gives way so that
/// the caret's cell and the key row are both whole, down to a window that holds
/// just those two. Closing the keyboard brings everything back.
#[test]
fn a_keyboard_in_landscape_leaves_the_caret_and_the_key_row_whole() {
    let mut a = app(2400, 1080);
    a.update(UiEvent::ScaleFactor(2.625));
    a.update(UiEvent::CellSize { w: 22.0, h: 45.0 });
    a.update(UiEvent::TouchDevice(true));
    a.update(UiEvent::Action(UiAction::NewSession));
    let closed = crate::layout::Insets {
        top: 63.0,
        ..Default::default()
    };
    a.update(UiEvent::Insets(closed));
    assert!(a.touch_accessory_visible());
    let before = a.layout();

    // 377, 257 and 175 px are left between the status bar and the keyboard.
    for bottom in [640.0, 760.0, 842.0] {
        let insets = crate::layout::Insets { bottom, ..closed };
        a.update(UiEvent::Insets(insets));
        let safe = crate::layout::safe_area((2400.0, 1080.0), insets);
        let (x, y, w, h) = a.ime_cursor_area().expect("a text caret");
        let caret = Rect::new(x, y, w, h);
        let l = a.layout();
        let pane = l.panes[0].content;
        assert_eq!(h, 45.0);
        assert_eq!(
            crate::layout::intersect(caret, crate::layout::intersect(pane, l.center)),
            caret,
            "bottom {bottom}: the caret is cut off by {pane:?}"
        );
        let map = View::dry_hit_map(&a);
        let mut keys = 0;
        for (zone, region, rect) in map.iter() {
            let clip = map.zone(zone).and_then(|z| z.clip).unwrap_or(rect);
            let shown = crate::layout::intersect(rect, clip);
            if shown.is_empty() {
                continue;
            }
            assert_eq!(crate::layout::intersect(shown, safe), shown);
            if matches!(
                region.hit,
                Hit::Surface(crate::surfaces::SurfaceHit::TouchKey(_))
            ) {
                keys += 1;
                assert_eq!(shown, rect, "bottom {bottom}: a key is cut off");
                assert!(rect.y >= caret.y + caret.h, "a key covers the caret");
            }
        }
        // The masthead is hidden, so More joins the eight keys.
        assert_eq!(l.masthead.h, 0.0, "bottom {bottom}");
        assert_eq!(keys, 9, "bottom {bottom}");
    }

    a.update(UiEvent::Insets(closed));
    assert_eq!(a.layout(), before);
}

/// A dialog in the strip a landscape keyboard leaves (97 px, less than the
/// dialog's own height): nothing leaves the strip, and whatever has the
/// keyboard is whole and clickable.
#[test]
fn a_dialog_above_the_keyboard_keeps_its_focused_control_reachable() {
    use crate::app::dialog::{Dialog, Focus};

    let mut a = app(2400, 1080);
    a.update(UiEvent::ScaleFactor(2.625));
    let insets = crate::layout::Insets {
        top: 63.0,
        bottom: 920.0,
        ..Default::default()
    };
    a.update(UiEvent::Insets(insets));
    let safe = crate::layout::safe_area((2400.0, 1080.0), insets);
    assert_eq!(safe.h, 97.0);
    let target = crate::net::RenameTarget::Folder {
        repo_root: "/r".into(),
        name: "old".into(),
    };
    let mut d = Dialog::rename(target, "old");
    for (focus, want) in [
        (Focus::Field(0), Hit::DialogField(0)),
        (Focus::Button(0), Hit::DialogButton(0)),
        (Focus::Button(1), Hit::DialogButton(1)),
    ] {
        d.focus = focus;
        a.dialog = Some(d.clone());
        let g = d.geom(a.layout().window, a.scale);
        assert_eq!(crate::layout::intersect(g.panel, safe), g.panel);
        let control = match focus {
            Focus::Button(i) => g.buttons[i],
            _ => g.fields[0].1,
        };
        assert_eq!(
            crate::layout::intersect(control, g.clip),
            control,
            "{focus:?} is cut off"
        );
        let (x, y) = (control.x + control.w / 2.0, control.y + control.h / 2.0);
        assert_eq!(probe(&a, x, y).0, want);

        let map = View::dry_hit_map(&a);
        for (zone, region, rect) in map.iter() {
            let clip = map.zone(zone).and_then(|z| z.clip).unwrap_or(rect);
            let shown = crate::layout::intersect(rect, clip);
            assert!(
                shown.is_empty() || crate::layout::intersect(shown, safe) == shown,
                "{:?} leaves {safe:?} with {focus:?}",
                region.hit
            );
        }
    }
}

/// The side zones' resize edges follow the pointer from the safe area's edge.
#[test]
fn dragging_a_side_zone_with_insets_keeps_the_edge_under_the_pointer() {
    let mut a = app(1600, 1000);
    a.update(UiEvent::Insets(crate::layout::Insets {
        left: 60.0,
        right: 40.0,
        ..Default::default()
    }));
    let l = a.layout();
    for (edge, dx) in [
        (l.sidebar_edge.unwrap(), 30.0),
        (l.panel_edge.unwrap(), -30.0),
    ] {
        let (x, y) = (edge.x + edge.w / 2.0, edge.y + 300.0);
        a.update(UiEvent::PointerMoved { x, y });
        for (to, pressed) in [(x, true), (x + dx, false)] {
            a.update(UiEvent::PointerMoved { x: to, y });
            a.update(UiEvent::Button {
                button: crate::app::PointerButton::Left,
                pressed,
            });
        }
    }
    let after = a.layout();
    let moved = |b: Option<Rect>, a: Option<Rect>| a.unwrap().x - b.unwrap().x;
    assert!((moved(l.sidebar_edge, after.sidebar_edge) - 30.0).abs() <= 1.0 + 4.0);
    assert!((moved(l.panel_edge, after.panel_edge) + 30.0).abs() <= 1.0 + 4.0);
}
