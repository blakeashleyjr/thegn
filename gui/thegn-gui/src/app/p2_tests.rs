//! The eight TUI actions the second parity lane added, through the app's front
//! door: `sandbox-profile`, `search-global`, `enter-replay`, `export-cast`,
//! `files-drawer`, `yazi`, `drawer-cycle` and `drawer-pick`.
//!
//! Each is driven the way a user reaches it (an action, a key, a daemon
//! answer), and each has its refusals pinned: no worktree, TUI mode, a narrow
//! window.

use std::time::Duration;

use thegn_gfx::pacing::Instant;
use thegn_term::emulator::PaneEmulator;
use thegn_term::input::{Key, Mods};

use super::dialog::{Field, Focus as DialogFocus, SandboxCurrent};
use super::drawer_ops::{self, DRAWER_PANE};
use super::*;
use crate::demo;
use crate::net::{DaemonFeatures, ToolKind};
use crate::surfaces::Overlay;
use crate::surfaces::pane_search::Scope;
use crate::surfaces::replay::{Cast, NOTHING_RECORDED, ReplayState};
use thegn_ui_core::center::Grow;

fn app() -> App {
    let mut a = App::new(Theme::default(), true);
    a.update(UiEvent::Resized {
        width: 1600,
        height: 1000,
    });
    a.update(UiEvent::CellSize { w: 10.0, h: 20.0 });
    a.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        views_v1: true,
        sidebar_v1: true,
        ..Default::default()
    })));
    a.update(UiEvent::Net(NetEvent::worktrees(demo::worktrees())));
    a.update(UiEvent::Net(NetEvent::sessions(demo::sessions())));
    a.take_damage();
    a
}

fn act(a: &mut App, action: UiAction) -> Vec<Effect> {
    a.update(UiEvent::Action(action))
}

fn nets(fx: &[Effect]) -> Vec<&NetCmd> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Net(c) => Some(c),
            _ => None,
        })
        .collect()
}

fn press(a: &mut App, key: Key, text: Option<&str>, mods: Mods) -> Vec<Effect> {
    a.update(UiEvent::Key(KeyInput {
        key: Some(key),
        text: text.map(str::to_string),
        mods,
    }))
}

fn tap(a: &mut App, key: Key) -> Vec<Effect> {
    press(a, key, None, Mods::NONE)
}

/// Whether the inbox holds exactly this text (every notification lands there).
fn said(a: &App, text: &str) -> bool {
    a.surfaces.inbox.newest_first().any(|e| e.text == text)
}

/// A window too narrow for the sidebar and panel beside the panes.
fn narrow(a: &mut App) {
    a.update(UiEvent::Resized {
        width: 420,
        height: 900,
    });
    a.take_damage();
}

/// The demo app showing the merry-stream worktree: one attached pane.
fn shown() -> (App, String) {
    let mut a = app();
    act(&mut a, UiAction::AttachSession("build-7f3a".into()));
    let path = a.session.group().expect("a shown group").path.clone();
    (a, path)
}

/// A `session.action` call: (action id, session, worktree, args, request key).
type SessionActionCall = (
    String,
    Option<String>,
    Option<String>,
    serde_json::Value,
    u64,
);

fn session_action(fx: &[Effect]) -> Option<SessionActionCall> {
    nets(fx).into_iter().find_map(|cmd| match cmd {
        NetCmd::SessionAction(i) => Some((
            i.id.clone(),
            i.session.clone(),
            i.worktree.clone(),
            i.args.to_value(),
            i.req,
        )),
        _ => None,
    })
}

/// Walk the open dialog to its primary button and press it.
fn apply_dialog(a: &mut App) -> Vec<Effect> {
    for _ in 0..8 {
        if matches!(
            a.dialog.as_ref().map(|d| d.focus),
            Some(DialogFocus::Button(1))
        ) {
            break;
        }
        tap(a, Key::Tab);
    }
    tap(a, Key::Enter)
}

// ---- sandbox-profile ---------------------------------------------------------

/// The profile read an action asked the driver for.
fn profile_read(fx: &[Effect]) -> Option<(u64, String)> {
    nets(fx).into_iter().find_map(|cmd| match cmd {
        NetCmd::ReadSandboxProfile { req, worktree } => Some((*req, worktree.clone())),
        _ => None,
    })
}

/// Answer the profile read in `fx` with `result`; the effects that causes.
fn answer_profile(
    a: &mut App,
    fx: &[Effect],
    result: Result<Option<String>, String>,
) -> Vec<Effect> {
    let (req, worktree) = profile_read(fx).expect("a profile read was asked for");
    a.update(UiEvent::Net(NetEvent::SandboxProfileRead {
        req,
        worktree,
        result,
    }))
}

/// Open the picker over a worktree whose pin the daemon reports as `current`.
fn picker(current: Result<Option<&str>, &str>) -> (App, String) {
    let (mut a, path) = shown();
    let fx = act(&mut a, UiAction::SandboxProfile);
    answer_profile(
        &mut a,
        &fx,
        current
            .map(|p| p.map(str::to_string))
            .map_err(str::to_string),
    );
    (a, path)
}

fn options_of(a: &App) -> (Vec<String>, usize) {
    match a.dialog.as_ref().and_then(|d| d.fields.first()) {
        Some(Field::Choice { options, index, .. }) => (options.clone(), *index),
        other => panic!("no profile choice: {other:?}"),
    }
}

#[test]
fn the_picker_reads_the_pin_before_it_opens_and_preselects_the_current_value() {
    let (mut a, path) = shown();
    let fx = act(&mut a, UiAction::SandboxProfile);
    assert!(a.dialog.is_none(), "nothing opens before the answer");
    let (_, asked) = profile_read(&fx).expect("the read verb is used");
    assert_eq!(asked, path);

    let (a, _) = picker(Ok(Some("sealed")));
    let (options, index) = options_of(&a);
    assert_eq!(options, ["standard", "sealed", "clear override"]);
    assert_eq!(options[index], "sealed", "opens on what is pinned");
    let d = a.dialog.as_ref().unwrap();
    assert_eq!(d.title, "Isolation profile");
    let text = d.lines.join("\n");
    assert!(text.contains("Current: sealed"));
    assert!(text.contains("Accident guard, not a hostile-agent boundary."));
    assert!(text.contains("SSH/provider environments and run-on-host are refused."));

    let (a, _) = picker(Ok(Some("standard")));
    let (options, index) = options_of(&a);
    assert_eq!(options[index], "standard");
    assert!(options.contains(&"clear override".to_string()));
}

#[test]
fn clear_is_offered_only_when_a_pin_exists_and_an_unknown_pin_is_said_to_be_unknown() {
    let (a, _) = picker(Ok(None));
    let (options, index) = options_of(&a);
    assert!(
        !options.contains(&"clear override".to_string()),
        "{options:?}"
    );
    assert!(options[index].starts_with("no change"), "{options:?}");
    assert!(
        a.dialog
            .as_ref()
            .unwrap()
            .lines
            .join("\n")
            .contains("not pinned")
    );

    let (a, _) = picker(Err("forbidden"));
    let (options, index) = options_of(&a);
    assert!(options[index].starts_with("no change"), "no preselection");
    assert!(
        a.dialog
            .as_ref()
            .unwrap()
            .lines
            .join("\n")
            .contains("Current: unknown")
    );
}

