use std::sync::Arc;

use super::*;
use crate::actions::keymap::default_leader;
use crate::app::{PointerButton, UiEvent};
use crate::demo;
use crate::layout::{self, LayoutInput};
use crate::net::PaneTerm;
use crate::theme::Theme;
use thegn_client::SessionInfo;
use thegn_proto::control_dto::SESSION_PROGRAM_ENV_ALLOWLIST;

const WINDOW: (u32, u32) = (1280, 800);
/// 1280x800 at 8x17 px cells.
const FIT: (u16, u16) = (47, 160);

fn app() -> App {
    let mut a = App::new(Theme::default(), true);
    a.update(UiEvent::Resized {
        width: WINDOW.0,
        height: WINDOW.1,
    });
    a.update(UiEvent::CellSize { w: 8.0, h: 17.0 });
    a.update(UiEvent::Net(NetEvent::worktrees(demo::worktrees())));
    a.update(UiEvent::Net(NetEvent::sessions(demo::sessions())));
    a
}

fn nets(fx: &[Effect]) -> Vec<&NetCmd> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Net(c) => Some(c),
            _ => None,
        })
        .collect()
}

/// Everything sent to a PTY by `fx`, concatenated.
fn input_bytes(fx: &[Effect]) -> Vec<u8> {
    nets(fx)
        .into_iter()
        .filter_map(|c| match c {
            NetCmd::Input { bytes, .. } => Some(bytes.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

fn key(key: Key, mods: Mods) -> UiEvent {
    UiEvent::Key(KeyInput {
        key: Some(key),
        text: None,
        mods,
    })
}

fn typed(c: char) -> UiEvent {
    UiEvent::Key(KeyInput {
        key: Some(Key::Char(c)),
        text: Some(c.to_string()),
        mods: Mods::NONE,
    })
}

/// Enter TUI mode (own session) and answer as the daemon would: the open
/// resolves to `session` and the attach is up. Returns the app, the TUI's pane
/// and its terminal.
fn in_tui(session: &str) -> (App, PaneId, Arc<PaneTerm>) {
    let mut a = app();
    let fx = a.update(UiEvent::Action(UiAction::EnterTuiMode));
    let (pane, term) = nets(&fx)
        .into_iter()
        .find_map(|c| match c {
            NetCmd::Open {
                pane,
                term,
                kind: OpenKind::Tui,
                ..
            } => Some((*pane, term.clone())),
            _ => None,
        })
        .expect("entering opens a TUI session");
    a.update(UiEvent::Net(NetEvent::PaneSession {
        pane,
        session: session.into(),
    }));
    a.update(UiEvent::Net(NetEvent::PaneStatus {
        pane,
        status: PaneStatus::Attached {
            cols: FIT.1,
            rows: FIT.0,
        },
    }));
    (a, pane, term)
}

fn roster_with(a: &mut App, extra: Vec<SessionInfo>) {
    let mut all = demo::sessions();
    all.extend(extra);
    a.update(UiEvent::Net(NetEvent::sessions(all)));
}

fn tui_session(id: &str) -> SessionInfo {
    SessionInfo {
        id: id.into(),
        program: "thegn".into(),
        rows: FIT.0,
        cols: FIT.1,
        ..Default::default()
    }
}

// ---- pure -------------------------------------------------------------------

#[test]
fn the_launch_asks_the_daemon_for_thegn_not_for_a_path() {
    let spec = launch_spec(47, 160, false);
    assert_eq!(
        spec.program, None,
        "an older daemon has no program field to honour"
    );
    assert_eq!(
        spec.argv,
        vec!["thegn".to_string()],
        "a bare name the daemon resolves, never a client path"
    );
    assert!(
        spec.cwd.is_none() && spec.worktree.is_none() && spec.agent.is_none(),
        "everything else is the daemon's choice"
    );
    assert_eq!((spec.rows, spec.cols), (47, 160));
    let env: std::collections::HashMap<_, _> = spec.env.iter().cloned().collect();
    assert_eq!(env["TERM"], "xterm-256color");
    assert_eq!(env["COLORTERM"], "truecolor");
    assert!(env["LC_CTYPE"].to_ascii_lowercase().contains("utf-8"));
    assert_eq!(
        env["THEGN_PROBE_MS"], "0",
        "nothing answers the TUI's DA/XTVERSION probe"
    );
    assert!(
        !env.contains_key("THEGN_SESSION_ID") && !env.contains_key("THEGN_CONTROL_SOCKET"),
        "the daemon's identity keys are its own"
    );
}

#[test]
fn a_daemon_that_advertises_the_program_is_asked_for_it_with_no_argv() {
    let spec = launch_spec(47, 160, true);
    assert_eq!(spec.program, Some(SessionProgram::Tui));
    assert!(
        spec.argv.is_empty(),
        "the daemon refuses `program` together with `argv`"
    );
    assert!(spec.agent.is_none() && spec.cwd.is_none() && spec.worktree.is_none());
    assert_eq!((spec.rows, spec.cols), (47, 160));
    assert!(
        spec.env
            .iter()
            .all(|(k, _)| SESSION_PROGRAM_ENV_ALLOWLIST.contains(&k.as_str())),
        "only terminal-identity keys may ride on a daemon-chosen program"
    );
}

#[test]
fn both_launches_carry_the_same_terminal_identity() {
    assert_eq!(
        launch_spec(10, 20, true).env,
        launch_spec(10, 20, false).env
    );
    assert!(
        launch_env()
            .iter()
            .all(|(k, _)| SESSION_PROGRAM_ENV_ALLOWLIST.contains(&k.as_str())),
        "the fallback env must also pass the allowlist, or an upgrade would start refusing"
    );
}

#[test]
fn the_roster_recognises_a_tui_by_basename() {
    assert!(is_tui_program("thegn"));
    assert!(is_tui_program("/nix/store/abc-thegn/bin/thegn"));
    assert!(!is_tui_program("thegn-gui"));
    assert!(!is_tui_program("sh"));
}

#[test]
fn the_identity_the_tui_sees_detects_as_truecolor_with_basic_glyphs() {
    use thegn_proto::termcaps::{ColorDepth, TermEnv, UnicodeLevel, detect};
    let env = launch_env();
    let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let caps = detect(&TermEnv {
        term: get("TERM"),
        colorterm: get("COLORTERM"),
        term_program: get("TERM_PROGRAM"),
        lc_ctype: get("LC_CTYPE"),
        ..TermEnv::default()
    });
    assert_eq!(caps.color, ColorDepth::Truecolor);
    assert_eq!(
        caps.unicode,
        UnicodeLevel::Basic,
        "no symbol font is bundled: not the Nerd-font level"
    );
    assert!(caps.mouse);
}

#[test]
fn only_the_leader_leaves_and_everything_else_goes_to_the_tui() {
    let leader = default_leader();
    let cs = Mods::CTRL | Mods::SHIFT;
    assert_eq!(route_key(leader, Some(Key::Char(' ')), cs), KeyRoute::Leave);
    // A Mac's Cmd+Shift+Space reads as the Ctrl chord, as in the keymap.
    assert_eq!(
        route_key(leader, Some(Key::Char(' ')), Mods::SUPER | Mods::SHIFT),
        KeyRoute::Leave
    );
    // The chords of the native keymap and of the TUI's own bindings are the TUI's.
    let forwarded = [
        (Key::Char('p'), cs),
        (Key::Char('p'), Mods::CTRL),
        (Key::Char(' '), Mods::CTRL),
        (Key::Char(' '), Mods::NONE),
        (Key::Char('k'), Mods::CTRL),
        (Key::Char('x'), Mods::ALT),
        (Key::Left, Mods::CTRL),
        (Key::Left, cs),
        (Key::F(1), Mods::NONE),
        (Key::Escape, Mods::NONE),
        (Key::Enter, Mods::SHIFT),
        (Key::Char('q'), Mods::NONE),
    ];
    for (k, m) in forwarded {
        assert_eq!(
            route_key(leader, Some(k), m),
            KeyRoute::Forward,
            "{k:?} {m:?}"
        );
    }
    assert_eq!(
        route_key(leader, None, Mods::NONE),
        KeyRoute::Forward,
        "a text-only event is typing"
    );
    // A user who rebinds the leader leaves with the new one.
    let mine = Chord::ch(Mods::ALT, '`');
    assert_eq!(
        route_key(mine, Some(Key::Char('`')), Mods::ALT),
        KeyRoute::Leave
    );
    assert_eq!(route_key(mine, Some(Key::Char(' ')), cs), KeyRoute::Forward);
}

#[test]
fn while_the_tui_owns_the_window_native_layout_actions_do_nothing() {
    for a in [
        UiAction::LeaveTuiMode,
        UiAction::Quit,
        UiAction::ZoomIn,
        UiAction::ZoomOut,
        UiAction::ZoomReset,
        UiAction::Paste,
    ] {
        assert!(allowed_while_active(&a), "{a:?}");
    }
    for a in [
        UiAction::OpenPalette,
        UiAction::NewSession,
        UiAction::SplitRight,
        UiAction::ToggleSidebar,
        UiAction::CloseActiveTab,
        UiAction::KillSession,
        UiAction::AttachSession("x".into()),
    ] {
        assert!(!allowed_while_active(&a), "{a:?}");
    }
}

#[test]
fn how_the_tui_ends_decides_the_notice_and_whether_the_session_is_forgotten() {
    assert_eq!(
        ending(&PaneStatus::Exited(Some(0))),
        Some(("thegn exited (code 0); back in the native UI".into(), true))
    );
    assert_eq!(
        ending(&PaneStatus::Exited(None)),
        Some(("thegn exited; back in the native UI".into(), true))
    );
    assert_eq!(
        ending(&PaneStatus::Error("open: refused".into())),
        Some(("TUI mode ended: open: refused".into(), false))
    );
    for working in [
        PaneStatus::Connecting,
        PaneStatus::Attached { cols: 80, rows: 24 },
        PaneStatus::Reconnecting("x".into()),
    ] {
        assert_eq!(ending(&working), None, "{working:?}");
    }
}

#[test]
fn the_banner_speaks_only_while_something_needs_saying() {
    let up = PaneStatus::Attached { cols: 80, rows: 24 };
    let ok = ConnState::Connected;
    assert_eq!(banner(&up, &ok, "Ctrl+Shift+Space"), None);
    assert_eq!(banner(&up, &ConnState::Demo, "L"), None);
    assert_eq!(
        banner(&PaneStatus::Connecting, &ok, "L").as_deref(),
        Some("Starting thegn…  ·  L returns to the native UI")
    );
    assert_eq!(
        banner(&PaneStatus::Reconnecting("x".into()), &ok, "L").as_deref(),
        Some("Reconnecting to the daemon…  ·  L returns to the native UI")
    );
    assert_eq!(
        banner(&up, &ConnState::Reconnecting("x".into()), "L").as_deref(),
        Some("Reconnecting to the daemon…  ·  L returns to the native UI")
    );
    assert_eq!(
        banner(&up, &ConnState::Failed("refused".into()), "L").as_deref(),
        Some("Daemon unreachable: refused  ·  L returns to the native UI")
    );
}

#[test]
fn fullscreen_stays_clear_of_the_system_bars() {
    let input = LayoutInput {
        size: (1080.0, 2400.0),
        scale: 2.625,
        sidebar: None,
        panel: None,
        tabs: 1,
        bottom_band: 0.0,
        insets: layout::Insets {
            top: 63.0,
            bottom: 840.0,
            ..Default::default()
        },
        shed: layout::ChromeShed::default(),
    };
    let l = fullscreen(layout::compute(&input, None), 7);
    let safe = thegn_gfx::Rect::new(0.0, 63.0, 1080.0, 1497.0);
    assert_eq!(l.panes[0].content, safe);
    assert_eq!((l.masthead.y, l.status.y), (63.0, 1560.0));
}

#[test]
fn fullscreen_gives_the_pane_the_whole_window_and_draws_no_chrome() {
    let input = LayoutInput {
        size: (1280.0, 800.0),
        scale: 1.0,
        sidebar: Some(240.0),
        panel: Some(300.0),
        tabs: 2,
        bottom_band: 0.0,
        insets: layout::Insets::default(),
        shed: layout::ChromeShed::default(),
    };
    let base = layout::compute(&input, None);
    assert!(
        base.sidebar.is_some() && base.panel.is_some() && base.masthead.h > 0.0,
        "the native layout has chrome"
    );
    let l = fullscreen(base, 7);
    assert!(
        l.sidebar.is_none()
            && l.panel.is_none()
            && l.sidebar_edge.is_none()
            && l.panel_edge.is_none()
    );
    assert!(l.splitters.is_empty() && l.tabs.is_empty());
    for r in [
        l.masthead,
        l.tabbar,
        l.center,
        l.status,
        l.new_tab,
        l.mast_palette,
        l.mast_sidebar,
        l.mast_panel,
    ] {
        assert!(r.w == 0.0 || r.h == 0.0, "{r:?} must have no area");
    }
    assert_eq!(l.panes.len(), 1);
    let g = &l.panes[0];
    assert_eq!(g.id, 7);
    assert_eq!(g.content, l.window);
    assert_eq!(g.outer, l.window);
    assert_eq!(g.header.h, 0.0, "no pane header");
}

#[test]
fn the_resize_debounce_trails_the_last_change_with_a_ceiling() {
    let t0 = Instant::now();
    let ms = Duration::from_millis;
    let mut d = Debounce::default();
    assert_eq!(d.deadline(), None, "no timer while idle");
    d.arm((30, 100), t0);
    assert_eq!(d.deadline(), Some(t0 + RESIZE_DEBOUNCE));
    assert_eq!(d.take_due(t0 + ms(10)), None, "not yet");
    // A moving window pushes the deadline out...
    d.arm((31, 100), t0 + ms(60));
    assert_eq!(d.deadline(), Some(t0 + ms(60) + RESIZE_DEBOUNCE));
    // ...but never past the ceiling after the first change.
    for step in 1..=20u32 {
        d.arm(
            (30 + (step % 5) as u16, 100),
            t0 + ms(60 + step as u64 * 50),
        );
    }
    assert!(
        d.deadline().unwrap() <= t0 + RESIZE_MAX_WAIT,
        "{:?}",
        d.deadline()
    );
    let due = d.deadline().unwrap();
    assert_eq!(
        d.take_due(due),
        Some((30 + (20 % 5) as u16, 100)),
        "the latest size wins"
    );
    assert_eq!(d.deadline(), None);
    assert_eq!(d.take_due(due + ms(1000)), None, "applied once");
    // Back at the applied size: nothing to do.
    d.arm((40, 120), t0);
    d.cancel();
    assert_eq!(d.deadline(), None);
}

// ---- the app ----------------------------------------------------------------

#[test]
fn entering_opens_thegn_at_the_window_size_with_the_chrome_hidden() {
    let mut a = app();
    let tabs = a.tabs.len();
    let fx = a.update(UiEvent::Action(UiAction::EnterTuiMode));
    let cmds = nets(&fx);
    let [
        NetCmd::Open {
            rows,
            cols,
            worktree: None,
            kind: OpenKind::Tui,
            ..
        },
    ] = cmds.as_slice()
    else {
        panic!("{cmds:?}")
    };
    assert_eq!(
        (*rows, *cols),
        FIT,
        "sized for the whole window, before it opens"
    );
    assert!(a.tui_active());
    assert_eq!(a.tabs.len(), tabs + 1);
    assert_eq!(a.focus, Focus::Center);
    let l = a.layout();
    assert!(l.sidebar.is_none() && l.panel.is_none());
    assert_eq!(l.panes[0].content, l.window);
    assert!(
        a.tui_banner().unwrap().starts_with("Starting thegn…"),
        "{:?}",
        a.tui_banner()
    );
    // The terminal is expected to run modifyOtherKeys before it says so.
    let pane = a.tui_pane().unwrap();
    assert!(a.panes[&pane].term.modes().extended_keys);
}

#[test]
fn leaving_detaches_restores_the_native_ui_and_keeps_the_session_running() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    let (before_tabs, before_active, before_focus) = (a.tabs.len(), a.active, a.focus);
    assert_eq!((before_tabs, before_active), (1, 0));
    let fx = a.update(UiEvent::Action(UiAction::EnterTuiMode));
    let pane = a.tui_pane().expect("on");
    a.update(UiEvent::Net(NetEvent::PaneSession {
        pane,
        session: "tui-1".into(),
    }));
    let fx2 = a.update(UiEvent::Action(UiAction::LeaveTuiMode));
    assert!(
        fx.iter()
            .all(|e| !matches!(e, Effect::Net(NetCmd::Kill { .. })))
    );
    assert!(
        nets(&fx2)
            .iter()
            .any(|c| matches!(c, NetCmd::Detach { pane: p } if *p == pane)),
        "{fx2:?}"
    );
    assert!(
        !nets(&fx2).iter().any(|c| matches!(c, NetCmd::Kill { .. })),
        "the TUI keeps running"
    );
    assert!(!a.tui_active());
    assert_eq!(
        (a.tabs.len(), a.active, a.focus),
        (before_tabs, before_active, before_focus)
    );
    assert!(!a.panes.contains_key(&pane));
    assert!(a.layout().sidebar.is_some(), "the chrome is back");
    assert!(a.tui_banner().is_none());
    // Leaving when not in the mode is a no-op.
    assert!(nets(&a.update(UiEvent::Action(UiAction::LeaveTuiMode))).is_empty());
}

#[test]
fn entering_again_reattaches_the_remembered_session_while_it_lives() {
    let (mut a, _pane, _term) = in_tui("tui-1");
    roster_with(&mut a, vec![tui_session("tui-0"), tui_session("tui-1")]);
    a.update(UiEvent::Action(UiAction::LeaveTuiMode));
    assert_eq!(a.tui.session(), Some("tui-1"));
    let fx = a.update(UiEvent::Action(UiAction::EnterTuiMode));
    let cmds = nets(&fx);
    let [
        NetCmd::Attach {
            session,
            interactive: true,
            rows,
            cols,
            ..
        },
    ] = cmds.as_slice()
    else {
        panic!("{cmds:?}")
    };
    assert_eq!(session, "tui-1");
    assert_eq!((*rows, *cols), FIT);
}

#[test]
fn a_session_that_has_gone_is_replaced_by_a_fresh_one() {
    let (mut a, _pane, _term) = in_tui("tui-1");
    // The roster says it exited while this client was away.
    roster_with(
        &mut a,
        vec![SessionInfo {
            exited_at_ms: Some(1),
            ..tui_session("tui-1")
        }],
    );
    a.update(UiEvent::Action(UiAction::LeaveTuiMode));
    let fx = a.update(UiEvent::Action(UiAction::EnterTuiMode));
    assert!(
        matches!(
            nets(&fx).as_slice(),
            [NetCmd::Open {
                kind: OpenKind::Tui,
                ..
            }]
        ),
        "{fx:?}"
    );
}

#[test]
fn another_clients_tui_is_never_adopted_unless_chosen() {
    let mut a = app();
    roster_with(&mut a, vec![tui_session("theirs")]);
    let fx = a.update(UiEvent::Action(UiAction::EnterTuiMode));
    assert!(
        matches!(
            nets(&fx).as_slice(),
            [NetCmd::Open {
                kind: OpenKind::Tui,
                ..
            }]
        ),
        "own TUI by default: {fx:?}"
    );
    a.update(UiEvent::Action(UiAction::LeaveTuiMode));
    let fx = a.update(UiEvent::Action(UiAction::EnterTuiModeSession(
        "theirs".into(),
    )));
    let cmds = nets(&fx);
    let [
        NetCmd::Attach {
            session,
            interactive: true,
            ..
        },
    ] = cmds.as_slice()
    else {
        panic!("{cmds:?}")
    };
    assert_eq!(session, "theirs");
}

#[test]
fn the_palette_offers_tui_mode_and_other_live_thegn_sessions() {
    let mut a = app();
    roster_with(
        &mut a,
        vec![
            tui_session("theirs"),
            SessionInfo {
                exited_at_ms: Some(1),
                ..tui_session("old")
            },
            SessionInfo {
                id: "sh".into(),
                program: "zsh".into(),
                ..Default::default()
            },
        ],
    );
    let acts = a.tui_palette_actions();
    assert_eq!(
        acts,
        vec![
            UiAction::EnterTuiMode,
            UiAction::EnterTuiModeSession("theirs".into())
        ]
    );
    a.update(UiEvent::Action(UiAction::OpenPalette));
    let items = &a.palette.as_ref().unwrap().items;
    assert!(
        items
            .iter()
            .any(|i| i.action == UiAction::EnterTuiMode && i.label.starts_with("TUI mode")),
        "{items:?}"
    );
    // Running the entry from the palette enters the mode and closes the palette.
    let at = items
        .iter()
        .position(|i| i.action == UiAction::EnterTuiMode)
        .unwrap();
    let mut fx = Vec::new();
    a.palette_run(Some(at), &mut fx);
    assert!(a.palette.is_none() && a.tui_active());
    assert!(
        matches!(
            nets(&fx).as_slice(),
            [NetCmd::Open {
                kind: OpenKind::Tui,
                ..
            }]
        ),
        "{fx:?}"
    );
}

#[test]
fn the_tui_quitting_returns_to_the_native_ui_with_a_notice_and_forgets_the_session() {
    let (mut a, pane, _term) = in_tui("tui-1");
    let fx = a.update(UiEvent::Net(NetEvent::PaneStatus {
        pane,
        status: PaneStatus::Exited(Some(0)),
    }));
    assert!(!a.tui_active());
    assert!(nets(&fx).iter().any(|c| matches!(c, NetCmd::Detach { .. })));
    assert_eq!(
        a.notice.as_deref(),
        Some("thegn exited (code 0); back in the native UI")
    );
    assert_eq!(
        a.tui.session(),
        None,
        "an exited session is not re-attached"
    );
}

#[test]
fn a_failed_open_leaves_with_the_reason_and_keeps_nothing() {
    let mut a = app();
    let fx = a.update(UiEvent::Action(UiAction::EnterTuiMode));
    let pane = a.tui_pane().unwrap();
    assert_eq!(nets(&fx).len(), 1);
    a.update(UiEvent::Net(NetEvent::PaneStatus {
        pane,
        status: PaneStatus::Error("open: forbidden".into()),
    }));
    assert!(!a.tui_active());
    assert_eq!(a.notice.as_deref(), Some("TUI mode ended: open: forbidden"));
}

#[test]
fn the_leader_key_leaves_and_every_other_key_reaches_the_tui_under_its_modes() {
    let (mut a, pane, term) = in_tui("tui-1");
    // Plain text and the TUI's own chords go to the PTY, not to the keymap.
    assert_eq!(input_bytes(&a.update(typed('a'))), b"a");
    assert_eq!(
        input_bytes(&a.update(key(Key::Char('x'), Mods::ALT))),
        b"\x1bx"
    );
    assert_eq!(
        input_bytes(&a.update(key(Key::Left, Mods::CTRL))),
        b"\x1b[1;5D"
    );
    assert!(a.tui_active(), "the native keymap never saw those");
    // A native chord (the palette) is the TUI's too.
    assert_eq!(
        input_bytes(&a.update(key(Key::Char('k'), Mods::CTRL))),
        b"\x1b[27;5;107~"
    );
    assert!(a.palette.is_none());
    // modifyOtherKeys as the program turns it off again: legacy bytes.
    term.feed(b"\x1b[>4m");
    assert_eq!(
        input_bytes(&a.update(key(Key::Char('k'), Mods::CTRL))),
        b"\x0b"
    );
    // The leader returns to the native UI and sends nothing.
    let fx = a.update(key(Key::Char(' '), Mods::CTRL | Mods::SHIFT));
    assert!(input_bytes(&fx).is_empty());
    assert!(!a.tui_active());
    assert!(!a.panes.contains_key(&pane));
}

#[test]
fn the_touch_control_latch_reaches_the_tui_as_its_ctrl_chord() {
    let (mut a, _pane, _term) = in_tui("tui-1");
    a.update(UiEvent::TouchDevice(true));
    for ev in [typed('k'), UiEvent::Ime("k".into())] {
        a.touch_control = true;
        assert_eq!(input_bytes(&a.update(ev)), b"\x1b[27;5;107~");
        assert!(!a.touch_control);
    }
}

/// The TUI's chords at `modifyOtherKeys` level 2 (what the TUI turns on):
/// what the client sends for each. Rows are `(key, mods, expected bytes)`.
#[test]
fn tui_default_chords_vectors() {
    let (mut a, _pane, term) = in_tui("tui-1");
    term.feed(b"\x1b[>4;2m");
    let (c, s, al, su) = (Mods::CTRL, Mods::SHIFT, Mods::ALT, Mods::SUPER);
    let table: Vec<(Key, Mods, Vec<u8>)> = vec![
        // Ctrl+Space opens the TUI's palette; Ctrl+h/j/k/l move focus.
        (Key::Char(' '), c, b"\x1b[27;5;32~".to_vec()),
        (Key::Char('h'), c, b"\x1b[27;5;104~".to_vec()),
        (Key::Char('j'), c, b"\x1b[27;5;106~".to_vec()),
        (Key::Char('k'), c, b"\x1b[27;5;107~".to_vec()),
        (Key::Char('l'), c, b"\x1b[27;5;108~".to_vec()),
        // Shift stays visible: Ctrl+Shift+letter is its own chord, not Ctrl+letter.
        (Key::Char('p'), c | s, b"\x1b[27;6;80~".to_vec()),
        (Key::Char('P'), c | s, b"\x1b[27;6;80~".to_vec()),
        (Key::Char('1'), c, b"\x1b[27;5;49~".to_vec()),
        (Key::Char('1'), c | al, b"\x1b[27;7;49~".to_vec()),
        // Super is not lost.
        (Key::Char('k'), su, b"\x1b[27;9;107~".to_vec()),
        // Alt+char keeps the ESC prefix every terminal sends.
        (Key::Char('x'), al, b"\x1bx".to_vec()),
        (Key::Char('H'), al | s, b"\x1bH".to_vec()),
        // Arrows and function keys use their xterm forms.
        (Key::Left, c, b"\x1b[1;5D".to_vec()),
        (Key::Right, c | s, b"\x1b[1;6C".to_vec()),
        (Key::Up, c | s, b"\x1b[1;6A".to_vec()),
        (Key::Down, al | s, b"\x1b[1;4B".to_vec()),
        (Key::F(1), Mods::NONE, b"\x1bOP".to_vec()),
        (Key::F(5), s, b"\x1b[15;2~".to_vec()),
        (Key::PageUp, c, b"\x1b[5;5~".to_vec()),
        // Enter, Escape, Tab.
        (Key::Enter, Mods::NONE, b"\r".to_vec()),
        (Key::Enter, s, b"\x1b[13;2u".to_vec()),
        (Key::Escape, Mods::NONE, b"\x1b".to_vec()),
        (Key::Tab, s, b"\x1b[Z".to_vec()),
    ];
    for (k, m, want) in table {
        let ch = match k {
            Key::Char(ch) if m == Mods::NONE || m == s => Some(ch.to_string()),
            _ => None,
        };
        let got = input_bytes(&a.update(UiEvent::Key(KeyInput {
            key: Some(k),
            text: ch,
            mods: m,
        })));
        assert_eq!(got, want, "{k:?} {m:?}: got {got:02x?}");
    }
    // Without the mode (a program that never asked for it) Ctrl+Shift+P is the
    // legacy byte, which is why the mode must be tracked.
    term.feed(b"\x1b[>4m");
    assert_eq!(input_bytes(&a.update(key(Key::Char('p'), c | s))), b"\x10");
}

#[test]
fn pasting_goes_to_the_tui_wrapped_when_it_asked_for_brackets() {
    let (mut a, _pane, term) = in_tui("tui-1");
    term.feed(b"\x1b[?2004h");
    // The paste travels as its own frame (THE-2501); the pane's modes wrap it
    // in brackets when it is written.
    let fx = a.update(UiEvent::Paste("hello".into()));
    let sent = nets(&fx);
    let [NetCmd::Paste { text, .. }] = sent.as_slice() else {
        panic!("one paste frame: {fx:?}");
    };
    assert_eq!(text, "hello");
    assert_eq!(
        thegn_term::input::encode_paste(text, &term.modes()),
        b"\x1b[200~hello\x1b[201~"
    );
}

#[test]
fn native_actions_do_not_act_on_the_hidden_ui() {
    let (mut a, _pane, _term) = in_tui("tui-1");
    let tabs = a.tabs.len();
    for act in [
        UiAction::SplitRight,
        UiAction::NewSession,
        UiAction::OpenPalette,
        UiAction::ToggleSidebar,
        UiAction::CloseActiveTab,
        UiAction::NextTab,
    ] {
        let fx = a.update(UiEvent::Action(act.clone()));
        assert!(nets(&fx).is_empty(), "{act:?} -> {fx:?}");
    }
    assert_eq!(a.tabs.len(), tabs);
    assert!(a.palette.is_none() && a.tui_active());
    // A pending `--session` attach waits: it would switch the active tab under the TUI.
    let fx = a.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    assert!(nets(&fx).is_empty());
}

#[test]
fn the_mouse_reaches_the_tui_as_sgr_reports_anywhere_in_the_window() {
    let (mut a, _pane, term) = in_tui("tui-1");
    term.feed(b"\x1b[?1000h\x1b[?1006h");
    // Where the native masthead would be: it is the TUI's now.
    a.update(UiEvent::PointerMoved { x: 84.0, y: 5.0 });
    let down = a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    });
    assert_eq!(
        input_bytes(&down),
        b"\x1b[<0;11;1M",
        "col 10, row 0 (0-based) -> 11;1"
    );
    let up = a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: false,
    });
    assert_eq!(input_bytes(&up), b"\x1b[<0;11;1m");
    // A wheel notch at the bottom right.
    a.update(UiEvent::PointerMoved {
        x: 1270.0,
        y: 790.0,
    });
    let wheel = a.update(UiEvent::Wheel {
        dx: 0.0,
        dy: 1.0,
        pixels: false,
    });
    assert!(
        !input_bytes(&wheel).is_empty(),
        "a wheel notch is reported to a program that tracks the mouse"
    );
    assert!(a.tui_active() && a.palette.is_none());
}

