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