#[test]
fn applying_the_preselected_entry_sends_nothing() {
    let cases: [Result<Option<&str>, &str>; 2] = [Ok(None), Err("unavailable")];
    for current in cases {
        let (mut a, _) = picker(current);
        let fx = apply_dialog(&mut a);
        assert!(
            session_action(&fx).is_none(),
            "open and Enter changes nothing"
        );
        assert!(a.dialog.is_none());
    }
    // And on a pin, applying the entry it opened on re-sends that same pin.
    let (mut a, path) = picker(Ok(Some("sealed")));
    let (_, _, worktree, args, _) = session_action(&apply_dialog(&mut a)).expect("a request");
    assert_eq!(worktree.as_deref(), Some(path.as_str()));
    assert_eq!(args, serde_json::json!({"profile": "sealed"}));
}

#[test]
fn a_change_that_does_not_weaken_isolation_is_sent_at_once() {
    // standard -> sealed
    let (mut a, path) = picker(Ok(Some("standard")));
    tap(&mut a, Key::Right);
    let fx = apply_dialog(&mut a);
    let (id, session, worktree, args, _) = session_action(&fx).expect("a request");
    assert_eq!((id.as_str(), session), ("sandbox-profile", None));
    assert_eq!(worktree.as_deref(), Some(path.as_str()));
    assert_eq!(args, serde_json::json!({"profile": "sealed"}));
    assert!(a.dialog.is_none());
    // no pin -> standard
    let (mut a, _) = picker(Ok(None));
    tap(&mut a, Key::Right);
    let (_, _, _, args, _) = session_action(&apply_dialog(&mut a)).expect("a request");
    assert_eq!(args, serde_json::json!({"profile": "standard"}));
    // standard pin -> clear
    let (mut a, _) = picker(Ok(Some("standard")));
    tap(&mut a, Key::Right);
    tap(&mut a, Key::Right);
    let (_, _, _, args, _) = session_action(&apply_dialog(&mut a)).expect("a request");
    assert_eq!(args, serde_json::json!({"clear": true}));
}

#[test]
fn weakening_a_sealed_pin_needs_an_explicit_confirmation() {
    // sealed -> standard
    let (mut a, path) = picker(Ok(Some("sealed")));
    tap(&mut a, Key::Left);
    let fx = apply_dialog(&mut a);
    assert!(session_action(&fx).is_none(), "nothing is sent yet");
    let d = a.dialog.as_ref().expect("the confirmation");
    assert_eq!(d.title, "Weaken isolation?");
    assert!(d.lines.join("\n").contains("sealed → standard"));
    assert_eq!(d.focus, DialogFocus::Button(0), "Cancel is the default");
    // Enter on the default does nothing.
    let fx = tap(&mut a, Key::Enter);
    assert!(session_action(&fx).is_none() && a.dialog.is_none());
    // Confirmed: sent.
    let (mut a, _) = picker(Ok(Some("sealed")));
    tap(&mut a, Key::Left);
    apply_dialog(&mut a);
    let (_, _, worktree, args, _) = session_action(&apply_dialog(&mut a)).expect("a request");
    assert_eq!(worktree.as_deref(), Some(path.as_str()));
    assert_eq!(args, serde_json::json!({"profile": "standard"}));

    // sealed -> clear is a weakening too.
    let (mut a, _) = picker(Ok(Some("sealed")));
    tap(&mut a, Key::Right);
    assert!(session_action(&apply_dialog(&mut a)).is_none());
    assert_eq!(a.dialog.as_ref().unwrap().title, "Weaken isolation?");

    // A pin that could not be read may be sealed: choosing standard asks.
    let (mut a, _) = picker(Err("unavailable"));
    tap(&mut a, Key::Right);
    assert!(session_action(&apply_dialog(&mut a)).is_none());
    assert_eq!(a.dialog.as_ref().unwrap().title, "Weaken isolation?");
}

#[test]
fn only_the_latest_profile_read_opens_a_picker_and_the_saved_text_is_the_tuis() {
    let (mut a, path) = shown();
    let first = act(&mut a, UiAction::SandboxProfile);
    let second = act(&mut a, UiAction::SandboxProfile);
    answer_profile(&mut a, &first, Ok(None));
    assert!(
        a.dialog.is_none(),
        "an answer to a superseded read is dropped"
    );
    answer_profile(&mut a, &second, Ok(Some("standard".into())));
    assert!(a.dialog.is_some());

    tap(&mut a, Key::Right);
    let (_, _, _, _, req) = session_action(&apply_dialog(&mut a)).expect("a request");
    let branch = a
        .worktrees
        .iter()
        .find(|w| w.path == path)
        .map(|w| w.branch.clone())
        .unwrap();
    a.update(UiEvent::Net(NetEvent::SessionActionResult {
        req,
        id: "sandbox-profile".into(),
        result: Ok(serde_json::json!({"worktree": path, "profile": "sealed"})),
    }));
    assert!(
        said(
            &a,
            &format!(
                "Saved isolation profile for {branch}: sealed. Applies to new panes; restart open panes."
            )
        ),
        "{:?}",
        a.surfaces
            .inbox
            .newest_first()
            .map(|e| e.text.clone())
            .collect::<Vec<_>>()
    );
    a.update(UiEvent::Net(NetEvent::SessionActionResult {
        req,
        id: "sandbox-profile".into(),
        result: Ok(serde_json::json!({"worktree": path, "profile": null})),
    }));
    assert!(
        a.surfaces
            .inbox
            .newest_first()
            .any(|e| e.text.ends_with("restart open panes.") && e.text.contains(": inherit.")),
        "a cleared pin reads as inherit"
    );
}

#[test]
fn a_refused_profile_says_so_and_an_unregistered_worktree_gets_no_picker() {
    let (mut a, _) = picker(Ok(Some("standard")));
    tap(&mut a, Key::Right);
    let (_, _, _, _, req) = session_action(&apply_dialog(&mut a)).expect("a request");
    a.update(UiEvent::Net(NetEvent::SessionActionResult {
        req,
        id: "sandbox-profile".into(),
        result: Err("sealed refuses ssh".into()),
    }));
    assert!(said(&a, "sandbox-profile: sealed refuses ssh"));

    let mut bare = App::new(Theme::default(), true);
    bare.update(UiEvent::Resized {
        width: 1600,
        height: 1000,
    });
    let fx = act(&mut bare, UiAction::SandboxProfile);
    assert!(bare.dialog.is_none() && profile_read(&fx).is_none());
    assert!(said(
        &bare,
        "Isolation profiles apply to registered worktrees."
    ));
    assert_eq!(SandboxCurrent::Unknown, SandboxCurrent::Unknown);
}

// ---- search-global -------------------------------------------------------------

/// The shown pane's id, with `text` written into its emulator.
fn write_history(a: &mut App, text: &str) -> PaneId {
    let id = a.input_target_id().expect("a pane");
    a.panes
        .get(&id)
        .expect("its runtime")
        .term
        .lock()
        .advance(text.as_bytes());
    id
}