#[test]
fn the_window_size_reaches_the_pty_once_after_the_debounce() {
    let (mut a, pane, _term) = in_tui("tui-1");
    assert_eq!(
        a.tui_deadline(),
        None,
        "nothing pending at the opening size"
    );
    // A drag across several sizes: no PTY resize while it moves.
    for w in [1200u32, 1100, 1000] {
        let fx = a.update(UiEvent::Resized {
            width: w,
            height: WINDOW.1,
        });
        assert!(
            nets(&fx)
                .iter()
                .all(|c| !matches!(c, NetCmd::Resize { .. })),
            "{fx:?}"
        );
    }
    let due = a
        .tui_deadline()
        .expect("a timer is armed for the trailing resize");
    assert!(
        a.next_deadline().is_some_and(|d| d <= due),
        "the shell's timer covers it"
    );
    assert_eq!(
        a.panes[&pane].sent,
        Some(FIT),
        "the PTY is still at the old size"
    );
    let fx = a.update(UiEvent::Deadline { now: due });
    let cmds = nets(&fx);
    let [
        NetCmd::Resize {
            pane: p,
            rows,
            cols,
        },
    ] = cmds.as_slice()
    else {
        panic!("{cmds:?}")
    };
    assert_eq!(
        (*p, *rows, *cols),
        (pane, 47, 125),
        "1000 px / 8 = 125 columns"
    );
    assert_eq!(a.panes[&pane].sent, Some((47, 125)));
    assert_eq!(a.tui_deadline(), None, "applied once, no timer left");
    assert!(
        nets(&a.update(UiEvent::Deadline {
            now: due + Duration::from_secs(5)
        }))
        .is_empty()
    );
}

