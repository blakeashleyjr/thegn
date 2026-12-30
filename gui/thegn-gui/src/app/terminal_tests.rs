//! The terminal features through the app's front door: pointer selection and
//! copy, links, the scrollbar, smooth scrolling and the keys that must never
//! reach a program.

use super::*;
use crate::demo;
use crate::keys::{ChordGate, KeyParts, PlatformKey, gate_key};
use thegn_ui_core::render_plan::{RenderPlan, plan};
use winit::event::ElementState;
use winit::keyboard::{Key as WinitKey, KeyCode, KeyLocation, NamedKey, PhysicalKey};

const CELL: (f32, f32) = (10.0, 20.0);

fn shell() -> (App, PaneId) {
    let mut a = App::new(Theme::default(), true);
    // No right panel: its git refresh debounce would be a deadline too.
    a.panel_visible = false;
    a.update(UiEvent::Resized {
        width: 1600,
        height: 1000,
    });
    a.update(UiEvent::CellSize {
        w: CELL.0,
        h: CELL.1,
    });
    a.update(UiEvent::Net(NetEvent::worktrees(demo::worktrees())));
    a.update(UiEvent::Net(NetEvent::sessions(demo::sessions())));
    a.update(UiEvent::Action(UiAction::NewSession));
    let id = a.tabs[0].focus;
    a.update(UiEvent::Net(NetEvent::PaneSession {
        pane: id,
        session: "s".into(),
    }));
    a.settle_persist();
    a.take_damage();
    (a, id)
}

fn out(a: &mut App, id: PaneId, bytes: &[u8]) {
    a.panes[&id].term.feed(bytes);
    a.panes[&id].term.publish();
    a.panes[&id].term.mark_dirty();
    a.update(UiEvent::PaneOutput {
        now: Instant::now(),
    });
    a.take_damage();
}

/// The pixel at the middle of cell `(col, row)` of the pane's grid.
fn at(a: &App, id: PaneId, col: u16, row: u16, right_half: bool) -> (f32, f32) {
    let c = a.content_of(id).expect("laid out");
    (
        c.x + f32::from(col) * CELL.0 + if right_half { 7.0 } else { 2.0 },
        c.y + f32::from(row) * CELL.1 + 10.0,
    )
}

fn mv(a: &mut App, (x, y): (f32, f32)) -> Vec<Effect> {
    a.update(UiEvent::PointerMoved { x, y })
}

fn press(a: &mut App) -> Vec<Effect> {
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    })
}

fn release(a: &mut App) -> Vec<Effect> {
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: false,
    })
}

fn drag(a: &mut App, id: PaneId, from: (u16, u16), to: (u16, u16)) {
    let p = at(a, id, from.0, from.1, false);
    mv(a, p);
    press(a);
    let q = at(a, id, to.0, to.1, true);
    mv(a, q);
    release(a);
}

fn key(c: char, mods: Mods) -> UiEvent {
    UiEvent::Key(KeyInput {
        key: Some(Key::Char(c)),
        text: Some(c.to_string()),
        mods,
    })
}

fn inputs(fx: &[Effect]) -> usize {
    fx.iter()
        .filter(|e| matches!(e, Effect::Net(NetCmd::Input { .. })))
        .count()
}

/// A platform key press, as winit reports one.
struct Platform {
    logical: WinitKey,
    text: Option<&'static str>,
    physical: KeyCode,
    repeat: bool,
}

impl PlatformKey for Platform {
    fn parts(&self) -> KeyParts<'_> {
        KeyParts {
            logical: &self.logical,
            location: KeyLocation::Standard,
            text: self.text,
            physical: PhysicalKey::Code(self.physical),
            state: ElementState::Pressed,
            repeat: self.repeat,
        }
    }
}