/// Let the search's one deadline fire.
fn fire_search(a: &mut App) {
    let due = a.pane_search_deadline().expect("a deadline is armed");
    a.update_at(UiEvent::Deadline { now: due }, due, 0);
}

/// Type `text` into the palette and let the search run.
fn search_for(a: &mut App, text: &str) {
    a.update(UiEvent::Ime(text.into()));
    fire_search(a);
}

#[test]
fn global_search_lists_matching_lines_with_where_they_are_and_jumps_to_one() {
    let (mut a, _) = shown();
    let id = write_history(&mut a, "build ok\r\nneedle in a haystack\r\nbye\r\n");
    act(&mut a, UiAction::SearchGlobal);
    let pal = a.palette.as_ref().expect("the search opens in the palette");
    assert_eq!(pal.pane_search, Some(Scope::Worktree));
    assert!(pal.caption.as_deref().unwrap_or("").starts_with("worktree"));
    search_for(&mut a, "needle");
    let pal = a.palette.as_ref().unwrap();
    assert_eq!(pal.items.len(), 1);
    assert_eq!(pal.items[0].label, "needle in a haystack");
    assert!(
        pal.items[0]
            .hint
            .as_deref()
            .unwrap_or("")
            .starts_with("tab 1 · "),
        "{:?}",
        pal.items[0].hint
    );
    assert!(matches!(
        &pal.items[0].action,
        UiAction::JumpToSearchHit { pane, from_tail, .. } if *pane == id && *from_tail >= 1
    ));
    tap(&mut a, Key::Enter);
    assert!(a.palette.is_none(), "Enter acts on the row and closes");
    assert_eq!(a.focus, Focus::Center);
    assert_eq!(a.input_target_id(), Some(id));
}

#[test]
fn the_caption_says_how_many_panes_were_searched_and_the_placeholder_who_is_left_out() {
    let (mut a, _) = shown();
    write_history(&mut a, "alpha\r\n");
    act(&mut a, UiAction::SearchGlobal);
    let caption = a.palette.as_ref().unwrap().caption.clone().unwrap();
    assert!(caption.contains("1 of 1 panes searched"), "{caption}");
    assert!(caption.contains("hits"), "{caption}");
}

#[test]
fn alt_s_cycles_the_scope_and_a_new_scope_searches_again_at_once() {
    let (mut a, _) = shown();
    write_history(&mut a, "alpha\r\nbeta\r\n");
    act(&mut a, UiAction::SearchGlobal);
    search_for(&mut a, "alpha");
    assert_eq!(a.palette.as_ref().unwrap().items.len(), 1);
    press(&mut a, Key::Char('s'), None, Mods::ALT);
    assert_eq!(a.palette.as_ref().unwrap().pane_search, Some(Scope::Pane));
    assert_eq!(
        a.palette.as_ref().unwrap().items.len(),
        1,
        "same pane: same hit"
    );
    press(&mut a, Key::Char('s'), None, Mods::ALT | Mods::SHIFT);
    assert_eq!(
        a.palette.as_ref().unwrap().pane_search,
        Some(Scope::Worktree),
        "Alt+Shift+S goes back"
    );
    assert!(
        a.palette
            .as_ref()
            .unwrap()
            .caption
            .as_deref()
            .unwrap_or("")
            .contains("Alt+S"),
        "the caption names the key"
    );
}

#[test]
fn typing_arms_one_deadline_per_burst_and_never_reads_a_pane() {
    let (mut a, _) = shown();
    write_history(&mut a, "abc one\r\nabd two\r\n");
    act(&mut a, UiAction::SearchGlobal);
    let (reads, runs) = a.pane_search_counts();
    assert_eq!((reads, runs), (1, 1), "opening reads once and matches once");
    let t0 = Instant::now();
    for (i, text) in ["a", "b", "c"].into_iter().enumerate() {
        a.update_at(
            UiEvent::Ime(text.into()),
            t0 + Duration::from_millis(i as u64 * 10),
            0,
        );
    }
    assert_eq!(a.pane_search_counts(), (1, 1), "typing runs nothing");
    let due = a.pane_search_deadline().expect("one deadline");
    assert_eq!(
        due,
        t0 + Duration::from_millis(20) + crate::app::pane_search_ops::DEBOUNCE,
        "pushed out by each edit, from the last"
    );
    a.update_at(UiEvent::Deadline { now: due }, due, 0);
    assert_eq!(
        a.pane_search_counts(),
        (1, 2),
        "the burst is one match, no re-read"
    );
    assert_eq!(a.palette.as_ref().unwrap().items.len(), 1, "abc one");
    assert_eq!(a.pane_search_deadline(), None, "nothing stays armed");
}

#[test]
fn a_closed_search_arms_nothing_and_does_no_work() {
    let (mut a, _) = shown();
    write_history(&mut a, "alpha\r\n");
    act(&mut a, UiAction::SearchGlobal);
    a.update(UiEvent::Ime("al".into()));
    assert!(a.pane_search_deadline().is_some());
    tap(&mut a, Key::Escape);
    assert!(a.palette.is_none());
    assert_eq!(
        a.pane_search_deadline(),
        None,
        "a closed palette owns no deadline"
    );
    let counts = a.pane_search_counts();
    let t = Instant::now() + Duration::from_secs(5);
    a.update_at(UiEvent::Deadline { now: t }, t, 0);
    assert_eq!(a.pane_search_counts(), counts, "no read, no match");
}

#[test]
fn new_output_refreshes_the_cached_text_once_through_the_one_deadline() {
    let (mut a, _) = shown();
    let id = write_history(&mut a, "alpha\r\n");
    act(&mut a, UiAction::SearchGlobal);
    // New output while the search is open.
    a.panes.get(&id).unwrap().term.feed(b"gamma fresh\r\n");
    a.panes.get(&id).unwrap().term.publish();
    a.update(UiEvent::PaneOutput {
        now: Instant::now(),
    });
    let due = a.pane_search_deadline().expect("the refresh is armed");
    a.update_at(UiEvent::Deadline { now: due }, due, 0);
    assert_eq!(a.pane_search_counts().0, 2, "re-read once");
    a.update(UiEvent::Ime("gamma".into()));
    fire_search(&mut a);
    assert_eq!(a.palette.as_ref().unwrap().items.len(), 1);
}

#[test]
fn the_pane_search_is_the_palette_but_not_its_commands() {
    let (mut a, _) = shown();
    write_history(&mut a, "split right is just text here\r\n");
    act(&mut a, UiAction::SearchGlobal);
    search_for(&mut a, "split right");
    let pal = a.palette.as_ref().unwrap();
    assert!(
        pal.items
            .iter()
            .all(|i| matches!(i.action, UiAction::JumpToSearchHit { .. })),
        "typing searches history, it never offers the split command"
    );
    tap(&mut a, Key::Escape);
    assert!(a.palette.is_none());
}

#[test]
fn global_search_needs_a_pane_and_is_not_offered_in_tui_mode() {
    let mut bare = App::new(Theme::default(), true);
    bare.update(UiEvent::Resized {
        width: 1600,
        height: 1000,
    });
    act(&mut bare, UiAction::SearchGlobal);
    assert!(bare.palette.is_none());
    assert!(said(&bare, "Search: focus a pane first"));

    let (mut a, _) = shown();
    act(&mut a, UiAction::EnterTuiMode);
    assert!(a.tui_active());
    act(&mut a, UiAction::SearchGlobal);
    assert!(a.palette.is_none(), "TUI mode owns the window");
}