#[test]
fn going_back_to_the_applied_size_cancels_the_pending_resize() {
    let (mut a, _pane, _term) = in_tui("tui-1");
    a.update(UiEvent::Resized {
        width: 1000,
        height: WINDOW.1,
    });
    assert!(a.tui_deadline().is_some());
    a.update(UiEvent::Resized {
        width: WINDOW.0,
        height: WINDOW.1,
    });
    assert_eq!(a.tui_deadline(), None);
}

#[test]
fn a_reconnect_shows_the_banner_without_resizing_the_pty() {
    let (mut a, pane, _term) = in_tui("tui-1");
    assert_eq!(a.tui_banner(), None);
    let window = a.layout().window;
    let fx = a.update(UiEvent::Net(NetEvent::PaneStatus {
        pane,
        status: PaneStatus::Reconnecting("lost".into()),
    }));
    assert!(
        nets(&fx)
            .iter()
            .all(|c| !matches!(c, NetCmd::Resize { .. }))
    );
    assert!(
        a.tui_banner()
            .unwrap()
            .starts_with("Reconnecting to the daemon")
    );
    assert_eq!(
        a.layout().panes[0].content,
        window,
        "the banner overlays the last row"
    );
    a.update(UiEvent::Net(NetEvent::PaneStatus {
        pane,
        status: PaneStatus::Attached {
            cols: FIT.1,
            rows: FIT.0,
        },
    }));
    assert_eq!(a.tui_banner(), None);
}

