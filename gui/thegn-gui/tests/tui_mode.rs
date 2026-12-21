//! TUI mode through the whole view stack: what the window shows when thegn's
//! own TUI has it (`app::tui_mode`), drawn by the real `View` and rasterised
//! by the software renderer.
//!
//! - Goldens: `tests/golden/tui_<state>_<w>x<h>@<scale>.png` (record with
//!   `THEGN_GUI_UPDATE_GOLDEN=1 cargo test -p thegn-gui --test tui_mode`, then
//!   LOOK at the images).
//! - Structure checks that need no golden: no chrome pixel anywhere, the
//!   banner only while it has something to say, the native UI back on leave.

mod common;

use common::{Rig, check_png};
use thegn_gui::actions::UiAction;
use thegn_gui::app::UiEvent;
use thegn_gui::net::{NetEvent, PaneId, PaneStatus};

/// A desktop and the browser test's awkward fractional scale.
const SIZES: [(u32, u32, f32); 2] = [(1280, 800, 1.0), (955, 654, 2.65)];

fn tag(w: u32, h: u32, s: f32) -> String {
    format!("{w}x{h}@{s:.2}")
}

/// Enter TUI mode; the open has not been answered yet ("Starting thegn…").
fn starting(r: &mut Rig) -> PaneId {
    r.act(UiAction::EnterTuiMode);
    r.app.tui_pane().expect("TUI mode is on")
}

/// A frame of thegn's TUI as the daemon would stream it: alternate screen, a
/// title bar, a sidebar column, a status row, mouse and bracketed paste on.
fn tui_frame(r: &mut Rig, pane: PaneId) {
    let (rows, cols) = r.app.panes[&pane].term.size();
    r.update(UiEvent::Net(NetEvent::PaneSession {
        pane,
        session: "tui-0001".into(),
    }));
    r.update(UiEvent::Net(NetEvent::PaneStatus {
        pane,
        status: PaneStatus::Attached { cols, rows },
    }));
    let mut s = String::from("\x1b[?1049h\x1b[?1000h\x1b[?1006h\x1b[?2004h\x1b[>4;2m\x1b[2J\x1b[H");
    s.push_str("\x1b[48;2;15;19;30m\x1b[38;2;90;93;101m \x1b[38;2;45;89;89m\u{fe} \x1b[38;2;200;204;216mthegn\x1b[38;2;46;51;64m v0.1.0-alpha.95\x1b[K\x1b[0m\r\n");
    for (i, line) in [
        "REPOS",
        "  thegn",
        "    merry-stream",
        "    main",
        "  muse",
        "",
        "SESSIONS",
        "  \u{25cf} build-7f3a",
        "  \u{25cb} agent-2c91",
    ]
    .iter()
    .enumerate()
    {
        let colour = if line.starts_with("    merry") {
            "\x1b[1;38;2;120;200;180m"
        } else {
            "\x1b[38;2;150;155;170m"
        };
        s.push_str(&format!("\x1b[{};1H{colour}{line}\x1b[K\x1b[0m", i + 3));
    }
    s.push_str(&format!("\x1b[{rows};1H\x1b[48;2;27;31;46m\x1b[38;2;120;200;180m work \x1b[38;2;150;155;170m ?: help  Ctrl+Space: palette\x1b[K\x1b[0m"));
    r.output(pane, s.as_bytes());
}

fn golden(state: &str, sizes: &[(u32, u32, f32)], build: impl Fn(&mut Rig)) {
    for &(w, h, s) in sizes {
        let mut r = Rig::new(w, h, s);
        build(&mut r);
        r.settle(80);
        let frame = r.cpu();
        assert_eq!((frame.width, frame.height), (w, h));
        check_png("golden", &format!("tui_{state}_{}", tag(w, h, s)), &frame);
    }
}

#[test]
fn starting_is_an_empty_window_with_a_status_line() {
    golden("starting", &SIZES, |r| {
        starting(r);
    });
}

#[test]
fn a_live_tui_has_the_whole_window() {
    golden("live", &SIZES[..1], |r| {
        let pane = starting(r);
        tui_frame(r, pane);
    });
}

#[test]
fn a_dropped_connection_is_a_banner_over_the_last_row() {
    golden("reconnecting", &SIZES[..1], |r| {
        let pane = starting(r);
        tui_frame(r, pane);
        r.update(UiEvent::Net(NetEvent::PaneStatus {
            pane,
            status: PaneStatus::Reconnecting("connection lost".into()),
        }));
    });
}

/// The point of the mode: none of the native chrome is visible. The masthead,
/// sidebar, tab bar and status bar all paint a different fill from the
/// terminal's background, so a corner pixel and a centre pixel of an empty TUI
/// must be the same colour.
#[test]
fn no_native_chrome_is_drawn_in_tui_mode() {
    for &(w, h, s) in &SIZES {
        let mut r = Rig::new(w, h, s);
        let native = {
            r.settle(80);
            r.cpu()
        };
        assert_ne!(
            native.pixel(w - 3, 2),
            native.pixel(w / 2, h / 2),
            "the native UI has a masthead the terminal does not"
        );
        starting(&mut r);
        r.settle(80);
        let f = r.cpu();
        let centre = f.pixel(w / 2, h / 2);
        // (The cursor sits in the top-left cell, so that corner is not sampled.)
        for (x, y) in [
            (w - 3, 2),
            (w / 2, 3),
            (2, h / 2),
            (w - 3, h / 2),
            (w / 3, h / 3),
        ] {
            assert_eq!(
                f.pixel(x, y),
                centre,
                "{}: pixel ({x}, {y}) is not terminal background",
                tag(w, h, s)
            );
        }
    }
}

#[test]
fn leaving_brings_the_native_ui_back_and_the_banner_goes() {
    let mut r = Rig::new(1280, 800, 1.0);
    r.settle(80);
    let native = r.cpu();
    let pane = starting(&mut r);
    tui_frame(&mut r, pane);
    r.settle(80);
    assert!(
        r.app.tui_banner().is_none(),
        "an attached TUI needs no banner"
    );
    r.act(UiAction::LeaveTuiMode);
    r.settle(80);
    assert!(!r.app.tui_active());
    let (max, over) = r.cpu().diff(&native, 0).expect("same size");
    assert_eq!(
        over, 0,
        "the native UI is exactly as it was before (max delta {max})"
    );
}

#[test]
fn the_pane_output_of_a_live_tui_is_a_panes_only_frame() {
    // Output must never recompose chrome, in TUI mode as everywhere (the
    // render-plan contract): the plan after output is an incremental one.
    let mut r = Rig::new(1280, 800, 1.0);
    let pane = starting(&mut r);
    tui_frame(&mut r, pane);
    r.settle(80);
    r.output(pane, b"\x1b[10;10Hhello");
    let plan = r.frame();
    assert!(
        matches!(&plan, thegn_ui_core::render_plan::RenderPlan::Incremental { panes, bars: false, statusbar: false, sidebar: false } if panes == &vec![pane]),
        "{plan:?}"
    );
}