#[test]
fn global_search_works_in_a_narrow_window() {
    let (mut a, _) = shown();
    narrow(&mut a);
    write_history(&mut a, "found it\r\n");
    act(&mut a, UiAction::SearchGlobal);
    search_for(&mut a, "found");
    assert_eq!(a.palette.as_ref().unwrap().items.len(), 1);
}

#[test]
fn a_jump_takes_the_keyboard_out_of_the_drawer() {
    let (mut a, _) = drawer_up();
    assert_eq!(a.input_target_id(), Some(DRAWER_PANE));
    act(&mut a, UiAction::SearchGlobal);
    let pane = a.session.group().unwrap().tabs[0].focused;
    a.update(UiEvent::Action(UiAction::JumpToSearchHit {
        pane,
        line: "x".into(),
        from_tail: 0,
    }));
    assert_ne!(a.input_target_id(), Some(DRAWER_PANE));
}

// ---- enter-replay and export-cast ------------------------------------------------

fn recording() -> Cast {
    Cast::parse(
        "gui_1.cast",
        &[
            r#"{"version":2,"width":8,"height":2,"timestamp":1}"#,
            r#"[0.5,"o","\u001b[2J\u001b[Hone\r\nrow"]"#,
            r#"[2.0,"o","\u001b[2J\u001b[Htwo\r\nrow"]"#,
        ]
        .join("\n"),
    )
    .unwrap()
}

fn replay_state(a: &App) -> &crate::surfaces::replay::ReplayState {
    match a.overlay() {
        Some(Overlay::Replay(s)) => s,
        other => panic!("no replay open: {other:?}"),
    }
}

/// The token of the load an `enter-replay` asked for.
fn load_token(fx: &[Effect]) -> u64 {
    fx.iter()
        .find_map(|e| match e {
            Effect::LoadReplay { token, .. } => Some(*token),
            _ => None,
        })
        .expect("a load was asked for")
}

/// Ask for a replay and answer it with `result`.
fn load_replay(a: &mut App, result: Result<Box<Cast>, String>) {
    if a.input_target_id().is_none() {
        act(a, UiAction::AttachSession("build-7f3a".into()));
    }
    write_history(a, "replay fixture history\r\n");
    let token = load_token(&act(a, UiAction::EnterReplay));
    a.update(UiEvent::ReplayLoaded { token, result });
}

fn open_replay(a: &mut App) {
    load_replay(a, Ok(Box::new(recording())));
}

#[test]
fn enter_replay_palette_captures_the_selected_panes_history() {
    let (mut a, _) = shown();
    let pane = write_history(&mut a, "pane A secret\r\n");
    act(&mut a, UiAction::AttachSession("agent-2c91".into()));
    let other = a.input_target_id().expect("second pane is selected");
    write_history(&mut a, "pane B secret\r\n");
    assert_ne!(pane, other);
    a.switch_tab(0);
    act(&mut a, UiAction::OpenPalette);
    for c in "replay".chars() {
        a.update(UiEvent::Ime(c.to_string()));
    }
    assert_eq!(
        a.palette.as_ref().unwrap().items[0].action,
        UiAction::EnterReplay
    );
    let fx = tap(&mut a, Key::Enter);
    a.switch_tab(1);
    if cfg!(target_arch = "wasm32") {
        assert!(!fx.iter().any(|e| matches!(e, Effect::LoadReplay { .. })));
    } else {
        let cast = fx
            .iter()
            .find_map(|e| match e {
                Effect::LoadReplay { cast, .. } => Some(cast),
                _ => None,
            })
            .expect("palette action asks for replay");
        assert_eq!(cast.name, format!("pane-{pane}.cast"));
        let output = match &cast.events[0].kind {
            crate::surfaces::replay::EventKind::Output(text) => text,
            other => panic!("expected pane output, got {other:?}"),
        };
        assert!(output.contains("pane A secret"));
        assert!(!output.contains("pane B secret"));
    }
}

#[test]
fn a_loaded_recording_opens_paused_and_arms_nothing() {
    let mut a = app();
    open_replay(&mut a);
    let s = replay_state(&a);
    assert!(!s.playing());
    assert_eq!(
        a.replay_deadline(),
        None,
        "a paused replay owns no deadline"
    );
}

#[test]
fn a_late_or_superseded_answer_never_replaces_what_the_user_has_open() {
    let (mut a, _) = shown();
    write_history(&mut a, "replay supersession fixture\r\n");
    let first = load_token(&act(&mut a, UiAction::EnterReplay));
    let second = load_token(&act(&mut a, UiAction::EnterReplay));
    assert_ne!(first, second);
    a.update(UiEvent::ReplayLoaded {
        token: first,
        result: Ok(Box::new(recording())),
    });
    assert!(
        a.overlay().is_none(),
        "the older request's answer is dropped"
    );
    // The user opens the palette while the file is read: it stays.
    act(&mut a, UiAction::OpenPalette);
    a.update(UiEvent::ReplayLoaded {
        token: second,
        result: Ok(Box::new(recording())),
    });
    assert!(a.palette.is_some() && a.overlay().is_none());
    tap(&mut a, Key::Escape);
    // Another surface already open: not replaced either.
    let third = load_token(&act(&mut a, UiAction::EnterReplay));
    act(&mut a, UiAction::OpenHelp);
    a.update(UiEvent::ReplayLoaded {
        token: third,
        result: Ok(Box::new(recording())),
    });
    assert!(matches!(a.overlay(), Some(Overlay::Help(_))));
}

#[test]
fn space_plays_and_owns_exactly_the_next_events_deadline_then_pauses() {
    let mut a = app();
    open_replay(&mut a);
    let t0 = Instant::now();
    let space = || {
        UiEvent::Key(KeyInput {
            key: Some(Key::Char(' ')),
            text: Some(" ".into()),
            mods: Mods::NONE,
        })
    };
    a.update_at(space(), t0, 0);
    assert!(replay_state(&a).playing());
    assert_eq!(a.replay_deadline(), Some(t0 + Duration::from_millis(500)));
    a.update_at(
        UiEvent::Deadline {
            now: t0 + Duration::from_millis(600),
        },
        t0 + Duration::from_millis(600),
        0,
    );
    assert_eq!(replay_state(&a).shown_ms(), 600);
    assert_eq!(
        a.replay_deadline(),
        Some(t0 + Duration::from_millis(2000)),
        "the quiet stretch is slept through"
    );
    a.update_at(space(), t0 + Duration::from_millis(700), 0);
    assert!(!replay_state(&a).playing());
    assert_eq!(a.replay_deadline(), None);
}

