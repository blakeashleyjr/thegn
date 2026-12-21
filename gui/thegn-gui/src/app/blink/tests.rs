use crate::app::{App, UiAction, UiEvent};
use crate::net::NetEvent;
use crate::theme::Theme;
use thegn_term::input::{Key, Mods};

fn shell() -> (App, thegn_ui_core::PaneId) {
    let mut a = App::new(Theme::default(), true);
    // No right panel: its git refresh debounce would be a deadline too.
    a.panel_visible = false;
    a.update(UiEvent::Resized {
        width: 1600,
        height: 1000,
    });
    a.update(UiEvent::CellSize { w: 10.0, h: 20.0 });
    a.update(UiEvent::Net(NetEvent::worktrees(crate::demo::worktrees())));
    a.update(UiEvent::Net(NetEvent::sessions(crate::demo::sessions())));
    a.update(UiEvent::Action(UiAction::NewSession));
    let id = a.tabs[0].focus;
    a.update(UiEvent::Net(NetEvent::PaneSession {
        pane: id,
        session: "s".into(),
    }));
    a.settle_persist();
    (a, id)
}

fn output(a: &mut App, id: thegn_ui_core::PaneId, bytes: &[u8]) {
    a.panes[&id].term.feed(bytes);
    a.panes[&id].term.publish();
    a.panes[&id].term.mark_dirty();
    a.update(UiEvent::PaneOutput {
        now: thegn_gfx::pacing::Instant::now(),
    });
}

#[test]
fn a_steady_cursor_has_no_timer_and_a_blinking_one_has_exactly_one() {
    let (mut a, id) = shell();
    assert_eq!(a.next_deadline(), None, "a steady cursor wakes nothing");
    output(&mut a, id, b"\x1b[5 q");
    let due = a.next_deadline().expect("blinking: a flip is scheduled");
    assert!(a.blink_on);
    a.update(UiEvent::Deadline { now: due });
    assert!(!a.blink_on, "the phase flipped");
    assert!(
        a.take_damage().0.panes.contains(&id),
        "only the pane repaints"
    );
    a.update(UiEvent::Deadline {
        now: a.next_deadline().unwrap(),
    });
    assert!(a.blink_on);
    output(&mut a, id, b"\x1b[2 q");
    assert_eq!(a.next_deadline(), None, "back to steady: the timer is gone");
    assert!(a.blink_on);
}

#[test]
fn an_unfocused_window_or_pane_or_the_setting_off_leaves_no_deadline_and_a_solid_cursor() {
    let (mut a, id) = shell();
    output(&mut a, id, b"\x1b[5 q");
    let due = a.next_deadline().unwrap();
    a.update(UiEvent::Deadline { now: due });
    assert!(!a.blink_on);
    a.update(UiEvent::Focused(false));
    assert_eq!(a.next_deadline(), None, "window unfocused");
    assert!(
        a.blink_on,
        "and the cursor is left solid (hollow, drawn by the renderer)"
    );
    a.update(UiEvent::Focused(true));
    assert!(a.next_deadline().is_some());
    a.update(UiEvent::Action(UiAction::FocusSidebar));
    assert_eq!(a.next_deadline(), None, "keys are not going to the pane");
    a.update(UiEvent::Action(UiAction::FocusCenter));
    a.cursor_blink = false;
    a.update(UiEvent::Focused(false));
    a.update(UiEvent::Focused(true));
    assert_eq!(a.next_deadline(), None, "blink off in the client prefs");
}

#[test]
fn typing_and_overlays_restart_or_stop_the_blink() {
    let (mut a, id) = shell();
    output(&mut a, id, b"\x1b[5 q");
    let due = a.next_deadline().unwrap();
    a.update(UiEvent::Deadline { now: due });
    assert!(!a.blink_on);
    a.update(UiEvent::Key(crate::app::KeyInput {
        key: Some(Key::Char('x')),
        text: Some("x".into()),
        mods: Mods::NONE,
    }));
    assert!(a.blink_on, "a keystroke shows the cursor");
    a.update(UiEvent::Action(UiAction::OpenPalette));
    assert_eq!(a.blink_deadline(), None, "the palette owns the keyboard");
    assert!(a.blink_on);
}