#[test]
fn a_held_key_repeats_into_the_focused_pane() {
    let (mut a, id) = shell();
    for (logical, text, physical, bytes) in [
        (
            WinitKey::Named(NamedKey::Backspace),
            None,
            KeyCode::Backspace,
            vec![0x7f],
        ),
        (
            WinitKey::Character("j".into()),
            Some("j"),
            KeyCode::KeyJ,
            b"j".to_vec(),
        ),
    ] {
        let mut gate = ChordGate::default();
        let event = |repeat| Platform {
            logical: logical.clone(),
            text,
            physical,
            repeat,
        };
        // The shell's three release paths: the next key, the modifier flags,
        // and the end of the event batch.
        assert!(gate_key(&mut gate, &event(false)).is_none());
        let pressed = gate_key(&mut gate, &event(true)).expect("the press");
        assert!(matches!(pressed, UiEvent::Key(_)), "{pressed:?}");
        let first = gate.modifiers_event(Mods::NONE).expect("a repeat");
        assert!(gate_key(&mut gate, &event(true)).is_none());
        let second = gate.flush_event().expect("a repeat");
        for repeated in [&first, &second] {
            assert!(matches!(repeated, UiEvent::KeyRepeat(_)), "{repeated:?}");
        }
        for ev in [pressed, first, second] {
            let sent: Vec<_> = a
                .update(ev)
                .into_iter()
                .filter_map(|e| match e {
                    Effect::Net(NetCmd::Input { pane, bytes }) => Some((pane, bytes)),
                    _ => None,
                })
                .collect();
            assert_eq!(sent, [(id, bytes.clone())]);
        }
    }
}

fn wrote(fx: &[Effect]) -> Option<&str> {
    fx.iter().find_map(|e| {
        if let Effect::WriteClipboard(t) = e {
            Some(t.as_str())
        } else {
            None
        }
    })
}

fn opened(fx: &[Effect]) -> Vec<&str> {
    fx.iter()
        .filter_map(|e| {
            if let Effect::OpenUrl(u) = e {
                Some(u.as_str())
            } else {
                None
            }
        })
        .collect()
}

fn cs() -> Mods {
    Mods::CTRL | Mods::SHIFT
}

#[test]
fn ctrl_shift_c_is_copy_and_never_reaches_the_program() {
    let (mut a, id) = shell();
    out(&mut a, id, b"hello world\r\nsecond line\r\n");
    let fx = a.update(key('C', cs()));
    assert_eq!(inputs(&fx), 0, "no ^C for the program");
    assert_eq!(wrote(&fx), None);
    assert_eq!(a.notice.as_deref(), Some("nothing selected"));
    drag(&mut a, id, (0, 0), (4, 0));
    let fx = a.update(key('C', cs()));
    assert_eq!(inputs(&fx), 0);
    assert_eq!(wrote(&fx), Some("hello"));
    // An observer pane too, and with the sidebar focused.
    a.update(UiEvent::Action(UiAction::ToggleInteractive));
    assert_eq!(inputs(&a.update(key('C', cs()))), 0);
    a.update(UiEvent::Action(UiAction::FocusSidebar));
    assert_eq!(inputs(&a.update(key('C', cs()))), 0);
}

#[test]
fn a_drag_selects_and_only_repaints_the_pane() {
    let (mut a, id) = shell();
    out(&mut a, id, b"hello world\r\n");
    let p = at(&a, id, 0, 0, false);
    mv(&mut a, p);
    a.take_damage();
    press(&mut a);
    let (d, _) = a.take_damage();
    assert_eq!(
        plan(&d, &a.overlays()),
        RenderPlan::Incremental {
            panes: vec![id],
            bars: false,
            statusbar: false,
            sidebar: false
        }
    );
    let q = at(&a, id, 4, 0, true);
    mv(&mut a, q);
    assert_eq!(a.selected_text().as_deref(), Some("hello"));
    let (d, _) = a.take_damage();
    assert_eq!(
        plan(&d, &a.overlays()),
        RenderPlan::Incremental {
            panes: vec![id],
            bars: false,
            statusbar: false,
            sidebar: false
        }
    );
    let fx = release(&mut a);
    assert_eq!(wrote(&fx), None, "copy_on_select is off by default");
    assert!(a.panes[&id].sel.active);
}

#[test]
fn double_click_selects_a_word_triple_a_line_alt_drag_a_block() {
    let (mut a, id) = shell();
    out(&mut a, id, b"hello world\r\nsecond line\r\n");
    let p = at(&a, id, 1, 0, false);
    mv(&mut a, p);
    press(&mut a);
    release(&mut a);
    assert_eq!(a.selected_text(), None, "a single click selects nothing");
    press(&mut a);
    release(&mut a);
    assert_eq!(
        a.selected_text().as_deref(),
        Some("hello"),
        "double click: the word"
    );
    press(&mut a);
    release(&mut a);
    assert_eq!(
        a.selected_text().as_deref(),
        Some("hello world\n"),
        "triple click: the line"
    );

    a.set_mods(Mods::ALT);
    let from = at(&a, id, 0, 0, false);
    mv(&mut a, from);
    // A press far from the last click starts a fresh single-click selection.
    let far = at(&a, id, 20, 5, false);
    mv(&mut a, far);
    press(&mut a);
    release(&mut a);
    mv(&mut a, from);
    press(&mut a);
    let to = at(&a, id, 2, 1, true);
    mv(&mut a, to);
    release(&mut a);
    let block = a.selected_text().expect("a block");
    assert_eq!(block, "hel\nsec", "Alt+drag selects a rectangle");
}