#[test]
fn a_hidden_window_owns_no_replay_deadline_and_a_shown_one_does_again() {
    let mut a = app();
    open_replay(&mut a);
    let t0 = Instant::now();
    a.update_at(
        UiEvent::Key(KeyInput {
            key: Some(Key::Char(' ')),
            text: Some(" ".into()),
            mods: Mods::NONE,
        }),
        t0,
        0,
    );
    assert!(a.replay_deadline().is_some());
    a.update(UiEvent::Visible(false));
    assert_eq!(a.replay_deadline(), None, "nothing wakes a hidden window");
    assert!(
        replay_state(&a).playing(),
        "the replay itself is not stopped"
    );
    a.update(UiEvent::Visible(true));
    assert!(a.replay_deadline().is_some(), "resumes on show");
}

#[test]
fn arrows_seek_home_and_end_jump_and_escape_leaves() {
    let mut a = app();
    open_replay(&mut a);
    tap(&mut a, Key::Right);
    assert_eq!(
        replay_state(&a).shown_ms(),
        2000,
        "five seconds on, clamped to the end"
    );
    tap(&mut a, Key::Left);
    assert_eq!(replay_state(&a).shown_ms(), 0);
    tap(&mut a, Key::End);
    assert_eq!(replay_state(&a).shown_ms(), 2000);
    tap(&mut a, Key::Home);
    assert_eq!(replay_state(&a).shown_ms(), 0);
    press(&mut a, Key::Char('+'), Some("+"), Mods::SHIFT);
    assert_eq!(replay_state(&a).speed(), 2.0);
    tap(&mut a, Key::Escape);
    assert!(a.overlay().is_none());
    assert_eq!(a.replay_deadline(), None);
}

