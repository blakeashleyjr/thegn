//! The git diff surface driven through its public event surface, in demo
//! mode: open it, navigate by keyboard, close it, and the app is quiet again
//! (the 0%-idle rule: no deadline, no animation armed by a closed surface).
//!
//! The view's memo verification is on: a diff whose paint depended on state
//! its zone did not hash would panic naming the zone.

mod common;

use common::Rig;
use common::surface_scenes::{calm, diff_open, press, press_with};
use thegn_gui::app::UiEvent;
use thegn_gui::surfaces::Overlay;
use thegn_gui::surfaces::diff::DiffMode;
use thegn_term::input::Key;

/// A rig with a pane when `pane` (a focused pane blinks its cursor, which is
/// a legitimate standing deadline).
fn rig(width: u32, height: u32, scale: f32, pane: bool) -> Rig {
    let mut r = Rig::new(width, height, scale);
    r.view.set_verify_memo(true);
    if pane {
        r.attach_demo("build-7f3a", 14);
    }
    calm(&mut r);
    r
}

/// Fire every deadline that is due 30 s from now, the way the prop tests
/// quiesce, until nothing is armed (at most a few rounds).
fn quiesce(r: &mut Rig) {
    let mut now = std::time::Instant::now();
    for _ in 0..20 {
        now += std::time::Duration::from_secs(30);
        r.update(UiEvent::Deadline { now });
        r.frame();
        if r.app.next_deadline().is_none() && !r.app.animating() {
            return;
        }
    }
}

fn state(r: &Rig) -> &thegn_gui::surfaces::diff::DiffState {
    match r.app.surfaces.overlay.as_ref() {
        Some(Overlay::Diff(s)) => s,
        other => panic!("the diff is not open: {:?}", other.is_some()),
    }
}

#[test]
fn the_diff_opens_navigates_by_keyboard_and_closes_leaving_the_app_quiet() {
    let mut r = rig(1280, 800, 1.0, false);
    quiesce(&mut r);
    diff_open(&mut r);
    r.settle(20);
    r.assert_overlay_drawn();
    assert_eq!(state(&r).files.len(), 4);
    assert_eq!(state(&r).hunk_selected, 0);

    // The message editor has the keyboard on open; Ctrl+G hands it to the diff.
    press_with(&mut r, Key::Char('g'), thegn_term::input::Mods::CTRL);
    assert_eq!(
        state(&r).focus,
        thegn_gui::surfaces::diff::DiffFocus::Diff,
        "Ctrl+G gives the diff the keyboard"
    );

    // Hunks: PageDown to the second, PageUp back.
    press(&mut r, Key::PageDown);
    r.settle(20);
    assert_eq!(state(&r).hunk_selected, 1);
    press(&mut r, Key::PageUp);
    r.settle(20);
    assert_eq!(state(&r).hunk_selected, 0);

    // Tab flips the view and back.
    press(&mut r, Key::Tab);
    r.settle(20);
    assert_eq!(state(&r).mode, DiffMode::SideBySide);
    r.assert_overlay_drawn();
    press(&mut r, Key::Tab);
    r.settle(20);
    assert_eq!(state(&r).mode, DiffMode::Unified);

    // Files: Down selects the next, Up returns.
    press(&mut r, Key::Down);
    r.settle(20);
    assert_eq!(state(&r).selected, 1);
    press(&mut r, Key::Up);
    r.settle(20);
    assert_eq!(state(&r).selected, 0);
    r.assert_overlay_drawn();

    // Esc closes; nothing is left armed.
    press(&mut r, Key::Escape);
    r.settle(50);
    assert!(r.app.surfaces.overlay.is_none(), "Esc closes the diff");
    quiesce(&mut r);
    assert!(
        r.app.next_deadline().is_none(),
        "a closed diff left a deadline armed"
    );
    assert!(!r.app.animating(), "a closed diff left an animation armed");
}

#[test]
fn the_open_diff_asks_for_no_frames_while_nothing_happens() {
    let mut r = rig(1280, 800, 1.0, false);
    quiesce(&mut r);
    diff_open(&mut r);
    r.settle(50);
    quiesce(&mut r);
    assert!(
        r.app.next_deadline().is_none(),
        "an idle diff armed a deadline"
    );
    assert!(!r.app.animating());
}

#[test]
fn the_diff_paints_at_every_window_size_without_leaving_its_box() {
    for (w, h, s) in [
        (360, 247, 1.0),
        (955, 654, 2.65),
        (1280, 800, 1.0),
        (1600, 1000, 2.0),
    ] {
        let mut r = rig(w, h, s, true);
        diff_open(&mut r);
        r.settle(20);
        r.assert_overlay_drawn();
        press(&mut r, Key::Tab);
        r.settle(20);
        r.assert_overlay_drawn();
    }
}

/// A confirmation asked from inside the diff (discard, push) must be the
/// topmost thing on screen and take the click: it was once painted under the
/// surface, invisible, with its buttons unreachable by the pointer.
#[test]
fn a_dialog_asked_from_the_diff_is_above_it_and_takes_the_click() {
    use thegn_gui::hit::Hit;
    use thegn_gui::ui::hit_map::Probe;
    let mut r = rig(1280, 800, 1.0, false);
    common::surface_scenes::diff_discard_confirm(&mut r);
    r.settle(20);
    assert!(r.app.dialog.is_some(), "the discard confirmation is open");
    let map = r.view.hit_map();
    let map = map.lock();
    let (_, _, rect) = map
        .iter()
        .find(|(_, region, _)| region.hit == Hit::DialogButton(0))
        .expect("the dialog's Cancel button is painted");
    let (x, y) = (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0);
    assert!(
        matches!(map.probe(x, y), Probe::Hit(hit) if hit.hit == Hit::DialogButton(0)),
        "the dialog is what the pointer finds there, not the diff under it"
    );
}