#[test]
fn shift_click_extends_the_selection() {
    let (mut a, id) = shell();
    out(&mut a, id, b"hello world\r\n");
    drag(&mut a, id, (0, 0), (2, 0));
    assert_eq!(a.selected_text().as_deref(), Some("hel"));
    a.set_mods(Mods::SHIFT);
    let p = at(&a, id, 7, 0, true);
    mv(&mut a, p);
    press(&mut a);
    release(&mut a);
    assert_eq!(a.selected_text().as_deref(), Some("hello wo"));
}

#[test]
fn a_selection_stays_on_its_text_through_output_and_scrolling() {
    let (mut a, id) = shell();
    out(&mut a, id, b"hello world\r\n");
    drag(&mut a, id, (0, 0), (4, 0));
    for i in 0..80 {
        out(&mut a, id, format!("filler {i}\r\n").as_bytes());
    }
    assert_eq!(
        a.selected_text().as_deref(),
        Some("hello"),
        "output scrolled it away, not out of the selection"
    );
    a.update(UiEvent::Action(UiAction::ScrollTop));
    assert_eq!(a.selected_text().as_deref(), Some("hello"));
    a.update(UiEvent::Action(UiAction::ScrollBottom));
    assert_eq!(a.panes[&id].scrolled, 0);
    assert_eq!(a.selected_text().as_deref(), Some("hello"));
    // Typing drops it, like a terminal.
    a.update(key('x', Mods::NONE));
    assert_eq!(a.selected_text(), None);
}

#[test]
fn dragging_past_the_edge_scrolls_from_a_timer_that_lives_only_as_long_as_the_drag() {
    let (mut a, id) = shell();
    for i in 0..120 {
        out(&mut a, id, format!("line {i}\r\n").as_bytes());
    }
    assert_eq!(a.next_deadline(), None);
    let p = at(&a, id, 2, 10, false);
    mv(&mut a, p);
    press(&mut a);
    let c = a.content_of(id).unwrap();
    mv(&mut a, (c.x + 30.0, c.y - 40.0));
    let due = a.next_deadline().expect("the autoscroll tick is scheduled");
    a.update(UiEvent::Deadline { now: due });
    assert!(a.panes[&id].scrolled >= 1, "scrolled into history");
    let scrolled = a.panes[&id].scrolled;
    a.update(UiEvent::Deadline {
        now: a.next_deadline().unwrap(),
    });
    assert!(a.panes[&id].scrolled > scrolled, "and keeps going");
    // Back inside: the timer stops by itself.
    let inside = at(&a, id, 2, 10, false);
    mv(&mut a, inside);
    assert_eq!(a.next_deadline(), None);
    mv(&mut a, (c.x + 30.0, c.y - 40.0));
    assert!(a.next_deadline().is_some());
    release(&mut a);
    assert_eq!(a.next_deadline(), None, "releasing ends it");
    assert!(a.selected_text().is_some_and(|t| t.contains("line")));
}

#[test]
fn copy_on_select_copies_when_the_button_comes_up() {
    let (mut a, id) = shell();
    a.copy_on_select = true;
    out(&mut a, id, b"hello world\r\n");
    let p = at(&a, id, 0, 0, false);
    mv(&mut a, p);
    press(&mut a);
    let q = at(&a, id, 4, 0, true);
    mv(&mut a, q);
    let fx = release(&mut a);
    assert_eq!(wrote(&fx), Some("hello"));
    // A bare click (elsewhere, so it is not a double click) copies nothing: it clears.
    let elsewhere = at(&a, id, 30, 3, false);
    mv(&mut a, elsewhere);
    press(&mut a);
    assert_eq!(wrote(&release(&mut a)), None);
}