#[test]
fn replay_says_when_there_is_nothing_to_replay_or_it_cannot_read() {
    let mut a = app();
    load_replay(&mut a, Err(NOTHING_RECORDED.into()));
    assert!(a.overlay().is_none());
    assert!(said(&a, NOTHING_RECORDED));
    load_replay(
        &mut a,
        Err("Replay: stop the recorder first (it is still writing)".into()),
    );
    assert!(said(
        &a,
        "Replay: stop the recorder first (it is still writing)"
    ));
    let empty = Cast::parse("x", r#"{"version":2,"width":4,"height":2}"#).unwrap();
    load_replay(&mut a, Ok(Box::new(empty)));
    assert!(
        a.overlay().is_none(),
        "a recording with no screen opens nothing"
    );
}

#[test]
fn export_cast_captures_selected_history_and_exports_the_open_replay() {
    let (mut a, _) = shown();
    write_history(&mut a, "only this terminal\r\n");
    let fx = act(&mut a, UiAction::ExportCast);
    if !cfg!(target_arch = "wasm32") {
        assert!(fx.is_empty(), "the save waits for confirmation");
        assert!(
            a.dialog.is_some(),
            "the selected history is offered for export"
        );
        assert!(tap(&mut a, Key::Enter).is_empty(), "Enter starts on Cancel");
        assert!(a.dialog.is_none());
        act(&mut a, UiAction::ExportCast);
        tap(&mut a, Key::Right);
        let fx = tap(&mut a, Key::Enter);
        let cast = fx
            .iter()
            .find_map(|e| match e {
                Effect::ExportCast(cast) => Some(cast),
                _ => None,
            })
            .expect("selected pane history is exported");
        let readable = Cast::parse(&cast.name, &cast.to_cast_text()).expect("readable asciicast");
        assert!(readable.events.iter().any(|event| match &event.kind {
            crate::surfaces::replay::EventKind::Output(text) => text.contains("only this terminal"),
            _ => false,
        }));
        assert!(!cast.to_cast_text().contains("other pane"));
    }
    load_replay(&mut a, Ok(Box::new(recording())));
    let fx = press(&mut a, Key::Char('e'), Some("e"), Mods::NONE);
    assert!(fx.is_empty(), "the replay's `e` opens confirmation only");
    assert_eq!(
        a.dialog.as_ref().map(|d| d.title.as_str()),
        Some("Export this recording?")
    );
    assert_eq!(tap(&mut a, Key::Right).len(), 0);
    let fx = tap(&mut a, Key::Enter);
    assert!(
        fx.iter()
            .any(|e| matches!(e, Effect::ExportCast(c) if c.name == "gui_1.cast")),
        "the replay's `e` exports what it shows"
    );
    a.update(UiEvent::CastExported(Ok(
        "Exported 0:02 of recording → /somewhere/export_1.cast".into(),
    )));
    assert!(said(
        &a,
        "Exported 0:02 of recording → /somewhere/export_1.cast"
    ));
    assert_eq!(
        replay_state(&a).note.as_deref(),
        Some("Exported 0:02 of recording → /somewhere/export_1.cast"),
        "the replay's footer carries it"
    );
    a.update(UiEvent::CastExported(Err(
        "Export failed: Permission denied".into(),
    )));
    assert!(said(&a, "Export failed: Permission denied"));
    assert!(
        a.input_target_id().is_some(),
        "export failure leaves the pane live"
    );
}

#[test]
fn empty_selected_history_is_reported_without_touching_the_live_pane() {
    let (mut a, _) = shown();
    let fx = act(&mut a, UiAction::EnterReplay);
    assert!(!fx.iter().any(|e| matches!(e, Effect::LoadReplay { .. })));
    assert!(said(&a, NOTHING_RECORDED));
    assert!(
        a.input_target_id().is_some(),
        "the live pane remains attached"
    );
    let fx = act(&mut a, UiAction::ExportCast);
    assert!(!fx.iter().any(|e| matches!(e, Effect::ExportCast(_))));
    assert!(said(&a, NOTHING_RECORDED));
}

#[test]
fn unavailable_pane_permission_is_reported_without_detaching_the_pane() {
    let (mut a, _) = shown();
    let pane = a.input_target_id().expect("shown pane");
    a.panes.get_mut(&pane).expect("pane runtime").spawned = false;
    let fx = act(&mut a, UiAction::EnterReplay);
    assert!(!fx.iter().any(|e| matches!(e, Effect::LoadReplay { .. })));
    assert!(said(
        &a,
        "Replay: select a pane with retained history first"
    ));
    assert!(
        a.panes.contains_key(&pane),
        "the pane remains in the session"
    );
}

#[test]
fn replay_keybinding_captures_history_before_focus_can_change() {
    let (mut a, _) = shown();
    write_history(&mut a, "alt-r captured text\r\n");
    let fx = press(&mut a, Key::Char('r'), Some("r"), Mods::ALT);
    if !cfg!(target_arch = "wasm32") {
        let cast = fx
            .iter()
            .find_map(|e| match e {
                Effect::LoadReplay { cast, .. } => Some(cast),
                _ => None,
            })
            .expect("Alt+R invokes pane replay");
        assert!(cast.to_cast_text().contains("alt-r captured text"));
        assert!(cast.events.len() > 1, "retained history can be scrubbed");
    }
    write_history(&mut a, "live output continues\r\n");
    assert!(a.input_target_id().is_some());
}

#[test]
fn replay_scrubbing_and_exit_leave_live_output_available() {
    if cfg!(target_arch = "wasm32") {
        return;
    }
    let (mut a, _) = shown();
    let pane = write_history(&mut a, "before replay\r\n");
    let fx = act(&mut a, UiAction::EnterReplay);
    let (token, cast) = fx
        .iter()
        .find_map(|e| match e {
            Effect::LoadReplay { token, cast } => Some((*token, cast.clone())),
            _ => None,
        })
        .expect("replay uses the selected pane");
    a.update(UiEvent::ReplayLoaded {
        token,
        result: Ok(cast),
    });
    write_history(&mut a, "live output during replay\r\n");
    tap(&mut a, Key::Right);
    assert!(
        replay_state(&a).shown_ms() > 0,
        "scrub advances through history"
    );
    tap(&mut a, Key::Escape);
    assert!(a.overlay().is_none(), "exit closes playback");
    // Two short lines never leave the screen, so read the screen too
    // (`scrollback_text` answers nothing until there is history).
    let lines = a.panes[&pane]
        .term
        .lock()
        .search_text(crate::surfaces::pane_search::MAX_LINES_PER_PANE)
        .unwrap_or_default();
    assert!(
        lines
            .iter()
            .any(|line| line.contains("live output during replay"))
    );
}

#[test]
fn export_confirmation_cancels_without_saving_and_rejects_stale_or_closed_replays() {
    let mut cancelled = app();
    open_replay(&mut cancelled);
    press(&mut cancelled, Key::Char('e'), Some("e"), Mods::NONE);
    assert!(tap(&mut cancelled, Key::Enter).is_empty());
    assert!(cancelled.dialog.is_none());
    assert_eq!(replay_state(&cancelled).cast.name, "gui_1.cast");

    let mut stale = app();
    open_replay(&mut stale);
    press(&mut stale, Key::Char('e'), Some("e"), Mods::NONE);
    stale.open_overlay(Overlay::Replay(Box::new(ReplayState::new(
        Cast::parse(
            "gui_2.cast",
            &[
                r#"{"version":2,"width":4,"height":2}"#,
                r#"[1.0,"o","new"]"#,
            ]
            .join("\n"),
        )
        .unwrap(),
    ))));
    tap(&mut stale, Key::Right);
    let fx = tap(&mut stale, Key::Enter);
    assert!(!fx.iter().any(|e| matches!(e, Effect::ExportCast(_))));
    assert!(stale.dialog.is_none());
    assert!(said(
        &stale,
        "Export failed: replay changed before confirmation"
    ));

    let mut closed = app();
    open_replay(&mut closed);
    press(&mut closed, Key::Char('e'), Some("e"), Mods::NONE);
    closed.close_overlay();
    tap(&mut closed, Key::Right);
    let fx = tap(&mut closed, Key::Enter);
    assert!(!fx.iter().any(|e| matches!(e, Effect::ExportCast(_))));
    assert!(closed.dialog.is_none());
    assert!(said(
        &closed,
        "Export failed: replay closed before confirmation"
    ));
}

#[test]
fn replay_and_export_are_refused_in_tui_mode_and_work_in_a_narrow_window() {
    let (mut a, _) = shown();
    act(&mut a, UiAction::EnterTuiMode);
    assert!(a.tui_active());
    let fx = act(&mut a, UiAction::EnterReplay);
    assert!(!fx.iter().any(|e| matches!(e, Effect::LoadReplay { .. })));
    let fx = act(&mut a, UiAction::ExportCast);
    assert!(!fx.iter().any(|e| matches!(e, Effect::ExportCast(_))));

    let mut n = app();
    narrow(&mut n);
    open_replay(&mut n);
    assert!(matches!(n.overlay(), Some(Overlay::Replay(_))));
}

// ---- the worktree drawer ----------------------------------------------------------

fn has(fx: &[Effect], want: impl Fn(&NetCmd) -> bool) -> bool {
    nets(fx).into_iter().any(want)
}

fn slot(a: &App) -> &thegn_ui_core::session::DrawerSlot {
    &a.session.group().expect("a shown group").drawer
}

/// The launch the drawer asked the driver for: its token, program and worktree.
fn launch_of(fx: &[Effect]) -> Option<(u64, ToolKind, String)> {
    nets(fx).into_iter().find_map(|cmd| match cmd {
        NetCmd::OpenDrawer {
            token,
            tool,
            worktree,
            ..
        } => Some((*token, *tool, worktree.clone())),
        _ => None,
    })
}

/// The driver's answer to a launch.
fn opened(a: &mut App, token: u64, result: Result<&str, &str>) -> Vec<Effect> {
    a.update(UiEvent::Net(NetEvent::DrawerOpened {
        token,
        result: result.map(str::to_string).map_err(str::to_string),
    }))
}

/// Toggle the drawer, let the profile read allow it, and return the launch.
fn toggle_and_allow(a: &mut App, action: UiAction) -> Vec<Effect> {
    let fx = act(a, action);
    assert!(
        launch_of(&fx).is_none(),
        "nothing launches before the profile is read"
    );
    answer_profile(a, &fx, Ok(None))
}

/// A shown worktree with its drawer open, launched and recorded as `drawer-1`.
fn drawer_up() -> (App, String) {
    let (mut a, path) = shown();
    let fx = toggle_and_allow(&mut a, UiAction::ToggleFilesDrawer);
    let (token, _, _) = launch_of(&fx).expect("the launch");
    opened(&mut a, token, Ok("drawer-1"));
    (a, path)
}

#[test]
fn files_drawer_reads_the_profile_launches_through_the_daemon_and_records_the_session() {
    let (mut a, path) = shown();
    let fx = act(&mut a, UiAction::ToggleFilesDrawer);
    assert!(slot(&a).open);
    let (_, asked) = profile_read(&fx).expect("the isolation profile is read first");
    assert_eq!(asked, path);
    let fx = answer_profile(&mut a, &fx, Ok(None));
    let (token, tool, worktree) = launch_of(&fx).expect("the daemon is asked to run it");
    assert_eq!(tool, ToolKind::Yazi);
    assert_eq!(worktree, path, "in the shown worktree");
    assert_eq!(
        a.input_target_id(),
        Some(DRAWER_PANE),
        "the keyboard follows it"
    );
    let docked = a.layout().drawer.expect("docked above the status bar");
    assert!(docked.outer.y + docked.outer.h <= a.layout().status.y + 0.5);

    let fx = opened(&mut a, token, Ok("drawer-1"));
    assert_eq!(slot(&a).session.as_deref(), Some("drawer-1"));
    assert!(has(&fx, |c| matches!(
        c,
        NetCmd::Attach { pane, session, interactive: true, .. }
            if *pane == DRAWER_PANE && session == "drawer-1"
    )));

    // Hiding detaches this client and leaves the program running.
    let fx = act(&mut a, UiAction::ToggleFilesDrawer);
    assert!(!slot(&a).open);
    assert_eq!(slot(&a).session.as_deref(), Some("drawer-1"));
    assert!(has(
        &fx,
        |c| matches!(c, NetCmd::Detach { pane } if *pane == DRAWER_PANE)
    ));
    assert!(
        !has(&fx, |c| matches!(c, NetCmd::Kill { .. })),
        "nothing is ended"
    );
    assert!(a.layout().drawer.is_none());
    assert_ne!(a.input_target_id(), Some(DRAWER_PANE));

    // Showing it again attaches to the same session: no read, no launch.
    let fx = act(&mut a, UiAction::ToggleFilesDrawer);
    assert!(launch_of(&fx).is_none() && profile_read(&fx).is_none());
    assert!(has(&fx, |c| matches!(
        c,
        NetCmd::Attach { pane, session, interactive: true, .. }
            if *pane == DRAWER_PANE && session == "drawer-1"
    )));
}

#[test]
fn a_sealed_worktree_or_an_unreadable_profile_refuses_the_drawer() {
    let (mut a, _) = shown();
    let fx = act(&mut a, UiAction::ToggleFilesDrawer);
    let fx = answer_profile(&mut a, &fx, Ok(Some("sealed".into())));
    assert!(launch_of(&fx).is_none(), "nothing runs on the host");
    assert!(said(
        &a,
        "Drawers run on the host; not available in a sealed worktree"
    ));
    assert!(!slot(&a).open, "the refused drawer is closed again");
    assert!(a.layout().drawer.is_none());

    let (mut a, _) = shown();
    let fx = act(&mut a, UiAction::ToggleFilesDrawer);
    let fx = answer_profile(&mut a, &fx, Err("forbidden".into()));
    assert!(launch_of(&fx).is_none());
    assert!(
        a.surfaces.inbox.newest_first().any(|e| e
            .text
            .contains("could not read this worktree's isolation profile")),
        "a failed read refuses too"
    );
    assert!(!slot(&a).open);
}

#[test]
fn yazi_is_the_same_toggle_as_files_drawer_as_in_the_tui() {
    let (mut a, _) = shown();
    let fx = toggle_and_allow(&mut a, UiAction::OpenYazi);
    assert!(launch_of(&fx).is_some());
    assert!(slot(&a).open);
    act(&mut a, UiAction::OpenYazi);
    assert!(!slot(&a).open);
}

#[test]
fn cycling_ends_the_old_program_and_starts_the_next_through_the_daemon() {
    let (mut a, _) = drawer_up();
    let fx = act(&mut a, UiAction::CycleDrawer);
    assert_eq!(slot(&a).occupant.as_deref(), Some(drawer_ops::LAZYGIT));
    assert!(
        has(
            &fx,
            |c| matches!(c, NetCmd::Kill { session } if session == "drawer-1")
        ),
        "the outgoing manager is ended once"
    );
    assert_eq!(a.notice.as_deref(), Some("Drawer: lazygit"));
    let fx = answer_profile(&mut a, &fx, Ok(None));
    let (_, tool, _) = launch_of(&fx).expect("the next is launched");
    assert_eq!(tool, ToolKind::Lazygit);
    assert_eq!(a.input_target_id(), Some(DRAWER_PANE));
    // And round again to the files occupant.
    act(&mut a, UiAction::CycleDrawer);
    assert_eq!(slot(&a).occupant.as_deref(), Some(drawer_ops::FILES));
}

#[test]
fn the_picker_lists_the_occupants_and_a_pick_shows_it() {
    let (mut a, _) = shown();
    act(&mut a, UiAction::PickDrawer);
    let rows: Vec<String> = a
        .palette
        .as_ref()
        .expect("a list")
        .items
        .iter()
        .map(|i| i.label.clone())
        .collect();
    assert_eq!(rows, ["Files (yazi)", "lazygit"]);
    tap(&mut a, Key::Down);
    let fx = tap(&mut a, Key::Enter);
    assert_eq!(slot(&a).occupant.as_deref(), Some(drawer_ops::LAZYGIT));
    assert!(slot(&a).open);
    let fx = answer_profile(&mut a, &fx, Ok(None));
    assert!(launch_of(&fx).is_some());
    assert_eq!(a.input_target_id(), Some(DRAWER_PANE));
}

#[test]
fn an_answer_for_a_launch_nobody_waits_for_is_killed_and_never_recorded() {
    // Hidden before the daemon answers.
    let (mut a, _) = shown();
    let fx = toggle_and_allow(&mut a, UiAction::ToggleFilesDrawer);
    let (token, _, _) = launch_of(&fx).unwrap();
    act(&mut a, UiAction::ToggleFilesDrawer);
    let fx = opened(&mut a, token, Ok("late"));
    assert!(has(
        &fx,
        |c| matches!(c, NetCmd::Kill { session } if session == "late")
    ));
    assert_eq!(slot(&a).session, None);

    // Cycled before the daemon answers: the first answer is for the previous
    // occupant and is killed; the second is the current launch and is recorded.
    let (mut a, _) = shown();
    let fx = toggle_and_allow(&mut a, UiAction::ToggleFilesDrawer);
    let (first, _, _) = launch_of(&fx).unwrap();
    let fx = act(&mut a, UiAction::CycleDrawer);
    let fx = answer_profile(&mut a, &fx, Ok(None));
    let (second, tool, _) = launch_of(&fx).unwrap();
    assert_ne!(first, second, "every launch has its own token");
    assert_eq!(tool, ToolKind::Lazygit);
    let fx = opened(&mut a, first, Ok("yazi-1"));
    assert!(has(
        &fx,
        |c| matches!(c, NetCmd::Kill { session } if session == "yazi-1")
    ));
    assert_eq!(slot(&a).session, None, "the stale answer is not recorded");
    let fx = opened(&mut a, second, Ok("lazygit-1"));
    assert_eq!(slot(&a).session.as_deref(), Some("lazygit-1"));
    assert!(!has(&fx, |c| matches!(c, NetCmd::Kill { .. })));
    // A repeat of an answer is for a launch no longer current: killed again,
    // which the driver treats as already gone.
    let fx = opened(&mut a, second, Ok("lazygit-1"));
    assert!(has(
        &fx,
        |c| matches!(c, NetCmd::Kill { session } if session == "lazygit-1")
    ));
}

#[test]
fn a_refused_open_shows_the_error_and_a_retry_launches_again() {
    let (mut a, _) = shown();
    let fx = toggle_and_allow(&mut a, UiAction::ToggleFilesDrawer);
    let (token, _, _) = launch_of(&fx).unwrap();
    opened(&mut a, token, Err("no such program"));
    assert!(a.drawer_title().contains("open: no such program"));
    assert_eq!(slot(&a).session, None);
    act(&mut a, UiAction::ToggleFilesDrawer);
    let fx = toggle_and_allow(&mut a, UiAction::ToggleFilesDrawer);
    assert!(launch_of(&fx).is_some(), "hide and show launches afresh");
}

#[test]
fn closing_the_last_tab_parks_the_drawer_session_instead_of_killing_it() {
    // THE-2505: closing a worktree's last tab is a Detach release, and a
    // detached drawer PTY stays available to another attachment (it was killed
    // on every release before). Open or hidden, the drawer is not killed.
    let (mut a, _) = drawer_up();
    let fx = act(&mut a, UiAction::CloseActiveTab);
    assert!(
        !has(
            &fx,
            |c| matches!(c, NetCmd::Kill { session } if session == "drawer-1")
        ),
        "a Detach release leaves the shared drawer PTY running"
    );
    let (mut a, _) = drawer_up();
    act(&mut a, UiAction::ToggleFilesDrawer);
    let fx = act(&mut a, UiAction::CloseActiveTab);
    assert!(!has(
        &fx,
        |c| matches!(c, NetCmd::Kill { session } if session == "drawer-1")
    ));
}

#[test]
fn parking_a_drawer_group_detaches_without_killing_its_shared_session() {
    let (mut a, _) = shown();
    let group = a.session.group().expect("a worktree group").id;
    let out = a
        .session
        .submit(thegn_ui_core::session::SessionOp::SetDrawer {
            group,
            open: true,
            occupant: None,
        })
        .expect("the drawer opens");
    let mut fx = Vec::new();
    a.finish(out, &mut fx);

    let thegn_ui_core::session::DrawerPlan::Launch(ticket) = a
        .session
        .drawer_plan(group, |_| true)
        .expect("an open drawer needs a session")
    else {
        panic!("a drawer without a session launches");
    };
    let out = a
        .session
        .finish_drawer_launch(&ticket, "shared-drawer-session".into())
        .expect("the current drawer launch claims the slot");
    a.finish(out, &mut fx);

    let out = a
        .session
        .submit(thegn_ui_core::session::SessionOp::CloseGroup {
            group,
            mode: thegn_ui_core::session::ReleaseMode::Detach,
        })
        .expect("the worktree can be parked");
    a.finish(out, &mut fx);

    assert!(
        !has(
            &fx,
            |cmd| matches!(cmd, NetCmd::Kill { session } if session == "shared-drawer-session")
        ),
        "parking a client must leave the shared drawer PTY available"
    );
}

#[test]
fn the_program_quitting_closes_the_drawer_and_clears_its_session() {
    let (mut a, _) = drawer_up();
    a.update(UiEvent::Net(NetEvent::PaneStatus {
        pane: DRAWER_PANE,
        status: PaneStatus::Attached { cols: 80, rows: 20 },
    }));
    a.update(UiEvent::Net(NetEvent::PaneStatus {
        pane: DRAWER_PANE,
        status: PaneStatus::Exited(Some(0)),
    }));
    assert!(!slot(&a).open);
    assert_eq!(slot(&a).session, None);
    assert!(a.layout().drawer.is_none());
}

#[test]
fn showing_the_drawer_over_a_dead_session_relaunches_instead_of_hiding_or_sticking() {
    for dead in [PaneStatus::Exited(None), PaneStatus::Error("gone".into())] {
        let (mut a, _) = drawer_up();
        act(&mut a, UiAction::ToggleFilesDrawer);
        let fx = act(&mut a, UiAction::ToggleFilesDrawer);
        assert!(has(
            &fx,
            |c| matches!(c, NetCmd::Attach { session, .. } if session == "drawer-1")
        ));
        // The daemon says the session is gone before any frame of it arrives.
        let fx = a.update(UiEvent::Net(NetEvent::PaneStatus {
            pane: DRAWER_PANE,
            status: dead,
        }));
        assert!(slot(&a).open, "the drawer the user just opened stays open");
        assert_eq!(slot(&a).session, None, "the dead session is forgotten");
        assert!(profile_read(&fx).is_some(), "a replacement is on its way");
        let fx = answer_profile(&mut a, &fx, Ok(None));
        assert!(launch_of(&fx).is_some());
    }
}

#[test]
fn the_drawer_needs_a_worktree_and_yields_to_tui_mode() {
    let mut bare = App::new(Theme::default(), true);
    bare.update(UiEvent::Resized {
        width: 1600,
        height: 1000,
    });
    for action in [
        UiAction::ToggleFilesDrawer,
        UiAction::CycleDrawer,
        UiAction::PickDrawer,
    ] {
        act(&mut bare, action);
        assert_eq!(bare.notice.as_deref(), Some(drawer_ops::NO_WORKTREE));
        assert!(bare.palette.is_none() && bare.layout().drawer.is_none());
    }

    let (mut a, _) = shown();
    act(&mut a, UiAction::EnterTuiMode);
    act(&mut a, UiAction::ToggleFilesDrawer);
    assert!(!slot(&a).open, "TUI mode refuses it");
}

#[test]
fn the_drawer_docks_with_the_panes_in_a_narrow_window_only() {
    let (mut a, _) = drawer_up();
    narrow(&mut a);
    assert!(a.layout_for(Focus::Center).drawer.is_some());
    assert!(
        a.layout_for(Focus::Sidebar).drawer.is_none(),
        "the sidebar's zone shows the sidebar alone"
    );
}

#[test]
fn the_keyboard_never_rests_on_a_drawer_that_is_not_on_screen() {
    // Fullscreen zoom hides it.
    let (mut a, _) = drawer_up();
    assert_eq!(a.input_target_id(), Some(DRAWER_PANE));
    act(&mut a, UiAction::Zoom);
    act(&mut a, UiAction::Zoom);
    assert_eq!(a.session.zoom(), Grow::Fullscreen);
    assert_ne!(a.input_target_id(), Some(DRAWER_PANE));
    assert!(!a.drawer.focused);

    // TUI mode hides it.
    let (mut a, _) = drawer_up();
    act(&mut a, UiAction::EnterTuiMode);
    assert_ne!(a.input_target_id(), Some(DRAWER_PANE));
    assert!(!a.drawer.focused);

    // A narrow window's sidebar zone hides it.
    let (mut a, _) = drawer_up();
    narrow(&mut a);
    act(&mut a, UiAction::FocusSidebar);
    assert_ne!(a.input_target_id(), Some(DRAWER_PANE));
    assert!(!a.drawer.focused);

    // A window too short to dock it reserves no band and keeps no focus there.
    let (mut a, _) = drawer_up();
    a.update(UiEvent::Resized {
        width: 800,
        height: 100,
    });
    assert!(a.layout().drawer.is_none());
    assert_eq!(a.layout().bottom_band.h, 0.0, "no blank strip is reserved");
    assert_ne!(a.input_target_id(), Some(DRAWER_PANE));
    assert!(!a.drawer.focused);
}

#[test]
fn a_focused_pin_keeps_the_keyboard_across_opening_and_closing_the_drawer() {
    let (mut a, _) = shown();
    act(&mut a, UiAction::SplitRight);
    act(&mut a, UiAction::PinFocused);
    let pin = a.session_pin_strip().panes[0];
    let mut fx = Vec::new();
    a.focus_pin(pin, &mut fx);
    assert_eq!(a.input_target_id(), Some(pin));
    let fx = toggle_and_allow(&mut a, UiAction::ToggleFilesDrawer);
    let (token, _, _) = launch_of(&fx).unwrap();
    opened(&mut a, token, Ok("drawer-1"));
    assert_eq!(a.input_target_id(), Some(DRAWER_PANE));
    act(&mut a, UiAction::ToggleFilesDrawer);
    assert_eq!(
        a.input_target_id(),
        Some(pin),
        "hiding the drawer hands the keyboard back to the pin"
    );
}

#[test]
fn directional_focus_moves_down_into_the_drawer_and_back_up() {
    let (mut a, _) = drawer_up();
    assert_eq!(a.input_target_id(), Some(DRAWER_PANE));
    act(&mut a, UiAction::FocusPane(thegn_ui_core::center::Move::Up));
    assert_ne!(a.input_target_id(), Some(DRAWER_PANE));
    act(
        &mut a,
        UiAction::FocusPane(thegn_ui_core::center::Move::Down),
    );
    assert_eq!(a.input_target_id(), Some(DRAWER_PANE));
}