#[test]
fn start_in_tui_mode_waits_for_the_daemon_greeting_and_happens_once() {
    let mut a = App::new(Theme::default(), false);
    a.update(UiEvent::Resized {
        width: WINDOW.0,
        height: WINDOW.1,
    });
    a.update(UiEvent::CellSize { w: 8.0, h: 17.0 });
    a.request_tui_on_start();
    assert!(!a.tui_active(), "nothing before the daemon greets");
    let fx = a.update(UiEvent::Net(NetEvent::Hello {
        server: "box 0.1".into(),
    }));
    assert!(
        matches!(
            nets(&fx).as_slice(),
            [NetCmd::Open {
                kind: OpenKind::Tui,
                ..
            }]
        ),
        "{fx:?}"
    );
    assert!(a.tui_active());
    a.update(UiEvent::Action(UiAction::LeaveTuiMode));
    let fx = a.update(UiEvent::Net(NetEvent::Hello {
        server: "box 0.1".into(),
    }));
    assert!(
        nets(&fx).is_empty(),
        "a reconnect's greeting does not re-enter"
    );
    assert!(!a.tui_active());
}

#[test]
fn an_open_pairing_question_keeps_tui_mode_out() {
    let mut a = app();
    a.update(UiEvent::Net(NetEvent::PairConfirm {
        origin: "https://example.test".into(),
        warnings: vec![],
    }));
    assert!(a.pair.is_some());
    assert!(nets(&a.update(UiEvent::Action(UiAction::EnterTuiMode))).is_empty());
    assert!(!a.tui_active());
}