#[test]
fn a_mouse_reporting_program_owns_presses_unless_shift_bypasses() {
    let (mut a, id) = shell();
    out(&mut a, id, b"hello world\r\n\x1b[?1000h\x1b[?1006h");
    let p = at(&a, id, 0, 0, false);
    mv(&mut a, p);
    let fx = press(&mut a);
    assert_eq!(inputs(&fx), 1, "the program gets the press");
    release(&mut a);
    assert!(!a.panes[&id].sel.active);
    a.set_mods(Mods::SHIFT);
    let fx = press(&mut a);
    assert_eq!(inputs(&fx), 0, "Shift keeps it local");
    let q = at(&a, id, 4, 0, true);
    let fx = mv(&mut a, q);
    assert_eq!(inputs(&fx), 0);
    release(&mut a);
    assert_eq!(a.selected_text().as_deref(), Some("hello"));
}

#[test]
fn copy_pane_copies_the_visible_screen() {
    let (mut a, id) = shell();
    out(&mut a, id, b"alpha\r\nbeta\r\n");
    let fx = a.update(UiEvent::Action(UiAction::CopyPane));
    assert_eq!(wrote(&fx), Some("alpha\nbeta"));
}

#[test]
fn ctrl_click_opens_vetted_links_only_and_confirms_a_mismatched_one() {
    let (mut a, id) = shell();
    out(
        &mut a,
        id,
        b"see https://thegn.dev/x now\r\n\x1b]8;;https://example.com/p\x1b\\docs\x1b]8;;\x1b\\ \x1b]8;;file:///etc/passwd\x1b\\evil\x1b]8;;\x1b\\\r\n",
    );
    // Hovering underlines and turns the pointer into a hand; plain hover opens nothing.
    let url = at(&a, id, 8, 0, false);
    let fx = mv(&mut a, url);
    assert!(
        fx.iter()
            .any(|e| matches!(e, Effect::Cursor(CursorKind::Pointer))),
        "{fx:?}"
    );
    assert_eq!(
        a.link_tooltip().map(|(_, l)| l.url.as_str()),
        Some("https://thegn.dev/x")
    );
    assert!(
        opened(&press(&mut a)).is_empty(),
        "no Ctrl: an ordinary press"
    );
    release(&mut a);
    // Ctrl+click on a plain URL opens it.
    a.set_mods(Mods::CTRL);
    let fx = press(&mut a);
    assert_eq!(opened(&fx), vec!["https://thegn.dev/x"]);
    release(&mut a);
    // An OSC 8 link whose text is not its address: the first click only shows it.
    let docs = at(&a, id, 1, 1, false);
    mv(&mut a, docs);
    let fx = press(&mut a);
    assert!(opened(&fx).is_empty());
    assert!(
        a.notice
            .as_deref()
            .unwrap()
            .contains("https://example.com/p"),
        "{:?}",
        a.notice
    );
    release(&mut a);
    let fx = press(&mut a);
    assert_eq!(
        opened(&fx),
        vec!["https://example.com/p"],
        "the second click confirms"
    );
    release(&mut a);
    // file: never opens, however often it is clicked.
    let evil = at(&a, id, 6, 1, false);
    mv(&mut a, evil);
    for _ in 0..3 {
        let fx = press(&mut a);
        assert!(opened(&fx).is_empty());
        release(&mut a);
    }
    assert!(
        a.notice.as_deref().unwrap().contains("not opened"),
        "{:?}",
        a.notice
    );
}

#[test]
fn the_scrollbar_thumb_drags_the_view_through_history() {
    let (mut a, id) = shell();
    for i in 0..200 {
        out(&mut a, id, format!("line {i}\r\n").as_bytes());
    }
    assert!(a.bar_of(id, false).is_none(), "no bar at the live tail");
    a.update(UiEvent::Action(UiAction::ScrollUp));
    let bar = a.bar_of(id, false).expect("scrolled back: the bar shows");
    let grab = (bar.track.x + 2.0, bar.thumb.y + 1.0);
    mv(&mut a, grab);
    press(&mut a);
    assert!(matches!(a.drag, Some(Drag::Scrollbar { .. })));
    let history = a.panes[&id].term.meta().history_len;
    let c = a.content_of(id).unwrap();
    mv(&mut a, (grab.0, c.y - 500.0));
    assert_eq!(
        a.panes[&id].scrolled, history,
        "dragged to the top: the oldest line"
    );
    mv(&mut a, (grab.0, c.y + c.h + 500.0));
    assert_eq!(
        a.panes[&id].scrolled, 0,
        "dragged to the bottom: the live tail"
    );
    release(&mut a);
    assert!(a.drag.is_none());
}

