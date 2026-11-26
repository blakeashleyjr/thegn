//! The right panel scrolls, and the row the keyboard is on stays on screen.
//!
//! A short window cannot hold the changes, the pull request and every CI run:
//! the rows below the fold used to be clipped with the focus ring on one of
//! them. Here the panel is made to overflow, the keyboard is walked to the
//! last item and the focus ring's row must be inside the viewport the
//! painter reports.

mod common;

use common::surface_scenes::{calm, press};
use common::{Rig, scenes};
use thegn_gui::actions::UiAction;
use thegn_gui::app::UiEvent;
use thegn_gui::hit::Hit;
use thegn_term::input::Key;

const SHORT: (u32, u32) = (1280, 400);

fn focused_rect(r: &Rig) -> Option<thegn_gfx::Rect> {
    let want = r.app.panel_focus_hit()?;
    let map = r.view.hit_map().lock().clone();
    map.iter()
        .find(|(_, region, _)| region.hit == Hit::Surface(want))
        .map(|(_, _, rect)| rect)
}

fn short_panel() -> Rig {
    let mut r = Rig::new(SHORT.0, SHORT.1, 1.0);
    scenes::one_pane(&mut r);
    calm(&mut r);
    r.act(UiAction::FocusPanel);
    r.settle(80);
    r
}

#[test]
fn a_short_window_overflows_the_panel() {
    let r = short_panel();
    let ext = r.app.panel_scroll.extent.borrow().clone();
    assert!(
        ext.content_h > ext.viewport_h && ext.viewport_h > 0.0,
        "the panel's content ({}) must not fit its viewport ({}) in a {SHORT:?} window",
        ext.content_h,
        ext.viewport_h
    );
    assert!(!ext.items.is_empty());
}

#[test]
fn walking_to_the_last_item_scrolls_it_into_view() {
    let mut r = short_panel();
    let top = r.app.panel_scroll.offset.get();
    assert_eq!(top, 0.0);
    // Down through every item (more than the panel has).
    for _ in 0..60 {
        press(&mut r, Key::Down);
    }
    r.settle(80);
    r.frame();
    let ext = r.app.panel_scroll.extent.borrow().clone();
    let offset = r.app.panel_scroll.offset.get();
    assert!(offset > 0.0, "the panel scrolled");
    assert!(
        offset <= ext.content_h - ext.viewport_h + 1.0,
        "and not past its content: {offset} of {}",
        ext.content_h - ext.viewport_h
    );
    let rect = focused_rect(&r).expect("the focused row is on screen and has a region");
    let panel = r.app.layout().panel.expect("panel");
    assert!(
        rect.y >= panel.y && rect.y + rect.h <= panel.y + panel.h + 1.0,
        "the focused row {rect:?} is inside the panel {panel:?}"
    );
}

#[test]
fn walking_back_to_the_first_item_scrolls_back_to_the_top() {
    let mut r = short_panel();
    for _ in 0..60 {
        press(&mut r, Key::Down);
    }
    for _ in 0..60 {
        press(&mut r, Key::Up);
    }
    r.settle(80);
    assert_eq!(r.app.panel_scroll.offset.get(), 0.0);
    assert!(focused_rect(&r).is_some());
}

#[test]
fn the_wheel_over_the_panel_scrolls_it_and_stops_at_the_ends() {
    let mut r = short_panel();
    let panel = r.app.layout().panel.expect("panel");
    r.update(UiEvent::PointerMoved {
        x: panel.x + panel.w / 2.0,
        y: panel.y + panel.h / 2.0,
    });
    for _ in 0..40 {
        r.update(UiEvent::Wheel {
            dx: 0.0,
            dy: -1.0,
            pixels: false,
        });
    }
    r.settle(80);
    let ext = r.app.panel_scroll.extent.borrow().clone();
    let max = ext.content_h - ext.viewport_h;
    assert_eq!(
        r.app.panel_scroll.offset.get().round(),
        max.round(),
        "stops at the end"
    );
    for _ in 0..80 {
        r.update(UiEvent::Wheel {
            dx: 0.0,
            dy: 1.0,
            pixels: false,
        });
    }
    r.settle(80);
    assert_eq!(r.app.panel_scroll.offset.get(), 0.0, "and at the start");
}

#[test]
fn rows_scrolled_out_register_no_regions() {
    let mut r = short_panel();
    for _ in 0..60 {
        press(&mut r, Key::Down);
    }
    r.settle(80);
    let panel = r.app.layout().panel.expect("panel");
    let map = r.view.hit_map().lock().clone();
    for (_, region, rect) in map.iter() {
        if let Hit::Surface(s) = region.hit
            && thegn_gui::app::panel_focus::item_of_hit(s).is_some()
        {
            assert!(
                rect.y >= panel.y && rect.y + rect.h <= panel.y + panel.h + 1.0,
                "{:?} at {rect:?} is outside the panel {panel:?}",
                region.hit
            );
        }
    }
}