#[test]
fn smooth_scrolling_keeps_a_remainder_that_settles_to_a_row() {
    let (mut a, id) = shell();
    for i in 0..100 {
        out(&mut a, id, format!("line {i}\r\n").as_bytes());
    }
    let p = at(&a, id, 5, 5, false);
    mv(&mut a, p);
    a.take_damage();
    a.update(UiEvent::Wheel {
        dx: 0.0,
        dy: CELL.1 * 0.4,
        pixels: true,
    });
    assert_eq!(a.panes[&id].scrolled, 0);
    assert!(
        (a.panes[&id].scroll_frac - 0.4).abs() < 1e-3,
        "{}",
        a.panes[&id].scroll_frac
    );
    assert!(
        a.take_damage().0.panes.contains(&id),
        "the glide repaints the pane"
    );
    let due = a
        .next_deadline()
        .expect("a settle timer exists while a remainder does");
    a.update(UiEvent::Deadline { now: due });
    assert_eq!(
        (a.panes[&id].scrolled, a.panes[&id].scroll_frac),
        (0, 0.0),
        "under half a row: back to where it was"
    );
    assert_eq!(a.next_deadline(), None);
    a.update(UiEvent::Wheel {
        dx: 0.0,
        dy: CELL.1 * 0.6,
        pixels: true,
    });
    let due = a.next_deadline().unwrap();
    a.update(UiEvent::Deadline { now: due });
    assert_eq!(
        (a.panes[&id].scrolled, a.panes[&id].scroll_frac),
        (1, 0.0),
        "over half: on to the next row"
    );
    // Forward at the live tail has nowhere to go: no remainder, no timer.
    a.update(UiEvent::Action(UiAction::ScrollBottom));
    a.update(UiEvent::Wheel {
        dx: 0.0,
        dy: -CELL.1 * 0.4,
        pixels: true,
    });
    assert_eq!(a.panes[&id].scroll_frac, 0.0);
    assert_eq!(a.next_deadline(), None);
}

#[test]
fn two_finger_touch_scroll_hits_the_contact_pane_and_scrolls_both_directions() {
    use crate::platform_touch::{TouchEvent, TouchRecognizer, gesture_events};

    fn touch(app: &mut App, recognizer: &mut TouchRecognizer, event: TouchEvent) {
        if let Some(gesture) = recognizer.feed(event) {
            let (events, _) = gesture_events(gesture);
            for event in events {
                app.update(event);
            }
        }
    }

    let (mut a, id) = shell();
    for i in 0..120 {
        out(&mut a, id, format!("line {i}\r\n").as_bytes());
    }
    let content = a.content_of(id).expect("pane content");
    let x = content.x + 40.0;
    let y = content.y + 100.0;
    let sidebar = a.layout().sidebar.expect("sidebar visible");
    a.update(UiEvent::PointerMoved {
        x: sidebar.x + 4.0,
        y: sidebar.y + 4.0,
    });
    let mut recognizer = TouchRecognizer::default();
    touch(
        &mut a,
        &mut recognizer,
        TouchEvent::Start {
            id: 1,
            x,
            y,
            at_ms: 0,
        },
    );
    touch(
        &mut a,
        &mut recognizer,
        TouchEvent::Start {
            id: 2,
            x,
            y: y + 20.0,
            at_ms: 0,
        },
    );
    touch(
        &mut a,
        &mut recognizer,
        TouchEvent::Move {
            id: 1,
            x,
            y: y - 40.0,
            at_ms: 1,
        },
    );
    touch(
        &mut a,
        &mut recognizer,
        TouchEvent::Move {
            id: 2,
            x,
            y: y - 20.0,
            at_ms: 2,
        },
    );
    assert!(
        a.panes[&id].scrolled > 0,
        "touch location scrolls its pane despite stale sidebar pointer"
    );
    let up = a.panes[&id].scrolled;

    touch(
        &mut a,
        &mut recognizer,
        TouchEvent::End {
            id: 1,
            x,
            y: y - 40.0,
            at_ms: 3,
        },
    );
    touch(
        &mut a,
        &mut recognizer,
        TouchEvent::End {
            id: 2,
            x,
            y: y - 20.0,
            at_ms: 3,
        },
    );
    touch(
        &mut a,
        &mut recognizer,
        TouchEvent::Start {
            id: 1,
            x,
            y: y - 40.0,
            at_ms: 4,
        },
    );
    touch(
        &mut a,
        &mut recognizer,
        TouchEvent::Start {
            id: 2,
            x,
            y: y - 20.0,
            at_ms: 4,
        },
    );
    touch(
        &mut a,
        &mut recognizer,
        TouchEvent::Move {
            id: 1,
            x,
            y,
            at_ms: 5,
        },
    );
    touch(
        &mut a,
        &mut recognizer,
        TouchEvent::Move {
            id: 2,
            x,
            y: y + 20.0,
            at_ms: 6,
        },
    );
    assert!(
        a.panes[&id].scrolled < up,
        "opposite touch direction returns toward live output"
    );
}

/// Hold a finger at `from` past the long press, slide it to `to` and lift it.
fn hold_and_drag(a: &mut App, from: (f32, f32), to: (f32, f32)) {
    use crate::platform_touch::{TouchEvent, TouchRecognizer, gesture_events};
    let hold = crate::ui::tokens::touch::LONG_PRESS_MS;
    let mut touch = TouchRecognizer::default();
    touch.feed(TouchEvent::Start {
        id: 1,
        x: from.0,
        y: from.1,
        at_ms: 0,
    });
    let gestures = [
        touch.tick(hold),
        touch.feed(TouchEvent::Move {
            id: 1,
            x: to.0,
            y: to.1,
            at_ms: hold + 10,
        }),
        touch.feed(TouchEvent::End {
            id: 1,
            x: to.0,
            y: to.1,
            at_ms: hold + 20,
        }),
    ];
    for gesture in gestures {
        let (events, _) = gesture_events(gesture.expect("every step is a gesture"));
        for event in events {
            a.update(event);
        }
    }
}

#[test]
fn a_long_press_then_drag_selects_text_and_releases_the_button() {
    let (mut a, id) = shell();
    out(&mut a, id, b"hello world\r\n");
    let from = at(&a, id, 0, 0, false);
    let to = at(&a, id, 4, 0, true);
    hold_and_drag(&mut a, from, to);
    assert_eq!(a.selected_text().as_deref(), Some("hello"));
    assert!(a.drag.is_none(), "the lift released the button");
}

#[test]
fn a_long_press_then_drag_never_presses_a_row_or_its_menu() {
    let (mut a, _) = shell();
    let sidebar = a.layout().sidebar.expect("sidebar visible");
    let (rows, _) = crate::layout::sidebar_rows(&a.rows, sidebar, a.scale);
    let from = (rows[0].x + rows[0].w / 2.0, rows[0].y + rows[0].h / 2.0);
    let tabs = a.tabs.len();
    hold_and_drag(&mut a, from, (from.0, from.1 + 60.0));
    assert!(a.menu.is_some(), "the long press's menu stays open");
    assert!(a.dialog.is_none() && a.drag.is_none());
    assert_eq!(a.tabs.len(), tabs, "nothing was activated");
}

#[test]
fn a_program_title_wins_over_the_session_label() {
    let (mut a, id) = shell();
    assert_eq!(a.panes[&id].display_title(), "s");
    a.update(UiEvent::Net(NetEvent::Term {
        pane: id,
        event: thegn_term::events::TermEvent::Title(Some("vim main.rs".into())),
    }));
    assert_eq!(a.panes[&id].display_title(), "vim main.rs");
}

/// Browser round: a drag started on a pane that did not have keyboard focus
/// used to be swallowed as the focus click. With no program reporting the
/// mouse, the first press selects.
#[test]
fn the_drag_that_also_focuses_selects() {
    let (mut a, id) = shell();
    out(&mut a, id, b"hello world\r\n");
    a.update(UiEvent::Action(UiAction::FocusSidebar));
    assert_eq!(a.focus, Focus::Sidebar);
    drag(&mut a, id, (0, 0), (4, 0));
    assert_eq!(a.selected_text().as_deref(), Some("hello"));
    assert_eq!(a.focus, Focus::Center, "the click still focused the pane");
}

/// The selection reaches the screen: the drag damages the pane, and the pane's
/// view carries the highlighted range the zone draws.
#[test]
fn a_drag_selection_is_published_for_drawing() {
    let (mut a, id) = shell();
    out(&mut a, id, b"hello world\r\n");
    drag(&mut a, id, (0, 0), (4, 0));
    let emu = a.panes[&id].term.lock();
    assert!(
        emu.selection_range().is_some(),
        "the emulator holds the range the view draws"
    );
}
